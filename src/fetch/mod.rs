mod acquire;
mod batch;
mod resources;

pub use batch::{
    batch_exit_code, fetch_batch, parse_batch_stdin, BatchFetchOptions, BatchItemFailure,
    BatchItemResult, BatchItemSuccess,
};
pub use resources::{
    format_resource_cue, format_resource_cue_with_hint, format_staged_resources_line,
};

use acquire::{
    acquire_page, classify_cdp_attach_result, map_cdp_error, map_transport_error,
    resolve_and_check_robots, try_fetch_raw_source,
};
use resources::{enrich_document_resources, infer_subresource_dest};

use crate::policy::{
    compute_safe_referer, resolve_raw_source_candidate, BlockReason, RenderMode, ResourcePolicy,
    SourceMode, ToolPolicy,
};
use crate::transport::cdp::{CdpRenderOptions, CdpRenderer};
use crate::transport::{
    transport_error_kind, HttpResponse, RequestHeaderOptions, TransportClient, TransportErrorKind,
    DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES, DEFAULT_RAW_MAX_RESPONSE_BYTES,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use thiserror::Error;

use crate::artifacts::{stage_artifact, stage_artifact_in_dir, StagedArtifact};
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose, SiteKey};
use crate::context::RuntimeContext;
use crate::extract::{self, ExtractOptions, OutputFormat, ParsedHtml, ResourceKind};
use crate::transport::web_bot_auth::{execute_guarded_get, execute_signed_get};

const MAX_TRANSCRIPT_FETCHES: usize = 4;
const MAX_STAGED_ARTIFACTS: usize = 8;
const MAX_SUBRESOURCE_BYTES: usize = 16 * 1024 * 1024;

/// Typed reason explaining why an acquired payload could not be extracted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedContentReason {
    BinaryPayload,
    EncryptedPdf,
    PdfWorkerTimeout,
    PdfParseError,
}

impl std::fmt::Display for UnsupportedContentReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BinaryPayload => f.write_str("binary payload"),
            Self::EncryptedPdf => f.write_str("encrypted PDF"),
            Self::PdfWorkerTimeout => f.write_str("PDF extraction timed out"),
            Self::PdfParseError => f.write_str("PDF parse error"),
        }
    }
}

fn format_unsupported_content(
    url: &str,
    content_type: Option<&str>,
    byte_count: usize,
    reason: UnsupportedContentReason,
) -> String {
    let ct = content_type.unwrap_or("unknown");
    match reason {
        UnsupportedContentReason::BinaryPayload => format!(
            "unsupported binary content ({ct}) on {url} ({byte_count} bytes); use --stage or --format raw --output <path>"
        ),
        other => format!(
            "unsupported content ({other}, {ct}) on {url} ({byte_count} bytes); use --stage or --format raw --output <path>"
        ),
    }
}

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("blocked by robots.txt on {host}: {url}")]
    RobotsDisallowed { host: String, url: String },

    #[error("HTTP {status} blocked ({reason}) fetching {url}: {detail}")]
    Blocked {
        url: String,
        status: u16,
        reason: BlockReason,
        detail: String,
    },

    #[error("challenge encountered (HTTP {status}) on {url}: {reason}")]
    Challenge {
        url: String,
        status: u16,
        reason: String,
    },

    #[error("HTTP {status} error fetching {url}")]
    HttpError { url: String, status: u16 },

    #[error("{}", format_unsupported_content(url, content_type.as_deref(), *byte_count, *reason))]
    UnsupportedContentType {
        url: String,
        content_type: Option<String>,
        byte_count: usize,
        reason: UnsupportedContentReason,
    },

    #[error("CEF renderer unavailable: {0}")]
    CefUnavailable(String),

    #[error("CDP renderer unavailable: {0}")]
    CdpUnavailable(String),

    #[error("timed out fetching {url}: {detail}")]
    Timeout { url: String, detail: String },

    #[error("response body from {url} exceeded {limit_bytes} byte limit")]
    ResponseTooLarge { url: String, limit_bytes: usize },

    #[error(transparent)]
    Transport(#[from] anyhow::Error),
}

impl FetchError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::RobotsDisallowed { .. } | Self::Blocked { .. } | Self::Challenge { .. } => 2,
            Self::HttpError { .. } => 3,
            Self::UnsupportedContentType { .. } => 5,
            Self::InvalidUrl(_)
            | Self::CefUnavailable(_)
            | Self::CdpUnavailable(_)
            | Self::Timeout { .. }
            | Self::ResponseTooLarge { .. }
            | Self::Transport(_) => 1,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::InvalidUrl(_) => "invalid_url",
            Self::RobotsDisallowed { .. } => "robots_disallowed",
            Self::Blocked { .. } => "blocked",
            Self::Challenge { .. } => "challenge",
            Self::HttpError { .. } => "http_error",
            Self::UnsupportedContentType { .. } => "unsupported_content_type",
            Self::CefUnavailable(_) => "cef_unavailable",
            Self::CdpUnavailable(_) => "cdp_unavailable",
            Self::Timeout { .. } => "timeout",
            Self::ResponseTooLarge { .. } => "response_too_large",
            Self::Transport(_) => "transport",
        }
    }

    pub fn block_reason(&self) -> Option<BlockReason> {
        match self {
            Self::Blocked { reason, .. } => Some(*reason),
            Self::Challenge { reason, .. } => {
                if reason.to_ascii_lowercase().contains("cloudflare") {
                    Some(BlockReason::CloudflareChallenge)
                } else {
                    Some(BlockReason::BotChallenge)
                }
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub extract: ExtractOptions,
    pub render: RenderMode,
    pub source: SourceMode,
    pub resources: ResourcePolicy,
    pub tools: ToolPolicy,
    pub stage_resources: Vec<String>,
    pub referer: Option<String>,
    pub wait_for_selector: Option<String>,
    pub respect_robots: bool,
    pub apply_rewrites: bool,
    pub reveal: crate::transport::RevealPolicy,
    pub scroll_steps: usize,
    pub no_cache: bool,
    pub public_only: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            extract: ExtractOptions::default(),
            render: RenderMode::Auto,
            source: SourceMode::Auto,
            resources: ResourcePolicy::None,
            tools: ToolPolicy::None,
            stage_resources: Vec::new(),
            referer: None,
            wait_for_selector: None,
            respect_robots: false,
            apply_rewrites: true,
            reveal: crate::transport::RevealPolicy::None,
            scroll_steps: 0,
            no_cache: false,
            public_only: false,
        }
    }
}

/// Machine-readable completeness classification of acquired document content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentOutcome {
    /// Acquired document passed response classification with usable content.
    Complete,
    /// Response remained an unhydrated JavaScript shell (unrendered or after rendering).
    IncompleteShell,
    /// Document (e.g., scanned PDF) contains only image/non-text content with zero extractable text.
    ImageOnlyDocument,
}

impl ContentOutcome {
    /// Returns the canonical snake_case string name for this outcome.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::IncompleteShell => "incomplete_shell",
            Self::ImageOnlyDocument => "image_only_document",
        }
    }
}

fn mime_for_known_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "pdf" => Some("application/pdf"),
        "json" => Some("application/json"),
        "ndjson" | "jsonl" => Some("application/x-ndjson"),
        "csv" => Some("text/csv"),
        "tsv" => Some("text/tab-separated-values"),
        "md" | "markdown" => Some("text/markdown; charset=utf-8"),
        "txt" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

/// Infer an offline extraction MIME type from a lowercase file extension or URL path.
pub fn infer_offline_content_type(ext: Option<&str>, url_path: &str) -> &'static str {
    if let Some(mime) = ext.and_then(mime_for_known_extension) {
        return mime;
    }
    let path_ext = url_path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|seg| seg.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase());
    if let Some(mime) = path_ext.as_deref().and_then(mime_for_known_extension) {
        return mime;
    }
    "text/html; charset=utf-8"
}

/// Result of offline byte extraction shared by `pleb extract` and MCP `pleb_extract`.
pub struct OfflineExtractResult {
    pub document: extract::ExtractedDocument,
    pub content_type: String,
    pub content_outcome: ContentOutcome,
    pub acquired_sha256: String,
}

/// Typed failure from offline byte extraction.
pub enum OfflineExtractError {
    UnsupportedContent(String),
    Extract(anyhow::Error),
}

/// Run the canonical §5.1 offline extraction pipeline (HTML/PDF/data/binary guard + projection).
pub async fn extract_offline_bytes(
    raw_bytes: &[u8],
    parsed_url: &url::Url,
    initial_content_type: String,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
    include_tool_manifest: bool,
    pdf_worker_executable: Option<&std::path::Path>,
) -> std::result::Result<OfflineExtractResult, OfflineExtractError> {
    let mut content_type = initial_content_type;
    let declared_html = matches!(
        extract::extract_mime(Some(&content_type)).as_deref(),
        Some("text/html" | "application/xhtml+xml")
    );
    let sniffed_html = extract::has_positive_html_prefix(raw_bytes);
    if sniffed_html && !declared_html {
        content_type = "text/html; charset=utf-8".to_string();
    }
    let acquired_sha256 = sha256_hex(raw_bytes);

    let (document, content_outcome) = if !declared_html
        && !sniffed_html
        && extract::is_verified_pdf_payload(Some(&content_type), parsed_url.path(), raw_bytes)
    {
        let pdf_res =
            extract::pdf::extract_pdf_supervised(raw_bytes, extract_opts, pdf_worker_executable)
                .await
                .map_err(|worker_err| {
                    let reason = worker_err.into_unsupported_reason();
                    OfflineExtractError::UnsupportedContent(format!(
                "unsupported content ({reason}, application/pdf) in offline extract ({} bytes)",
                raw_bytes.len()
            ))
                })?;
        (pdf_res.document, pdf_res.content_outcome)
    } else {
        if let Some(detected_mime) =
            extract::detect_binary_content_with_magic_sniff(Some(&content_type), raw_bytes, true)
        {
            return Err(OfflineExtractError::UnsupportedContent(format!(
                "unsupported binary content ({}) in offline extract ({} bytes)",
                detected_mime.as_deref().unwrap_or("binary"),
                raw_bytes.len()
            )));
        }
        let initial_opts = ExtractOptions {
            max_bytes: None,
            focus: None,
            section: None,
            offset: 0,
            ..extract_opts.clone()
        };
        let mut doc = extract::extract_document_bytes(
            raw_bytes,
            parsed_url,
            Some(&content_type),
            &initial_opts,
        )
        .map_err(OfflineExtractError::Extract)?;
        extract::finalize_extracted_document(
            &mut doc,
            extract_opts,
            include_resource_manifest,
            include_tool_manifest,
        );
        (doc, ContentOutcome::Complete)
    };

    Ok(OfflineExtractResult {
        document,
        content_type,
        content_outcome,
        acquired_sha256,
    })
}

/// Compute lowercase SHA-256 hex digest over exact acquired source bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchOutput {
    pub url: String,
    pub final_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation_url: Option<String>,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub content_bytes: usize,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    pub acquired_sha256: String,
    pub escalated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    #[serde(skip)]
    pub slice_origin: crate::extract::SliceOrigin,
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<crate::extract::ResourceDescriptor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<crate::extract::WebMcpToolDescriptor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_gates: Vec<crate::extract::UiGateDescriptor>,
}

pub struct FetchHtmlResult {
    pub html: String,
    pub url: String,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    pub acquired_sha256: String,
    pub warning: Option<String>,
    pub parsed: Option<ParsedHtml>,
}

/// Shared acquisition result carrying both the extracted `FetchOutput` and
/// outgoing navigational links discovered from HTML before optional Markdown
/// mirror substitution (Milestone 11 §2.3).
#[derive(Debug, Clone)]
pub struct FetchedNavigationDocument {
    pub output: FetchOutput,
    pub discovered_links: Vec<url::Url>,
    pub discovered_links_with_titles: Vec<(url::Url, Option<String>)>,
}

/// Shared acquisition entry point for multi-page exploration (`crawl`/`map`).
/// Shares canonical acquisition, RFC 9111 anonymous page caching, PDF worker
/// supervision, and structured-data projection with `fetch_document`, while
/// extracting outgoing HTML links before optional Markdown mirror substitution.
pub async fn fetch_document_with_links(
    ctx: &RuntimeContext,
    url: &str,
    options: &FetchOptions,
    collect_links: bool,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let start = Instant::now();
    if options.extract.format == OutputFormat::Raw {
        return Err(FetchError::Transport(anyhow::anyhow!(
            "use fetch_raw for OutputFormat::Raw"
        )));
    }
    let is_axtree = options.extract.format == OutputFormat::Axtree;
    validate_axtree_prereqs(ctx, options, is_axtree)?;

    let result =
        fetch_navigated_with_links(ctx, url, options, is_axtree, start, collect_links).await;
    if ctx.is_authenticated() {
        result
            .map(|mut nav| {
                nav.output = sanitize_authenticated_fetch_output(options, nav.output);
                nav
            })
            .map_err(sanitize_authenticated_error)
    } else {
        result
    }
}

#[derive(Debug, Clone)]
pub struct FetchRawResult {
    pub bytes: Vec<u8>,
    pub url: String,
    pub final_url: String,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub timing_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StagedAssetOutput {
    pub url: String,
    pub final_url: String,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub byte_count: usize,
    pub staged_path: String,
    pub timing_ms: u64,
}

pub(super) struct PendingPdfCacheCommit {
    pub(super) cache_gen: u64,
    pub(super) key_hex: String,
    pub(super) request_url: String,
    pub(super) stale_revision: Option<u64>,
    pub(super) evidence: crate::transport::HttpCacheEvidence,
}

struct AcquiredPage {
    pub(super) body: Vec<u8>,
    pub(super) final_url: String,
    pub(super) extract_base_url: Option<url::Url>,
    pub(super) status_code: u16,
    pub(super) content_type: Option<String>,
    pub(super) strategy: String,
    pub(super) content_outcome: ContentOutcome,
    pub(super) escalated: bool,
    pub(super) cached: bool,
    pub(super) warning: Option<String>,
    pub(super) parsed: Option<ParsedHtml>,
    pub(super) axtree_text: Option<String>,
    pub(super) imperative_tools: Vec<crate::extract::WebMcpToolDescriptor>,
    pub(super) capture_meta: crate::transport::BrowserCaptureMetadata,
    pub(super) pending_pdf_cache: Option<PendingPdfCacheCommit>,
    pub(super) navigational_links: Vec<(url::Url, Option<String>)>,
}

/// Target for `fetch_target`: either a normal URL navigation or a passive loopback CDP attach.
#[derive(Debug, Clone)]
pub enum FetchTarget {
    /// Standard network/rendered fetch of an `http://` or `https://` URL.
    Navigate(String),
    /// Passive read-only snapshot of an already-loaded loopback `/devtools/page/<id>` tab.
    AttachCdp {
        /// Optional origin assertion (`http://` or `https://`); fails if attached tab origin differs.
        expected_origin: Option<String>,
    },
}

/// Returns only the normalized `scheme://host[:port]` origin for allowlisted
/// authenticated diagnostics (stripping paths, queries, fragments, userinfo).
pub fn sanitize_diagnostic_origin(raw: &str) -> String {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| CanonicalOrigin::from_url(&u).ok())
        .map(|o| o.serialized())
        .unwrap_or_else(|| "redacted-origin".to_string())
}

/// Enforces the Milestone 9 §4.3 diagnostic allowlist on `FetchError` values
/// produced inside `AuthenticatedRuntime` (operation, normalized origin, HTTP
/// status, typed reason / kind, and numeric backend code only).
pub fn sanitize_authenticated_error(err: FetchError) -> FetchError {
    match err {
        FetchError::InvalidUrl(_) => {
            FetchError::InvalidUrl("invalid authenticated target URL".to_string())
        }
        FetchError::RobotsDisallowed { host, url } => FetchError::RobotsDisallowed {
            host,
            url: sanitize_diagnostic_origin(&url),
        },
        FetchError::Blocked {
            url,
            status,
            reason,
            ..
        } => FetchError::Blocked {
            url: sanitize_diagnostic_origin(&url),
            status,
            reason,
            detail: format!("authenticated request blocked ({reason})"),
        },
        FetchError::Challenge {
            url,
            status,
            reason,
        } => FetchError::Challenge {
            url: sanitize_diagnostic_origin(&url),
            status,
            reason,
        },
        FetchError::HttpError { url, status } => FetchError::HttpError {
            url: sanitize_diagnostic_origin(&url),
            status,
        },
        FetchError::UnsupportedContentType {
            url,
            byte_count,
            reason,
            ..
        } => FetchError::UnsupportedContentType {
            url: sanitize_diagnostic_origin(&url),
            content_type: None,
            byte_count,
            reason,
        },
        FetchError::CefUnavailable(_) => {
            FetchError::CefUnavailable("CEF renderer is disabled in authenticated mode".to_string())
        }
        FetchError::CdpUnavailable(_) => FetchError::CdpUnavailable(
            "authenticated CDP session failed or is unsupported".to_string(),
        ),
        FetchError::Timeout { url, .. } => FetchError::Timeout {
            url: sanitize_diagnostic_origin(&url),
            detail: "authenticated request timed out".to_string(),
        },
        FetchError::ResponseTooLarge { url, limit_bytes } => FetchError::ResponseTooLarge {
            url: sanitize_diagnostic_origin(&url),
            limit_bytes,
        },
        FetchError::Transport(e) => {
            let kind = match transport_error_kind(&e) {
                Some(TransportErrorKind::Timeout) => "timeout",
                Some(TransportErrorKind::LoadError) => "load_error",
                Some(TransportErrorKind::InvalidSelector) => "invalid_selector",
                Some(TransportErrorKind::ResponseTooLarge) => "response_too_large",
                Some(TransportErrorKind::Canceled) => "canceled",
                Some(TransportErrorKind::ProtocolMismatch) => "protocol_mismatch",
                Some(TransportErrorKind::RedirectBlocked) => "redirect_blocked",
                Some(TransportErrorKind::Network) => "network",
                None => "transport",
            };
            FetchError::Transport(anyhow::anyhow!("authenticated transport error ({kind})"))
        }
    }
}

fn validate_authenticated_origin(
    ctx: &RuntimeContext,
    url: &url::Url,
) -> std::result::Result<Option<CanonicalOrigin>, FetchError> {
    let Some(session) = ctx.auth_session() else {
        return Ok(None);
    };
    let jar = session
        .jar
        .lock()
        .map_err(|_| FetchError::Transport(anyhow::anyhow!("cookie jar lock poisoned")))?;
    jar.pin()
        .validate_target_url(url)
        .map(Some)
        .map_err(|e| FetchError::InvalidUrl(e.to_string()))
}

#[allow(clippy::too_many_arguments)]
async fn execute_ctx_http_get(
    ctx: &RuntimeContext,
    client: &TransportClient,
    url: &str,
    timeout: Duration,
    max_body_bytes: usize,
    opts: &RequestHeaderOptions,
    purpose: RequestPurpose,
    authorized_origin: Option<&CanonicalOrigin>,
    explicit_initiating_site: Option<&SiteKey>,
) -> anyhow::Result<HttpResponse> {
    if let Some(session) = ctx.auth_session() {
        let origin = match authorized_origin {
            Some(o) => o.clone(),
            None => {
                let jar = session
                    .jar
                    .lock()
                    .map_err(|_| anyhow::anyhow!("cookie jar lock poisoned"))?;
                jar.pin().validate_target_url_str(url)?
            }
        };
        return execute_guarded_get(
            client,
            url,
            timeout,
            max_body_bytes,
            opts,
            session,
            purpose,
            &origin,
            explicit_initiating_site,
        )
        .await;
    }

    let parsed = url::Url::parse(url)?;
    let signer = ctx.web_bot_auth_signer_for_url(&parsed)?;
    execute_signed_get(
        client,
        url,
        timeout,
        max_body_bytes,
        opts,
        signer.as_deref(),
    )
    .await
}

fn stage_for_ctx(
    ctx: &RuntimeContext,
    source_url: &url::Url,
    content_type: Option<&str>,
    bytes: &[u8],
    expected_kind: Option<ResourceKind>,
) -> anyhow::Result<StagedArtifact> {
    if let Some(session) = ctx.auth_session() {
        let Some(ref out_dir) = session.output_dir else {
            anyhow::bail!("authenticated staging requires an explicit private --output-dir <DIR>");
        };
        return stage_artifact_in_dir(
            out_dir,
            source_url,
            content_type,
            bytes,
            expected_kind,
            false,
        );
    }
    stage_artifact(
        &ctx.config.state_dir,
        source_url,
        content_type,
        bytes,
        expected_kind,
    )
}

pub async fn fetch_document(
    ctx: &RuntimeContext,
    url: &str,
    options: &FetchOptions,
) -> std::result::Result<FetchOutput, FetchError> {
    fetch_target(ctx, FetchTarget::Navigate(url.to_string()), options).await
}

fn validate_axtree_prereqs(
    ctx: &RuntimeContext,
    options: &FetchOptions,
    is_axtree: bool,
) -> std::result::Result<(), FetchError> {
    if is_axtree {
        if matches!(options.render, RenderMode::Cronet | RenderMode::Cef) {
            return Err(FetchError::CdpUnavailable(
                "--format axtree requires CDP rendering (cannot be used with --render cronet or --render cef)"
                    .to_string(),
            ));
        }
        if ctx.config.proxy.is_some() {
            return Err(FetchError::CdpUnavailable(
                "CDP renderer cannot be used with --proxy because WebSocket CDP connections would bypass the proxy"
                    .to_string(),
            ));
        }
        if ctx.configured_cdp_url().is_none() {
            return Err(FetchError::CdpUnavailable(
                "--format axtree requires --cdp-url or PLEB_CDP_URL".to_string(),
            ));
        }
    }
    Ok(())
}

pub async fn fetch_target(
    ctx: &RuntimeContext,
    target: FetchTarget,
    options: &FetchOptions,
) -> std::result::Result<FetchOutput, FetchError> {
    let start = Instant::now();
    if options.extract.format == OutputFormat::Raw {
        return Err(FetchError::Transport(anyhow::anyhow!(
            "use fetch_raw for OutputFormat::Raw"
        )));
    }

    let is_axtree = options.extract.format == OutputFormat::Axtree;
    validate_axtree_prereqs(ctx, options, is_axtree)?;

    let result = match target {
        FetchTarget::Navigate(ref url) => {
            fetch_navigated_with_links(ctx, url, options, is_axtree, start, false)
                .await
                .map(|nav| nav.output)
        }
        FetchTarget::AttachCdp {
            ref expected_origin,
        } => {
            if ctx.is_authenticated() {
                return Err(FetchError::CdpUnavailable(
                    "--no-navigate cannot be combined with --storage-state".to_string(),
                ));
            }
            fetch_attached_cdp(ctx, expected_origin.as_deref(), options, is_axtree, start).await
        }
    };
    if ctx.is_authenticated() {
        result
            .map(|out| sanitize_authenticated_fetch_output(options, out))
            .map_err(sanitize_authenticated_error)
    } else {
        result
    }
}

/// Redact authenticated `FetchOutput` diagnostics across EVERY return path
/// (HTML, structured data, PDF, and same-origin raw-source rewrites) so missing
/// `--section` projections or warnings can never disclose document headings/keys.
fn sanitize_authenticated_fetch_output(
    options: &FetchOptions,
    mut out: FetchOutput,
) -> FetchOutput {
    if options.extract.section.is_some() && out.content.starts_with("<!-- Section ") {
        out.content =
            "<!-- Requested section was not found in authenticated document. -->".to_string();
        out.content_bytes = out.content.len();
        out.warning = Some("requested section was not found in authenticated document".to_string());
    } else if out.strategy == "raw_source" && out.warning.is_some() {
        out.warning = Some(if options.extract.section.is_some() {
            "requested section was not found in authenticated document".to_string()
        } else {
            "authenticated extraction completed with advisory warning".to_string()
        });
    }
    out
}

async fn fetch_attached_cdp(
    ctx: &RuntimeContext,
    expected_origin: Option<&str>,
    options: &FetchOptions,
    is_axtree: bool,
    start: Instant,
) -> std::result::Result<FetchOutput, FetchError> {
    if options.reveal != crate::transport::RevealPolicy::None || options.scroll_steps > 0 {
        return Err(FetchError::CdpUnavailable(
            "--no-navigate is passive and cannot be combined with --reveal or --scroll".to_string(),
        ));
    }
    if options.render != RenderMode::Cdp {
        return Err(FetchError::CdpUnavailable(
            "--no-navigate requires --render cdp".to_string(),
        ));
    }
    if ctx.config.proxy.is_some() {
        return Err(FetchError::CdpUnavailable(
            "CDP renderer cannot be used with --proxy because WebSocket CDP connections would bypass the proxy"
                .to_string(),
        ));
    }
    if !matches!(
        options.resources,
        ResourcePolicy::None | ResourcePolicy::Manifest
    ) || !options.stage_resources.is_empty()
    {
        return Err(FetchError::CdpUnavailable(
            "--no-navigate supports only --resources none or manifest (cannot issue subresource network fetches)"
                .to_string(),
        ));
    }
    if let Some(exp) = expected_origin {
        let _ = parse_http_url(exp)?;
    }

    let cdp_url = ctx.configured_cdp_url().ok_or_else(|| {
        FetchError::CdpUnavailable(
            "--no-navigate requires --cdp-url or PLEB_CDP_URL pointing to ws://<loopback>/devtools/page/<id>"
                .to_string(),
        )
    })?;
    let max_response_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    crate::transport::cdp::validate_loopback_page_cdp_url(&cdp_url)
        .map_err(|e| map_cdp_error("attached-cdp-page", e, max_response_bytes))?;

    let cdp = CdpRenderer::new(cdp_url.clone(), ctx.config.state_dir.clone(), None);
    let opts = CdpRenderOptions {
        wait_for_selector: options.wait_for_selector.clone(),
        capture_axtree: is_axtree,
        max_response_bytes,
        allow_local_targets: true,
        ..Default::default()
    };
    let res = cdp
        .render_attached(expected_origin, &opts, ctx.config.cdp_timeout)
        .await
        .map_err(|e| map_cdp_error(expected_origin.unwrap_or(&cdp_url), e, max_response_bytes))?;

    let requested_url = expected_origin
        .map(str::to_string)
        .unwrap_or_else(|| res.final_url.clone());
    let page = classify_cdp_attach_result(expected_origin, res)?;
    extract_and_finalize_page_with_links(
        ctx,
        &requested_url,
        page,
        options,
        is_axtree,
        None,
        start,
        false,
    )
    .await
    .map(|nav| nav.output)
}

async fn fetch_navigated_with_links(
    ctx: &RuntimeContext,
    url: &str,
    options: &FetchOptions,
    is_axtree: bool,
    start: Instant,
    collect_links: bool,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let has_browser_actions =
        options.reveal != crate::transport::RevealPolicy::None || options.scroll_steps > 0;
    if options.scroll_steps > crate::transport::reveal::MAX_SCROLL_STEPS {
        return Err(FetchError::Transport(anyhow::anyhow!(
            "--scroll exceeds maximum {} steps",
            crate::transport::reveal::MAX_SCROLL_STEPS
        )));
    }
    if ctx.is_authenticated() {
        if options.render == RenderMode::Cef {
            return Err(FetchError::CefUnavailable(
                "CEF renderer cannot be used with --storage-state".to_string(),
            ));
        }
        if (has_browser_actions || options.wait_for_selector.is_some() || is_axtree)
            && options.render != RenderMode::Cdp
        {
            return Err(FetchError::CdpUnavailable(
                "browser-only options (--reveal, --scroll, --wait-for-selector, --format axtree) require explicit --render cdp when using --storage-state"
                    .to_string(),
            ));
        }
    }

    let effective_render = if ctx.is_authenticated() {
        match options.render {
            RenderMode::Auto => RenderMode::Cronet,
            other => other,
        }
    } else if is_axtree && options.render == RenderMode::Auto {
        RenderMode::Cdp
    } else if has_browser_actions {
        match options.render {
            RenderMode::Cronet => {
                return Err(FetchError::CefUnavailable(
                    "--reveal and --scroll require a browser renderer (--render cef, cdp, or auto)"
                        .to_string(),
                ));
            }
            RenderMode::Auto => {
                let cef_available = ctx.cef.is_available();
                let cdp_available = ctx.cdp_renderer().is_some();
                if (ctx.config.prefer_cdp && cdp_available) || (!cef_available && cdp_available) {
                    RenderMode::Cdp
                } else if cef_available {
                    RenderMode::Cef
                } else {
                    return Err(FetchError::CefUnavailable(format!(
                        "--reveal/--scroll requested but no browser renderer (CEF or CDP) is available; install CEF ({}) or pass --cdp-url",
                        crate::transport::cef::rebuild_command_hint()
                    )));
                }
            }
            explicit => explicit,
        }
    } else {
        options.render
    };

    let (effective, _) = resolve_and_check_robots(
        ctx,
        url,
        options.apply_rewrites && !ctx.is_authenticated(),
        options.respect_robots,
        options.public_only,
    )
    .await?;
    let authorized_origin = validate_authenticated_origin(ctx, &effective)?;

    let effective_source_mode = if options.source == SourceMode::None
        || has_browser_actions
        || matches!(
            options.extract.format,
            OutputFormat::Html | OutputFormat::Raw | OutputFormat::Axtree
        )
        || matches!(effective_render, RenderMode::Cef | RenderMode::Cdp)
    {
        SourceMode::None
    } else {
        options.source
    };

    if options.apply_rewrites && effective_source_mode != SourceMode::None {
        if let Some(candidate) = resolve_raw_source_candidate(&effective) {
            if let Some(output) = try_fetch_raw_source(
                ctx,
                url,
                &effective,
                &candidate,
                options,
                authorized_origin.as_ref(),
                start,
            )
            .await?
            {
                let discovered_links_with_titles = if collect_links {
                    let base = output
                        .representation_url
                        .as_deref()
                        .and_then(|u| url::Url::parse(u).ok())
                        .or_else(|| url::Url::parse(&output.final_url).ok());
                    base.map(|b| extract_markdown_links_with_titles(&output.content, &b))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let discovered_links = discovered_links_with_titles
                    .iter()
                    .map(|(u, _)| u.clone())
                    .collect();
                return Ok(FetchedNavigationDocument {
                    output,
                    discovered_links,
                    discovered_links_with_titles,
                });
            }
        }
    }

    let page = acquire_page(
        ctx,
        &effective,
        effective_render,
        effective_source_mode,
        options.wait_for_selector.as_deref(),
        options.respect_robots,
        is_axtree,
        options.reveal,
        options.scroll_steps,
        options.no_cache,
        options.apply_rewrites && !ctx.is_authenticated(),
        options.public_only,
        authorized_origin.as_ref(),
        collect_links,
    )
    .await?;

    extract_and_finalize_page_with_links(
        ctx,
        url,
        page,
        options,
        is_axtree,
        authorized_origin.as_ref(),
        start,
        collect_links,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn extract_and_finalize_page_with_links(
    ctx: &RuntimeContext,
    url: &str,
    mut page: AcquiredPage,
    options: &FetchOptions,
    is_axtree: bool,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
    collect_links: bool,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let acquired_sha256 = sha256_hex(&page.body);
    let representation_url = page
        .extract_base_url
        .as_ref()
        .map(|u| u.as_str().to_string())
        .filter(|u| u != &page.final_url);
    let final_url_parsed = url::Url::parse(&page.final_url).or_else(|_| parse_http_url(url))?;

    if !is_axtree
        && extract::is_verified_pdf_payload(
            page.content_type.as_deref(),
            final_url_parsed.path(),
            &page.body,
        )
    {
        let pdf_res = match extract::pdf::extract_pdf_supervised(
            &page.body,
            &options.extract,
            ctx.config.pdf_worker_executable.as_deref(),
        )
        .await
        {
            Ok(res) => res,
            Err(worker_err) => {
                if let Some(ref commit) = page.pending_pdf_cache {
                    if let Some(stale_rev) = commit.stale_revision {
                        let _ = ctx.page_cache.evict_if_matches(
                            commit.cache_gen,
                            &commit.key_hex,
                            stale_rev,
                        );
                    }
                }
                return Err(FetchError::UnsupportedContentType {
                    url: page.final_url.clone(),
                    content_type: page.content_type.clone(),
                    byte_count: page.body.len(),
                    reason: worker_err.into_unsupported_reason(),
                });
            }
        };
        if let Some(ref commit) = page.pending_pdf_cache {
            let stored = if pdf_res.content_outcome == ContentOutcome::Complete {
                ctx.page_cache
                    .store(
                        commit.cache_gen,
                        commit.stale_revision,
                        &commit.key_hex,
                        &crate::policy::PageCacheStoreInput {
                            request_url: commit.request_url.clone(),
                            final_url: page.final_url.clone(),
                            extract_base_url: None,
                            status_code: page.status_code,
                            content_type: Some("application/pdf".to_string()),
                            strategy: page.strategy.clone(),
                            content_outcome: pdf_res.content_outcome,
                            body: page.body.clone(),
                        },
                        &commit.evidence,
                        crate::policy::page_cache::now_unix_secs(),
                    )
                    .unwrap_or(false)
            } else {
                false
            };
            if !stored {
                if let Some(stale_rev) = commit.stale_revision {
                    let _ = ctx.page_cache.evict_if_matches(
                        commit.cache_gen,
                        &commit.key_hex,
                        stale_rev,
                    );
                }
            }
        }
        let had_page_warning = page.warning.is_some();
        let mut warning = if ctx.is_authenticated() {
            pdf_res.warning_kind.map(|w| w.message().to_string())
        } else {
            let mut w = page.warning;
            merge_warning(&mut w, pdf_res.document.warning);
            w
        };
        if ctx.is_authenticated() && warning.is_none() && had_page_warning {
            warning = Some("authenticated page returned with advisory warning".to_string());
        }
        let content_bytes = pdf_res.document.content.len();
        return Ok(FetchedNavigationDocument {
            output: FetchOutput {
                url: url.to_string(),
                final_url: page.final_url,
                representation_url,
                status_code: page.status_code,
                content_type: page.content_type,
                title: pdf_res.document.title,
                content: pdf_res.document.content,
                content_bytes,
                strategy: page.strategy,
                content_outcome: pdf_res.content_outcome,
                acquired_sha256,
                escalated: page.escalated,
                cached: page.cached,
                truncated: pdf_res.document.truncated,
                next_offset: pdf_res.document.next_offset,
                slice_origin: pdf_res.document.slice_origin,
                timing_ms: start.elapsed().as_millis() as u64,
                warning,
                resources: Vec::new(),
                tools: Vec::new(),
                ui_gates: Vec::new(),
            },
            discovered_links: Vec::new(),
            discovered_links_with_titles: Vec::new(),
        });
    }

    let extract_url = page.extract_base_url.as_ref().unwrap_or(&final_url_parsed);
    let mut decoded_body_cache: Option<String> = None;
    let discovered_links_with_titles = if collect_links {
        if !page.navigational_links.is_empty() {
            std::mem::take(&mut page.navigational_links)
        } else if extract::is_html_content_type(page.content_type.as_deref()) {
            let body_text = decoded_body_cache.get_or_insert_with(|| {
                crate::extract::decode_text_bytes(&page.body, page.content_type.as_deref())
            });
            let parsed = page
                .parsed
                .get_or_insert_with(|| ParsedHtml::parse(body_text));
            parsed.links_with_titles(&final_url_parsed)
        } else if crate::policy::is_markdown_content_type(page.content_type.as_deref())
            || matches!(
                page.strategy.as_str(),
                "markdown_negotiated" | "markdown_mirror"
            )
        {
            let body_text = decoded_body_cache.get_or_insert_with(|| {
                crate::extract::decode_text_bytes(&page.body, page.content_type.as_deref())
            });
            extract_markdown_links_with_titles(body_text, extract_url)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let discovered_links: Vec<url::Url> = discovered_links_with_titles
        .iter()
        .map(|(u, _)| u.clone())
        .collect();

    let needs_enrichment = options.resources != ResourcePolicy::None
        || !options.stage_resources.is_empty()
        || options.tools == ToolPolicy::Manifest;
    let has_slice_or_projection = options.extract.max_bytes.is_some()
        || options.extract.focus.is_some()
        || options.extract.section.is_some()
        || options.extract.offset > 0;
    let has_revealed_panels =
        !page.capture_meta.revealed_panels.is_empty() || page.capture_meta.reveal_capped;
    let effective_expand = options.reveal.implies_expand(options.extract.expand);
    let initial_extract_opts = if is_axtree {
        ExtractOptions {
            format: OutputFormat::Html,
            expand: effective_expand,
            max_bytes: None,
            focus: None,
            section: None,
            offset: 0,
            ..options.extract.clone()
        }
    } else if (needs_enrichment || has_revealed_panels) && has_slice_or_projection {
        ExtractOptions {
            expand: effective_expand,
            max_bytes: None,
            focus: None,
            section: None,
            offset: 0,
            ..options.extract.clone()
        }
    } else {
        ExtractOptions {
            expand: effective_expand,
            ..options.extract.clone()
        }
    };
    let mut extracted = if page.parsed.is_some() {
        let body_text = decoded_body_cache.unwrap_or_else(|| {
            crate::extract::decode_text_bytes(&page.body, page.content_type.as_deref())
        });
        extract::extract_document_parsed(
            &body_text,
            page.parsed,
            extract_url,
            page.content_type.as_deref(),
            &initial_extract_opts,
        )?
    } else {
        extract::extract_document_bytes(
            &page.body,
            extract_url,
            page.content_type.as_deref(),
            &initial_extract_opts,
        )?
    };

    if is_axtree {
        extracted.content = page.axtree_text.ok_or_else(|| {
            FetchError::CdpUnavailable("CDP render did not capture accessibility tree".to_string())
        })?;
        extracted.truncated = false;
    } else if has_revealed_panels {
        let panel_opts = ExtractOptions {
            expand: effective_expand,
            ..options.extract.clone()
        };
        extract::merge_revealed_panels(
            &mut extracted,
            &page.capture_meta.revealed_panels,
            page.capture_meta.reveal_capped,
            extract_url,
            &panel_opts,
        );
    }

    // Spec §4.2: disable passive XHR dataset indexing by default when
    // authenticated so opaque token-bearing API URLs are never promoted.
    if !ctx.is_authenticated() {
        crate::transport::reveal::filter_and_index_xhr_datasets(
            &final_url_parsed,
            &page.capture_meta.datasets,
            &mut extracted.resources,
        );
    }

    if !page.imperative_tools.is_empty() {
        let imperative: Vec<_> = page
            .imperative_tools
            .into_iter()
            .filter(|t| t.source == extract::WebMcpToolSource::Imperative)
            .collect();
        extracted.tools = extract::webmcp::merge_webmcp_tools(extracted.tools, imperative);
    }

    let mut warning = if ctx.is_authenticated() {
        page.warning
            .map(|_| "authenticated page returned with advisory warning".to_string())
    } else {
        page.warning
    };
    if ctx.is_authenticated() {
        if page.capture_meta.reveal_warning.is_some() {
            merge_warning(
                &mut warning,
                Some("authenticated reveal completed with advisory warning".to_string()),
            );
        }
    } else {
        merge_warning(&mut warning, page.capture_meta.reveal_warning);
    }
    if ctx.is_authenticated() {
        if options.extract.section.is_some() && extracted.content.starts_with("<!-- Section ") {
            // Never disclose document headings or nested JSON keys inside authenticated miss comments.
            extracted.content =
                "<!-- Requested section was not found in authenticated document. -->".to_string();
        }
        if extracted.warning.take().is_some() {
            let safe_msg = if options.extract.section.is_some() {
                "requested section was not found in authenticated document"
            } else {
                "authenticated extraction completed with advisory warning"
            };
            merge_warning(&mut warning, Some(safe_msg.to_string()));
        }
    } else {
        merge_warning(&mut warning, extracted.warning.take());
    }
    if needs_enrichment {
        let missing_resources = enrich_document_resources(
            ctx,
            &final_url_parsed,
            authorized_origin,
            &mut extracted.content,
            &mut extracted.resources,
            options,
        )
        .await?;
        if !missing_resources.is_empty() {
            let drift_warning = format!(
                "requested resource(s) not found in acquired representation: {}",
                missing_resources.join(", ")
            );
            merge_warning(&mut warning, Some(drift_warning));
        }
    }

    let append_tools_manifest = options.tools == ToolPolicy::Manifest;
    // `enrich_document_resources` already appends the resource manifest when `ResourcePolicy::Manifest`,
    // so only pass `append_tools_manifest` + final projection/slice here.
    if ((needs_enrichment || has_revealed_panels) && has_slice_or_projection)
        || (is_axtree && has_slice_or_projection)
        || append_tools_manifest
    {
        extract::finalize_extracted_document(
            &mut extracted,
            &options.extract,
            false,
            append_tools_manifest,
        );
        if ctx.is_authenticated() {
            if extracted.warning.take().is_some() {
                let safe_msg = if options.extract.section.is_some() {
                    "requested section was not found in authenticated document"
                } else {
                    "authenticated extraction completed with advisory warning"
                };
                merge_warning(&mut warning, Some(safe_msg.to_string()));
            }
        } else {
            merge_warning(&mut warning, extracted.warning.take());
        }
    }

    if ctx.is_authenticated()
        && options.extract.section.is_some()
        && extracted.content.starts_with("<!-- Section ")
    {
        extracted.content =
            "<!-- Requested section was not found in authenticated document. -->".to_string();
    }

    let content_bytes = extracted.content.len();
    Ok(FetchedNavigationDocument {
        output: FetchOutput {
            url: url.to_string(),
            final_url: page.final_url,
            representation_url,
            status_code: page.status_code,
            content_type: page.content_type,
            title: extracted.title,
            content: extracted.content,
            content_bytes,
            strategy: page.strategy,
            content_outcome: page.content_outcome,
            acquired_sha256,
            escalated: page.escalated,
            cached: page.cached,
            truncated: extracted.truncated,
            next_offset: extracted.next_offset,
            slice_origin: extracted.slice_origin,
            timing_ms: start.elapsed().as_millis() as u64,
            warning,
            resources: extracted.resources,
            tools: extracted.tools,
            ui_gates: extracted.ui_gates,
        },
        discovered_links,
        discovered_links_with_titles,
    })
}

/// Extracts fence-aware inline `[label](href)` links from Markdown representations
/// (used for `markdown_negotiated` and cached `markdown_mirror` hits).
fn extract_markdown_links_with_titles(
    markdown: &str,
    base: &url::Url,
) -> Vec<(url::Url, Option<String>)> {
    let mut links = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut open_fence: Option<(char, usize)> = None;

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some((fc, fl)) = open_fence {
            let t = line.trim();
            if t.len() >= fl && t.chars().all(|c| c == fc) {
                open_fence = None;
            }
            continue;
        }
        if let Some(fc) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') {
            let fl = trimmed.chars().take_while(|&c| c == fc).count();
            if fl >= 3 {
                open_fence = Some((fc, fl));
                continue;
            }
        }

        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'[' && (i == 0 || bytes[i - 1] != b'!') {
                if let Some(close_bracket_rel) = line[i + 1..].find("](") {
                    let label_end = i + 1 + close_bracket_rel;
                    let href_start = label_end + 2;
                    if let Some(close_paren_rel) = line[href_start..].find(')') {
                        let href_end = href_start + close_paren_rel;
                        let raw_href = line[href_start..href_end]
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .trim_matches(|c| c == '<' || c == '>');
                        if !raw_href.is_empty() && !raw_href.starts_with('#') {
                            if let crate::extract::url::ResolvedUrl::Resolved(cleaned) =
                                crate::extract::url::resolve_and_clean_url(raw_href, base)
                            {
                                if let Ok(resolved) = url::Url::parse(&cleaned) {
                                    if matches!(resolved.scheme(), "http" | "https") {
                                        let norm =
                                            crate::extract::url::normalize_crawl_url(&resolved);
                                        if seen.insert(norm) {
                                            let collapsed: String = line[i + 1..label_end]
                                                .split_whitespace()
                                                .collect::<Vec<_>>()
                                                .join(" ");
                                            let title = (!collapsed.is_empty())
                                                .then(|| collapsed.chars().take(120).collect());
                                            links.push((resolved, title));
                                        }
                                    }
                                }
                            }
                        }
                        i = href_end + 1;
                        continue;
                    }
                }
            }
            i += 1;
        }
    }

    links
}

fn merge_warning(dst: &mut Option<String>, src: Option<String>) {
    let Some(msg) = src else {
        return;
    };
    *dst = Some(match dst.take() {
        Some(existing) => format!("{existing}; {msg}"),
        None => msg,
    });
}

pub async fn fetch_html(
    ctx: &RuntimeContext,
    url: &str,
    respect_robots: bool,
) -> std::result::Result<FetchHtmlResult, FetchError> {
    let inner = async {
        let apply_rewrites = !ctx.is_authenticated();
        let (effective, _) =
            resolve_and_check_robots(ctx, url, apply_rewrites, respect_robots, false).await?;
        let authorized_origin = validate_authenticated_origin(ctx, &effective)?;
        let render_mode = if ctx.is_authenticated() {
            RenderMode::Cronet
        } else {
            RenderMode::Auto
        };
        let page = acquire_page(
            ctx,
            &effective,
            render_mode,
            SourceMode::None,
            None,
            respect_robots,
            false,
            crate::transport::RevealPolicy::None,
            0,
            true,
            apply_rewrites,
            false,
            authorized_origin.as_ref(),
            false,
        )
        .await?;
        let final_path = url::Url::parse(&page.final_url)
            .map(|u| u.path().to_string())
            .unwrap_or_default();
        if extract::is_verified_pdf_payload(page.content_type.as_deref(), &final_path, &page.body) {
            return Err(FetchError::UnsupportedContentType {
                url: page.final_url,
                content_type: page.content_type,
                byte_count: page.body.len(),
                reason: UnsupportedContentReason::BinaryPayload,
            });
        }
        let acquired_sha256 = sha256_hex(&page.body);
        let html = crate::extract::decode_text_bytes(&page.body, page.content_type.as_deref());
        Ok(FetchHtmlResult {
            html,
            url: page.final_url,
            status_code: page.status_code,
            content_type: page.content_type,
            strategy: page.strategy,
            content_outcome: page.content_outcome,
            acquired_sha256,
            warning: page.warning,
            parsed: page.parsed,
        })
    }
    .await;
    if ctx.is_authenticated() {
        inner.map_err(sanitize_authenticated_error)
    } else {
        inner
    }
}

pub async fn fetch_raw(
    ctx: &RuntimeContext,
    url: &str,
    respect_robots: bool,
) -> std::result::Result<FetchRawResult, FetchError> {
    let inner = async {
        let start = Instant::now();
        let (parsed, host) =
            resolve_and_check_robots(ctx, url, false, respect_robots, false).await?;
        let authorized_origin = validate_authenticated_origin(ctx, &parsed)?;

        let max_bytes = ctx
            .config
            .max_response_bytes
            .unwrap_or(DEFAULT_RAW_MAX_RESPONSE_BYTES);
        let req_opts = RequestHeaderOptions::default();
        let resp = execute_ctx_http_get(
            ctx,
            &ctx.client,
            parsed.as_str(),
            ctx.config.timeout,
            max_bytes,
            &req_opts,
            RequestPurpose::TopLevelNavigation,
            authorized_origin.as_ref(),
            None,
        )
        .await
        .map_err(|e| map_transport_error(parsed.as_str(), e, max_bytes))?;
        let timing_ms = start.elapsed().as_millis() as u64;

        if resp.status >= 400 {
            return Err(FetchError::HttpError {
                url: resp.final_url,
                status: resp.status,
            });
        }

        ctx.site_cache
            .record(&host, ctx.client.transport_name(), timing_ms);

        Ok(FetchRawResult {
            bytes: resp.body,
            url: url.to_string(),
            final_url: resp.final_url,
            status_code: resp.status,
            content_type: resp.content_type,
            timing_ms,
        })
    }
    .await;
    if ctx.is_authenticated() {
        inner.map_err(sanitize_authenticated_error)
    } else {
        inner
    }
}

pub async fn fetch_staged_asset(
    ctx: &RuntimeContext,
    url: &str,
    referer: Option<&str>,
    respect_robots: bool,
) -> std::result::Result<StagedAssetOutput, FetchError> {
    let inner = async {
        let start = Instant::now();
        let (parsed, host) =
            resolve_and_check_robots(ctx, url, false, respect_robots, false).await?;
        let authorized_origin = validate_authenticated_origin(ctx, &parsed)?;

        let (safe_referer, initiating_site) = match referer {
            Some(raw) if !raw.trim().is_empty() => {
                let parent = parse_http_url(raw.trim())?;
                let init_site = CanonicalOrigin::from_url(&parent)
                    .ok()
                    .map(|o| o.site_key());
                (compute_safe_referer(&parent, &parsed), init_site)
            }
            _ => (None, None),
        };
        let req_opts = RequestHeaderOptions {
            accept_markdown: false,
            referer: safe_referer,
            subresource_dest: Some(infer_subresource_dest(&parsed)),
            ..Default::default()
        };

        let max_bytes = ctx
            .config
            .max_response_bytes
            .unwrap_or(DEFAULT_RAW_MAX_RESPONSE_BYTES);
        let resp = execute_ctx_http_get(
            ctx,
            &ctx.client,
            parsed.as_str(),
            ctx.config.timeout,
            max_bytes,
            &req_opts,
            RequestPurpose::Subresource,
            authorized_origin.as_ref(),
            initiating_site.as_ref(),
        )
        .await
        .map_err(|e| map_transport_error(parsed.as_str(), e, max_bytes))?;
        let timing_ms = start.elapsed().as_millis() as u64;

        if resp.status >= 400 {
            return Err(FetchError::HttpError {
                url: resp.final_url,
                status: resp.status,
            });
        }

        let final_url_parsed = url::Url::parse(&resp.final_url).unwrap_or(parsed);
        let staged = stage_for_ctx(
            ctx,
            &final_url_parsed,
            resp.content_type.as_deref(),
            &resp.body,
            None,
        )
        .map_err(FetchError::Transport)?;

        ctx.site_cache
            .record(&host, ctx.client.transport_name(), timing_ms);

        Ok(StagedAssetOutput {
            url: url.to_string(),
            final_url: resp.final_url,
            status_code: resp.status,
            content_type: staged.content_type,
            byte_count: staged.byte_count,
            staged_path: staged.path.display().to_string(),
            timing_ms,
        })
    }
    .await;
    if ctx.is_authenticated() {
        inner.map_err(sanitize_authenticated_error)
    } else {
        inner
    }
}

pub fn parse_http_url(url: &str) -> std::result::Result<url::Url, FetchError> {
    let parsed = url::Url::parse(url).map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        other => Err(FetchError::InvalidUrl(format!(
            "unsupported scheme {:?} (only http and https)",
            other
        ))),
    }
}

fn resolve_target_url(ctx: &RuntimeContext, parsed: &url::Url, apply_rewrites: bool) -> url::Url {
    if !apply_rewrites {
        return parsed.clone();
    }
    ctx.rules
        .rewrite_url(parsed)
        .unwrap_or_else(|| parsed.clone())
}

#[cfg(test)]
mod tests {
    use super::acquire::is_non_retryable_cef_error;
    use super::*;
    use crate::extract::{ResourceDescriptor, ResourceSalience};
    use crate::policy::{RawSourceCandidate, RawSourceKind};
    use crate::transport::TransportError;

    #[test]
    fn transport_error_kind_maps_directly_to_fetch_error() {
        let timeout = map_transport_error(
            "https://example.com",
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                "timed out after 5s",
            )),
            1024,
        );
        assert!(matches!(timeout, FetchError::Timeout { .. }));
        assert_eq!(timeout.kind(), "timeout");

        let too_large = map_transport_error(
            "https://example.com",
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::ResponseTooLarge,
                "limit exceeded",
            )),
            2048,
        );
        assert!(matches!(
            too_large,
            FetchError::ResponseTooLarge {
                limit_bytes: 2048,
                ..
            }
        ));

        let mismatch = map_transport_error(
            "https://example.com",
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "expected v6-meta",
            )),
            1024,
        );
        assert!(matches!(mismatch, FetchError::CefUnavailable(_)));

        let cdp_mismatch = map_cdp_error(
            "https://example.com",
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "CDP Target.createTarget missing",
            )),
            1024,
        );
        assert!(matches!(cdp_mismatch, FetchError::CdpUnavailable(_)));
        assert_eq!(cdp_mismatch.kind(), "cdp_unavailable");
        assert_eq!(cdp_mismatch.exit_code(), 1);

        let invalid_selector_err = anyhow::Error::new(TransportError::new(
            TransportErrorKind::InvalidSelector,
            "bad css selector",
        ));
        assert!(is_non_retryable_cef_error(&invalid_selector_err));
        let mapped = map_transport_error("https://example.com", invalid_selector_err, 1024);
        assert!(matches!(mapped, FetchError::Transport(_)));
    }

    #[tokio::test]
    async fn try_fetch_raw_source_handles_markdown_code_404_and_binary_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, ct, body): (&str, &str, &[u8]) = match path {
                        "/README.md" => (
                            "200 OK",
                            "text/plain; charset=utf-8",
                            b"# Raw Readme\n\nHello raw. [Install](README-FULL.md#installation)\n\n![Arch](docs/arch.png)",
                        ),
                        "/lib.rs" => (
                            "200 OK",
                            "text/plain; charset=utf-8",
                            b"pub fn answer() -> u32 { 42 }\n",
                        ),
                        "/binary.bin" => ("200 OK", "application/pdf", b"%PDF-1.7\n"),
                        "/missing.rs" => ("404 Not Found", "text/plain", b"not found"),
                        "/robots.txt" => (
                            "200 OK",
                            "text/plain",
                            b"User-agent: *\nDisallow: /lib.rs\n",
                        ),
                        _ => ("404 Not Found", "text/plain", b"unknown"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                });
            }
        });

        let state_dir =
            std::path::PathBuf::from(format!("/tmp/pleb-t-{}-rawsrc", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
            state_dir: state_dir.clone(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();

        let effective = url::Url::parse("https://github.com/org/repo/blob/main/README.md").unwrap();
        let opts = FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        };

        // 1. Markdown raw source succeeds with strategy == "raw_source".
        let md_cand = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/README.md")).unwrap(),
            filename: "README.md".to_string(),
            kind: RawSourceKind::Markdown,
        };
        let md_out = try_fetch_raw_source(
            &ctx,
            effective.as_str(),
            &effective,
            &md_cand,
            &opts,
            None,
            Instant::now(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(md_out.strategy, "raw_source");
        assert!(md_out.content.contains("Hello raw."));
        assert!(md_out
            .content
            .contains("https://github.com/org/repo/blob/main/README-FULL.md#installation"));
        assert!(md_out.content.contains(&format!("{base}/docs/arch.png")));

        // 2. Code raw source succeeds with strategy == "raw_source".
        let rs_cand = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/lib.rs")).unwrap(),
            filename: "lib.rs".to_string(),
            kind: RawSourceKind::Code {
                language: Some("rust"),
            },
        };
        let rs_out = try_fetch_raw_source(
            &ctx,
            effective.as_str(),
            &effective,
            &rs_cand,
            &opts,
            None,
            Instant::now(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(rs_out.strategy, "raw_source");
        assert!(rs_out.content.contains("```rust"));
        assert!(rs_out.content.contains("pub fn answer()"));

        // 3. 404 returns None so fetch_document falls back to HTML.
        let missing_cand = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/missing.rs")).unwrap(),
            filename: "missing.rs".to_string(),
            kind: RawSourceKind::Code {
                language: Some("rust"),
            },
        };
        assert!(try_fetch_raw_source(
            &ctx,
            effective.as_str(),
            &effective,
            &missing_cand,
            &opts,
            None,
            Instant::now()
        )
        .await
        .unwrap()
        .is_none());

        // 4. Binary content returns None so fetch_document falls back cleanly.
        let bin_cand = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/binary.bin")).unwrap(),
            filename: "binary.bin".to_string(),
            kind: RawSourceKind::Code { language: None },
        };
        assert!(try_fetch_raw_source(
            &ctx,
            effective.as_str(),
            &effective,
            &bin_cand,
            &opts,
            None,
            Instant::now()
        )
        .await
        .unwrap()
        .is_none());

        // 5. respect_robots=true skips disallowed raw_url.
        let robots_opts = FetchOptions {
            respect_robots: true,
            ..opts
        };
        assert!(try_fetch_raw_source(
            &ctx,
            effective.as_str(),
            &effective,
            &rs_cand,
            &robots_opts,
            None,
            Instant::now()
        )
        .await
        .unwrap()
        .is_none());

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn format_resource_cue_summarizes_high_salience_only() {
        let resources = vec![
            ResourceDescriptor {
                identifier: "r1".to_string(),
                kind: ResourceKind::Diagram,
                url: "https://example.com/arch.png".to_string(),
                mime_hint: Some("image/png".to_string()),
                section_heading: None,
                label: Some("Arch".to_string()),
                dimensions: Some((800, 400)),
                salience: ResourceSalience::High,
                staged_path: None,
                byte_count: None,
                content_type: None,
            },
            ResourceDescriptor {
                identifier: "r2".to_string(),
                kind: ResourceKind::Image,
                url: "https://example.com/photo.jpg".to_string(),
                mime_hint: None,
                section_heading: None,
                label: Some("Photo".to_string()),
                dimensions: None,
                salience: ResourceSalience::Medium,
                staged_path: None,
                byte_count: None,
                content_type: None,
            },
            ResourceDescriptor {
                identifier: "r3".to_string(),
                kind: ResourceKind::Transcript,
                url: "https://example.com/captions.vtt".to_string(),
                mime_hint: Some("text/vtt".to_string()),
                section_heading: None,
                label: Some("English".to_string()),
                dimensions: None,
                salience: ResourceSalience::High,
                staged_path: None,
                byte_count: None,
                content_type: None,
            },
        ];
        let cue = format_resource_cue(&resources).unwrap();
        assert_eq!(
            cue,
            "Resources: 1 diagram (r1), 1 transcript (r3) — pass --resources manifest or --stage-resources <ids>"
        );
        assert!(format_resource_cue(&resources[1..2]).is_none());
    }

    #[tokio::test]
    async fn enrich_document_resources_stages_diagrams_rewrites_markdown_and_inlines_transcripts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, ct, body): (&str, &str, &[u8]) = match path {
                        "/arch.png" => (
                            "200 OK",
                            "image/png",
                            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
                        ),
                        "/talk.vtt" => (
                            "200 OK",
                            "text/vtt; charset=utf-8",
                            b"WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n<v Alice>Welcome to the architecture talk.\n",
                        ),
                        "/bad.png" => (
                            "200 OK",
                            "text/html",
                            b"<!DOCTYPE html><html><body>soft 404</body></html>",
                        ),
                        _ => ("404 Not Found", "text/plain", b"not found"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                });
            }
        });

        let state_dir =
            std::path::PathBuf::from(format!("/tmp/pleb-t-{}-enrich", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
            state_dir: state_dir.clone(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();

        let page_url = url::Url::parse(&format!("{base}/post")).unwrap();
        let png_url = format!("{base}/arch.png");
        let vtt_url = format!("{base}/talk.vtt");
        let bad_url = format!("{base}/bad.png");
        let mut content = format!("# Architecture\n\n![System Diagram]({png_url})\n");
        let mut resources = vec![
            ResourceDescriptor {
                identifier: "r1".to_string(),
                kind: ResourceKind::Diagram,
                url: png_url.clone(),
                mime_hint: Some("image/png".to_string()),
                section_heading: Some("Architecture".to_string()),
                label: Some("System Diagram".to_string()),
                dimensions: Some((800, 400)),
                salience: ResourceSalience::High,
                staged_path: None,
                byte_count: None,
                content_type: None,
            },
            ResourceDescriptor {
                identifier: "r2".to_string(),
                kind: ResourceKind::Transcript,
                url: vtt_url,
                mime_hint: Some("text/vtt".to_string()),
                section_heading: Some("Architecture".to_string()),
                label: Some("English Captions".to_string()),
                dimensions: None,
                salience: ResourceSalience::High,
                staged_path: None,
                byte_count: None,
                content_type: None,
            },
            ResourceDescriptor {
                identifier: "r3".to_string(),
                kind: ResourceKind::Diagram,
                url: bad_url,
                mime_hint: Some("image/png".to_string()),
                section_heading: None,
                label: Some("Broken Soft 404".to_string()),
                dimensions: Some((500, 300)),
                salience: ResourceSalience::High,
                staged_path: None,
                byte_count: None,
                content_type: None,
            },
        ];

        let opts = FetchOptions {
            resources: ResourcePolicy::All,
            stage_resources: vec!["r2".to_string()],
            ..Default::default()
        };

        enrich_document_resources(&ctx, &page_url, None, &mut content, &mut resources, &opts)
            .await
            .unwrap();

        let staged_png = resources[0].staged_path.as_deref().unwrap();
        assert!(std::path::Path::new(staged_png).exists());
        assert_eq!(resources[0].byte_count, Some(16));
        assert!(content.contains(&format!("![System Diagram]({staged_png})")));
        assert!(content.contains("## Staged Resources"));
        assert!(content.contains("- **r1** (diagram, 16 bytes):"));

        // Transcript was inlined and also staged because r2 was explicitly in --stage-resources.
        assert!(content.contains("## Media Transcript: English Captions"));
        assert!(content.contains("Welcome to the architecture talk."));
        assert!(resources[1].staged_path.is_some());

        // Disguised HTML-as-PNG was safely rejected without failing enrichment.
        assert!(resources[2].staged_path.is_none());

        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
