use serde::{Deserialize, Serialize};

use super::{
    acquire::{
        acquire_page, acquire_raw_source, check_capture_robots, AcquireRequest, AcquisitionMode,
    },
    validate_public_runtime, ContentOutcome, FetchError, PublicFetchRequest,
};
use crate::context::RuntimeContext;
use crate::evidence::CanonicalExtractOptions;
use crate::extract::{self, ExtractOptions, ExtractedDocument, RevealPolicy};
use crate::policy::page_cache::classify_hop_evidence_refusal;
use crate::policy::{RenderMode, ResourcePolicy};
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
    pub(super) verified_public_egress: bool,
    pub(super) history_redirect_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionUnitStart {
    pub byte_start: usize,
    pub heading: String,
    pub alignment_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectionUnitsHint {
    Markdown,
    Pdf { pages: Vec<(usize, usize)> },
    OpenApi { spans: Vec<ProjectionUnitStart> },
}

#[derive(Debug)]
pub struct ProjectedRepresentation {
    pub document: ExtractedDocument,
    pub content_outcome: ContentOutcome,
    pub units_hint: ProjectionUnitsHint,
}

pub(super) fn require_public_capture_evidence(
    evidence: &HttpCacheEvidence,
    mime: Option<&str>,
) -> Result<(), FetchError> {
    if let Some(refusal) = classify_hop_evidence_refusal(evidence) {
        return Err(FetchError::Transport(
            PublicCaptureDisallowedError::new(refusal, mime).into(),
        ));
    }
    Ok(())
}

pub async fn acquire_public_representation_for_evidence(
    ctx: &RuntimeContext,
    request: &PublicFetchRequest,
) -> Result<AcquiredRepresentation, FetchError> {
    acquire_for_collection(ctx, request, None).await
}

pub(crate) async fn acquire_for_collection(
    ctx: &RuntimeContext,
    request: &PublicFetchRequest,
    collection: Option<&crate::evidence::CollectionName>,
) -> Result<AcquiredRepresentation, FetchError> {
    acquire_public_representation_for_evidence_inner(ctx, request)
        .await
        .map_err(|err| match &err {
            FetchError::Transport(source) if source.is::<PublicCaptureDisallowedError>() => {
                let refusal = source
                    .downcast_ref::<PublicCaptureDisallowedError>()
                    .unwrap();
                FetchError::InvalidInput(capture_refusal_message(
                    refusal,
                    request.url(),
                    collection,
                ))
            }
            _ => super::sanitize_public_capture_error(err),
        })
}

fn capture_refusal_message(
    error: &PublicCaptureDisallowedError,
    requested_url: &str,
    collection: Option<&crate::evidence::CollectionName>,
) -> String {
    let (crate::policy::page_cache::PublicCaptureRefusal::SetCookie, Some(name)) =
        (error.refusal, collection)
    else {
        return error.to_string();
    };
    let url = if url::Url::parse(requested_url).is_ok_and(|u| {
        u.fragment().is_none()
            && u.username().is_empty()
            && u.password().is_none()
            && !crate::policy::page_cache::credential_query(&u)
    }) {
        super::shell_quote(requested_url)
    } else {
        "<url>".into()
    };
    let mime = error.mime.as_deref().unwrap_or("<mime>");
    format!("public capture refused (set_cookie): response set a cookie; hint: if permitted, pin bytes offline with \
        pleb fetch --raw {url} | pleb evidence import {name} - --url {url} --content-type '{mime}' \
        (add --allow-mcp-exposure only if safe for MCP readers)")
}

#[test]
fn refusal_uses_only_the_requested_url_and_validated_mime() {
    use crate::policy::page_cache::PublicCaptureRefusal;
    let error = PublicCaptureDisallowedError::new(
        PublicCaptureRefusal::SetCookie,
        Some("text/html; boundary=private"),
    );
    let message = capture_refusal_message(
        &error,
        "https://example.org/a'b?c=1&d=2",
        Some(&"audit".parse().unwrap()),
    );
    assert!(message.contains(
        r"pleb fetch --raw 'https://example.org/a'\''b?c=1&d=2' | pleb evidence import audit -"
    ));
    assert!(message.contains("--content-type 'text/html'") && !message.contains("private"));
    for suffix in ["?access_token=SECRET", "#SECRET"] {
        let hint = capture_refusal_message(
            &error,
            &format!("https://example.org/{suffix}"),
            Some(&"audit".parse().unwrap()),
        );
        assert!(!hint.contains("SECRET") && hint.matches("<url>").count() == 2);
    }
    assert!(!capture_refusal_message(&error, "private", None).contains("private"));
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
    let effective = super::resolve_target_url(ctx, &requested, options.applies_rewrites());
    let raw_source = options
        .applies_rewrites()
        .then(|| crate::policy::resolve_raw_source_candidate(&effective))
        .flatten();
    super::acquire::validate_capture_url(&requested, options.public_only)?;
    // Public transport uses an isolated, DNS-pinned client for every hop, and
    // permitted localhost test egress also needs a fresh, cookieless client.
    // Never touch `ctx.client()` so capture never starts a persistent Cronet
    // engine or contends with a running daemon.
    let client =
        crate::transport::TransportClient::new_anonymous_cookieless(None, ctx.config.timeout)?;
    let mode = AcquisitionMode::PublicEvidenceCapture {
        robots_client: &client,
    };
    if effective != requested || raw_source.is_some() {
        check_capture_robots(ctx, &client, &requested, options.public_only).await?;
    }
    if effective != requested && raw_source.is_some() {
        check_capture_robots(ctx, &client, &effective, options.public_only).await?;
    }
    let representation = if let Some(raw) = raw_source {
        acquire_raw_source(
            ctx,
            super::acquire::RawSourceRequest {
                override_client: Some(&client),
                original_url: request.url(),
                effective_url: &effective,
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
                    parsed: &effective,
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
                },
                None,
            )
            .await?
            .into_handoff(request.url(), options.expected_sha256.as_deref())?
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

pub async fn project_representation_offline(
    pdf_worker_executable: Option<&std::path::Path>,
    raw_bytes: &[u8],
    recipe: &ProjectionRecipe,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ProjectedRepresentation, FetchError> {
    let canonical = CanonicalExtractOptions::canonical().to_extract_options();
    // Snapshots saved before `auto` recorded `none`. Both replay from the stored bytes.
    if options.format != canonical.format
        || options.scope != canonical.scope
        || options.reveal.is_explicit()
        || options.include_images != canonical.include_images
        || options.include_links != canonical.include_links
        || options.has_projection_or_slice()
        || options.max_entries.is_some()
        || !options.resource_kinds.is_empty()
    {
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
    )
    .await
}

pub(super) async fn project_representation_with_options(
    pdf_worker_executable: Option<&std::path::Path>,
    raw_bytes: &[u8],
    recipe: &ProjectionRecipe,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ProjectedRepresentation, FetchError> {
    if *recipe == ProjectionRecipe::Pdf {
        let result =
            extract::pdf::extract_pdf_supervised(raw_bytes, options, pdf_worker_executable)
                .await
                .map_err(|error| FetchError::UnsupportedContentType {
                    url: "stored representation".into(),
                    content_type: Some("application/pdf".into()),
                    byte_count: raw_bytes.len(),
                    reason: error.into_unsupported_reason(),
                })?;
        return Ok(ProjectedRepresentation {
            document: result.document,
            content_outcome: result.content_outcome,
            units_hint: ProjectionUnitsHint::Pdf {
                pages: result.page_starts,
            },
        });
    }
    let base = |url: Option<&str>| match url {
        Some(url) => super::parse_http_url(url),
        None => Ok(url::Url::parse(crate::extract::url::OFFLINE_NO_BASE_URL)
            .expect("static offline sentinel URL is valid")),
    };
    let (mut draft, html_outcome) = match recipe {
        ProjectionRecipe::Html { base_url } => {
            let inferred;
            let mime = if extract::is_html_content_type(content_type) {
                content_type
            } else {
                inferred = extract::html_content_type(content_type);
                Some(inferred.as_str())
            };
            let (draft, outcome) = super::extract_offline_html_draft(
                raw_bytes,
                &base(base_url.as_deref())?,
                mime,
                options,
            )?;
            (draft, Some(outcome))
        }
        ProjectionRecipe::RawForgeCode { .. } | ProjectionRecipe::RawForgeMarkdown { .. } => (
            raw_forge_draft(raw_bytes, recipe, content_type, options)?,
            None,
        ),
        ProjectionRecipe::MarkdownMirror { mirror_url, .. } => {
            let url = base(Some(mirror_url))?;
            (
                markdown_draft(raw_bytes, content_type, &url, &url, options)?,
                None,
            )
        }
        ProjectionRecipe::NegotiatedMarkdown { base_url } => {
            let url = base(base_url.as_deref())?;
            (
                markdown_draft(raw_bytes, content_type, &url, &url, options)?,
                None,
            )
        }
        ProjectionRecipe::StructuredData {
            content_type: mime,
            base_url,
        } => (
            extract::extract_document_bytes_draft(
                raw_bytes,
                &base(base_url.as_deref())?,
                mime.as_deref().or(content_type).or(Some("text/plain")),
                options,
            )?,
            None,
        ),
        ProjectionRecipe::PlainText { content_type: mime } => (
            extract::extract_document_bytes_draft(
                raw_bytes,
                &base(None)?,
                mime.as_deref().or(content_type).or(Some("text/plain")),
                options,
            )?,
            None,
        ),
        ProjectionRecipe::Pdf => unreachable!("PDF dispatched to the worker"),
    };
    let spans = std::mem::take(&mut draft.open_api_spans);
    let document = draft.finalize(options, false);
    let units_hint = if spans.is_empty() {
        ProjectionUnitsHint::Markdown
    } else {
        ProjectionUnitsHint::OpenApi { spans }
    };
    let content_outcome = match html_outcome {
        Some(ContentOutcome::Complete) if document.content.trim().is_empty() => {
            ContentOutcome::IncompleteShell
        }
        Some(outcome) => outcome,
        None => ContentOutcome::Complete,
    };
    Ok(ProjectedRepresentation {
        document,
        content_outcome,
        units_hint,
    })
}

pub(super) fn markdown_draft(
    bytes: &[u8],
    content_type: Option<&str>,
    page_url: &url::Url,
    link_base: &url::Url,
    options: &ExtractOptions,
) -> Result<extract::ExtractedDocumentDraft, FetchError> {
    let (decoded, lossy) = extract::decode_text_bytes_with_status(bytes, content_type);
    markdown_draft_decoded(&decoded, lossy, page_url, link_base, options)
}

pub(super) fn markdown_draft_decoded(
    decoded: &str,
    lossy: bool,
    page_url: &url::Url,
    link_base: &url::Url,
    options: &ExtractOptions,
) -> Result<extract::ExtractedDocumentDraft, FetchError> {
    let body = if options.scope == extract::ExtractionScope::Full
        || options.format == extract::OutputFormat::Html
    {
        decoded
    } else {
        extract::native_markdown::strip_schema_footer(decoded)
    };
    let mut draft = extract::extract_document_core(
        body,
        None,
        page_url,
        link_base,
        Some("text/markdown"),
        options,
    )?;
    draft
        .document
        .mark_incomplete_if(lossy, extract::CompletenessFlags::LOSSY_DECODE);
    Ok(draft)
}

pub(super) fn raw_forge_markdown_draft_decoded(
    decoded: &str,
    lossy: bool,
    raw_url: &str,
    logical_url: &str,
    options: &ExtractOptions,
) -> Result<extract::ExtractedDocumentDraft, FetchError> {
    let mut draft = extract::extract_document_core(
        decoded,
        None,
        &super::parse_http_url(raw_url)?,
        &super::parse_http_url(logical_url)?,
        Some("text/markdown"),
        options,
    )?;
    draft
        .document
        .mark_incomplete_if(lossy, extract::CompletenessFlags::LOSSY_DECODE);
    Ok(draft)
}

pub(super) fn raw_forge_draft(
    bytes: &[u8],
    recipe: &ProjectionRecipe,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<extract::ExtractedDocumentDraft, FetchError> {
    match recipe {
        ProjectionRecipe::StructuredData {
            content_type: mime, ..
        } if options.scope == extract::ExtractionScope::Full && options.sections.is_empty() => {
            // Preserve source whitespace and JSON key order, without Markdown fences.
            let (decoded, lossy) =
                extract::decode_text_bytes_with_status(bytes, content_type.or(mime.as_deref()));
            let mut draft: extract::ExtractedDocumentDraft =
                ExtractedDocument::plain(None, decoded.into_owned(), false).into();
            draft
                .document
                .mark_incomplete_if(lossy, extract::CompletenessFlags::LOSSY_DECODE);
            Ok(draft)
        }
        ProjectionRecipe::RawForgeCode { filename, language } => {
            let (decoded, lossy) = extract::decode_text_bytes_with_status(bytes, content_type);
            let mut draft =
                extract::raw_code_draft(filename, &decoded, language.as_deref(), options);
            draft
                .document
                .mark_incomplete_if(lossy, extract::CompletenessFlags::LOSSY_DECODE);
            Ok(draft)
        }
        ProjectionRecipe::RawForgeMarkdown {
            raw_url,
            logical_url,
        } => {
            let (decoded, lossy) = extract::decode_text_bytes_with_status(bytes, content_type);
            raw_forge_markdown_draft_decoded(&decoded, lossy, raw_url, logical_url, options)
        }
        ProjectionRecipe::StructuredData {
            content_type: mime,
            base_url: Some(url),
        } => Ok(extract::extract_document_bytes_draft(
            bytes,
            &super::parse_http_url(url)?,
            mime.as_deref(),
            options,
        )?),
        _ => unreachable!("expected forge recipe"),
    }
}

pub(super) fn network_recipe(
    body: &[u8],
    final_url: &url::Url,
    representation_url: Option<&str>,
    strategy: &str,
    content_type: Option<&str>,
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
        let content_type = match (mime.as_deref(), data) {
            (Some("text/plain"), Some(format)) => Some(data_content_type(format, content_type)),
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
    use crate::context::RuntimeConfig;
    use crate::evidence::tests::StateDirectory;
    use crate::evidence::{
        index_projection, CollectionName, CommitSnapshot, EvidenceStore, McpAccess, OriginKind,
        UnitKind, DEFAULT_MAX_TOTAL_BYTES,
    };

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
            let recipe = network_recipe(body, &url, None, strategy, Some("text/plain"));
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
        let draft = markdown_draft(body, None, &url, &url, &full).unwrap();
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
            classify_hop_evidence_refusal(&final_response),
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
            .web_bot_auth_signer_for_url(&"https://example.org".parse().unwrap())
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
                html_final_url: url.into(), mirror_url: "https://example.net/mirror/article.md".into()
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
}
