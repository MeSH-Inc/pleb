use serde::{Deserialize, Serialize};

use super::{
    acquire::{
        acquire_page, acquire_raw_source, check_capture_robots, AcquireRequest, AcquisitionMode,
    },
    validate_public_runtime, ContentOutcome, FetchError, PublicFetchRequest,
};
use crate::extract::{
    self, CanonicalExtractOptions, ExtractOptions, ExtractedDocument, RevealPolicy,
};
use crate::http_evidence::CustodyAdmission;
use crate::policy::{RenderMode, ResourcePolicy};
use crate::runtime::{Acquisition, RuntimeContext};
use crate::transport::{HttpCacheEvidence, PublicCaptureDisallowedError};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectionRecipe {
    Html {
        base_url: Option<String>,
    },
    RawForgeCode {
        filename: String,
        language: Option<String>,
    },
    RawForgeMarkdown {
        raw_url: String,
        logical_url: String,
    },
    MarkdownMirror {
        html_final_url: String,
        mirror_url: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_paid_content: bool,
    },
    NegotiatedMarkdown {
        base_url: Option<String>,
    },
    Pdf,
    StructuredData {
        content_type: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
    },
    PlainText {
        content_type: Option<String>,
    },
}

#[derive(Debug)]
pub struct AcquiredRepresentation {
    pub raw_bytes: Vec<u8>,
    pub acquired_sha256: String,
    pub requested_url: String,
    pub final_url: String,
    pub representation_url: Option<String>,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    pub cache_evidence: HttpCacheEvidence,
    pub recipe: ProjectionRecipe,
    pub navigational_links: super::NavigationLinks,
    pub(super) pending_pdf_cache: Option<super::PendingPdfCacheCommit>,
    pub(super) cached: bool,
    pub(super) acquisition_source: crate::history::AcquisitionSource,
}

pub use crate::extract::ProjectionUnitStart;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectionUnitsHint {
    Markdown,
    Pdf {
        pages: Vec<(usize, usize)>,
        document_tail_start: Option<usize>,
    },
    OpenApi {
        spans: Vec<ProjectionUnitStart>,
    },
}

#[derive(Debug)]
pub struct ProjectedRepresentation {
    pub document: ExtractedDocument,
    pub content_outcome: ContentOutcome,
    pub units_hint: ProjectionUnitsHint,
    /// Scripts may still add text that stored HTML does not show, so it cannot prove absence.
    pub large_hydration_payload: bool,
}

pub(super) fn require_public_capture_evidence(
    evidence: &HttpCacheEvidence,
    mime: Option<&str>,
) -> Result<(), FetchError> {
    CustodyAdmission::check(evidence)
        .map(|_| ())
        .map_err(|refusal| {
            FetchError::Transport(PublicCaptureDisallowedError::new(refusal, mime).into())
        })
}

pub async fn acquire_public_representation_for_evidence(
    ctx: &RuntimeContext,
    request: &PublicFetchRequest,
) -> Result<AcquiredRepresentation, FetchError> {
    acquire_public_representation_typed(ctx, request)
        .await
        .map_err(|err| match &err {
            FetchError::Transport(source) if source.is::<PublicCaptureDisallowedError>() => {
                let refusal = source
                    .downcast_ref::<PublicCaptureDisallowedError>()
                    .unwrap();
                FetchError::InvalidInput(refusal.to_string())
            }
            _ => err,
        })
}

pub(crate) async fn acquire_public_representation_typed(
    ctx: &RuntimeContext,
    request: &PublicFetchRequest,
) -> Result<AcquiredRepresentation, FetchError> {
    acquire_public_representation_for_evidence_inner(ctx, request)
        .await
        .map_err(|err| match &err {
            FetchError::Transport(source) if source.is::<PublicCaptureDisallowedError>() => err,
            _ => super::sanitize_public_capture_error(err),
        })
}

async fn acquire_public_representation_for_evidence_inner(
    ctx: &RuntimeContext,
    request: &PublicFetchRequest,
) -> Result<AcquiredRepresentation, FetchError> {
    let options = request.options();
    validate_public_runtime(ctx, options.public_only)?;
    if options.extract.reveal.is_explicit()
        || options.resources != ResourcePolicy::None
        || options.referer.is_some()
    {
        return Err(FetchError::InvalidInput(
            "evidence capture forbids browser actions, manifests and referer".into(),
        ));
    }
    let requested = super::parse_http_url(request.url())?;
    let raw_source = options
        .applies_rewrites()
        .then(|| crate::policy::resolve_raw_source_candidate(&requested))
        .flatten();
    super::acquire::validate_capture_url(&requested, options.public_only)?;
    // Public transport uses an isolated, DNS-pinned client for every hop, and
    // permitted localhost test egress also needs a fresh, cookieless client.
    // Never touch `ctx.client()` so capture never starts a persistent Cronet
    // engine or contends with a running daemon.
    let limiter = &ctx.politeness;
    let scope = (ctx as &dyn Acquisition).scope(options.public_only)?;
    let ctx: &dyn Acquisition = &scope;
    let client = if options.public_only {
        ctx.client()?
    } else {
        std::sync::Arc::new(
            crate::transport::TransportClient::new_anonymous_cookieless(None, ctx.timeout())?
                .with_politeness(limiter),
        )
    };
    let mode = AcquisitionMode::PublicEvidenceCapture {
        robots_client: &client,
    };
    if raw_source.is_some() {
        check_capture_robots(ctx, &client, &requested, options.public_only).await?;
    }
    let representation = if let Some(raw) = raw_source {
        acquire_raw_source(
            ctx,
            super::acquire::RawSourceRequest {
                override_client: Some(&client),
                original_url: request.url(),
                effective_url: &requested,
                candidate: &raw,
                options,
                authorized_origin: None,
                mode,
            },
        )
        .await?
    } else {
        None
    };
    let representation = match representation {
        Some(representation) => representation,
        None => {
            acquire_page(
                ctx,
                AcquireRequest {
                    override_client: Some(&client),
                    parsed: &requested,
                    render_mode: RenderMode::Cronet,
                    source_mode: options.source,
                    wait_for_selector: None,
                    respect_robots: true,
                    reveal: RevealPolicy::None,
                    scroll_steps: 0,
                    no_cache: true,
                    public_only: options.public_only,
                    authorized_origin: None,
                    collect_links: false,
                    expected_sha256: options.expected_sha256.as_deref(),
                    mode,
                    disable_structured_api: true,
                    save_unsupported: false,
                },
                None,
            )
            .await?
            .into_handoff(request.url(), options.expected_sha256.as_deref())
            .await?
            .0
        }
    };
    debug_assert!(representation.pending_pdf_cache.is_none());
    if representation.status_code != 200 {
        return Err(FetchError::HttpError {
            url: representation.final_url,
            status: representation.status_code,
        });
    }
    require_public_capture_evidence(
        &representation.cache_evidence,
        representation.content_type.as_deref(),
    )?;
    Ok(representation)
}

/// Project the exact stored representation without network access.
pub async fn project_representation(
    ctx: &RuntimeContext,
    raw_bytes: &[u8],
    recipe: &ProjectionRecipe,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ProjectedRepresentation, FetchError> {
    project_representation_offline(
        ctx.config.pdf_worker_executable.as_deref(),
        raw_bytes,
        recipe,
        content_type,
        options,
    )
    .await
}

/// Check the body independently of its display cap. Offline replay always
/// requires the entire body. Saved PDFs can apply a cap after the commit.
pub(super) fn matches_canonical_body(options: &ExtractOptions) -> bool {
    let canonical = CanonicalExtractOptions::canonical().to_extract_options();
    // Snapshots saved before `auto` recorded `none`. Both replay from the stored bytes.
    options.format == canonical.format
        && options.scope == canonical.scope
        && !options.reveal.is_explicit()
        && options.include_images == canonical.include_images
        && options.include_links == canonical.include_links
        && !options.has_selection_or_offset()
        && options.max_entries.is_none()
        && options.resource_kinds.is_empty()
}

/// Optional already-decoded / already-parsed inputs supplied by live and offline callers so
/// unifying on [`prepare_representation_draft`] adds zero extra decodes or DOM parses.
#[derive(Default)]
pub(super) struct RepresentationInputs<'a> {
    pub(super) decoded: Option<(&'a str, bool)>,
    pub(super) parsed: Option<extract::ParsedHtml>,
    pub(super) override_base_url: Option<&'a url::Url>,
    pub(super) classify_html_shell: bool,
    pub(super) preserve_forge_structured_source: bool,
}

fn resolve_plan_url(
    override_url: Option<&url::Url>,
    url: Option<&str>,
) -> Result<url::Url, FetchError> {
    if let Some(url) = override_url {
        return Ok(url.clone());
    }
    match url {
        Some(url) => super::parse_http_url(url),
        None => Ok(url::Url::parse(crate::extract::url::OFFLINE_NO_BASE_URL)
            .expect("static offline sentinel URL is valid")),
    }
}

pub(super) fn prepare_representation_draft(
    recipe: &ProjectionRecipe,
    raw_bytes: &[u8],
    content_type: Option<&str>,
    options: &ExtractOptions,
    inputs: RepresentationInputs<'_>,
) -> Result<(extract::ExtractedDocumentDraft, Option<super::OfflineHtml>), FetchError> {
    let decode = |mime: Option<&str>| -> (std::borrow::Cow<'_, str>, bool) {
        match inputs.decoded {
            Some((text, lossy)) => (std::borrow::Cow::Borrowed(text), lossy),
            None => extract::decode_text_bytes_with_status(raw_bytes, mime),
        }
    };
    let mut parsed = inputs.parsed;
    let mut html = None;
    let (draft, lossy) = match recipe {
        ProjectionRecipe::Pdf => unreachable!("PDF dispatched to the worker"),
        ProjectionRecipe::Html { base_url } => {
            let inferred;
            let mime = if extract::is_html_content_type(content_type) {
                content_type
            } else {
                inferred = extract::html_content_type(content_type);
                Some(inferred.as_str())
            };
            let (decoded, lossy) = decode(mime);
            html = inputs
                .classify_html_shell
                .then(|| super::observe_offline_html(&decoded, &mut parsed));
            let draft = extract::extract_document_parsed_draft(
                &decoded,
                parsed,
                &resolve_plan_url(inputs.override_base_url, base_url.as_deref())?,
                mime,
                options,
            )?;
            (draft, lossy)
        }
        ProjectionRecipe::RawForgeCode { filename, language } => {
            let (decoded, lossy) = decode(content_type);
            (
                extract::raw_code_draft(filename, &decoded, language.as_deref(), options),
                lossy,
            )
        }
        ProjectionRecipe::RawForgeMarkdown {
            raw_url,
            logical_url,
        } => {
            let (decoded, lossy) = decode(content_type);
            let mut draft = extract::extract_document_core(
                &decoded,
                None,
                &super::parse_http_url(raw_url)?,
                &super::parse_http_url(logical_url)?,
                Some("text/markdown"),
                options,
            )?;
            if options.fragment_window_eligible() {
                if let Some(target @ extract::FragmentTarget::SourceLines { start, .. }) =
                    options.fragment.as_ref()
                {
                    let len = draft.document.content.len();
                    if let Some(start_offset) = extract::fragment::find_source_line_offset(
                        &draft.document.content,
                        0,
                        len,
                        *start,
                    ) {
                        draft.resolved_fragment = Some(extract::fragment::ResolvedFragment {
                            label: target.label(),
                            start_offset,
                            allow_heading_context: false,
                        });
                    } else {
                        draft.fragment_miss_warning = Some(
                            "Requested source line range is out of range; returning document from start."
                                .to_string(),
                        );
                    }
                }
            }
            (draft, lossy)
        }
        ProjectionRecipe::MarkdownMirror { .. } | ProjectionRecipe::NegotiatedMarkdown { .. } => {
            let (decoded, lossy) = decode(content_type);
            let body = if options.scope == extract::ExtractionScope::Full
                || options.format == extract::OutputFormat::Html
            {
                &decoded
            } else {
                extract::native_markdown::strip_schema_footer(&decoded)
            };
            let url = match recipe {
                ProjectionRecipe::MarkdownMirror { mirror_url, .. } => Some(mirror_url.as_str()),
                ProjectionRecipe::NegotiatedMarkdown { base_url } => base_url.as_deref(),
                _ => unreachable!(),
            };
            let url = resolve_plan_url(inputs.override_base_url, url)?;
            (
                extract::extract_document_core(
                    body,
                    None,
                    &url,
                    &url,
                    Some("text/markdown"),
                    options,
                )?,
                lossy,
            )
        }
        ProjectionRecipe::StructuredData {
            content_type: mime, ..
        }
        | ProjectionRecipe::PlainText { content_type: mime } => {
            let full_raw = inputs.preserve_forge_structured_source
                && matches!(recipe, ProjectionRecipe::StructuredData { .. })
                && options.scope == extract::ExtractionScope::Full
                && options.sections.is_empty();
            let effective_mime = if full_raw {
                content_type.or(mime.as_deref())
            } else {
                mime.as_deref().or(content_type).or(Some("text/plain"))
            };
            if full_raw {
                // Preserve source whitespace and JSON key order, without Markdown fences.
                let (decoded, lossy) = decode(effective_mime);
                (
                    ExtractedDocument::plain(None, decoded.into_owned(), false).into(),
                    lossy,
                )
            } else {
                let url = resolve_plan_url(inputs.override_base_url, base_url_of(recipe))?;
                match inputs.decoded {
                    Some((text, lossy)) => (
                        extract::extract_document_parsed_draft(
                            text,
                            None,
                            &url,
                            effective_mime,
                            options,
                        )?,
                        lossy,
                    ),
                    None => (
                        extract::extract_document_bytes_draft(
                            raw_bytes,
                            &url,
                            effective_mime,
                            options,
                        )?,
                        false,
                    ),
                }
            }
        }
    };
    let mut draft = draft;
    draft
        .document
        .mark_incomplete_if(lossy, extract::CompletenessFlags::LOSSY_DECODE);
    Ok((draft, html))
}

fn base_url_of(recipe: &ProjectionRecipe) -> Option<&str> {
    match recipe {
        ProjectionRecipe::StructuredData { base_url, .. } => base_url.as_deref(),
        _ => None,
    }
}

pub async fn project_representation_offline(
    pdf_worker_executable: Option<&std::path::Path>,
    raw_bytes: &[u8],
    recipe: &ProjectionRecipe,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ProjectedRepresentation, FetchError> {
    if options.max_bytes.is_some() || !matches_canonical_body(options) {
        return Err(FetchError::InvalidInput(
            "projection requires canonical extraction options".into(),
        ));
    }
    project_representation_with_options(
        pdf_worker_executable,
        raw_bytes,
        recipe,
        content_type,
        options,
        true,
        None,
    )
    .await
}

pub(super) async fn project_representation_with_options(
    pdf_worker_executable: Option<&std::path::Path>,
    raw_bytes: &[u8],
    recipe: &ProjectionRecipe,
    content_type: Option<&str>,
    options: &ExtractOptions,
    acquisition_complete: bool,
    acquisition_digest: Option<&str>,
) -> Result<ProjectedRepresentation, FetchError> {
    if *recipe == ProjectionRecipe::Pdf {
        let proj_ctx = extract::ProjectionContext::acquired(
            acquisition_complete,
            acquisition_digest.map(str::to_owned),
            false,
            false,
        );
        let result = extract::pdf::extract_pdf_for_document(
            raw_bytes,
            options,
            pdf_worker_executable,
            &proj_ctx,
        )
        .await
        .map_err(|error| FetchError::UnsupportedContentType {
            url: "stored representation".into(),
            content_type: Some("application/pdf".into()),
            byte_count: raw_bytes.len(),
            reason: super::pdf_worker_error_reason(error),
            saved_file: None,
        })?;
        return Ok(ProjectedRepresentation {
            document: result.document,
            content_outcome: result.content_outcome,
            units_hint: ProjectionUnitsHint::Pdf {
                pages: result.page_starts,
                document_tail_start: result.document_tail_start,
            },
            large_hydration_payload: false,
        });
    }
    // Bound queued copies of archived input as well as live projections.
    // Supervised PDFs above have a separate process and byte budget.
    let permit = crate::work::admit_cpu()
        .await
        .map_err(super::projection_worker_error)?;
    let (recipe, raw, content_type, options, digest) = (
        recipe.clone(),
        raw_bytes.to_vec(),
        content_type.map(str::to_owned),
        options.clone(),
        acquisition_digest.map(str::to_owned),
    );
    permit
        .run(move || {
            project_non_pdf(
                &recipe,
                &raw,
                content_type.as_deref(),
                &options,
                acquisition_complete,
                digest,
            )
        })
        .await
        .map_err(super::projection_worker_error)?
}

pub(super) fn apply_mirror_paywall_completeness(
    recipe: &ProjectionRecipe,
    options: &ExtractOptions,
    draft: &mut extract::ExtractedDocumentDraft,
) {
    if let ProjectionRecipe::MarkdownMirror {
        is_paid_content: true,
        ..
    } = recipe
    {
        if options.format != extract::OutputFormat::Html
            && extract::looks_paywall_truncated(&draft.document.content)
        {
            draft
                .document
                .mark_incomplete_if(true, extract::CompletenessFlags::PAYWALL_TRUNCATED);
            super::merge_warning(
                &mut draft.document.warning,
                Some(extract::PAYWALL_TRUNCATED_WARNING.to_string()),
            );
        }
    }
}

fn project_non_pdf(
    recipe: &ProjectionRecipe,
    raw_bytes: &[u8],
    content_type: Option<&str>,
    options: &ExtractOptions,
    acquisition_complete: bool,
    acquisition_digest: Option<String>,
) -> Result<ProjectedRepresentation, FetchError> {
    let (mut draft, html) = prepare_representation_draft(
        recipe,
        raw_bytes,
        content_type,
        options,
        RepresentationInputs {
            classify_html_shell: true,
            ..Default::default()
        },
    )?;
    apply_mirror_paywall_completeness(recipe, options, &mut draft);
    let content_outcome = match html.as_ref().map(|html| html.outcome) {
        Some(ContentOutcome::Complete) if draft.document.content.trim().is_empty() => {
            ContentOutcome::IncompleteShell
        }
        Some(outcome) => outcome,
        None => ContentOutcome::Complete,
    };
    let spans = std::mem::take(&mut draft.open_api_spans);
    let proj_ctx = extract::ProjectionContext::acquired(
        acquisition_complete && content_outcome == ContentOutcome::Complete,
        acquisition_digest,
        false,
        false,
    );
    let document = draft.capture(options, &proj_ctx);
    let units_hint = if spans.is_empty() {
        ProjectionUnitsHint::Markdown
    } else {
        ProjectionUnitsHint::OpenApi { spans }
    };
    Ok(ProjectedRepresentation {
        document,
        content_outcome,
        units_hint,
        large_hydration_payload: html.is_some_and(|html| html.large_hydration_payload),
    })
}

#[cfg(test)]
pub(super) fn raw_forge_draft(
    bytes: &[u8],
    recipe: &ProjectionRecipe,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<extract::ExtractedDocumentDraft, FetchError> {
    prepare_representation_draft(
        recipe,
        bytes,
        content_type,
        options,
        RepresentationInputs {
            preserve_forge_structured_source: true,
            ..Default::default()
        },
    )
    .map(|(draft, _)| draft)
}

pub(super) fn network_recipe(
    body: &[u8],
    final_url: &url::Url,
    representation_url: Option<&str>,
    strategy: &str,
    content_type: Option<&str>,
    mirror_is_paid_content: bool,
) -> ProjectionRecipe {
    if strategy == "markdown_negotiated" && !extract::has_positive_html_prefix(body, content_type) {
        return ProjectionRecipe::NegotiatedMarkdown {
            base_url: Some(final_url.to_string()),
        };
    }
    if strategy == "markdown_mirror" && !extract::has_positive_html_prefix(body, content_type) {
        return ProjectionRecipe::MarkdownMirror {
            html_final_url: final_url.to_string(),
            mirror_url: representation_url.unwrap_or(final_url.as_str()).to_owned(),
            is_paid_content: mirror_is_paid_content,
        };
    }
    document_recipe(body, final_url, Some(final_url.to_string()), content_type)
}

pub(super) fn data_content_type(
    format: extract::data::DataFormat,
    original: Option<&str>,
) -> String {
    use extract::data::DataFormat;
    let mime = match format {
        DataFormat::Json => "application/json",
        DataFormat::Ndjson => "application/x-ndjson",
        DataFormat::Csv => "text/csv",
        DataFormat::Tsv => "text/tab-separated-values",
    };
    mime_with_parameters(mime, original)
}

fn mime_with_parameters(mime: &str, original: Option<&str>) -> String {
    match original.and_then(|s| s.split_once(';')) {
        Some((_, parameters)) => format!("{mime};{parameters}"),
        None => mime.to_owned(),
    }
}

pub(crate) fn document_recipe(
    body: &[u8],
    format_url: &url::Url,
    base_url: Option<String>,
    content_type: Option<&str>,
) -> ProjectionRecipe {
    let mime = extract::extract_mime(content_type);
    if extract::is_verified_pdf_payload(content_type, format_url.path(), body) {
        ProjectionRecipe::Pdf
    } else if extract::has_positive_html_prefix(body, content_type)
        || extract::is_html_content_type(content_type)
    {
        ProjectionRecipe::Html { base_url }
    } else if crate::policy::is_markdown_content_type(content_type) {
        ProjectionRecipe::NegotiatedMarkdown { base_url }
    } else {
        let data = extract::effective_data_format(mime.as_deref(), format_url, body);
        let path = format_url.path().as_bytes();
        let is_plain_svg = mime.as_deref() == Some("text/plain")
            && path.len() >= 4
            && path[path.len() - 4..].eq_ignore_ascii_case(b".svg")
            && !extract::has_positive_html_prefix(body, None);
        let content_type = match (mime.as_deref(), data) {
            (Some("text/plain"), Some(format)) => Some(data_content_type(format, content_type)),
            (Some("text/plain"), None) if is_plain_svg => {
                Some(mime_with_parameters("image/svg+xml", content_type))
            }
            _ => content_type.map(str::to_owned),
        };
        if data.is_some()
            || matches!(
                mime.as_deref(),
                Some(
                    "application/xml"
                        | "text/xml"
                        | "application/rss+xml"
                        | "application/atom+xml"
                        | "application/rdf+xml"
                        | "application/feed+json"
                )
            )
        {
            ProjectionRecipe::StructuredData {
                content_type,
                base_url,
            }
        } else {
            ProjectionRecipe::PlainText { content_type }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::tests::StateDirectory;
    use crate::evidence::{
        index_projection, CollectionName, CommitSnapshot, EvidenceStore, McpAccess, OriginKind,
        UnitKind, DEFAULT_MAX_TOTAL_BYTES,
    };
    use crate::runtime::RuntimeConfig;

    #[tokio::test]
    async fn negotiated_and_mirrored_markdown_share_json_ld_cleanup() {
        let url = url::Url::parse("https://example.org/pricing").unwrap();
        let body = br#"# Plans

Use `<script type="application/ld+json">inline</script>`.

```html
<script type="application/ld+json">sample</script>
```

<script
 type="application/ld+json">{"name":"metadata"}</script>

```json
{"@context":"https://schema.org","@type":"WebPage","name":"footer metadata"}
```
"#;
        let options = CanonicalExtractOptions::canonical().to_extract_options();
        for strategy in ["markdown_negotiated", "markdown_mirror"] {
            let recipe = network_recipe(body, &url, None, strategy, Some("text/plain"), false);
            let doc =
                project_representation_offline(None, body, &recipe, Some("text/plain"), &options)
                    .await
                    .unwrap()
                    .document;
            assert!(
                doc.content.contains("inline</script>") && doc.content.contains("sample</script>")
            );
            assert!(!doc.content.contains("metadata"), "{}", doc.content);
        }
        let mut full = options.clone();
        full.scope = extract::ExtractionScope::Full;
        let (draft, _) = prepare_representation_draft(
            &ProjectionRecipe::NegotiatedMarkdown {
                base_url: Some(url.to_string()),
            },
            body,
            None,
            &full,
            RepresentationInputs::default(),
        )
        .unwrap();
        assert!(draft.document.content.contains("footer metadata"));
        let forge = ProjectionRecipe::RawForgeMarkdown {
            raw_url: url.to_string(),
            logical_url: url.to_string(),
        };
        let doc = project_representation_offline(None, body, &forge, None, &options)
            .await
            .unwrap()
            .document;
        assert!(doc.content.contains("footer metadata"));
    }

    #[test]
    fn public_hop_admission_uses_privacy_and_completeness_without_freshness() {
        let public = HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["max-age=0, no-cache".into()],
            vary: vec!["Accept-Encoding, accept".into()],
            ..Default::default()
        };
        assert!(require_public_capture_evidence(&public, None).is_ok());
        for evidence in [
            HttpCacheEvidence {
                cache_evidence_complete: false,
                ..public.clone()
            },
            HttpCacheEvidence {
                disqualified_any_hop: true,
                ..public.clone()
            },
            HttpCacheEvidence {
                had_set_cookie_any_hop: true,
                ..public.clone()
            },
            HttpCacheEvidence {
                transport_used_cookies: true,
                ..public.clone()
            },
            HttpCacheEvidence {
                cache_control: vec!["private=\"Set-Cookie\"".into()],
                ..public.clone()
            },
            HttpCacheEvidence {
                cache_control: vec!["no-store".into()],
                ..public.clone()
            },
            HttpCacheEvidence {
                vary: vec!["Accept, Authorization".into()],
                ..public.clone()
            },
            HttpCacheEvidence {
                vary: vec!["User-Agent".into()],
                ..public.clone()
            },
            HttpCacheEvidence {
                vary: vec!["Cookie".into()],
                ..public.clone()
            },
            HttpCacheEvidence {
                vary: vec!["*".into()],
                ..public.clone()
            },
        ] {
            assert!(require_public_capture_evidence(&evidence, None).is_err());
            let mut mirror = public.clone();
            mirror.merge_hop(&evidence);
            assert!(require_public_capture_evidence(&mirror, None).is_err());
        }
        let mut mirror = public;
        mirror.merge_hop(&HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["max-age=42".into()],
            vary: vec!["Accept".into()],
            ..Default::default()
        });
        assert!(require_public_capture_evidence(&mirror, None).is_ok());
        assert_eq!(mirror.cache_control, ["max-age=0, no-cache"]);
    }

    #[test]
    fn combining_evidence_keeps_the_first_refusal_and_final_freshness() {
        use crate::policy::page_cache::PublicCaptureRefusal;

        let initial = HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["no-store".into()],
            etag: Some("initial".into()),
            ..Default::default()
        };
        let mut redirect = HttpCacheEvidence {
            cache_evidence_complete: true,
            had_set_cookie_any_hop: true,
            ..Default::default()
        };
        redirect.merge_hop(&initial);
        let mut final_response = HttpCacheEvidence {
            cache_evidence_complete: true,
            cache_control: vec!["max-age=60".into()],
            etag: Some("final".into()),
            ..Default::default()
        };
        final_response.merge_hop(&redirect);
        assert_eq!(
            crate::http_evidence::classify_hop_evidence_refusal(&final_response),
            Some(PublicCaptureRefusal::NoStore)
        );
        assert!(final_response.disqualified_any_hop);
        assert!(final_response.had_set_cookie_any_hop);
        assert_eq!(final_response.cache_control, ["max-age=60"]);
        assert_eq!(final_response.etag.as_deref(), Some("final"));
    }

    #[tokio::test]
    async fn localhost_raw_source_capture_sends_unsigned_requests() {
        use crate::auth::{init_web_bot_auth, CredentialStorage};
        use crate::policy::{RawSourceCandidate, RawSourceKind};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state = StateDirectory::new();
        init_web_bot_auth(
            state.path(),
            "https://agent.example.org/",
            CredentialStorage::File,
            false,
        )
        .unwrap();
        let context = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_owned(),
            allow_local_mcp_batch_for_tests: true,
            ..Default::default()
        })
        .unwrap();
        assert!(context
            .resolve_web_bot_auth_signer_for_url(&"https://example.org".parse().unwrap())
            .await
            .unwrap()
            .is_some());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut paths = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, _) = line.split_once(':').unwrap();
                    assert!(!matches!(
                        name.to_ascii_lowercase().as_str(),
                        "signature"
                            | "signature-input"
                            | "signature-agent"
                            | "cookie"
                            | "authorization"
                    ));
                }
                let body = if path == "/robots.txt" {
                    "User-agent: *\nAllow: /\n"
                } else {
                    "fn main() {}\n"
                };
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                paths.push(path);
            }
            paths
        });
        let logical =
            url::Url::parse("https://github.com/example/project/blob/main/main.rs").unwrap();
        let candidate = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/main.rs")).unwrap(),
            filename: "main.rs".into(),
            kind: RawSourceKind::Code {
                language: Some("rust"),
            },
        };
        let client = crate::transport::TransportClient::new_anonymous_cookieless(
            None,
            context.config.timeout,
        )
        .unwrap();
        let result = acquire_raw_source(
            &context,
            super::super::acquire::RawSourceRequest {
                override_client: Some(&client),
                original_url: logical.as_str(),
                effective_url: &logical,
                candidate: &candidate,
                options: &super::super::FetchOptions {
                    respect_robots: true,
                    no_cache: true,
                    render: RenderMode::Cronet,
                    ..Default::default()
                },
                authorized_origin: None,
                mode: AcquisitionMode::PublicEvidenceCapture {
                    robots_client: &client,
                },
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.strategy, "raw_source");
        assert_eq!(
            result.representation_url.as_deref(),
            Some(candidate.raw_url.as_str())
        );
        assert_eq!(server.await.unwrap(), ["/robots.txt", "/main.rs"]);
    }

    #[tokio::test]
    async fn recorded_recipes_reproduce_canonical_projection_offline() {
        let state = StateDirectory::new();
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let options = CanonicalExtractOptions::canonical().to_extract_options();
        let url = "https://example.com/folder/article";
        let markdown = "# Guide\n\n[part](part.md) and café.";
        let schema = br##"{
            "openapi":"3.0.3","info":{"title":"Pets","version":"1"},
            "paths":{"/lost":{"$ref":"#/missing"},"/pets":{"get":{"summary":"List","responses":{}}}},
            "components":{"schemas":{"Pet":{"type":"object"}}}
        }"##;
        let samples: &[(&[u8], ProjectionRecipe, Option<&str>, &str)] = &[
            (b"<html><title>Guide</title><body><main><p>Read <a href='part.md'>this page</a> for details.</p></main></body></html>",
                ProjectionRecipe::Html { base_url: Some(url.into()) }, Some("text/html"), "https://example.com/folder/part.md"),
            (b"<html><title>Local</title><body><main><p>Read <a href='part.md'>this page</a> offline.</p></main></body></html>",
                ProjectionRecipe::Html { base_url: None }, Some("text/html"), "[this page](part.md)"),
            (b"fn main() { /* ``` */ }",
                ProjectionRecipe::RawForgeCode { filename: "example.rs".into(), language: Some("rust".into()) },
                Some("text/plain"), "````rust"),
            (markdown.as_bytes(), ProjectionRecipe::RawForgeMarkdown {
                raw_url: "https://raw.example.net/project/article".into(), logical_url: url.into()
            }, Some("text/plain"), "https://example.com/folder/part.md"),
            (markdown.as_bytes(), ProjectionRecipe::MarkdownMirror {
                html_final_url: url.into(), mirror_url: "https://example.net/mirror/article.md".into(), is_paid_content: false
            }, Some("text/plain"), "https://example.net/mirror/part.md"),
            (markdown.as_bytes(), ProjectionRecipe::NegotiatedMarkdown { base_url: Some(url.into()) },
                Some("text/markdown"), "https://example.com/folder/part.md"),
            (schema, ProjectionRecipe::StructuredData { content_type: Some("application/json".into()), base_url: Some(url.into()) },
                Some("application/json"), "GET /pets"),
            (b"\xef\xbb\xbfcaf\xc3\xa9", ProjectionRecipe::PlainText { content_type: Some("text/plain".into()) },
                Some("text/plain"), "café"),
        ];
        let store = EvidenceStore::new(state.path()).unwrap();
        let collection = CollectionName::parse("replay").unwrap();
        store
            .init_collection(
                &collection,
                DEFAULT_MAX_TOTAL_BYTES,
                samples.len(),
                McpAccess::None,
            )
            .unwrap();
        for (bytes, recipe, mime, expected) in samples {
            let first = project_representation(&ctx, bytes, recipe, *mime, &options)
                .await
                .unwrap();
            let saved = store
                .commit_snapshot(
                    &collection,
                    CommitSnapshot {
                        origin_kind: OriginKind::LocalImport,
                        requested_url: None,
                        final_url: None,
                        representation_url: None,
                        status_code: None,
                        content_type: *mime,
                        strategy: "local_import",
                        raw_bytes: bytes,
                        recipe,
                        projected: &first,
                    },
                )
                .unwrap();
            let snapshot = store
                .read_snapshot_and_projection(&collection, &saved.snapshot_id, true)
                .unwrap();
            let source = store
                .read_verified_blob(&collection, &snapshot.record.acquired_sha256)
                .unwrap();
            let second = project_representation(
                &ctx,
                &source,
                &snapshot.record.recipe,
                snapshot.record.content_type.as_deref(),
                &snapshot.record.extract_options.to_extract_options(),
            )
            .await
            .unwrap();
            assert_eq!(
                snapshot.projection.as_bytes(),
                second.document.content.as_bytes(),
                "{recipe:?}"
            );
            assert_eq!(
                first.content_outcome,
                ContentOutcome::Complete,
                "{recipe:?}"
            );
            assert_eq!(first.units_hint, second.units_hint);
            assert!(
                first.document.content.contains(expected),
                "{recipe:?}: {}",
                first.document.content
            );
            let units = index_projection(&first.document.content, &first.units_hint).unwrap();
            if matches!(recipe, ProjectionRecipe::StructuredData { .. }) {
                assert_eq!(
                    units
                        .iter()
                        .map(|unit| unit.alignment_key.as_str())
                        .collect::<Vec<_>>(),
                    [
                        "overview",
                        "index",
                        "unresolved_paths",
                        "op:GET /pets",
                        "schemas",
                        "schema:Pet"
                    ]
                );
                assert!(units.iter().all(|unit| unit.kind == UnitKind::OpenApiUnit));
                assert!(
                    first.document.content[units[3].byte_start..units[3].byte_end]
                        .trim_start()
                        .starts_with("## GET /pets")
                );
            }
        }
        let feed = br#"<rss version="2.0"><channel><title>Manual</title>
            <item><title>Chapter</title><link>chapter.html</link><description>Read this.</description></item>
            </channel></rss>"#;
        let base = super::super::parse_http_url(url).unwrap();
        let mime = Some("application/rss+xml");
        let recipe = document_recipe(feed, &base, Some(url.into()), mime);
        let serialized = serde_json::to_string(&recipe).unwrap();
        let recorded = serde_json::from_str::<ProjectionRecipe>(&serialized).unwrap();
        let projected = project_representation(&ctx, feed, &recorded, mime, &options)
            .await
            .unwrap();
        assert!(projected
            .document
            .content
            .contains("https://example.com/folder/chapter.html"));

        let shell = project_representation(
            &ctx,
            b"<html><body><div id='root'></div><script src='/app.js'></script></body></html>",
            &ProjectionRecipe::Html {
                base_url: Some(url.into()),
            },
            Some("text/html"),
            &options,
        )
        .await
        .unwrap();
        assert_eq!(shell.content_outcome, ContentOutcome::IncompleteShell);
    }

    #[test]
    fn raw_forge_full_scope_honors_authoritative_charset_and_lossy_status() {
        let full_opts = ExtractOptions {
            scope: extract::ExtractionScope::Full,
            ..Default::default()
        };

        // 1. Declared windows-1252 with bytes [0xC2, 0xA3] (valid UTF-8 for "£") must decode as "Â£".
        let csv_bytes = b"col\n\xC2\xA3\n";
        let recipe_1252 = ProjectionRecipe::StructuredData {
            content_type: Some("text/csv; charset=windows-1252".into()),
            base_url: Some("https://raw.githubusercontent.com/org/repo/main/a.csv".into()),
        };
        let draft_1252 = raw_forge_draft(
            csv_bytes,
            &recipe_1252,
            Some("text/csv; charset=windows-1252"),
            &full_opts,
        )
        .unwrap();
        assert_eq!(draft_1252.document.content, "col\nÂ£\n");
        assert!(!draft_1252.document.is_source_incomplete());

        // 2. Unsupported charset=windows-1251 with valid UTF-8 non-ASCII bytes must mark source_incomplete.
        let utf8_non_ascii = "col\nпривет\n".as_bytes();
        let recipe_1251 = ProjectionRecipe::StructuredData {
            content_type: Some("text/csv; charset=windows-1251".into()),
            base_url: Some("https://raw.githubusercontent.com/org/repo/main/b.csv".into()),
        };
        let draft_1251 = raw_forge_draft(
            utf8_non_ascii,
            &recipe_1251,
            Some("text/csv; charset=windows-1251"),
            &full_opts,
        )
        .unwrap();
        assert!(
            draft_1251.document.is_source_incomplete(),
            "unsupported windows-1251 charset on non-ASCII payload must set source_incomplete"
        );
    }

    #[tokio::test]
    async fn saved_pdf_display_cap_is_never_an_offline_recipe() {
        let mut opts = CanonicalExtractOptions::canonical().to_extract_options();
        opts.max_bytes = Some(96);
        let error = project_representation_offline(
            None,
            b"%PDF-1.4",
            &ProjectionRecipe::Pdf,
            Some("application/pdf"),
            &opts,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, FetchError::InvalidInput(_)), "{error:?}");
    }

    #[test]
    fn html_projections_report_hydration_payloads_from_their_only_parse() {
        use crate::extract::{html_tree::DOCUMENT_PARSES, ParsedHtml};
        let payload = format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"plans":"{}"}}</script>"#,
            "x".repeat(12_000)
        );
        let prose = "<p>Calibrated relays keep their rating after cooling.</p>";
        let pages = [
            (format!("<main><h1>Plans</h1>{prose}</main>{payload}"), true),
            (format!("<main><h1>Plans</h1>{}</main>{payload}", prose.repeat(20)), true),
            // The visible text outweighs the payload.
            (format!("<main>{}</main>{payload}", prose.repeat(400)), false),
            (format!("<main><h1>Plans</h1>{}</main>", prose.repeat(20)), false),
            (format!("<main>{prose}</main>"), false),
            // Classification of these stops before it measures the page.
            (format!("<title>Just a moment...</title><script src=/cdn-cgi/challenge-platform/x></script><main>{prose}</main>{payload}"), true),
        ];
        let recipe = ProjectionRecipe::Html { base_url: None };
        for (page, expected) in &pages {
            for mime in [
                None,
                Some("text/html"),
                Some("text/html; charset=windows-1252"),
            ] {
                for find in [None, Some("nightshade")] {
                    let options = ExtractOptions {
                        find: find.map(Into::into),
                        ..Default::default()
                    };
                    let before = DOCUMENT_PARSES.get();
                    let projected =
                        project_non_pdf(&recipe, page.as_bytes(), mime, &options, true, None)
                            .unwrap();
                    assert_eq!(DOCUMENT_PARSES.get() - before, 1, "{page:.60}");
                    let (text, _) = extract::decode_text_bytes_with_status(page.as_bytes(), mime);
                    let separate = ParsedHtml::parse(&text).text_metrics();
                    assert_eq!(
                        separate.has_large_hydration_payload, *expected,
                        "{page:.60}"
                    );
                    assert_eq!(projected.large_hydration_payload, *expected, "{page:.60}");
                }
            }
        }
    }

    #[tokio::test]
    async fn project_representation_offline_rejects_find_option() {
        let mut opts = CanonicalExtractOptions::canonical().to_extract_options();
        opts.find = Some("needle".into());
        let err = project_representation_offline(
            None,
            b"<html><body><p>needle</p></body></html>",
            &ProjectionRecipe::Html { base_url: None },
            Some("text/html; charset=utf-8"),
            &opts,
        )
        .await
        .expect_err("project_representation_offline must reject non-canonical find option");
        assert!(matches!(err, FetchError::InvalidInput(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn project_representation_offline_replays_recorded_reveal_policies_only() {
        let page = br#"<html><body><main><h1>Membership</h1><p>Open a section below.</p>
            <h3><button aria-expanded="false" aria-controls="cards">Card types</button></h3>
            <div id="cards" hidden><p>A standard card is free for residents of the harbor
            district and lasts three years. A visitor card costs 12 credits and lasts ninety
            days. Both cards work at every branch desk and at the self-service kiosks.
            Renewals are free and can be made at any desk. Standard card holders may borrow
            up to 20 items for 21 days. Visitor card holders may borrow up to 5 items for 14
            days. Reference atlases and local history folders stay in the reading room.
            Overdue items pause borrowing until they are returned. Lost cards are replaced
            at any branch desk for 2 credits.</p></div></main></body></html>"#;
        let project = |reveal| async move {
            let mut options = CanonicalExtractOptions::canonical().to_extract_options();
            options.reveal = reveal;
            project_representation_offline(
                None,
                page,
                &ProjectionRecipe::Html { base_url: None },
                Some("text/html; charset=utf-8"),
                &options,
            )
            .await
            .map(|projected| projected.document.content)
        };

        // New snapshots record `auto`; snapshots saved before it record `none`.
        let current = project(RevealPolicy::Auto).await.unwrap();
        assert!(current.contains("#### Disclosure: Card types") && current.contains("12 credits"));
        let earlier = project(RevealPolicy::None).await.unwrap();
        assert!(earlier.contains("Open a section below.") && !earlier.contains("12 credits"));

        // No snapshot records a named policy, so none replays.
        for named in [
            RevealPolicy::Tabs,
            RevealPolicy::Disclosures,
            RevealPolicy::All,
        ] {
            let err = project(named)
                .await
                .expect_err("named reveal must not replay");
            assert!(matches!(err, FetchError::InvalidInput(_)), "got {err:?}");
        }
    }

    #[tokio::test]
    async fn network_recipe_preserves_svg_recognition_for_text_plain_svg_urls() {
        let options = CanonicalExtractOptions::canonical().to_extract_options();
        let svg = br#"<?xml version="1.0"?><svg><title>Topology</title><path d="M0 0"/><text>Gateway</text></svg>"#;
        for (raw_url, mime, expected_recipe_mime) in [
            (
                "https://example.org/assets/topology.svg",
                "text/plain",
                "image/svg+xml",
            ),
            (
                "https://example.org/assets/TOPOLOGY.SVG",
                "text/plain; charset=utf-8",
                "image/svg+xml; charset=utf-8",
            ),
        ] {
            let url = url::Url::parse(raw_url).unwrap();
            let recipe = network_recipe(svg, &url, None, "direct", Some(mime), false);
            assert_eq!(
                recipe,
                ProjectionRecipe::PlainText {
                    content_type: Some(expected_recipe_mime.into()),
                }
            );
            let round_tripped: ProjectionRecipe =
                serde_json::from_str(&serde_json::to_string(&recipe).unwrap()).unwrap();
            let projected =
                project_representation_offline(None, svg, &round_tripped, Some(mime), &options)
                    .await
                    .unwrap();
            let live = extract::extract_document_bytes(svg, &url, Some(mime), &options).unwrap();
            assert_eq!(projected.document.content, live.content);
            assert_eq!(projected.document.title, live.title);
            assert!(projected.document.content.contains("# Topology"));
            assert!(projected.document.content.contains("Gateway"));
        }

        let plain_url = url::Url::parse("https://example.org/assets/notes.txt").unwrap();
        assert_eq!(
            network_recipe(svg, &plain_url, None, "direct", Some("text/plain"), false),
            ProjectionRecipe::PlainText {
                content_type: Some("text/plain".into()),
            }
        );

        let html_on_svg = b"<!doctype html><html><body><p>Not an SVG</p></body></html>";
        let svg_url = url::Url::parse("https://example.org/assets/page.svg").unwrap();
        assert!(matches!(
            network_recipe(
                html_on_svg,
                &svg_url,
                None,
                "direct",
                Some("text/plain"),
                false
            ),
            ProjectionRecipe::Html { .. }
        ));

        let legacy: ProjectionRecipe =
            serde_json::from_str(r#"{"kind":"plain_text","content_type":"text/plain"}"#).unwrap();
        assert_eq!(
            legacy,
            ProjectionRecipe::PlainText {
                content_type: Some("text/plain".into()),
            }
        );
    }
}
