mod acquire;
mod batch;
mod public;
mod representation;
pub(crate) mod resources;

pub(crate) use batch::select_feed_boundary;
pub use batch::{
    batch_exit_code, batch_stdin_requests, fetch_batch, fetch_batch_requests,
    fetch_batch_stream_with_pending, parse_batch_stdin, BatchFetchOptions, BatchItemFailure,
    BatchItemResult, BatchItemSuccess, BatchRequest, BatchRequestSource, BatchSummary,
    SearchSnippetFallback,
};
pub(crate) use public::validate_public_runtime;
pub use public::{
    fetch_public_batch, fetch_public_document, public_egress, PublicFetchRequest,
    PublicRequestError, PublicUrl,
};
pub use representation::{
    acquire_public_representation_for_evidence, project_representation,
    project_representation_offline, AcquiredRepresentation, ProjectedRepresentation,
    ProjectionRecipe, ProjectionUnitStart, ProjectionUnitsHint,
};
pub(crate) use representation::{acquire_public_representation_typed, document_recipe};
pub use resources::{
    format_resource_cue, format_resource_cue_with_details, format_staged_resources_line,
    format_staged_resources_line_with_details,
};

use acquire::{
    acquire_page, classify_cdp_attach_result, map_cdp_error, map_transport_error,
    resolve_and_check_robots, try_fetch_feed_rewrite, try_fetch_raw_source, AcquireRequest,
    RawSourceRequest,
};
use resources::{enrich_document_resources, infer_subresource_dest};

use crate::policy::{
    compute_safe_referer, resolve_feed_rewrite, resolve_raw_source_candidate, BlockReason,
    RenderMode, ResourcePolicy, SourceMode,
};
use crate::transport::cdp::{CdpRenderOptions, CdpRenderer};
pub(crate) use crate::transport::reveal::MAX_SCROLL_STEPS;
use crate::transport::{
    transport_error_kind, HttpResponse, RequestHeaderOptions, TransportClient, TransportErrorKind,
    DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES, DEFAULT_RAW_MAX_RESPONSE_BYTES,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use thiserror::Error;

use crate::artifacts::{stage_artifact, stage_artifact_in_dir, StagedArtifact};
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose, SiteKey};
use crate::runtime::RuntimeContext;

async fn record_stats_async(ctx: &RuntimeContext, event: crate::stats::StatsEvent) {
    if ctx.is_authenticated() {
        return;
    }
    let state_dir = ctx.config.state_dir.clone();
    let ts = crate::calendar::now_unix_secs();
    let _ = tokio::task::spawn_blocking(move || {
        crate::stats::record_event_at(&state_dir, event, ts);
    })
    .await;
}

async fn record_fetch_failure_async(
    ctx: &RuntimeContext,
    err: &FetchError,
    requested_url: Option<&str>,
    strategy: Option<&str>,
    escalated: bool,
    timing_ms: u64,
) {
    if ctx.is_authenticated() {
        return;
    }
    let pending = crate::stats::PendingFailure::from_fetch_error(
        ctx.config.caller_surface,
        err,
        requested_url,
        strategy,
        escalated,
        timing_ms,
    );
    let state_dir = ctx.config.state_dir.clone();
    let _ = tokio::task::spawn_blocking(move || pending.record(&state_dir)).await;
}
use crate::extract::{self, ExtractOptions, OutputFormat, ParsedHtml, ResourceKind};
use crate::transport::web_bot_auth::{execute_guarded_get, execute_signed_get};

const MAX_TRANSCRIPT_FETCHES: usize = 4;
const MAX_STAGED_ARTIFACTS: usize = 8;
const MAX_SUBRESOURCE_BYTES: usize = 16 * 1024 * 1024;

/// Typed reason explaining why an acquired payload could not be extracted.
pub(super) fn pdf_worker_error_reason(
    err: crate::extract::pdf::PdfWorkerError,
) -> UnsupportedContentReason {
    use crate::extract::pdf::PdfWorkerError;
    match err {
        PdfWorkerError::Encrypted => UnsupportedContentReason::EncryptedPdf,
        PdfWorkerError::Timeout => UnsupportedContentReason::PdfWorkerTimeout,
        PdfWorkerError::ParseError | PdfWorkerError::WorkerFailed => {
            UnsupportedContentReason::PdfParseError
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedContentReason {
    BinaryPayload,
    DownloadTypeMismatch,
    InvalidDownload,
    IncompleteShell,
    EncryptedPdf,
    PdfWorkerTimeout,
    PdfParseError,
}

impl UnsupportedContentReason {
    pub fn is_download_rejection(self) -> bool {
        matches!(
            self,
            Self::DownloadTypeMismatch | Self::InvalidDownload | Self::IncompleteShell
        )
    }
}

impl std::fmt::Display for UnsupportedContentReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BinaryPayload => f.write_str("binary payload"),
            Self::DownloadTypeMismatch => f.write_str("unexpected response media type"),
            Self::InvalidDownload => f.write_str("empty or mislabeled download"),
            Self::IncompleteShell => f.write_str("incomplete JavaScript shell"),
            Self::EncryptedPdf => f.write_str("encrypted PDF"),
            Self::PdfWorkerTimeout => f.write_str("PDF extraction timed out"),
            Self::PdfParseError => f.write_str("PDF parse error"),
        }
    }
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn format_unsupported_content(
    url: &str,
    content_type: Option<&str>,
    byte_count: usize,
    reason: UnsupportedContentReason,
) -> String {
    let ct = content_type.unwrap_or("unknown");
    let url = diagnostic_path(url);
    let quoted = shell_quote(&url);
    match reason {
        reason if reason.is_download_rejection() => format!(
            "download rejected ({reason}, {ct}) on {url} ({byte_count} bytes)"
        ),
        UnsupportedContentReason::BinaryPayload => format!(
            "unsupported binary content ({ct}) on {url} ({byte_count} bytes); save it with `pleb fetch --stage {quoted}`"
        ),
        other => format!(
            "unsupported content ({other}, {ct}) on {url} ({byte_count} bytes); save it with `pleb fetch --stage {quoted}`"
        ),
    }
}

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("{0}")]
    InvalidInput(String),

    #[error("representation SHA-256 mismatch (expected {expected}, actual {actual})")]
    DigestMismatch { expected: String, actual: String },

    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("blocked by robots.txt on {host}: {}", robots_diagnostic(.url))]
    RobotsDisallowed { host: String, url: String },

    #[error("HTTP {status} blocked ({reason}) fetching {}: {detail}", diagnostic_path(.url))]
    Blocked {
        url: String,
        status: u16,
        reason: BlockReason,
        detail: String,
    },

    #[error("challenge encountered (HTTP {status}) on {}: {reason}", diagnostic_path(.url))]
    Challenge {
        url: String,
        status: u16,
        block_reason: BlockReason,
        reason: String,
    },

    #[error("HTTP {status} error fetching {}", diagnostic_path(.url))]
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

    #[error("timed out fetching {}: {detail}", diagnostic_path(.url))]
    Timeout { url: String, detail: String },

    #[error("response body from {} exceeded {limit_bytes} byte limit", diagnostic_path(.url))]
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
            Self::InvalidInput(_) | Self::InvalidUrl(_) => 6,
            Self::Timeout { .. } => 7,
            Self::DigestMismatch { .. }
            | Self::ResponseTooLarge { .. }
            | Self::CefUnavailable(_)
            | Self::CdpUnavailable(_) => 8,
            Self::Transport(err) => match transport_error_kind(err) {
                Some(TransportErrorKind::Timeout | TransportErrorKind::Network) => 7,
                Some(TransportErrorKind::ResponseTooLarge) => 8,
                _ => 1,
            },
        }
    }

    error_kinds! {
        Self::InvalidInput(_) => "invalid_input",
        Self::DigestMismatch { .. } => "digest_mismatch",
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

    pub fn block_reason(&self) -> Option<BlockReason> {
        match self {
            Self::Blocked { reason, .. } => Some(*reason),
            Self::Challenge { block_reason, .. } => Some(*block_reason),
            _ => None,
        }
    }

    pub fn cdp_proxy_bypass() -> Self {
        Self::CdpUnavailable(
            "CDP renderer cannot be used with --proxy because WebSocket CDP connections would bypass the proxy"
                .to_string(),
        )
    }
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub extract: ExtractOptions,
    pub render: RenderMode,
    pub source: SourceMode,
    pub resources: ResourcePolicy,
    pub stage_resources: Vec<String>,
    pub referer: Option<String>,
    pub wait_for_selector: Option<String>,
    pub respect_robots: bool,
    pub scroll_steps: usize,
    pub no_cache: bool,
    pub public_only: bool,
    /// Keep publisher reads inside the requested search host(s) and path(s) across redirects.
    pub search_site: Vec<String>,
    pub expected_sha256: Option<crate::surface::Sha256Digest>,
    /// Internal history correlation fields (never part of CLI/MCP schemas).
    #[doc(hidden)]
    pub history_parent_id: Option<String>,
    #[doc(hidden)]
    pub history_group_id: Option<String>,
    #[doc(hidden)]
    pub history_batch_index: Option<usize>,
    #[doc(hidden)]
    pub suppress_history: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            extract: ExtractOptions::default(),
            render: RenderMode::Auto,
            source: SourceMode::Auto,
            resources: ResourcePolicy::None,
            stage_resources: Vec::new(),
            referer: None,
            wait_for_selector: None,
            respect_robots: false,
            scroll_steps: 0,
            no_cache: false,
            public_only: false,
            search_site: Vec::new(),
            expected_sha256: None,
            history_parent_id: None,
            history_group_id: None,
            history_batch_index: None,
            suppress_history: false,
        }
    }
}

impl FetchOptions {
    /// Whether host rewrite rules and forge raw-source rewrites may replace the requested URL.
    pub fn applies_rewrites(&self) -> bool {
        self.source != SourceMode::Literal
    }

    /// Whether this request requires interactive browser actions (scrolling or browser reveal).
    /// Reveal clicks controls only under a browser render; `--render cronet` rescues statically.
    pub fn has_browser_actions(&self) -> bool {
        self.scroll_steps > 0
            || (self.extract.reveal.is_explicit() && self.render != RenderMode::Cronet)
    }

    /// Returns a conflict message if this fetch's render or browser options are incompatible
    /// with `--storage-state` or `--cookie-header`.
    pub fn authenticated_render_conflict(&self) -> Option<&'static str> {
        if self.render == RenderMode::Cef {
            return Some("CEF renderer cannot be used with --storage-state or --cookie-header");
        }
        let requires_cdp = self.has_browser_actions() || self.wait_for_selector.is_some();
        if requires_cdp && self.render != RenderMode::Cdp {
            return Some(
                "browser-only options (--reveal, --scroll, --wait-for-selector) require explicit --render cdp when using --storage-state or --cookie-header",
            );
        }
        None
    }
}

pub use crate::policy::ContentOutcome;
pub(crate) use crate::sha256_digest_hex;
pub use crate::sha256_hex;

fn mime_for_known_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "pdf" => Some("application/pdf"),
        "svg" => Some("image/svg+xml"),
        "json" => Some("application/json"),
        "ndjson" | "jsonl" => Some("application/x-ndjson"),
        "csv" => Some("text/csv"),
        "tsv" => Some("text/tab-separated-values"),
        "xml" => Some("application/xml"),
        "rss" => Some("application/rss+xml"),
        "atom" => Some("application/atom+xml"),
        "vtt" => Some("text/vtt"),
        "srt" => Some("application/x-subrip"),
        "html" | "htm" => Some("text/html; charset=utf-8"),
        "xhtml" => Some("application/xhtml+xml"),
        "md" | "markdown" => Some("text/markdown; charset=utf-8"),
        "txt" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

fn infer_known_offline_content_type(ext: Option<&str>, url_path: &str) -> Option<&'static str> {
    if let Some(mime) = ext.and_then(mime_for_known_extension) {
        return Some(mime);
    }
    let path_ext = url_path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|seg| seg.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase());
    path_ext.as_deref().and_then(mime_for_known_extension)
}

/// Infer an offline extraction MIME type from a lowercase file extension or URL path.
#[cfg(test)]
pub(crate) fn infer_offline_content_type(ext: Option<&str>, url_path: &str) -> &'static str {
    infer_known_offline_content_type(ext, url_path).unwrap_or("text/html; charset=utf-8")
}

/// Infer an offline extraction MIME type from extension, URL path, or untyped leading
/// payload signature before falling back to `text/html; charset=utf-8`.
pub fn infer_offline_content_type_for_bytes(
    ext: Option<&str>,
    url_path: &str,
    bytes: &[u8],
) -> &'static str {
    if let Some(mime) = infer_known_offline_content_type(ext, url_path) {
        return mime;
    }
    if extract::transcript::has_webvtt_header_bytes(bytes) {
        return "text/vtt";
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

fn offline_html_outcome(decoded: &str, parsed: &mut Option<ParsedHtml>) -> ContentOutcome {
    if matches!(
        crate::policy::classify_response_with_parsed(200, true, decoded, parsed),
        crate::policy::ResponseClassification::JavaScriptShell { .. }
    ) {
        ContentOutcome::IncompleteShell
    } else {
        ContentOutcome::Complete
    }
}

fn extract_offline_html_text_draft(
    decoded: &str,
    page_url: &url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> anyhow::Result<(extract::ExtractedDocumentDraft, ContentOutcome)> {
    let mut parsed = None;
    let content_outcome = offline_html_outcome(decoded, &mut parsed);
    let draft =
        extract::extract_document_parsed_draft(decoded, parsed, page_url, content_type, options)?;
    Ok((draft, content_outcome))
}

pub(super) fn extract_offline_html_draft(
    raw_bytes: &[u8],
    page_url: &url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> anyhow::Result<(extract::ExtractedDocumentDraft, ContentOutcome)> {
    let (decoded, lossy) = extract::decode_text_bytes_with_status(raw_bytes, content_type);
    let (mut draft, content_outcome) =
        extract_offline_html_text_draft(&decoded, page_url, content_type, options)?;
    draft
        .document
        .mark_incomplete_if(lossy, extract::CompletenessFlags::LOSSY_DECODE);
    Ok((draft, content_outcome))
}

/// Run the canonical §5.1 offline extraction pipeline (HTML/PDF/data/binary guard + projection).
pub async fn extract_offline_bytes(
    raw_bytes: &[u8],
    parsed_url: &url::Url,
    initial_content_type: String,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
    pdf_worker_executable: Option<&std::path::Path>,
) -> std::result::Result<OfflineExtractResult, OfflineExtractError> {
    let prepared =
        PreparedOfflineInput::prepare_unchecked(raw_bytes, parsed_url, initial_content_type);
    extract_prepared_offline_bytes(
        raw_bytes,
        parsed_url,
        &prepared,
        extract_opts,
        include_resource_manifest,
        pdf_worker_executable,
    )
    .await
}

/// Run the canonical §5.1 offline extraction pipeline on an already-decoded UTF-8 string
/// (such as inline MCP JSON `content`), skipping raw byte charset sniffing while computing
/// `acquired_sha256` over the exact UTF-8 input bytes.
pub async fn extract_offline_utf8(
    text: &str,
    parsed_url: &url::Url,
    initial_content_type: String,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
    pdf_worker_executable: Option<&std::path::Path>,
) -> std::result::Result<OfflineExtractResult, OfflineExtractError> {
    let prepared =
        PreparedOfflineInput::prepare_unchecked(text.as_bytes(), parsed_url, initial_content_type);
    extract_prepared_offline_inner(
        text.as_bytes(),
        Some(text),
        parsed_url,
        &prepared,
        extract_opts,
        include_resource_manifest,
        pdf_worker_executable,
    )
    .await
}

/// Pre-validated offline input metadata carrying resolved content-type, PDF classification,
/// and the single SHA-256 digest computed during input verification.
#[derive(Debug, Clone)]
pub struct PreparedOfflineInput {
    pub content_type: String,
    pub is_pdf: bool,
    pub acquired_sha256: String,
}

impl PreparedOfflineInput {
    fn prepare_unchecked(
        raw_bytes: &[u8],
        parsed_url: &url::Url,
        initial_content_type: String,
    ) -> Self {
        let (content_type, is_pdf) =
            classify_offline_extract(raw_bytes, parsed_url, initial_content_type);
        Self {
            content_type,
            is_pdf,
            acquired_sha256: sha256_hex(raw_bytes),
        }
    }

    /// Resolves effective content-type, detects verified PDFs, computes the input SHA-256 once,
    /// and validates `expected_sha256` against it.
    pub fn prepare(
        raw_bytes: &[u8],
        parsed_url: &url::Url,
        initial_content_type: String,
        expected_sha256: Option<&crate::surface::Sha256Digest>,
    ) -> Result<Self, FetchError> {
        let acquired_sha256 = verify_input_digest(raw_bytes, expected_sha256)?;
        let (content_type, is_pdf) =
            classify_offline_extract(raw_bytes, parsed_url, initial_content_type);
        Ok(Self {
            content_type,
            is_pdf,
            acquired_sha256,
        })
    }
}

/// Run the canonical §5.1 offline extraction pipeline synchronously using a pre-validated
/// [`PreparedOfflineInput`] so SHA-256 is never recomputed.
///
/// Returns `None` when the payload is a verified PDF that requires the supervised async worker.
pub fn try_extract_prepared_offline_bytes_sync(
    raw_bytes: &[u8],
    parsed_url: &url::Url,
    prepared: &PreparedOfflineInput,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
) -> Option<std::result::Result<OfflineExtractResult, OfflineExtractError>> {
    debug_assert!(
        extract_opts.validate_projection().is_ok(),
        "unvalidated projection"
    );
    if prepared.is_pdf {
        return None;
    }
    Some(extract_offline_non_pdf_inner(
        raw_bytes,
        None,
        parsed_url,
        prepared.content_type.clone(),
        prepared.acquired_sha256.clone(),
        extract_opts,
        include_resource_manifest,
    ))
}

/// Run the canonical §5.1 offline extraction pipeline synchronously on an already-decoded
/// UTF-8 string using a pre-validated [`PreparedOfflineInput`].
///
/// Returns `None` when the payload is a verified PDF that requires the supervised async worker.
pub fn try_extract_prepared_offline_utf8_sync(
    text: &str,
    parsed_url: &url::Url,
    prepared: &PreparedOfflineInput,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
) -> Option<std::result::Result<OfflineExtractResult, OfflineExtractError>> {
    debug_assert!(
        extract_opts.validate_projection().is_ok(),
        "unvalidated projection"
    );
    if prepared.is_pdf {
        return None;
    }
    Some(extract_offline_non_pdf_inner(
        text.as_bytes(),
        Some(text),
        parsed_url,
        prepared.content_type.clone(),
        prepared.acquired_sha256.clone(),
        extract_opts,
        include_resource_manifest,
    ))
}

/// Run the canonical §5.1 offline extraction pipeline using a pre-validated
/// [`PreparedOfflineInput`] (reusing its computed SHA-256 digest across async PDF extraction).
pub async fn extract_prepared_offline_bytes(
    raw_bytes: &[u8],
    parsed_url: &url::Url,
    prepared: &PreparedOfflineInput,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
    pdf_worker_executable: Option<&std::path::Path>,
) -> std::result::Result<OfflineExtractResult, OfflineExtractError> {
    extract_prepared_offline_inner(
        raw_bytes,
        None,
        parsed_url,
        prepared,
        extract_opts,
        include_resource_manifest,
        pdf_worker_executable,
    )
    .await
}

/// Run the canonical §5.1 offline extraction pipeline synchronously when the payload is not a PDF.
///
/// Returns `None` when the payload is a verified PDF that requires the supervised async worker.
pub fn try_extract_offline_bytes_sync(
    raw_bytes: &[u8],
    parsed_url: &url::Url,
    initial_content_type: String,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
) -> Option<std::result::Result<OfflineExtractResult, OfflineExtractError>> {
    let prepared =
        PreparedOfflineInput::prepare_unchecked(raw_bytes, parsed_url, initial_content_type);
    try_extract_prepared_offline_bytes_sync(
        raw_bytes,
        parsed_url,
        &prepared,
        extract_opts,
        include_resource_manifest,
    )
}

fn classify_offline_extract(
    raw_bytes: &[u8],
    parsed_url: &url::Url,
    initial_content_type: String,
) -> (String, bool) {
    let mut content_type = initial_content_type;
    let declared_html = matches!(
        extract::extract_mime(Some(&content_type)).as_deref(),
        Some("text/html" | "application/xhtml+xml")
    );
    let sniffed_html = extract::has_positive_html_prefix(raw_bytes, Some(&content_type));
    if sniffed_html && !declared_html {
        content_type = extract::html_content_type(Some(&content_type));
    }
    let is_pdf = !declared_html
        && !sniffed_html
        && extract::is_verified_pdf_payload(Some(&content_type), parsed_url.path(), raw_bytes);
    (content_type, is_pdf)
}

fn finalize_offline_extract(
    mut document: extract::ExtractedDocument,
    content_type: String,
    content_outcome: ContentOutcome,
    acquired_sha256: String,
) -> OfflineExtractResult {
    document.finalize_find_provenance(
        acquired_sha256.clone(),
        content_outcome == ContentOutcome::Complete,
    );
    document.finalize_focus_provenance(content_outcome == ContentOutcome::Complete);
    OfflineExtractResult {
        document,
        content_type,
        content_outcome,
        acquired_sha256,
    }
}

fn extract_offline_non_pdf_inner(
    raw_bytes: &[u8],
    utf8_text: Option<&str>,
    parsed_url: &url::Url,
    content_type: String,
    acquired_sha256: String,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
) -> std::result::Result<OfflineExtractResult, OfflineExtractError> {
    if let Some(detected_mime) =
        extract::detect_binary_for_path(Some(&content_type), raw_bytes, parsed_url.path(), true)
    {
        return Err(OfflineExtractError::UnsupportedContent(format!(
            "unsupported binary content ({}) in offline extract ({} bytes)",
            detected_mime.as_deref().unwrap_or("binary"),
            raw_bytes.len()
        )));
    }
    let utf8_decoded = utf8_text.map(|text| text.strip_prefix('\u{FEFF}').unwrap_or(text));
    let (draft, content_outcome) = if extract::is_html_content_type(Some(&content_type)) {
        match utf8_decoded {
            Some(decoded) => extract_offline_html_text_draft(
                decoded,
                parsed_url,
                Some(&content_type),
                extract_opts,
            ),
            None => {
                extract_offline_html_draft(raw_bytes, parsed_url, Some(&content_type), extract_opts)
            }
        }
        .map_err(OfflineExtractError::Extract)?
    } else if let Some(decoded) = utf8_decoded {
        (
            extract::extract_document_parsed_draft(
                decoded,
                None,
                parsed_url,
                Some(&content_type),
                extract_opts,
            )
            .map_err(OfflineExtractError::Extract)?,
            ContentOutcome::Complete,
        )
    } else {
        (
            extract::extract_document_bytes_draft(
                raw_bytes,
                parsed_url,
                Some(&content_type),
                extract_opts,
            )
            .map_err(OfflineExtractError::Extract)?,
            ContentOutcome::Complete,
        )
    };
    let document = draft.finalize(extract_opts, include_resource_manifest);
    Ok(finalize_offline_extract(
        document,
        content_type,
        content_outcome,
        acquired_sha256,
    ))
}

async fn extract_prepared_offline_inner(
    raw_bytes: &[u8],
    utf8_text: Option<&str>,
    parsed_url: &url::Url,
    prepared: &PreparedOfflineInput,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
    pdf_worker_executable: Option<&std::path::Path>,
) -> std::result::Result<OfflineExtractResult, OfflineExtractError> {
    debug_assert!(
        extract_opts.validate_projection().is_ok(),
        "unvalidated projection"
    );
    if prepared.is_pdf {
        let pdf_res =
            extract::pdf::extract_pdf_supervised(raw_bytes, extract_opts, pdf_worker_executable)
                .await
                .map_err(|worker_err| {
                    let reason = pdf_worker_error_reason(worker_err);
                    OfflineExtractError::UnsupportedContent(format!(
                "unsupported content ({reason}, application/pdf) in offline extract ({} bytes)",
                raw_bytes.len()
            ))
                })?;
        return Ok(finalize_offline_extract(
            pdf_res.document,
            prepared.content_type.clone(),
            pdf_res.content_outcome,
            prepared.acquired_sha256.clone(),
        ));
    }

    extract_offline_non_pdf_inner(
        raw_bytes,
        utf8_text,
        parsed_url,
        prepared.content_type.clone(),
        prepared.acquired_sha256.clone(),
        extract_opts,
        include_resource_manifest,
    )
}

/// Check a pinned local file or stdin buffer before projecting or storing it, returning
/// the computed lowercase SHA-256 hex digest.
pub fn verify_input_digest(
    bytes: &[u8],
    expected: Option<&crate::surface::Sha256Digest>,
) -> Result<String, FetchError> {
    acquired_digest(bytes, expected.map(|d| d.as_ref()))
}

fn acquired_digest(
    bytes: &[u8],
    expected: Option<&str>,
) -> std::result::Result<String, FetchError> {
    verify_acquired_digest(sha256_hex(bytes), expected)
}

pub(crate) fn verify_acquired_digest(
    actual: String,
    expected: Option<&str>,
) -> Result<String, FetchError> {
    if let Some(expected) = expected.filter(|expected| !actual.eq_ignore_ascii_case(expected)) {
        return Err(FetchError::DigestMismatch {
            expected: expected.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(actual)
}

/// Compact receipt attached to [`FetchOutput`] when `pleb fetch --save-evidence <col>`
/// commits the live public representation to a local evidence collection in the same request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedEvidenceReceipt {
    pub collection: String,
    pub snapshot_id: String,
    pub citation: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_date: Option<String>,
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
    /// Complete rendered feed part boundaries, for subsequent wire cuts.
    pub feed_ends: Option<Vec<crate::extract::FeedBoundary>>,
    #[serde(skip)]
    pub slice_origin: crate::extract::SliceOrigin,
    #[serde(skip)]
    pub pre_slice_sections: Option<crate::extract::PreSliceSections>,
    pub timing_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_outcome: Option<crate::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find_result: Option<crate::extract::FindResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<crate::extract::ResourceDescriptor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<crate::extract::SectionMatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_gates: Vec<crate::extract::UiGateDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<SavedEvidenceReceipt>,
    #[doc(hidden)]
    #[serde(skip)]
    pub history_projected_text_sha256: Option<String>,
    #[doc(hidden)]
    #[serde(skip)]
    pub history_headings: Vec<String>,
    #[doc(hidden)]
    #[serde(skip)]
    pub history_custody: crate::history::AcquisitionCustody,
}

impl FetchOutput {
    /// Whether a browser (CEF or CDP) produced the delivered document.
    pub fn is_browser_rendered(&self) -> bool {
        matches!(self.strategy.as_str(), "cef" | "cdp" | "cdp_attach")
    }

    #[allow(clippy::too_many_arguments)]
    fn from_document(
        url: &str,
        final_url: String,
        representation_url: Option<String>,
        status_code: u16,
        content_type: Option<String>,
        strategy: String,
        content_outcome: ContentOutcome,
        acquired_sha256: String,
        escalated: bool,
        cached: bool,
        start: Instant,
        mut document: extract::ExtractedDocument,
    ) -> Self {
        let complete = content_outcome == ContentOutcome::Complete;
        document.finalize_find_provenance(acquired_sha256.clone(), complete);
        document.finalize_focus_provenance(complete);
        Self {
            url: url.to_string(),
            final_url,
            representation_url,
            status_code,
            content_type,
            title: document.title,
            author: document.author,
            published_date: document.published_date,
            content_bytes: document.content.len(),
            content: document.content,
            strategy,
            content_outcome,
            acquired_sha256,
            escalated,
            cached,
            truncated: document.truncated,
            next_offset: document.next_offset,
            feed_ends: document.feed_ends,
            slice_origin: document.slice_origin,
            pre_slice_sections: document.pre_slice_sections,
            timing_ms: start.elapsed().as_millis() as u64,
            focus_outcome: document.focus_outcome,
            focus_section: document.focus_section,
            find_result: document.find_result,
            warning: document.warning,
            resources: document.resources,
            sections: document.section_matches,
            ui_gates: document.ui_gates,
            evidence: None,
            history_projected_text_sha256: document.projected_text_sha256,
            history_headings: document.pre_slice_headings,
            history_custody: crate::history::AcquisitionCustody::default(),
        }
    }
}

#[derive(Serialize)]
pub struct FetchMetadataOutput<'a> {
    url: &'a str,
    final_url: &'a str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    representation_url: Option<&'a str>,
    status_code: u16,
    content_type: Option<&'a str>,
    title: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    author: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    published_date: Option<&'a str>,
    strategy: &'a str,
    content_outcome: ContentOutcome,
    acquired_sha256: &'a str,
    escalated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cached: bool,
    truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
    timing_ms: u64,
    content_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warning: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus_outcome: Option<crate::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus_section: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    find_result: Option<&'a crate::extract::FindResult>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    resources: &'a [extract::ResourceDescriptor],
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    sections: &'a [crate::extract::SectionMatch],
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    ui_gates: &'a [extract::UiGateDescriptor],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<&'a SavedEvidenceReceipt>,
}

impl<'a> From<&'a FetchOutput> for FetchMetadataOutput<'a> {
    fn from(res: &'a FetchOutput) -> Self {
        Self {
            url: &res.url,
            final_url: &res.final_url,
            representation_url: res.representation_url.as_deref(),
            status_code: res.status_code,
            content_type: res.content_type.as_deref(),
            title: res.title.as_deref(),
            author: res.author.as_deref(),
            published_date: res.published_date.as_deref(),
            strategy: &res.strategy,
            content_outcome: res.content_outcome,
            acquired_sha256: &res.acquired_sha256,
            escalated: res.escalated,
            cached: res.cached,
            truncated: res.truncated,
            next_offset: res.next_offset,
            timing_ms: res.timing_ms,
            content_bytes: res.content_bytes,
            focus_outcome: res.focus_outcome,
            focus_section: res.focus_section.as_deref(),
            find_result: res.find_result.as_ref(),
            warning: res.warning.as_deref(),
            resources: &res.resources,
            sections: &res.sections,
            ui_gates: &res.ui_gates,
            evidence: res.evidence.as_ref(),
        }
    }
}

/// Shared acquisition result carrying both the extracted `FetchOutput` and
/// outgoing navigational links discovered from HTML before optional Markdown
/// mirror substitution (Milestone 11 §2.3).
#[derive(Debug, Clone)]
pub struct FetchedNavigationDocument {
    pub output: FetchOutput,
    pub discovered_links_with_titles: NavigationLinks,
    pub(crate) raw_bytes: usize,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct FetchAttemptTrace {
    pub(crate) strategy: Option<String>,
    pub(crate) escalated: bool,
}

impl FetchAttemptTrace {
    pub(crate) fn set_strategy(&mut self, strategy: impl Into<String>) {
        self.strategy = Some(strategy.into());
    }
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
    debug_assert!(
        options.extract.validate_projection().is_ok(),
        "unvalidated projection"
    );
    let start = Instant::now();

    let result = fetch_navigated_with_links(ctx, url, options, start, collect_links, None).await;
    if ctx.is_authenticated() {
        result.map_err(sanitize_authenticated_error)
    } else {
        result
    }
}

#[derive(Debug, Clone)]
pub struct FetchRawResult {
    /// Present only for a checked download.
    pub acquired_sha256: Option<String>,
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

#[derive(Debug)]
pub(super) struct PendingPdfCacheCommit {
    pub(super) cache_gen: u64,
    pub(super) key_hex: String,
    pub(super) request_url: String,
    pub(super) stale_revision: Option<u64>,
    pub(super) evidence: crate::transport::HttpCacheEvidence,
}

struct AcquiredPage {
    pub(super) cache_evidence: Option<crate::transport::HttpCacheEvidence>,
    pub(super) body: Vec<u8>,
    pub(super) body_is_utf8: bool,
    pub(super) acquired_sha256: Option<String>,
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
    pub(super) capture_meta: crate::transport::BrowserCaptureMetadata,
    pub(super) pending_pdf_cache: Option<PendingPdfCacheCommit>,
    mirror_metadata: Option<crate::policy::page_cache::MirrorMetadata>,
    pub(super) navigational_links: NavigationLinks,
    pub(super) acquisition_source: crate::history::AcquisitionSource,
}

struct AcquiredPageDetails {
    body_is_utf8: bool,
    extract_base_url: Option<url::Url>,
    final_url: url::Url,
    content_outcome: ContentOutcome,
    escalated: bool,
    warning: Option<String>,
    parsed: Option<ParsedHtml>,
    capture_meta: crate::transport::BrowserCaptureMetadata,
}

fn decode_acquired_body<'a>(
    raw_bytes: &'a [u8],
    content_type: Option<&str>,
    body_is_utf8: bool,
) -> (std::borrow::Cow<'a, str>, bool) {
    if body_is_utf8 {
        match std::str::from_utf8(raw_bytes) {
            Ok(text) => (
                std::borrow::Cow::Borrowed(text.strip_prefix('\u{FEFF}').unwrap_or(text)),
                false,
            ),
            Err(_) => (String::from_utf8_lossy(raw_bytes), true),
        }
    } else {
        crate::extract::decode_text_bytes_with_status(raw_bytes, content_type)
    }
}

impl AcquiredPage {
    fn into_handoff(
        self,
        requested_url: &str,
        expected_sha256: Option<&str>,
    ) -> Result<(AcquiredRepresentation, AcquiredPageDetails), FetchError> {
        let acquired_sha256 = match self.acquired_sha256 {
            Some(digest) => verify_acquired_digest(digest, expected_sha256)?,
            None => acquired_digest(&self.body, expected_sha256)?,
        };
        let final_url =
            url::Url::parse(&self.final_url).or_else(|_| parse_http_url(requested_url))?;
        let representation_url = self
            .extract_base_url
            .as_ref()
            .map(ToString::to_string)
            .filter(|url| url != &self.final_url);
        let recipe = representation::network_recipe(
            &self.body,
            &final_url,
            representation_url.as_deref(),
            &self.strategy,
            self.content_type.as_deref(),
        );
        Ok((
            AcquiredRepresentation {
                recipe,
                acquired_sha256,
                raw_bytes: self.body,
                requested_url: requested_url.to_owned(),
                final_url: self.final_url,
                representation_url,
                status_code: self.status_code,
                content_type: self.content_type,
                strategy: self.strategy,
                content_outcome: self.content_outcome,
                cache_evidence: self.cache_evidence.unwrap_or_default(),
                navigational_links: self.navigational_links,
                pending_pdf_cache: self.pending_pdf_cache,
                cached: self.cached,
                acquisition_source: self.acquisition_source,
            },
            AcquiredPageDetails {
                body_is_utf8: self.body_is_utf8,
                extract_base_url: self.extract_base_url,
                final_url,
                content_outcome: self.content_outcome,
                escalated: self.escalated,
                warning: self.warning,
                parsed: self.parsed,
                capture_meta: self.capture_meta,
            },
        ))
    }
}

impl AcquiredRepresentation {
    fn into_output(
        self,
        outcome: ContentOutcome,
        escalated: bool,
        start: Instant,
        document: extract::ExtractedDocument,
    ) -> FetchOutput {
        let is_passive_cdp = self.strategy == "cdp_attach";
        let is_navigated_cdp = self.strategy == "cdp";
        let custody = crate::history::AcquisitionCustody {
            verified_public_egress: self.cache_evidence.verified_public_egress,
            acquisition_source: self.acquisition_source,
            transport_used_cookies: self.cache_evidence.transport_used_cookies,
            is_passive_cdp,
            is_navigated_cdp,
            redirect_urls: self.cache_evidence.redirect_urls,
        };
        let mut out = FetchOutput::from_document(
            &self.requested_url,
            self.final_url,
            self.representation_url,
            self.status_code,
            self.content_type,
            self.strategy,
            outcome,
            self.acquired_sha256,
            escalated,
            self.cached,
            start,
            document,
        );
        out.history_custody = custody;
        out
    }
}

/// Returns true when `extract` matches the canonical unsliced PDF projection produced during
/// evidence capture so the caller can reuse `canonical_projected` without respawning the PDF worker.
fn matches_canonical_pdf_projection(recipe: &ProjectionRecipe, extract: &ExtractOptions) -> bool {
    if !matches!(recipe, ProjectionRecipe::Pdf) {
        return false;
    }
    let canonical = crate::extract::CanonicalExtractOptions::canonical().to_extract_options();
    extract.format == canonical.format
        && extract.scope == canonical.scope
        && !extract.reveal.is_explicit()
        && extract.include_images == canonical.include_images
        && extract.include_links == canonical.include_links
        && !extract.has_projection_or_slice()
        && extract.max_entries.is_none()
        && extract.resource_kinds.is_empty()
}

/// Projects an already-acquired public representation into a [`FetchOutput`] using the caller's
/// extraction options without issuing a second network request. When `canonical_projected` is
/// supplied and matches an unsliced canonical PDF request, moves it straight into the output
/// instead of spawning the supervised PDF worker a second time.
pub async fn project_acquired_to_fetch_output(
    ctx: &RuntimeContext,
    acquired: AcquiredRepresentation,
    canonical_projected: Option<ProjectedRepresentation>,
    extract: &ExtractOptions,
    start: Instant,
) -> Result<FetchOutput, FetchError> {
    let projected = match canonical_projected {
        Some(projected) if matches_canonical_pdf_projection(&acquired.recipe, extract) => projected,
        _ => {
            representation::project_representation_with_options(
                ctx.config.pdf_worker_executable.as_deref(),
                &acquired.raw_bytes,
                &acquired.recipe,
                acquired.content_type.as_deref(),
                extract,
            )
            .await?
        }
    };
    let outcome = if extract.has_projection_or_slice() {
        acquired.content_outcome
    } else {
        projected.content_outcome
    };
    Ok(acquired.into_output(outcome, false, start, projected.document))
}

/// Target for a normal URL navigation or a passive loopback CDP attach.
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

/// Recovery hint for an HTTP 404, shared by the CLI and MCP error payloads.
pub const NOT_FOUND_HINT: &str =
    "Check the URL or use pleb map on the site root to find available pages.";

/// Recovery hint when an authenticated session hits a login wall.
pub const AUTH_LOGIN_WALL_HINT: &str =
    "Session cookies expired or rejected; refresh --storage-state or --cookie-header.";

/// Recovery hint for CLI unsupported binary/non-text responses that can be staged or downloaded.
pub const CLI_UNSUPPORTED_CONTENT_HINT: &str =
    "Use --stage to save this asset or --raw -o <path> to download the response.";

/// Recovery hint when a CLI `--wait-for-selector` CSS selector is rejected.
pub const CLI_INVALID_SELECTOR_HINT: &str = "Check the CSS selector passed to --wait-for-selector.";

/// Recovery hint when an MCP `wait_for_selector` CSS selector is rejected.
pub const MCP_INVALID_SELECTOR_HINT: &str = "Check the CSS selector passed to wait_for_selector.";

/// Recovery hint when a redirect is blocked by host/origin/SSRF policy.
pub const REDIRECT_BLOCKED_HINT: &str =
    "Redirect target is blocked by host or origin policy; use a direct allowed URL.";

/// Recovery hint when a request was canceled before completion.
pub const CANCELED_HINT: &str = "Request was canceled before completion.";

/// Recovery hint when public capture rejects a response (private, cookies, or no-store).
pub const PUBLIC_CAPTURE_DISALLOWED_HINT: &str =
    "Response is ineligible for public capture (private, cookies, or no-store); use a public cacheable source or authorized local import.";

/// Recovery hint when daemon/renderer IPC protocol versions disagree.
pub const PROTOCOL_MISMATCH_HINT: &str =
    "Restart the pleb daemon or reinstall matching renderer binaries and retry.";

/// Specific recovery hint for one fetch error when its `kind` alone would mislead or omit
/// surface-appropriate next steps. Returns `None` when [`recovery_hint`] for `err.kind()`
/// is already accurate.
pub fn fetch_error_hint_for(
    err: &FetchError,
    authenticated: bool,
    surface: crate::surface::Surface,
) -> Option<&'static str> {
    if authenticated && err.block_reason() == Some(BlockReason::LoginWall) {
        return Some(AUTH_LOGIN_WALL_HINT);
    }
    match err {
        FetchError::HttpError { status: 404, .. } => Some(NOT_FOUND_HINT),
        FetchError::UnsupportedContentType { reason, .. }
            if surface.is_command_line() && !reason.is_download_rejection() =>
        {
            Some(CLI_UNSUPPORTED_CONTENT_HINT)
        }
        FetchError::Transport(inner) => match transport_error_kind(inner) {
            Some(TransportErrorKind::InvalidSelector) => Some(if surface.is_command_line() {
                CLI_INVALID_SELECTOR_HINT
            } else {
                MCP_INVALID_SELECTOR_HINT
            }),
            Some(TransportErrorKind::RedirectBlocked) => Some(REDIRECT_BLOCKED_HINT),
            Some(TransportErrorKind::Canceled) => Some(CANCELED_HINT),
            Some(TransportErrorKind::PublicCaptureDisallowed) => {
                Some(PUBLIC_CAPTURE_DISALLOWED_HINT)
            }
            Some(TransportErrorKind::ProtocolMismatch) => Some(PROTOCOL_MISMATCH_HINT),
            Some(TransportErrorKind::ResponseTooLarge) => Some(recovery_hint("response_too_large")),
            Some(TransportErrorKind::ChallengeBlocked) => Some(recovery_hint("challenge")),
            _ => None,
        },
        _ => None,
    }
}

/// Specific recovery hint for one unauthenticated MCP fetch error when its kind alone would mislead.
pub fn fetch_error_hint(err: &FetchError) -> Option<&'static str> {
    fetch_error_hint_for(err, false, crate::surface::Surface::McpFetch)
}

/// Final recovery advice string for a [`FetchError`] on `surface`.
pub fn fetch_error_advice(
    err: &FetchError,
    authenticated: bool,
    surface: crate::surface::Surface,
) -> &'static str {
    fetch_error_hint_for(err, authenticated, surface).unwrap_or_else(|| recovery_hint(err.kind()))
}

pub fn recovery_hint(kind: &str) -> &'static str {
    match kind {
        "challenge" | "blocked" => {
            "Do not retry through pleb. Use an authorized alternative source."
        }
        "unsupported_content_type" | "extract_error" => {
            "Check the input MIME type and supply supported text."
        }
        "not_found" | "invalid_citation" => {
            "List the collection and check the snapshot or citation."
        }
        "timeout" | "network" | "transport" => "Check connectivity and retry later.",
        "robots_disallowed" => "Choose a source that permits access.",
        "digest_mismatch" => {
            "The document changed since pinning; inspect a fresh outline and retry with the new acquired_sha256."
        }
        "response_too_large" => {
            "Response exceeded the byte limit; raise the response size limit or fetch a smaller resource."
        }
        "cef_unavailable" => {
            "CEF renderer is unavailable; verify installation with pleb status or retry without browser rendering."
        }
        "cdp_unavailable" => {
            "CDP renderer is unavailable; check the configured CDP endpoint with pleb status or retry without CDP."
        }
        _ => "Check the tool arguments and access permissions.",
    }
}

fn sensitive_url(url: &url::Url) -> bool {
    !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || crate::policy::page_cache::credential_query(url)
        || url.query_pairs().any(|(key, _)| {
            key.eq_ignore_ascii_case("sig") || key.eq_ignore_ascii_case("signature")
        })
}

pub(crate) fn failure_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(url) if sensitive_url(&url) => sanitize_capture_origin(raw),
        Err(_) if raw.contains(['?', '#', '@']) => "redacted-origin".into(),
        _ => raw.into(),
    }
}

fn robots_diagnostic(raw: &str) -> String {
    diagnostic_path(&failure_url(raw))
}

pub fn diagnostic_path(raw: &str) -> String {
    let origin = sanitize_capture_origin(raw);
    match url::Url::parse(raw) {
        Ok(url) if origin != "redacted-origin" && raw != origin => {
            format!("{origin}{}", url.path())
        }
        _ => origin,
    }
}

/// Returns only the normalized `scheme://host[:port]` origin for allowlisted
/// authenticated diagnostics (stripping paths, queries, fragments, userinfo).
pub use crate::auth::sanitize_diagnostic_origin;

enum SanitizeScope {
    Authenticated,
    PublicCapture,
}

fn sanitize_fetch_error(err: FetchError, scope: SanitizeScope) -> FetchError {
    let sanitize_origin = |raw: &str| match scope {
        SanitizeScope::Authenticated => sanitize_diagnostic_origin(raw),
        SanitizeScope::PublicCapture => sanitize_capture_origin(raw),
    };
    match err {
        FetchError::InvalidInput(_) | FetchError::DigestMismatch { .. } => err,
        FetchError::InvalidUrl(_) => FetchError::InvalidUrl(match scope {
            SanitizeScope::Authenticated => "invalid authenticated target URL".to_string(),
            SanitizeScope::PublicCapture => "invalid public capture URL".to_string(),
        }),
        FetchError::RobotsDisallowed { host, url } => FetchError::RobotsDisallowed {
            host,
            url: match scope {
                SanitizeScope::Authenticated => sanitize_diagnostic_origin(&url),
                SanitizeScope::PublicCapture => robots_diagnostic(&url),
            },
        },
        FetchError::Blocked {
            url,
            status,
            reason,
            ..
        } => FetchError::Blocked {
            url: sanitize_origin(&url),
            status,
            reason,
            detail: match scope {
                SanitizeScope::Authenticated => format!("authenticated request blocked ({reason})"),
                SanitizeScope::PublicCapture => format!("public capture blocked ({reason})"),
            },
        },
        FetchError::Challenge {
            url,
            status,
            block_reason,
            reason,
        } => FetchError::Challenge {
            url: sanitize_origin(&url),
            status,
            block_reason,
            reason,
        },
        FetchError::HttpError { url, status } => FetchError::HttpError {
            url: sanitize_origin(&url),
            status,
        },
        FetchError::UnsupportedContentType {
            url,
            byte_count,
            reason,
            ..
        } => FetchError::UnsupportedContentType {
            url: sanitize_origin(&url),
            content_type: None,
            byte_count,
            reason,
        },
        FetchError::CefUnavailable(_) => FetchError::CefUnavailable(match scope {
            SanitizeScope::Authenticated => {
                "CEF renderer is disabled in authenticated mode".to_string()
            }
            SanitizeScope::PublicCapture => {
                "CEF renderer is disabled in public capture".to_string()
            }
        }),
        FetchError::CdpUnavailable(_) => FetchError::CdpUnavailable(match scope {
            SanitizeScope::Authenticated => {
                "authenticated CDP session failed or is unsupported".to_string()
            }
            SanitizeScope::PublicCapture => {
                "CDP renderer is disabled in public capture".to_string()
            }
        }),
        FetchError::Timeout { url, .. } => FetchError::Timeout {
            url: sanitize_origin(&url),
            detail: match scope {
                SanitizeScope::Authenticated => "authenticated request timed out".to_string(),
                SanitizeScope::PublicCapture => "public capture request timed out".to_string(),
            },
        },
        FetchError::ResponseTooLarge { url, limit_bytes } => FetchError::ResponseTooLarge {
            url: sanitize_origin(&url),
            limit_bytes,
        },
        FetchError::Transport(e) => match transport_error_kind(&e) {
            Some(kind) => {
                let label = kind.as_str();
                let msg = match scope {
                    SanitizeScope::Authenticated => {
                        format!("authenticated transport error ({label})")
                    }
                    SanitizeScope::PublicCapture => {
                        format!("public capture transport error ({label})")
                    }
                };
                FetchError::Transport(anyhow::Error::new(crate::transport::TransportError::new(
                    kind, msg,
                )))
            }
            None => FetchError::Transport(anyhow::anyhow!(match scope {
                SanitizeScope::Authenticated => "authenticated transport error (transport)",
                SanitizeScope::PublicCapture => "public capture transport error",
            })),
        },
    }
}

/// Enforces the Milestone 9 §4.3 diagnostic allowlist on `FetchError` values
/// produced inside `AuthenticatedRuntime` (operation, normalized origin, HTTP
/// status, typed reason / kind, and numeric backend code only).
pub fn sanitize_authenticated_error(err: FetchError) -> FetchError {
    sanitize_fetch_error(err, SanitizeScope::Authenticated)
}

fn sanitize_capture_origin(raw: &str) -> String {
    let Ok(parsed) = url::Url::parse(raw) else {
        return "redacted-origin".to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return "redacted-origin".to_string();
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        "redacted-origin".to_string()
    } else {
        origin
    }
}

/// Redacts public evidence capture errors so redirected signed URLs, credentials,
/// and raw response headers (such as `WWW-Authenticate`) never leak into CLI or
/// MCP diagnostics while preserving origin, HTTP status, typed reason, and exit code.
pub(crate) fn sanitize_public_capture_error(err: FetchError) -> FetchError {
    sanitize_fetch_error(err, SanitizeScope::PublicCapture)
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

pub async fn fetch_target(
    ctx: &RuntimeContext,
    target: FetchTarget,
    options: &FetchOptions,
) -> std::result::Result<FetchOutput, FetchError> {
    debug_assert!(
        options.extract.validate_projection().is_ok(),
        "unvalidated projection"
    );
    let start = Instant::now();
    let hist_ticket = if options.suppress_history {
        crate::history::HistoryTicket::DISABLED
    } else {
        ctx.capture_history_ticket_async().await
    };

    let surgical = crate::stats::SurgicalFlags {
        focus: options.extract.focus.is_some(),
        sections: !options.extract.sections.is_empty(),
        find: options.extract.find.is_some(),
        outline: options.extract.outline,
        offset: options.extract.offset > 0,
    };

    let mut trace = FetchAttemptTrace::default();
    let result = match target {
        FetchTarget::Navigate(ref url) => {
            fetch_navigated_with_links(ctx, url, options, start, false, Some(&mut trace)).await
        }
        FetchTarget::AttachCdp {
            ref expected_origin,
        } => {
            trace.set_strategy("cdp_attach");
            if ctx.is_authenticated() {
                return Err(FetchError::CdpUnavailable(
                    "--no-navigate cannot be combined with --storage-state or --cookie-header"
                        .to_string(),
                ));
            }
            fetch_attached_cdp(ctx, expected_origin.as_deref(), options, start).await
        }
    };
    let is_passive_attach = matches!(target, FetchTarget::AttachCdp { .. });
    match &result {
        Ok(nav) => {
            let out = &nav.output;
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::Fetch {
                    surface: ctx.config.caller_surface,
                    ok: true,
                    raw: false,
                    staged: false,
                    strategy: Some(out.strategy.clone()),
                    cached: out.cached,
                    escalated: out.escalated,
                    outcome: Some(crate::stats::content_outcome_kind(out.content_outcome)),
                    error_kind: None,
                    raw_bytes: nav.raw_bytes as u64,
                    output_bytes: out.content_bytes as u64,
                    timing_ms: out.timing_ms,
                    surgical,
                },
            )
            .await;
            if !options.suppress_history && !is_passive_attach && hist_ticket.is_enabled() {
                let obs = build_fetch_history_observation(out, nav.raw_bytes as u64, options);
                ctx.record_history_with_ticket_async(hist_ticket, move |rec| {
                    rec.record_fetch(&obs)
                })
                .await;
            }
        }
        Err(err) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            let requested_url = match &target {
                FetchTarget::Navigate(url) => Some(url.as_str()),
                FetchTarget::AttachCdp { expected_origin } => expected_origin.as_deref(),
            };
            let error_kind = crate::stats::fetch_error_kind(err).to_string();
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::Fetch {
                    surface: ctx.config.caller_surface,
                    ok: false,
                    raw: false,
                    staged: false,
                    strategy: trace.strategy.clone(),
                    cached: false,
                    escalated: trace.escalated,
                    outcome: None,
                    error_kind: Some(error_kind.clone()),
                    raw_bytes: 0,
                    output_bytes: 0,
                    timing_ms,
                    surgical,
                },
            )
            .await;
            record_fetch_failure_async(
                ctx,
                err,
                requested_url,
                trace.strategy.as_deref(),
                trace.escalated,
                timing_ms,
            )
            .await;
            if !options.suppress_history && !is_passive_attach && hist_ticket.is_enabled() {
                if let Some(req_url) = requested_url {
                    let obs = build_failed_fetch_history_observation(
                        req_url,
                        trace.strategy.clone(),
                        trace.escalated,
                        false,
                        false,
                        crate::stats::fetch_error_status(err),
                        error_kind,
                        timing_ms,
                        options,
                    );
                    ctx.record_history_with_ticket_async(hist_ticket, move |rec| {
                        rec.record_fetch(&obs)
                    })
                    .await;
                }
            }
        }
    }
    let result = result.map(|nav| nav.output);
    if ctx.is_authenticated() {
        result.map_err(sanitize_authenticated_error)
    } else {
        result
    }
}

fn surgical_from_options(options: &FetchOptions) -> crate::history::SurgicalReceipt {
    crate::history::SurgicalReceipt {
        focus: options.extract.focus.clone(),
        find: options
            .extract
            .find
            .as_ref()
            .map(|f| f.iter().map(str::to_string).collect())
            .unwrap_or_default(),
        sections: options.extract.sections.clone(),
        outline: options.extract.outline,
        offset: (options.extract.offset > 0).then_some(options.extract.offset),
    }
}

fn source_mode_str(mode: SourceMode) -> &'static str {
    match mode {
        SourceMode::Auto => "auto",
        SourceMode::Literal => "literal",
        SourceMode::Negotiate => "negotiate",
    }
}

fn find_caution_str(caution: crate::extract::FindCaution) -> &'static str {
    match caution {
        crate::extract::FindCaution::PatternSyntax => "pattern_syntax",
        crate::extract::FindCaution::OutsideScope => "outside_scope",
    }
}

fn build_fetch_history_observation(
    out: &FetchOutput,
    raw_bytes: u64,
    options: &FetchOptions,
) -> crate::history::FetchObservation {
    let (find_summary, find_checked_scope, find_complete) = match out.find_result.as_ref() {
        Some(fr) => {
            let terms = fr
                .terms
                .iter()
                .map(|t| crate::history::FindQuerySummary {
                    query: t.query.clone(),
                    total_matches: t.total_matches,
                    certified_absent: t.certified_absent,
                    caution: t.caution.map(|c| find_caution_str(c).to_string()),
                })
                .collect();
            (terms, Some(fr.checked_scope.clone()), Some(fr.complete))
        }
        None => (Vec::new(), None, None),
    };
    crate::history::FetchObservation {
        request_url: out.url.clone(),
        final_url: Some(out.final_url.clone()),
        representation_url: out.representation_url.clone(),
        ok: true,
        delivery: crate::history::DeliveryStatus::Returned,
        status_code: Some(out.status_code),
        content_type: out.content_type.clone(),
        strategy: Some(out.strategy.clone()),
        escalated: out.escalated,
        cached: out.cached,
        raw: false,
        staged: false,
        content_outcome: Some(out.content_outcome.as_str().to_string()),
        focus_outcome: out
            .focus_outcome
            .map(|f| format!("{f:?}").to_ascii_lowercase()),
        focus_section: out.focus_section.clone(),
        title: out.title.clone(),
        author: out.author.clone(),
        published_date: out.published_date.clone(),
        acquired_sha256: Some(out.acquired_sha256.clone()),
        projected_text_sha256: out.history_projected_text_sha256.clone(),
        extractor_version: Some(crate::extract::current_extractor_version()),
        source_mode: Some(source_mode_str(options.source).to_string()),
        raw_bytes,
        output_bytes: out.content_bytes as u64,
        truncated: out.truncated,
        timing_ms: out.timing_ms,
        surgical: surgical_from_options(options),
        headings: out.history_headings.clone(),
        headings_partial: false,
        find_summary,
        find_checked_scope,
        find_complete,
        error_kind: None,
        evidence: out
            .evidence
            .as_ref()
            .map(|e| crate::history::EvidenceLinkReceipt {
                collection: e.collection.clone(),
                snapshot_id: e.snapshot_id.clone(),
                citation: e.citation.clone(),
            }),
        custody: out.history_custody.clone(),
        parent_id: options.history_parent_id.clone(),
        group_id: options.history_group_id.clone(),
        batch_index: options.history_batch_index,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_failed_fetch_history_observation(
    request_url: &str,
    strategy: Option<String>,
    escalated: bool,
    raw: bool,
    staged: bool,
    status_code: Option<u16>,
    error_kind: String,
    timing_ms: u64,
    options: &FetchOptions,
) -> crate::history::FetchObservation {
    let is_navigated_cdp = strategy.as_deref() == Some("cdp");
    crate::history::FetchObservation {
        request_url: request_url.to_string(),
        ok: false,
        delivery: crate::history::DeliveryStatus::Failed,
        status_code,
        strategy,
        escalated,
        raw,
        staged,
        timing_ms,
        surgical: surgical_from_options(options),
        error_kind: Some(error_kind),
        custody: crate::history::AcquisitionCustody {
            verified_public_egress: options.public_only,
            is_navigated_cdp,
            ..Default::default()
        },
        parent_id: options.history_parent_id.clone(),
        group_id: options.history_group_id.clone(),
        batch_index: options.history_batch_index,
        ..Default::default()
    }
}

/// Parameters for recording a finalized `pleb fetch --save-evidence` receipt.
pub struct SaveEvidenceHistoryInput<'a> {
    pub out: Option<&'a FetchOutput>,
    pub raw_bytes: u64,
    pub request_url: &'a str,
    pub final_url: Option<&'a str>,
    pub acquired_sha256: Option<&'a str>,
    pub evidence: crate::history::EvidenceLinkReceipt,
    pub error_kind: Option<String>,
    pub timing_ms: u64,
    pub options: &'a FetchOptions,
    pub history_ticket: crate::history::HistoryTicket,
}

/// Records a finalized `pleb fetch --save-evidence` acquisition (including the committed
/// `SavedEvidenceReceipt` even if subsequent caller projection fails).
pub async fn record_save_evidence_fetch_history(
    ctx: &RuntimeContext,
    input: SaveEvidenceHistoryInput<'_>,
) {
    if !input.history_ticket.is_enabled() {
        return;
    }
    let obs = if let Some(projected) = input.out {
        let mut obs = build_fetch_history_observation(projected, input.raw_bytes, input.options);
        obs.evidence = Some(input.evidence);
        obs
    } else {
        crate::history::FetchObservation {
            request_url: input.request_url.to_string(),
            final_url: input.final_url.map(str::to_string),
            ok: false,
            delivery: crate::history::DeliveryStatus::Failed,
            acquired_sha256: input.acquired_sha256.map(str::to_string),
            raw_bytes: input.raw_bytes,
            timing_ms: input.timing_ms,
            surgical: surgical_from_options(input.options),
            error_kind: input.error_kind,
            evidence: Some(input.evidence),
            custody: crate::history::AcquisitionCustody {
                verified_public_egress: true,
                ..Default::default()
            },
            ..Default::default()
        }
    };
    ctx.record_history_with_ticket_async(input.history_ticket, move |rec| rec.record_fetch(&obs))
        .await;
}

async fn fetch_attached_cdp(
    ctx: &RuntimeContext,
    expected_origin: Option<&str>,
    options: &FetchOptions,
    start: Instant,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    if options.scroll_steps > 0 {
        return Err(FetchError::CdpUnavailable(
            "--no-navigate is passive and cannot be combined with --scroll".to_string(),
        ));
    }
    if options.render != RenderMode::Cdp {
        return Err(FetchError::CdpUnavailable(
            "--no-navigate requires --render cdp".to_string(),
        ));
    }
    if ctx.config.proxy.is_active() {
        return Err(FetchError::cdp_proxy_bypass());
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
    extract_and_finalize_page_with_links(ctx, &requested_url, page, options, None, start, false)
        .await
}

fn static_reveal_can_escalate(error: &FetchError) -> bool {
    matches!(error, FetchError::Blocked { reason, .. } if reason.allows_browser_fallback())
}

async fn fetch_navigated_with_links(
    ctx: &RuntimeContext,
    url: &str,
    options: &FetchOptions,
    start: Instant,
    collect_links: bool,
    mut trace: Option<&mut FetchAttemptTrace>,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let has_browser_actions = options.has_browser_actions();
    if options.scroll_steps > MAX_SCROLL_STEPS {
        return Err(FetchError::Transport(anyhow::anyhow!(
            "--scroll exceeds maximum {} steps",
            MAX_SCROLL_STEPS
        )));
    }
    if ctx.is_authenticated() {
        if let Some(conflict) = options.authenticated_render_conflict() {
            return Err(if options.render == RenderMode::Cef {
                FetchError::CefUnavailable(conflict.to_string())
            } else {
                FetchError::CdpUnavailable(conflict.to_string())
            });
        }
    }

    let static_first = options.render == RenderMode::Auto
        && has_browser_actions
        && options.scroll_steps == 0
        && options.wait_for_selector.is_none()
        && !ctx.is_authenticated();
    let effective_render = if ctx.is_authenticated() {
        match options.render {
            RenderMode::Auto => RenderMode::Cronet,
            other => other,
        }
    } else if static_first {
        RenderMode::Cronet
    } else if has_browser_actions {
        match options.render {
            RenderMode::Cronet => {
                if let Some(t) = trace.as_deref_mut() {
                    t.set_strategy("cef");
                }
                return Err(FetchError::CefUnavailable(
                    "--scroll requires a browser renderer (--render cef, cdp, or auto)".to_string(),
                ));
            }
            RenderMode::Auto => {
                let cef_available = ctx.cef_usable();
                let cdp_available = ctx.cdp_renderer().is_some();
                if (ctx.config.prefer_cdp && cdp_available) || (!cef_available && cdp_available) {
                    RenderMode::Cdp
                } else if cef_available {
                    RenderMode::Cef
                } else {
                    if let Some(t) = trace.as_deref_mut() {
                        t.set_strategy("cef");
                    }
                    if ctx.cef.is_available() {
                        if let Err(reason) = ctx.config.proxy.cef_proxy_arg() {
                            return Err(FetchError::CefUnavailable(reason));
                        }
                    }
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
        options.applies_rewrites() && !ctx.is_authenticated(),
        options.respect_robots,
        options.public_only,
    )
    .await?;
    let authorized_origin = validate_authenticated_origin(ctx, &effective)?;

    let browser_reveal = if matches!(effective_render, RenderMode::Cef | RenderMode::Cdp) {
        options.extract.reveal.browser()
    } else {
        crate::extract::RevealPolicy::None
    };
    let effective_source_mode = if static_first
        || options.source == SourceMode::Literal
        || options.extract.format == OutputFormat::Html
        || matches!(effective_render, RenderMode::Cef | RenderMode::Cdp)
    {
        SourceMode::Literal
    } else {
        options.source
    };

    if effective_source_mode != SourceMode::Literal {
        if let Some(candidate) = resolve_raw_source_candidate(&effective) {
            let mut discovered_links_with_titles = Vec::new();
            if let Some((output, raw_bytes)) = try_fetch_raw_source(
                ctx,
                RawSourceRequest {
                    override_client: None,
                    original_url: url,
                    effective_url: &effective,
                    candidate: &candidate,
                    options,
                    authorized_origin: authorized_origin.as_ref(),
                    mode: acquire::AcquisitionMode::Standard,
                },
                start,
                collect_links.then_some(&mut discovered_links_with_titles),
            )
            .await?
            {
                return Ok(FetchedNavigationDocument {
                    output,
                    discovered_links_with_titles,
                    raw_bytes,
                });
            }
        }
    }

    if effective_source_mode == SourceMode::Auto && !ctx.is_authenticated() {
        if let Some(candidate) = resolve_feed_rewrite(&effective) {
            if let Some(page) = try_fetch_feed_rewrite(ctx, &effective, &candidate, options).await?
            {
                return extract_and_finalize_page_with_links(
                    ctx,
                    url,
                    page,
                    options,
                    authorized_origin.as_ref(),
                    start,
                    collect_links,
                )
                .await;
            }
        }
    }

    let build_request = |render, reveal| AcquireRequest {
        override_client: None,
        parsed: &effective,
        render_mode: render,
        source_mode: effective_source_mode,
        wait_for_selector: options.wait_for_selector.as_deref(),
        respect_robots: options.respect_robots,
        reveal,
        scroll_steps: options.scroll_steps,
        no_cache: options.no_cache
            || url::Url::parse(url).is_ok_and(|u| crate::policy::page_cache::credential_query(&u)),
        public_only: options.public_only,
        authorized_origin: authorized_origin.as_ref(),
        collect_links,
        expected_sha256: options.expected_sha256.as_deref(),
        mode: if !options.search_site.is_empty() {
            acquire::AcquisitionMode::ScopedSearch(&options.search_site)
        } else if static_first && render == RenderMode::Cronet {
            acquire::AcquisitionMode::StaticReveal
        } else {
            acquire::AcquisitionMode::Standard
        },
    };

    let result = acquire_page(
        ctx,
        build_request(effective_render, browser_reveal),
        trace.as_deref_mut(),
    )
    .await;
    let page = if static_first {
        let candidate = match result {
            Ok(mut page) => {
                let complete = page.status_code == 200
                    && page.content_outcome == ContentOutcome::Complete
                    && extract::is_html_content_type(page.content_type.as_deref())
                    && page
                        .parsed
                        .get_or_insert_with(|| {
                            let (decoded, _) = decode_acquired_body(
                                &page.body,
                                page.content_type.as_deref(),
                                page.body_is_utf8,
                            );
                            ParsedHtml::parse(&decoded)
                        })
                        .satisfies_reveal(&options.extract);
                complete.then_some(page)
            }
            Err(error)
                if static_reveal_can_escalate(&error)
                    && !options.public_only
                    && (ctx.cef_usable() || ctx.cdp_renderer().is_some()) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        if let Some(page) = candidate {
            page
        } else {
            let render =
                if (ctx.config.prefer_cdp || !ctx.cef_usable()) && ctx.cdp_renderer().is_some() {
                    RenderMode::Cdp
                } else {
                    RenderMode::Cef
                };
            if let Some(t) = trace.as_deref_mut() {
                t.escalated = true;
                t.set_strategy(if render == RenderMode::Cdp {
                    "cdp"
                } else {
                    "cef"
                });
            }
            let mut page = acquire_page(
                ctx,
                build_request(render, options.extract.reveal.browser()),
                trace,
            )
            .await?;
            page.escalated = true;
            page
        }
    } else {
        result?
    };
    extract_and_finalize_page_with_links(
        ctx,
        url,
        page,
        options,
        authorized_origin.as_ref(),
        start,
        collect_links,
    )
    .await
}

async fn extract_and_finalize_page_with_links(
    ctx: &RuntimeContext,
    url: &str,
    page: AcquiredPage,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
    collect_links: bool,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let mirror_metadata = page.mirror_metadata.clone();
    let (mut representation, mut page) =
        page.into_handoff(url, options.expected_sha256.as_deref())?;
    let final_url_parsed = &page.final_url;
    if matches!(representation.recipe, ProjectionRecipe::Pdf) {
        let mut pdf_res = match extract::pdf::extract_pdf_for_document(
            &representation.raw_bytes,
            &options.extract,
            ctx.config.pdf_worker_executable.as_deref(),
            ctx.is_authenticated(),
        )
        .await
        {
            Ok(res) => res,
            Err(worker_err) => {
                if let Some(ref commit) = representation.pending_pdf_cache {
                    if let Some(stale_rev) = commit.stale_revision {
                        let _ = ctx
                            .page_cache
                            .evict_if_matches_async(
                                commit.cache_gen,
                                commit.key_hex.clone(),
                                stale_rev,
                            )
                            .await;
                    }
                }
                return Err(FetchError::UnsupportedContentType {
                    url: representation.final_url.clone(),
                    content_type: representation.content_type.clone(),
                    byte_count: representation.raw_bytes.len(),
                    reason: pdf_worker_error_reason(worker_err),
                });
            }
        };
        if let Some(ref commit) = representation.pending_pdf_cache {
            ctx.page_cache
                .commit_or_evict_async(
                    commit.cache_gen,
                    commit.key_hex.clone(),
                    commit
                        .stale_revision
                        .map(|revision| (commit.key_hex.clone(), revision)),
                    crate::policy::PageCacheStoreInput {
                        request_url: commit.request_url.clone(),
                        final_url: representation.final_url.clone(),
                        extract_base_url: None,
                        navigational_links: None,
                        status_code: representation.status_code,
                        content_type: Some("application/pdf".to_string()),
                        strategy: representation.strategy.clone(),
                        content_outcome: pdf_res.content_outcome,
                        body: &representation.raw_bytes,
                    },
                    &commit.evidence,
                    crate::calendar::now_unix_secs(),
                    &representation.acquired_sha256,
                    None,
                )
                .await;
        }
        let had_page_warning = page.warning.is_some();
        let mut warning = if ctx.is_authenticated() {
            None
        } else {
            page.warning.take()
        };
        merge_warning(&mut warning, pdf_res.document.warning.take());
        if ctx.is_authenticated() && warning.is_none() && had_page_warning {
            warning = Some("authenticated page returned with advisory warning".to_string());
        }
        pdf_res.document.warning = warning;
        page.content_outcome = pdf_res.content_outcome;
        let raw_bytes = representation.raw_bytes.len();
        return Ok(FetchedNavigationDocument {
            output: representation.into_output(
                page.content_outcome,
                page.escalated,
                start,
                pdf_res.document,
            ),
            discovered_links_with_titles: Vec::new(),
            raw_bytes,
        });
    }

    let extract_url = page.extract_base_url.as_ref().unwrap_or(final_url_parsed);
    let mut decoded_body_cache: Option<(std::borrow::Cow<'_, str>, bool)> = None;
    let decode_body = || {
        decode_acquired_body(
            &representation.raw_bytes,
            representation.content_type.as_deref(),
            page.body_is_utf8,
        )
    };
    let discovered_links_with_titles = if collect_links {
        if representation.strategy == "markdown_mirror" {
            std::mem::take(&mut representation.navigational_links)
        } else if extract::is_html_content_type(representation.content_type.as_deref()) {
            let (body_text, _) = decoded_body_cache.get_or_insert_with(decode_body);
            let parsed = page
                .parsed
                .get_or_insert_with(|| ParsedHtml::parse(body_text));
            parsed.navigation_links(final_url_parsed)
        } else if crate::policy::is_markdown_content_type(representation.content_type.as_deref())
            || matches!(
                representation.strategy.as_str(),
                "markdown_negotiated" | "markdown_mirror"
            )
        {
            let (body_text, _) = decoded_body_cache.get_or_insert_with(decode_body);
            let mut links = extract_markdown_links_with_titles(body_text, extract_url);
            if !representation.navigational_links.is_empty() {
                let mut seen: std::collections::HashSet<_> = links
                    .iter()
                    .map(|(url, _, _)| extract::url::normalize_crawl_url(url))
                    .collect();
                links.extend(
                    representation
                        .navigational_links
                        .drain(..)
                        .filter(|(url, _, _)| seen.insert(extract::url::normalize_crawl_url(url))),
                );
            }
            links
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let needs_enrichment = !matches!(
        options.resources,
        ResourcePolicy::None | ResourcePolicy::Manifest
    ) || !options.stage_resources.is_empty();
    // The renderer sets both flags so that releases without `still_loading` also see a partial page.
    let still_loading = page.capture_meta.still_loading;
    let reveal_capped = page.capture_meta.reveal_capped && !still_loading;
    let has_revealed_panels = !page.capture_meta.revealed_panels.is_empty() || reveal_capped;
    let mut draft = if matches!(
        representation.strategy.as_str(),
        "markdown_mirror" | "markdown_negotiated"
    ) && !extract::has_positive_html_prefix(
        &representation.raw_bytes,
        representation.content_type.as_deref(),
    ) {
        let (body_text, lossy) = decoded_body_cache.unwrap_or_else(decode_body);
        representation::markdown_draft_decoded(
            &body_text,
            lossy,
            extract_url,
            extract_url,
            &options.extract,
        )?
    } else if page.parsed.is_some() || page.body_is_utf8 {
        let (body_text, lossy) = decoded_body_cache.unwrap_or_else(decode_body);
        let mut draft = extract::extract_document_parsed_draft(
            &body_text,
            page.parsed.take(),
            extract_url,
            representation.content_type.as_deref(),
            &options.extract,
        )?;
        draft
            .document
            .mark_incomplete_if(lossy, extract::CompletenessFlags::LOSSY_DECODE);
        draft
    } else {
        extract::extract_document_bytes_draft(
            &representation.raw_bytes,
            extract_url,
            representation.content_type.as_deref(),
            &options.extract,
        )?
    };
    let extracted = &mut draft.document;
    if let Some(meta) = mirror_metadata {
        extracted.title = extracted.title.take().or(meta.title);
        extracted.author = extracted.author.take().or(meta.author);
        extracted.published_date = extracted.published_date.take().or(meta.published_date);
    }

    if has_revealed_panels {
        extract::merge_revealed_panels(
            extracted,
            &page.capture_meta.revealed_panels,
            reveal_capped,
            extract_url,
            &options.extract,
        );
    }
    extracted.mark_incomplete_if(reveal_capped, extract::CompletenessFlags::REVEAL_CAPPED);
    extracted.mark_incomplete_if(still_loading, extract::CompletenessFlags::STILL_LOADING);

    // Spec §4.2: disable passive XHR dataset indexing by default when
    // authenticated so opaque token-bearing API URLs are never promoted.
    if !ctx.is_authenticated() {
        crate::transport::reveal::filter_and_index_xhr_datasets(
            final_url_parsed,
            &page.capture_meta.datasets,
            &mut extracted.resources,
        );
    }

    extracted.filter_resources(&options.extract.resource_kinds);
    if ctx.is_authenticated() {
        sanitize_authenticated_extraction_warning(extracted);
    }

    let mut warning = if ctx.is_authenticated() {
        page.warning
            .take()
            .map(|_| "authenticated page returned with advisory warning".to_string())
    } else {
        page.warning.take()
    };
    if ctx.is_authenticated() {
        if page.capture_meta.reveal_warning.is_some() {
            merge_warning(
                &mut warning,
                Some("authenticated reveal completed with advisory warning".to_string()),
            );
        }
    } else {
        merge_warning(&mut warning, page.capture_meta.reveal_warning.take());
    }
    if needs_enrichment {
        let enriched = enrich_document_resources(
            ctx,
            final_url_parsed,
            authorized_origin,
            &mut extracted.content,
            &mut extracted.resources,
            &mut warning,
            options,
        )
        .await?;
        extracted.mark_incomplete(enriched.completeness);
        merge_warning(
            &mut warning,
            missing_resources_warning(&enriched.missing_explicit, ctx.is_authenticated()),
        );
    }

    let append_resources_manifest = options.resources == ResourcePolicy::Manifest;
    let mut extracted = draft.finish(
        &options.extract,
        append_resources_manifest,
        ctx.is_authenticated(),
    );
    merge_warning(&mut warning, extracted.warning.take());

    extracted.warning = warning;
    let raw_bytes = representation.raw_bytes.len();
    Ok(FetchedNavigationDocument {
        output: representation.into_output(page.content_outcome, page.escalated, start, extracted),
        discovered_links_with_titles,
        raw_bytes,
    })
}

pub type NavigationLinks = Vec<(url::Url, Option<String>, extract::dom::LinkPriority)>;

/// Extract fence-aware navigation links from a Markdown representation.
fn extract_markdown_links_with_titles(markdown: &str, base: &url::Url) -> NavigationLinks {
    use crate::extract::url::{normalize_crawl_url, resolve_and_clean_url, ResolvedUrl};

    let mut links = Vec::new();
    let mut seen = std::collections::HashSet::new();
    crate::extract::native_markdown::visit_inline_links(markdown, |label, href| {
        if href.is_empty() || href.starts_with('#') {
            return;
        }
        let ResolvedUrl::Resolved(cleaned) = resolve_and_clean_url(href, base) else {
            return;
        };
        let Ok(url) = url::Url::parse(&cleaned) else {
            return;
        };
        if matches!(url.scheme(), "http" | "https") && seen.insert(normalize_crawl_url(&url)) {
            links.push((
                url,
                crate::extract::normalize_navigation_title(label),
                extract::dom::LinkPriority::Normal,
            ));
        }
    });
    links
}

fn sanitize_authenticated_extraction_warning(document: &mut extract::ExtractedDocument) {
    if document.warning.is_some() {
        document.warning =
            Some("authenticated extraction completed with advisory warning".to_owned());
    }
}

fn missing_resources_warning(missing_resources: &[String], authenticated: bool) -> Option<String> {
    if authenticated {
        return (!missing_resources.is_empty()).then(|| {
            format!(
                "{} requested resource(s) not found in acquired representation",
                missing_resources.len()
            )
        });
    }
    (!missing_resources.is_empty()).then(|| {
        format!(
            "requested resource(s) not found in acquired representation: {}",
            missing_resources.join(", ")
        )
    })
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

pub async fn fetch_raw(
    ctx: &RuntimeContext,
    url: &str,
    respect_robots: bool,
) -> std::result::Result<FetchRawResult, FetchError> {
    fetch_raw_with_checks(ctx, url, respect_robots, None).await
}

/// Checks applied to the same response that supplies the output bytes.
#[derive(Debug, Default)]
pub struct DownloadChecks<'a> {
    pub expected_sha256: Option<&'a str>,
    pub expected_content_type: Option<&'a str>,
}

impl DownloadChecks<'_> {
    fn verify(&self, requested: &str, response: &HttpResponse) -> Result<String, FetchError> {
        use crate::policy::ResponseClassification;

        let reject = |reason| FetchError::UnsupportedContentType {
            url: response.final_url.clone(),
            content_type: response.content_type.clone(),
            byte_count: response.body.len(),
            reason,
        };
        if let Some(classification) = acquire::probe_classification(response, Some(requested))? {
            if matches!(
                classification,
                ResponseClassification::JavaScriptShell { .. }
            ) {
                return Err(reject(UnsupportedContentReason::IncompleteShell));
            }
            if let Some(error) = acquire::classification_error(
                response.final_url.clone(),
                classification,
                &response.diagnostics,
            ) {
                return Err(error);
            }
        }
        let content_type = response.content_type.as_deref();
        if let Some(expected) = self.expected_content_type {
            let actual = extract::extract_mime(content_type);
            if !actual.is_some_and(|ty| ty.eq_ignore_ascii_case(expected)) {
                return Err(reject(UnsupportedContentReason::DownloadTypeMismatch));
            }
        }
        let bytes = &response.body;
        if bytes.is_empty() || !crate::artifacts::download_matches_type(content_type, bytes) {
            return Err(reject(UnsupportedContentReason::InvalidDownload));
        }
        acquired_digest(bytes, self.expected_sha256)
    }
}

struct DownloadSuccess {
    final_url: String,
    status_code: u16,
    content_type: Option<String>,
    acquired_sha256: Option<String>,
    bytes: u64,
    timing_ms: u64,
    custody: crate::history::AcquisitionCustody,
}

fn custody_from_response_evidence(
    ev: &crate::transport::HttpCacheEvidence,
) -> crate::history::AcquisitionCustody {
    crate::history::AcquisitionCustody {
        verified_public_egress: ev.verified_public_egress,
        acquisition_source: crate::history::AcquisitionSource::Network,
        transport_used_cookies: ev.transport_used_cookies,
        is_passive_cdp: false,
        is_navigated_cdp: false,
        redirect_urls: ev.redirect_urls.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_checked(
    ctx: &RuntimeContext,
    url: &str,
    respect_robots: bool,
    req_opts: &RequestHeaderOptions,
    purpose: RequestPurpose,
    initiating_site: Option<&SiteKey>,
    require_200: bool,
    transport_name: &mut Option<String>,
) -> Result<(url::Url, HttpResponse), FetchError> {
    let (parsed, host) = resolve_and_check_robots(ctx, url, false, respect_robots, false).await?;
    let authorized_origin = validate_authenticated_origin(ctx, &parsed)?;

    let max_bytes = ctx
        .config
        .max_response_bytes
        .unwrap_or(DEFAULT_RAW_MAX_RESPONSE_BYTES);
    let client = ctx.client().map_err(FetchError::Transport)?;
    *transport_name = Some(client.transport_name().to_string());
    let resp = execute_ctx_http_get(
        ctx,
        &client,
        parsed.as_str(),
        ctx.config.timeout,
        max_bytes,
        req_opts,
        purpose,
        authorized_origin.as_ref(),
        initiating_site,
    )
    .await
    .map_err(|e| map_transport_error(parsed.as_str(), e, max_bytes))?;

    acquire::reject_download_probe_challenge(&resp)?;

    if respect_robots && resp.final_url != parsed.as_str() {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        if !ctx.robots.is_allowed(&robots_client, &resp.final_url).await {
            return Err(FetchError::RobotsDisallowed {
                host: url::Url::parse(&resp.final_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or(host),
                url: resp.final_url,
            });
        }
    }

    if resp.status >= 400 || resp.status == 206 || (require_200 && resp.status != 200) {
        return Err(FetchError::HttpError {
            url: resp.final_url,
            status: resp.status,
        });
    }

    ctx.site_cache
        .forget(&crate::policy::SiteCache::key(&parsed));
    Ok((parsed, resp))
}

#[allow(clippy::too_many_arguments)]
async fn record_download_outcome(
    ctx: &RuntimeContext,
    url: &str,
    start: Instant,
    raw: bool,
    staged: bool,
    fallback_strategy: &'static str,
    transport_name: Option<String>,
    hist_ticket: crate::history::HistoryTicket,
    outcome: Result<&DownloadSuccess, &FetchError>,
) {
    match outcome {
        Ok(res) => {
            let strat = transport_name.or_else(|| Some(fallback_strategy.to_string()));
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::Fetch {
                    surface: ctx.config.caller_surface,
                    ok: true,
                    raw,
                    staged,
                    strategy: strat.clone(),
                    cached: false,
                    escalated: false,
                    outcome: None,
                    error_kind: None,
                    raw_bytes: res.bytes,
                    output_bytes: res.bytes,
                    timing_ms: res.timing_ms,
                    surgical: crate::stats::SurgicalFlags::default(),
                },
            )
            .await;
            if hist_ticket.is_enabled() {
                let obs = crate::history::FetchObservation {
                    request_url: url.to_string(),
                    final_url: Some(res.final_url.clone()),
                    ok: true,
                    delivery: crate::history::DeliveryStatus::Returned,
                    status_code: Some(res.status_code),
                    content_type: res.content_type.clone(),
                    strategy: strat,
                    raw,
                    staged,
                    acquired_sha256: res.acquired_sha256.clone(),
                    raw_bytes: res.bytes,
                    output_bytes: res.bytes,
                    timing_ms: res.timing_ms,
                    custody: res.custody.clone(),
                    ..Default::default()
                };
                ctx.record_history_with_ticket_async(hist_ticket, move |rec| {
                    rec.record_fetch(&obs)
                })
                .await;
            }
        }
        Err(err) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            let strat = transport_name;
            let error_kind = crate::stats::fetch_error_kind(err).to_string();
            record_stats_async(
                ctx,
                crate::stats::StatsEvent::Fetch {
                    surface: ctx.config.caller_surface,
                    ok: false,
                    raw,
                    staged,
                    strategy: strat.clone(),
                    cached: false,
                    escalated: false,
                    outcome: None,
                    error_kind: Some(error_kind.clone()),
                    raw_bytes: 0,
                    output_bytes: 0,
                    timing_ms,
                    surgical: crate::stats::SurgicalFlags::default(),
                },
            )
            .await;
            record_fetch_failure_async(
                ctx,
                err,
                Some(url),
                strat.as_deref().or(Some(fallback_strategy)),
                false,
                timing_ms,
            )
            .await;
            if hist_ticket.is_enabled() {
                let obs = crate::history::FetchObservation {
                    request_url: url.to_string(),
                    ok: false,
                    delivery: crate::history::DeliveryStatus::Failed,
                    status_code: crate::stats::fetch_error_status(err),
                    strategy: strat.or_else(|| Some(fallback_strategy.to_string())),
                    raw,
                    staged,
                    timing_ms,
                    error_kind: Some(error_kind),
                    ..Default::default()
                };
                ctx.record_history_with_ticket_async(hist_ticket, move |rec| {
                    rec.record_fetch(&obs)
                })
                .await;
            }
        }
    }
}

pub async fn fetch_raw_with_checks(
    ctx: &RuntimeContext,
    url: &str,
    respect_robots: bool,
    checks: Option<DownloadChecks<'_>>,
) -> Result<FetchRawResult, FetchError> {
    let start = Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let mut transport_name: Option<String> = None;
    let inner = async {
        let req_opts = RequestHeaderOptions::default();
        let (_, resp) = download_checked(
            ctx,
            url,
            respect_robots,
            &req_opts,
            RequestPurpose::TopLevelNavigation,
            None,
            checks.is_some(),
            &mut transport_name,
        )
        .await?;
        let timing_ms = start.elapsed().as_millis() as u64;
        let acquired_sha256 = checks.map(|check| check.verify(url, &resp)).transpose()?;
        let custody = custody_from_response_evidence(&resp.cache_evidence);
        Ok((
            FetchRawResult {
                acquired_sha256,
                bytes: resp.body,
                url: url.to_string(),
                final_url: resp.final_url,
                status_code: resp.status,
                content_type: resp.content_type,
                timing_ms,
            },
            custody,
        ))
    }
    .await;
    match &inner {
        Ok((res, custody)) => {
            let summary = DownloadSuccess {
                final_url: res.final_url.clone(),
                status_code: res.status_code,
                content_type: res.content_type.clone(),
                acquired_sha256: res.acquired_sha256.clone(),
                bytes: res.bytes.len() as u64,
                timing_ms: res.timing_ms,
                custody: custody.clone(),
            };
            record_download_outcome(
                ctx,
                url,
                start,
                true,
                false,
                "raw",
                transport_name,
                hist_ticket,
                Ok(&summary),
            )
            .await;
        }
        Err(err) => {
            record_download_outcome(
                ctx,
                url,
                start,
                true,
                false,
                "raw",
                transport_name,
                hist_ticket,
                Err(err),
            )
            .await;
        }
    }
    let result = inner.map(|(res, _)| res);
    if ctx.is_authenticated() {
        result.map_err(sanitize_authenticated_error)
    } else {
        result
    }
}

pub async fn fetch_staged_asset(
    ctx: &RuntimeContext,
    url: &str,
    referer: Option<&str>,
    respect_robots: bool,
) -> std::result::Result<StagedAssetOutput, FetchError> {
    let start = Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let mut transport_name: Option<String> = None;
    let inner = async {
        let parsed = parse_http_url(url)?;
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
        let (parsed, resp) = download_checked(
            ctx,
            url,
            respect_robots,
            &req_opts,
            RequestPurpose::Subresource,
            initiating_site.as_ref(),
            false,
            &mut transport_name,
        )
        .await?;
        let timing_ms = start.elapsed().as_millis() as u64;
        let custody = custody_from_response_evidence(&resp.cache_evidence);

        let final_url_parsed = url::Url::parse(&resp.final_url).unwrap_or_else(|_| parsed.clone());
        let staged = stage_for_ctx(
            ctx,
            &final_url_parsed,
            resp.content_type.as_deref(),
            &resp.body,
            None,
        )
        .map_err(FetchError::Transport)?;

        Ok((
            StagedAssetOutput {
                url: url.to_string(),
                final_url: resp.final_url,
                status_code: resp.status,
                content_type: staged.content_type,
                byte_count: staged.byte_count,
                staged_path: staged.path.display().to_string(),
                timing_ms,
            },
            custody,
        ))
    }
    .await;
    match &inner {
        Ok((res, custody)) => {
            let summary = DownloadSuccess {
                final_url: res.final_url.clone(),
                status_code: res.status_code,
                content_type: res.content_type.clone(),
                acquired_sha256: None,
                bytes: res.byte_count as u64,
                timing_ms: res.timing_ms,
                custody: custody.clone(),
            };
            record_download_outcome(
                ctx,
                url,
                start,
                false,
                true,
                "staged",
                transport_name,
                hist_ticket,
                Ok(&summary),
            )
            .await;
        }
        Err(err) => {
            record_download_outcome(
                ctx,
                url,
                start,
                false,
                true,
                "staged",
                transport_name,
                hist_ticket,
                Err(err),
            )
            .await;
        }
    }
    let result = inner.map(|(res, _)| res);
    if ctx.is_authenticated() {
        result.map_err(sanitize_authenticated_error)
    } else {
        result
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
    fn download_custody_preserves_redirect_hops_and_cookie_usage() {
        let ev = crate::transport::HttpCacheEvidence {
            verified_public_egress: true,
            transport_used_cookies: true,
            redirect_urls: vec![
                "https://example.org/step1".to_string(),
                "https://example.org/step2".to_string(),
            ],
            ..Default::default()
        };
        let custody = custody_from_response_evidence(&ev);
        assert!(custody.verified_public_egress);
        assert!(custody.transport_used_cookies);
        assert_eq!(
            custody.redirect_urls,
            vec!["https://example.org/step1", "https://example.org/step2"]
        );
        assert_eq!(
            custody.acquisition_source,
            crate::history::AcquisitionSource::Network
        );
    }

    #[test]
    fn robots_reports_public_path_but_only_authenticated_origin() {
        let err = FetchError::RobotsDisallowed {
            host: "example.org".into(),
            url: "https://example.org/blocked/doc?lang=en".into(),
        };
        assert_eq!(
            err.to_string(),
            "blocked by robots.txt on example.org: https://example.org/blocked/doc"
        );
        for raw in [
            "https://user:secret@example.org/blocked/doc",
            "https://example.org/blocked/doc?token=hidden",
            "https://example.org/blocked/doc#private",
            "https://example.org/blocked/doc?sig=signed",
        ] {
            assert_eq!(robots_diagnostic(raw), "https://example.org");
        }
        assert!(!sanitize_authenticated_error(err)
            .to_string()
            .contains("/blocked"));
    }

    #[test]
    fn batch_failure_redacts_credentials_in_both_fields() {
        for suffix in ["?access_token=SECRET", "#private", "?token=SECRET#private"] {
            let url = format!("https://example.org/denied/SECRET{suffix}");
            let err = FetchError::RobotsDisallowed {
                host: "example.org".into(),
                url: url.clone(),
            };
            let row = BatchItemResult::from_result(&url, Err(err), false);
            let json = serde_json::to_value(row).unwrap();
            assert_eq!(json["url"], "https://example.org");
            assert_eq!(
                json["error"],
                "blocked by robots.txt on example.org: https://example.org"
            );
        }
    }

    #[test]
    fn static_reveal_only_escalates_network_blocks() {
        for (reason, eligible) in [
            (BlockReason::EdgeWafBlock, true),
            (BlockReason::OriginForbidden, true),
            (BlockReason::CookieWall, false),
            (BlockReason::LoginWall, false),
            (BlockReason::RateLimited, false),
            (BlockReason::BotChallenge, false),
        ] {
            assert_eq!(
                static_reveal_can_escalate(&FetchError::Blocked {
                    reason,
                    status: 403,
                    url: String::new(),
                    detail: String::new()
                }),
                eligible
            );
        }
        assert!(!static_reveal_can_escalate(&FetchError::Challenge {
            status: 503,
            url: String::new(),
            block_reason: BlockReason::BotChallenge,
            reason: String::new()
        }));
        assert!(!static_reveal_can_escalate(&FetchError::RobotsDisallowed {
            host: String::new(),
            url: String::new()
        }));
    }

    #[test]
    fn definitive_challenge_transport_error_is_terminal() {
        use crate::policy::classify::classify_definitive_challenge_headers;
        use crate::transport::{ChallengeTransportError, DiagnosticHeaders};

        let mut headers = DiagnosticHeaders::default();
        headers.capture_header("cf-mitigated", "Challenge");
        let reason = classify_definitive_challenge_headers(403, &headers).unwrap();
        assert!(classify_definitive_challenge_headers(200, &headers).is_none());
        let challenged_url = "https://example.org/challenge";
        let error = anyhow::Error::new(ChallengeTransportError {
            url: challenged_url.into(),
            status: 403,
            block_reason: reason.block_reason(),
            reason: reason.to_string(),
        });
        assert_eq!(
            transport_error_kind(&error),
            Some(TransportErrorKind::ChallengeBlocked)
        );
        assert!(!crate::transport::is_retryable_network_error(&error));
        let error = super::acquire::map_transport_error("https://example.org", error, 4096);
        assert_eq!(error.kind(), "challenge");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(error.block_reason(), Some(BlockReason::CloudflareChallenge));
        assert!(matches!(error, FetchError::Challenge { url, .. } if url == challenged_url));
    }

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

        let http_mismatch = map_transport_error(
            "https://example.com",
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "daemon protocol v7 incompatible",
            )),
            1024,
        );
        assert!(matches!(http_mismatch, FetchError::Transport(_)));
        assert_eq!(http_mismatch.kind(), "transport");
        assert_eq!(http_mismatch.exit_code(), 1);

        let cef_proto_mismatch = map_transport_error(
            "https://example.com",
            anyhow::Error::new(crate::transport::cef::CefProtocolError(
                "expected v6-meta".into(),
            )),
            1024,
        );
        assert!(matches!(cef_proto_mismatch, FetchError::CefUnavailable(_)));
        assert_eq!(cef_proto_mismatch.kind(), "cef_unavailable");
        assert_eq!(cef_proto_mismatch.exit_code(), 8);

        let cef_daemon_mismatch = super::acquire::map_cef_error(
            "https://example.com",
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "legacy daemon missing egress-v1",
            )),
        );
        assert!(matches!(cef_daemon_mismatch, FetchError::CefUnavailable(_)));
        assert_eq!(cef_daemon_mismatch.kind(), "cef_unavailable");
        assert_eq!(cef_daemon_mismatch.exit_code(), 8);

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
        assert_eq!(cdp_mismatch.exit_code(), 8);

        let typed_cf = FetchError::Challenge {
            url: "https://example.com".into(),
            status: 403,
            block_reason: BlockReason::CloudflareChallenge,
            reason: "generic interstitial label".into(),
        };
        assert_eq!(
            typed_cf.block_reason(),
            Some(BlockReason::CloudflareChallenge)
        );
        let typed_bot = FetchError::Challenge {
            url: "https://example.com".into(),
            status: 403,
            block_reason: BlockReason::BotChallenge,
            reason: "mentions cloudflare in prose only".into(),
        };
        assert_eq!(typed_bot.block_reason(), Some(BlockReason::BotChallenge));

        let invalid_selector_err = anyhow::Error::new(TransportError::new(
            TransportErrorKind::InvalidSelector,
            "bad css selector",
        ));
        assert!(is_non_retryable_cef_error(&invalid_selector_err));
        let mapped = map_transport_error("https://example.com", invalid_selector_err, 1024);
        assert!(matches!(mapped, FetchError::Transport(_)));
    }

    #[test]
    fn authenticated_missing_resource_warning_omits_requested_tokens() {
        let missing = vec!["https://example.com/private/manual.pdf?token=secret".to_owned()];
        assert_eq!(
            missing_resources_warning(&missing, true).as_deref(),
            Some("1 requested resource(s) not found in acquired representation")
        );
        assert!(missing_resources_warning(&missing, false)
            .unwrap()
            .ends_with(&missing[0]));
        assert_eq!(missing_resources_warning(&[], true), None);
    }

    #[tokio::test]
    async fn localhost_raw_source_handles_markdown_code_404_binary_and_challenged_revalidation() {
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
                    if path == "/challenge.md" {
                        let conditional = req
                            .lines()
                            .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
                        let response = if conditional {
                            "HTTP/1.1 202 Accepted\r\nX-Amzn-Waf-Action: challenge\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nshort".to_owned()
                        } else {
                            let body = "# Cached forge content";
                            format!("HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nCache-Control: no-cache\r\nETag: \"raw-challenge\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                        };
                        let _ = socket.write_all(response.as_bytes()).await;
                        return;
                    }
                    if path == "/replacement.md" {
                        let conditional = req
                            .lines()
                            .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
                        let (body, cache_headers) = if conditional {
                            ("# Replacement forge content", "Cache-Control: no-store\r\n")
                        } else {
                            (
                                "# Original forge content",
                                "Cache-Control: no-cache\r\nETag: \"raw-replacement\"\r\n",
                            )
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\n{cache_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                        return;
                    }
                    if path == "/digest.md" {
                        let conditional = req
                            .lines()
                            .any(|line| line.to_ascii_lowercase().starts_with("if-none-match:"));
                        let response = if conditional {
                            "HTTP/1.1 304 Not Modified\r\nCache-Control: public, max-age=120\r\nETag: \"raw-digest\"\r\nConnection: close\r\n\r\n".to_owned()
                        } else {
                            let body = "# Forge source\n\nCommitted documentation.";
                            format!("HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nCache-Control: no-cache\r\nETag: \"raw-digest\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                        };
                        let _ = socket.write_all(response.as_bytes()).await;
                        return;
                    }
                    let (status, ct, body): (&str, &str, &[u8]) = match path {
                        "/README.md" => (
                            "200 OK",
                            "text/plain; charset=utf-8",
                            concat!("# Raw Readme\n\nHello raw. [Install](README-FULL.md#installation)\n\n![Arch](docs/arch.png)\n\n",
                                "README paragraph longer than the map projection bound. README paragraph longer than the map projection bound. ",
                                "README paragraph longer than the map projection bound. README paragraph longer than the map projection bound. ",
                                "README paragraph longer than the map projection bound.\n\n",
                                "`[inline code](/not-a-link)` [Balanced Guide](/docs/f(x))\n"
                            ).as_bytes(),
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

        let state_dir = std::path::PathBuf::from(format!("/tmp/pleb-t-{}-511", std::process::id()));
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let _ = std::fs::remove_dir_all(&state_dir);
        crate::context::ensure_private_dir(&state_dir).unwrap();
        let ctx = RuntimeContext::new(crate::context::RuntimeConfig {
            state_dir: state_dir.clone(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            use_daemon: false,
            allow_local_page_cache_for_tests: true,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();

        let effective = url::Url::parse("https://github.com/org/repo/blob/main/README.md").unwrap();
        let opts = FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        };

        let digest_candidate = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/digest.md")).unwrap(),
            filename: "digest.md".to_string(),
            kind: RawSourceKind::Markdown,
        };
        let fetch_digest = |options| {
            try_fetch_raw_source(
                &ctx,
                RawSourceRequest {
                    override_client: None,
                    original_url: effective.as_str(),
                    effective_url: &effective,
                    candidate: &digest_candidate,
                    options,
                    authorized_origin: None,
                    mode: acquire::AcquisitionMode::Standard,
                },
                Instant::now(),
                None,
            )
        };
        let wrong_digest = FetchOptions {
            expected_sha256: Some("0".repeat(64).parse().unwrap()),
            ..opts.clone()
        };
        let right_digest = FetchOptions {
            expected_sha256: Some(
                sha256_hex(b"# Forge source\n\nCommitted documentation.")
                    .parse()
                    .unwrap(),
            ),
            ..opts.clone()
        };
        assert_eq!(
            fetch_digest(&wrong_digest).await.unwrap_err().kind(),
            "digest_mismatch"
        );
        assert_eq!(
            crate::policy::page_cache::page_cache_stats(&state_dir).entries,
            0
        );
        assert!(!fetch_digest(&right_digest).await.unwrap().unwrap().0.cached);
        assert_eq!(
            fetch_digest(&wrong_digest).await.unwrap_err().kind(),
            "digest_mismatch"
        );
        // A mismatching 304 cannot make the stale entry fresh.
        let (cached, _) = fetch_digest(&right_digest).await.unwrap().unwrap();
        assert!(cached.cached);
        assert_eq!(
            cached.acquired_sha256,
            right_digest.expected_sha256.as_deref().unwrap()
        );
        assert_eq!(
            fetch_digest(&wrong_digest).await.unwrap_err().kind(),
            "digest_mismatch"
        );

        let replacement_candidate = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/replacement.md")).unwrap(),
            filename: "replacement.md".to_owned(),
            kind: RawSourceKind::Markdown,
        };
        let original_digest = FetchOptions {
            expected_sha256: Some(sha256_hex(b"# Original forge content").parse().unwrap()),
            ..opts.clone()
        };
        let fetch_replacement = || {
            try_fetch_raw_source(
                &ctx,
                RawSourceRequest {
                    override_client: None,
                    original_url: effective.as_str(),
                    effective_url: &effective,
                    candidate: &replacement_candidate,
                    options: &original_digest,
                    authorized_origin: None,
                    mode: acquire::AcquisitionMode::Standard,
                },
                Instant::now(),
                None,
            )
        };
        let entries_before = crate::policy::page_cache::page_cache_stats(&state_dir).entries;
        fetch_replacement().await.unwrap().unwrap();
        assert_eq!(
            crate::policy::page_cache::page_cache_stats(&state_dir).entries,
            entries_before + 1
        );
        assert!(matches!(
            fetch_replacement().await,
            Err(FetchError::DigestMismatch { actual, .. }) if actual == sha256_hex(b"# Replacement forge content")
        ));
        assert_eq!(
            crate::policy::page_cache::page_cache_stats(&state_dir).entries,
            entries_before
        );

        let challenge_candidate = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/challenge.md")).unwrap(),
            filename: "challenge.md".to_owned(),
            kind: RawSourceKind::Markdown,
        };
        let fetch_challenged_source = || {
            try_fetch_raw_source(
                &ctx,
                RawSourceRequest {
                    override_client: None,
                    original_url: effective.as_str(),
                    effective_url: &effective,
                    candidate: &challenge_candidate,
                    options: &opts,
                    authorized_origin: None,
                    mode: acquire::AcquisitionMode::Standard,
                },
                Instant::now(),
                None,
            )
        };
        fetch_challenged_source().await.unwrap().unwrap();
        assert_eq!(
            crate::policy::page_cache::page_cache_stats(&state_dir).entries,
            entries_before + 1
        );
        let challenge = fetch_challenged_source().await.unwrap_err();
        assert_eq!(challenge.exit_code(), 2);
        assert!(matches!(
            challenge,
            FetchError::Challenge { status: 202, .. }
        ));
        assert_eq!(
            crate::policy::page_cache::page_cache_stats(&state_dir).entries,
            entries_before
        );

        // 1. Markdown raw source succeeds with strategy == "raw_source".
        let md_cand = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/README.md")).unwrap(),
            filename: "README.md".to_string(),
            kind: RawSourceKind::Markdown,
        };
        let (md_out, _) = try_fetch_raw_source(
            &ctx,
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: &effective,
                candidate: &md_cand,
                options: &opts,
                authorized_origin: None,
                mode: acquire::AcquisitionMode::Standard,
            },
            Instant::now(),
            None,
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

        let mut navigation = Vec::new();
        let projected_opts = FetchOptions {
            extract: ExtractOptions {
                max_bytes: Some(256),
                ..Default::default()
            },
            ..opts.clone()
        };
        let (projected, _) = try_fetch_raw_source(
            &ctx,
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: &effective,
                candidate: &md_cand,
                options: &projected_opts,
                authorized_origin: None,
                mode: acquire::AcquisitionMode::Standard,
            },
            Instant::now(),
            Some(&mut navigation),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(projected.final_url, effective.as_str());
        assert_eq!(
            projected.representation_url.as_deref(),
            Some(md_cand.raw_url.as_str())
        );
        assert!(!projected.content.contains("Balanced Guide"));
        assert!(navigation
            .iter()
            .any(|(url, label, _)| url.path() == "/docs/f(x)"
                && label.as_deref() == Some("Balanced Guide")));
        assert!(!navigation
            .iter()
            .any(|(url, _, _)| url.path() == "/not-a-link"));

        // 2. Code raw source succeeds with strategy == "raw_source".
        let rs_cand = RawSourceCandidate {
            raw_url: url::Url::parse(&format!("{base}/lib.rs")).unwrap(),
            filename: "lib.rs".to_string(),
            kind: RawSourceKind::Code {
                language: Some("rust"),
            },
        };
        let (rs_out, _) = try_fetch_raw_source(
            &ctx,
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: &effective,
                candidate: &rs_cand,
                options: &opts,
                authorized_origin: None,
                mode: acquire::AcquisitionMode::Standard,
            },
            Instant::now(),
            None,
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
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: &effective,
                candidate: &missing_cand,
                options: &opts,
                authorized_origin: None,
                mode: acquire::AcquisitionMode::Standard,
            },
            Instant::now(),
            None,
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
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: &effective,
                candidate: &bin_cand,
                options: &opts,
                authorized_origin: None,
                mode: acquire::AcquisitionMode::Standard,
            },
            Instant::now(),
            None,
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
            RawSourceRequest {
                override_client: None,
                original_url: effective.as_str(),
                effective_url: &effective,
                candidate: &rs_cand,
                options: &robots_opts,
                authorized_origin: None,
                mode: acquire::AcquisitionMode::Standard,
            },
            Instant::now(),
            None,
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
        use crate::arguments::Surface;
        let cue = format_resource_cue(&resources, Surface::CliFetch).unwrap();
        assert_eq!(
            cue,
            "Resources: 1 diagram (r1), 1 transcript (r3) — pass --resources transcripts, --resources manifest, or --stage-resources <ids>"
        );
        assert_eq!(
            format_resource_cue(&resources, Surface::McpFetch).unwrap(),
            "Resources: 1 diagram (r1), 1 transcript (r3) — pass resources=\"transcripts\", resources=\"manifest\", or stage_resources=\"<ids>\""
        );
        assert_eq!(
            format_resource_cue(&resources, Surface::CliExtract).unwrap(),
            "Resources: 1 diagram (r1), 1 transcript (r3) — pass --resources manifest or re-fetch with pleb fetch --resources transcripts"
        );
        assert!(format_resource_cue(&resources[1..2], Surface::CliFetch).is_none());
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

        let enriched = enrich_document_resources(
            &ctx,
            &page_url,
            None,
            &mut content,
            &mut resources,
            &mut None,
            &opts,
        )
        .await
        .unwrap();
        assert!(enriched.completeness.is_empty());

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

    #[tokio::test]
    async fn env_proxy_refuses_cef_upfront_and_in_renderer_and_disables_page_cache() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use crate::transport::ProxyPolicy;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SEQ: AtomicUsize = AtomicUsize::new(8000);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();

        let cases = [
            (
                ProxyPolicy::from_env_vars(
                    Some("http://proxy.lan:8080"),
                    Some("http://proxy.lan:8080"),
                    Some("localhost"),
                ),
                "NO_PROXY",
            ),
            (
                ProxyPolicy::from_env_vars(
                    Some("http://proxy-a.lan:8080"),
                    Some("http://proxy-b.lan:8080"),
                    None,
                ),
                "HTTP_PROXY",
            ),
        ];

        for (policy, expected_fragment) in cases {
            let ctx = RuntimeContext::new(RuntimeConfig {
                state_dir: state_dir.clone(),
                proxy: policy,
                no_web_bot_auth: true,
                use_daemon: false,
                ..Default::default()
            })
            .unwrap();

            // 1. Upfront RenderMode::Cef refusal in acquire_page.
            let err = fetch_document(
                &ctx,
                "https://example.com/",
                &FetchOptions {
                    render: RenderMode::Cef,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, FetchError::CefUnavailable(ref msg) if msg.contains(expected_fragment)),
                "expected CefUnavailable containing {expected_fragment}, got {err:?}"
            );

            // 2. Defense-in-depth in CefRenderer::render.
            let render_err = ctx
                .cef
                .render(
                    "https://example.com/",
                    &crate::transport::cef::CefRenderOptions::default(),
                    Duration::from_secs(5),
                )
                .await
                .unwrap_err();
            assert_eq!(
                transport_error_kind(&render_err),
                Some(TransportErrorKind::ProtocolMismatch)
            );
            assert!(render_err.to_string().contains(expected_fragment));

            // 3. CDP renderer disabled when Env proxy is active.
            assert!(ctx.cdp_renderer().is_none());
        }

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn extract_offline_bytes_classifies_js_shell_and_finalizes_find_provenance() {
        let url = url::Url::parse("https://spa.example.com/app").unwrap();
        let find_opts = ExtractOptions {
            find: Some("missing_phrase".into()),
            ..Default::default()
        };

        let shell_html = b"<!doctype html><html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>";
        let shell = extract_offline_bytes(
            shell_html,
            &url,
            "text/html; charset=utf-8".to_string(),
            &find_opts,
            false,
            None,
        )
        .await
        .ok()
        .expect("offline extract should succeed for JS shell HTML");
        assert_eq!(shell.content_outcome, ContentOutcome::IncompleteShell);
        let shell_find = shell
            .document
            .find_result
            .as_ref()
            .expect("find_result expected");
        assert_eq!(
            shell_find.digest.as_deref(),
            Some(shell.acquired_sha256.as_str())
        );
        assert!(!shell_find.complete);
        assert!(!shell_find.certified_absent);
        assert_eq!(shell_find.total_matches, 0);
        assert!(
            shell
                .document
                .content
                .contains("document incomplete; absence not certified"),
            "unexpected absence text: {}",
            shell.document.content
        );

        // > 2,000,000 B script-padded JS shell must still report IncompleteShell and never certify absence.
        let padded_shell = format!(
            "<!doctype html><html><body><div id=\"root\"></div><script>{}</script></body></html>",
            " ".repeat(2_000_001)
        );
        let huge_shell = extract_offline_bytes(
            padded_shell.as_bytes(),
            &url,
            "text/html; charset=utf-8".to_string(),
            &find_opts,
            false,
            None,
        )
        .await
        .ok()
        .expect("offline extract should succeed for >2MB JS shell HTML");
        assert_eq!(huge_shell.content_outcome, ContentOutcome::IncompleteShell);
        let huge_find = huge_shell
            .document
            .find_result
            .as_ref()
            .expect("find_result expected");
        assert!(!huge_find.complete);
        assert!(!huge_find.certified_absent);

        let complete_html = b"<!doctype html><html><body><main><h1>Docs</h1><p>Complete server-rendered documentation body.</p></main></body></html>";
        let complete = extract_offline_bytes(
            complete_html,
            &url,
            "text/html; charset=utf-8".to_string(),
            &find_opts,
            false,
            None,
        )
        .await
        .ok()
        .expect("offline extract should succeed for complete HTML");
        assert_eq!(complete.content_outcome, ContentOutcome::Complete);
        let complete_find = complete
            .document
            .find_result
            .as_ref()
            .expect("find_result expected");
        assert_eq!(
            complete_find.digest.as_deref(),
            Some(complete.acquired_sha256.as_str())
        );
        assert!(complete_find.complete);
        assert!(complete_find.certified_absent);
        assert_eq!(complete_find.total_matches, 0);
    }

    #[test]
    fn reveal_capped_prevents_certified_absence_in_fetch_output() {
        let url = url::Url::parse("https://docs.example.com/tabs").unwrap();
        let html =
            b"<!doctype html><html><body><main><p>Visible panel text.</p></main></body></html>";
        let find_opts = ExtractOptions {
            find: Some("hidden_tab_token".into()),
            ..Default::default()
        };
        let mut draft = extract::extract_document_bytes_draft(
            html,
            &url,
            Some("text/html; charset=utf-8"),
            &find_opts,
        )
        .unwrap();
        // Simulate reveal_capped=true propagation before finalizing.
        draft
            .document
            .mark_incomplete(extract::CompletenessFlags::REVEAL_CAPPED);
        let doc = draft.finish(&find_opts, false, false);
        let out = FetchOutput::from_document(
            url.as_str(),
            url.to_string(),
            None,
            200,
            Some("text/html; charset=utf-8".to_string()),
            "cdp".to_string(),
            ContentOutcome::Complete,
            sha256_hex(html),
            false,
            false,
            Instant::now(),
            doc,
        );
        let find = out.find_result.as_ref().expect("find_result expected");
        assert!(!find.complete);
        assert!(!find.certified_absent);
        assert!(
            out.content
                .contains("document incomplete; absence not certified"),
            "clipped reveal must not certify absence: {}",
            out.content
        );
    }

    #[tokio::test]
    async fn fetch_and_extract_resources_manifest_with_find_have_identical_results() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8500);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();

        let html = r#"<!doctype html><html><head><title>Parity</title></head><body><main><h1>Architecture</h1><p>Core prose without manifest headers.</p><figure><img src="/arch-diagram.svg" alt="Architecture Diagram" width="800" height="600"></figure></main></body></html>"#;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let html_bytes = html.as_bytes().to_vec();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = html_bytes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let target_url = format!("http://{addr}/parity");
        let parsed = url::Url::parse(&target_url).unwrap();
        let extract_opts = ExtractOptions {
            find: Some("Linked Resources".into()),
            ..Default::default()
        };

        let offline = extract_offline_bytes(
            html.as_bytes(),
            &parsed,
            "text/html; charset=utf-8".to_string(),
            &extract_opts,
            true,
            None,
        )
        .await
        .ok()
        .expect("offline extract should succeed");

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();
        let fetched = fetch_document(
            &ctx,
            &target_url,
            &FetchOptions {
                resources: ResourcePolicy::Manifest,
                extract: extract_opts,
                ..Default::default()
            },
        )
        .await
        .expect("fetch should succeed");

        assert_eq!(offline.document.find_result, fetched.find_result);
        assert_eq!(offline.document.content, fetched.content);
        let find = fetched.find_result.as_ref().expect("find_result expected");
        assert_eq!(find.total_matches, 0);
        assert!(find.certified_absent);
        assert!(
            !fetched.resources.is_empty(),
            "resource descriptors should still be preserved in metadata"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn unsupported_charset_non_ascii_html_denies_certified_absence_on_all_paths() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8600);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();

        // Build >600 bytes of HTML declared as windows-1251 containing non-ASCII bytes
        // so live fetch classification populates `page.parsed` before extraction.
        let mut raw_html = Vec::from(
            b"<!doctype html><html><head><title>Win1251</title></head><body><main><h1>Report</h1><p>"
                .as_slice(),
        );
        // Cyrillic "Привет мир " in windows-1251 (non-ASCII, invalid UTF-8).
        raw_html.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2, b' ']);
        for _ in 0..20 {
            raw_html.extend_from_slice(
                b"Complete server-rendered paragraph body to trigger DOM classification. ",
            );
        }
        raw_html.extend_from_slice(b"</p></main></body></html>");
        assert!(raw_html.len() >= 600);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = raw_html.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = served.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=windows-1251\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let target_url = format!("http://{addr}/win1251");
        let parsed_url = url::Url::parse(&target_url).unwrap();
        let ct = "text/html; charset=windows-1251";
        let find_opts = ExtractOptions {
            find: Some("missing_token".into()),
            ..Default::default()
        };

        // 1. Direct bytes draft path.
        let mut bytes_doc =
            extract::extract_document_bytes_draft(&raw_html, &parsed_url, Some(ct), &find_opts)
                .unwrap()
                .finalize(&find_opts, false);
        bytes_doc.finalize_find_provenance(sha256_hex(&raw_html), true);
        let bytes_find = bytes_doc.find_result.as_ref().unwrap();
        assert!(!bytes_find.complete);
        assert!(!bytes_find.certified_absent);

        // 2. Offline single-parse path (`extract_offline_bytes`).
        let offline = extract_offline_bytes(
            &raw_html,
            &parsed_url,
            ct.to_string(),
            &find_opts,
            false,
            None,
        )
        .await
        .ok()
        .expect("offline extract should succeed");
        let offline_find = offline.document.find_result.as_ref().unwrap();
        assert_eq!(offline_find, bytes_find);

        // 3. Live fetch path with pre-parsed DOM (`extract_document_parsed_draft`).
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();
        let fetched = fetch_document(
            &ctx,
            &target_url,
            &FetchOptions {
                extract: find_opts,
                ..Default::default()
            },
        )
        .await
        .expect("live fetch should succeed");
        let live_find = fetched.find_result.as_ref().unwrap();
        assert_eq!(live_find, bytes_find);
        assert!(!live_find.complete);
        assert!(!live_find.certified_absent);

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn find_with_staged_resources_stages_without_injecting_false_hits() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8700);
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
        let html = r#"<!doctype html><html><head><title>Diagram</title></head><body><main><h1>Overview</h1><p>Core prose without staging markers.</p><figure><img src="/diagram.png" alt="Architecture" width="800" height="400"></figure></main></body></html>"#;
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let html = html.as_bytes().to_vec();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (ct, body): (&str, &[u8]) = if path == "/diagram.png" {
                        ("image/png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
                    } else {
                        ("text/html; charset=utf-8", &html)
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();
        let fetched = fetch_document(
            &ctx,
            &format!("http://{addr}/page"),
            &FetchOptions {
                resources: ResourcePolicy::Diagrams,
                extract: ExtractOptions {
                    find: Some("Staged Resources".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .expect("fetch with --resources diagrams --find should succeed");

        let find = fetched.find_result.as_ref().expect("find_result expected");
        assert_eq!(find.total_matches, 0);
        assert!(find.certified_absent);
        let staged_path = fetched
            .resources
            .iter()
            .find_map(|r| r.staged_path.as_deref())
            .expect("diagram asset should still be staged on disk");
        assert!(std::path::Path::new(staged_path).exists());
        assert!(!fetched.content.contains(staged_path));

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn credentialed_proxy_disables_auto_cef_escalation_and_rejects_explicit_cef() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use crate::transport::ProxyPolicy;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8800);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();

        let fake_renderer = state_dir.join("pleb-renderer");
        std::fs::write(
            &fake_renderer,
            format!(
                "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL={}\n# PLEB_RENDERER_SANDBOX={}\n# PLEB_RENDERER_POLICY={}\nexit 99\n",
                crate::transport::cef::EXPECTED_PROTOCOL,
                crate::transport::cef::EXPECTED_SANDBOX_CAPABILITY,
                crate::transport::cef::EXPECTED_POLICY_REVISION,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_renderer, std::fs::Permissions::from_mode(0o755)).unwrap();

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let resp = if first.contains("/shell") {
                        let body = "<!doctype html><html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nforbidden".to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            proxy: ProxyPolicy::Explicit(format!("http://u:p@{proxy_addr}")),
            cef_renderer_executable: Some(fake_renderer),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();

        assert!(ctx.cef.is_available());
        assert!(!ctx.cef_usable());

        // Auto mode degrades JS shell to IncompleteShell instead of trying CEF and failing with CefUnavailable.
        let shell = fetch_document(&ctx, "http://example.test/shell", &FetchOptions::default())
            .await
            .expect("auto mode with credentialed proxy should degrade JS shell to IncompleteShell");
        assert_eq!(shell.content_outcome, ContentOutcome::IncompleteShell);

        // Auto mode maps plain 403 to Blocked(OriginForbidden), never CefUnavailable.
        let err_403 = fetch_document(
            &ctx,
            "http://example.test/forbidden",
            &FetchOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err_403,
                FetchError::Blocked {
                    status: 403,
                    reason: BlockReason::OriginForbidden,
                    ..
                }
            ),
            "expected Blocked(OriginForbidden), got {err_403:?}"
        );

        // Static-first --reveal with plain 403 also preserves Blocked(OriginForbidden).
        let err_reveal_403 = fetch_document(
            &ctx,
            "http://example.test/forbidden",
            &FetchOptions {
                extract: ExtractOptions {
                    reveal: crate::extract::RevealPolicy::Tabs,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err_reveal_403,
                FetchError::Blocked {
                    status: 403,
                    reason: BlockReason::OriginForbidden,
                    ..
                }
            ),
            "expected static-first reveal 403 to preserve Blocked(OriginForbidden), got {err_reveal_403:?}"
        );

        // Explicit --render cef reports CefUnavailable upfront.
        let err_explicit_cef = fetch_document(
            &ctx,
            "http://example.test/shell",
            &FetchOptions {
                render: RenderMode::Cef,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err_explicit_cef, FetchError::CefUnavailable(ref msg) if msg.contains("credential-bearing")),
            "expected CefUnavailable for explicit --render cef, got {err_explicit_cef:?}"
        );

        proxy_server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn transcript_enrichment_propagates_incompleteness_and_suppresses_find_headings() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8850);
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
                    let (ct, body): (&str, Vec<u8>) = match path {
                        "/clean" => (
                            "text/html; charset=utf-8",
                            b"<!doctype html><html><head><title>Talk</title></head><body><main><h1>Keynote</h1><p>Opening remarks.</p><video><track kind=\"captions\" label=\"English\" src=\"/clean.vtt\"></video></main></body></html>".to_vec(),
                        ),
                        "/clean.vtt" => (
                            "text/vtt; charset=utf-8",
                            b"WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nDistributed consensus details.\n".to_vec(),
                        ),
                        "/lossy" => (
                            "text/html; charset=utf-8",
                            b"<!doctype html><html><head><title>Talk</title></head><body><main><h1>Keynote</h1><p>Opening remarks.</p><video><track kind=\"captions\" label=\"English\" src=\"/lossy.vtt\"></video></main></body></html>".to_vec(),
                        ),
                        "/lossy.vtt" => (
                            "text/vtt; charset=utf-8",
                            b"WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nCorrupt \xFF\xFE caption.\n".to_vec(),
                        ),
                        _ => ("text/plain", b"not found".to_vec()),
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();

        // 1. Clean transcript under --find "Media Transcript" must NOT trigger a synthetic heading hit.
        let no_synthetic = fetch_document(
            &ctx,
            &format!("http://{addr}/clean"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    find: Some("Media Transcript".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let find_none = no_synthetic.find_result.as_ref().unwrap();
        assert_eq!(find_none.total_matches, 0);
        assert!(find_none.certified_absent);

        // 2. Real transcript text is still searchable under --find.
        let real_hit = fetch_document(
            &ctx,
            &format!("http://{addr}/clean"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    find: Some("Distributed consensus".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(real_hit.find_result.as_ref().unwrap().total_matches, 1);

        // 3. Lossy transcript propagates source_incomplete so --find refuses to certify absence.
        let lossy = fetch_document(
            &ctx,
            &format!("http://{addr}/lossy"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    find: Some("missing_phrase".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let find_lossy = lossy.find_result.as_ref().unwrap();
        assert!(!find_lossy.complete);
        assert!(!find_lossy.certified_absent);

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn redirected_robots_disallowed_body_challenge_reports_challenge_not_robots() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8900);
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
                    let resp = match path {
                        "/robots.txt" => {
                            let body = "User-agent: *\nDisallow: /blocked/\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/start" => "HTTP/1.1 302 Found\r\nLocation: /blocked/gate\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/blocked/gate" => {
                            // Body-classifiable 403 challenge (no CF-Mitigated header).
                            let body = "<!doctype html><html><head><title>Just a moment...</title></head><body><p>Verify you are human</p></body></html>";
                            format!(
                                "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();

        let err = fetch_document(
            &ctx,
            &format!("http://{addr}/start"),
            &FetchOptions {
                respect_robots: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, FetchError::Challenge { status: 403, .. }),
            "expected Challenge for body-classifiable 403 on redirected robots-disallowed path, got {err:?}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn raw_and_staged_reject_206_and_prioritize_challenges_before_robots_and_downloads() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8950);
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
                    let resp = match path {
                        "/robots.txt" => {
                            let body = "User-agent: *\nDisallow: /blocked/\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/partial" => {
                            let body = "partial bytes";
                            format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/redir-challenge" => "HTTP/1.1 302 Found\r\nLocation: /blocked/interstitial\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/blocked/interstitial" | "/ok-challenge" => {
                            let body = "<!doctype html><html><head><title>Just a moment...</title></head><body><p>Performing security verification</p></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();

        let partial_url = format!("http://{addr}/partial");
        assert!(matches!(
            fetch_raw(&ctx, &partial_url, false).await.unwrap_err(),
            FetchError::HttpError { status: 206, .. }
        ));
        assert!(matches!(
            fetch_staged_asset(&ctx, &partial_url, None, false)
                .await
                .unwrap_err(),
            FetchError::HttpError { status: 206, .. }
        ));

        for (path, respect_robots) in [("/redir-challenge", true), ("/ok-challenge", false)] {
            let target = format!("http://{addr}{path}");
            assert!(
                matches!(
                    fetch_raw(&ctx, &target, respect_robots).await.unwrap_err(),
                    FetchError::Challenge { status: 200, .. }
                ),
                "fetch_raw must classify {path} as Challenge"
            );
            assert!(
                matches!(
                    fetch_staged_asset(&ctx, &target, None, respect_robots)
                        .await
                        .unwrap_err(),
                    FetchError::Challenge { status: 200, .. }
                ),
                "fetch_staged_asset must classify {path} as Challenge"
            );
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn missing_partial_or_empty_selected_transcript_marks_source_incomplete() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(8970);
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
                    let (status, ct, body) = match path {
                        "/page-404" => (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/missing.vtt\"></video><p>Summary.</p></main></body></html>",
                        ),
                        "/page-206" => (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/partial.vtt\"></video><p>Summary.</p></main></body></html>",
                        ),
                        "/page-empty" => (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/empty.vtt\"></video><p>Summary.</p></main></body></html>",
                        ),
                        "/missing.vtt" => ("404 Not Found", "text/plain", "not found"),
                        "/partial.vtt" => (
                            "206 Partial Content",
                            "text/vtt; charset=utf-8",
                            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nTruncated cue.\n",
                        ),
                        "/empty.vtt" => ("200 OK", "text/vtt; charset=utf-8", ""),
                        _ => ("404 Not Found", "text/plain", "not found"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
            ..Default::default()
        })
        .unwrap();

        for page_path in ["/page-404", "/page-206", "/page-empty"] {
            let out = fetch_document(
                &ctx,
                &format!("http://{addr}{page_path}"),
                &FetchOptions {
                    resources: ResourcePolicy::Transcripts,
                    extract: ExtractOptions {
                        find: Some("absent_phrase".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let find = out.find_result.as_ref().unwrap();
            assert!(
                !find.complete && !find.certified_absent,
                "{page_path} must mark source_incomplete and refuse certified_absent: {find:?}"
            );
            assert!(
                !out.content.contains("Truncated cue."),
                "{page_path} must not inline partial HTTP 206 transcript bytes"
            );
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn browser_rendered_html_with_windows_1252_meta_preserves_utf8() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use crate::transport::cef::CefRenderResult;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SEQ: AtomicUsize = AtomicUsize::new(8990);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            no_web_bot_auth: true,
            use_daemon: false,
            ..Default::default()
        })
        .unwrap();

        let url = "https://example.org/cafe";
        let html = "<html><head><meta charset=\"windows-1252\"></head><body><main><p>Café</p></main></body></html>";
        let page = acquire::classify_cef_result(
            &ctx,
            url,
            CefRenderResult {
                html: html.to_string(),
                final_url: url.to_string(),
                status_code: 200,
                capture_meta: Default::default(),
                diagnostic_headers: Default::default(),
            },
            None,
            false,
        )
        .unwrap();
        assert!(page.body_is_utf8);
        assert_eq!(page.content_type.as_deref(), Some("text/html"));

        let nav = extract_and_finalize_page_with_links(
            &ctx,
            url,
            page,
            &FetchOptions {
                extract: ExtractOptions {
                    find: Some("Café".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
            Instant::now(),
            false,
        )
        .await
        .unwrap();
        assert!(
            nav.output.content.contains("Café") && !nav.output.content.contains("CafÃ©"),
            "rendered DOM HTML must not be double-decoded as windows-1252: {}",
            nav.output.content
        );
        let find = nav.output.find_result.as_ref().unwrap();
        assert_eq!(find.total_matches, 1);
        assert!(!find.certified_absent);

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn transcript_rejects_html_and_non_caption_200_while_preserving_plain_webvtt() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(9020);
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
                    let (ct, body) = match path {
                        "/page-html" => (
                            "text/html; charset=utf-8",
                            "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/empty.vtt\"></video><p>Summary.</p></main></body></html>",
                        ),
                        "/empty.vtt" => (
                            "text/html; charset=utf-8",
                            "<html><body>Sign in to view captions</body></html>",
                        ),
                        "/page-plain-bad" => (
                            "text/html; charset=utf-8",
                            "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/plain-bad.vtt\"></video><p>Summary.</p></main></body></html>",
                        ),
                        "/plain-bad.vtt" => ("text/plain; charset=utf-8", "Sign in to view captions"),
                        "/page-plain-vtt" => (
                            "text/html; charset=utf-8",
                            "<html><body><main><h1>Talk</h1><video><track kind=\"captions\" src=\"/plain.vtt\"></video><p>Summary.</p></main></body></html>",
                        ),
                        "/plain.vtt" => (
                            "text/plain; charset=utf-8",
                            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nGenuine plain VTT caption.\n",
                        ),
                        _ => ("text/plain", "not found"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
            ..Default::default()
        })
        .unwrap();

        for bad_path in ["/page-html", "/page-plain-bad"] {
            let out = fetch_document(
                &ctx,
                &format!("http://{addr}{bad_path}"),
                &FetchOptions {
                    resources: ResourcePolicy::Transcripts,
                    extract: ExtractOptions {
                        find: Some("absent_phrase".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let find = out.find_result.as_ref().unwrap();
            assert!(
                !find.complete && !find.certified_absent,
                "{bad_path} must stay incomplete and uncertified: {find:?}"
            );
            assert!(!out.content.contains("Sign in to view captions"));
        }

        let plain_ok = fetch_document(
            &ctx,
            &format!("http://{addr}/page-plain-vtt"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    find: Some("absent_phrase".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let find_ok = plain_ok.find_result.as_ref().unwrap();
        assert!(find_ok.complete && find_ok.certified_absent);

        let plain_hit = fetch_document(
            &ctx,
            &format!("http://{addr}/page-plain-vtt"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(plain_hit.content.contains("Genuine plain VTT caption."));

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn http_429_html_challenge_fails_immediately_while_ordinary_429_retries() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        static SEQ: AtomicUsize = AtomicUsize::new(9040);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();

        let challenge_hits = Arc::new(AtomicUsize::new(0));
        let plain_hits = Arc::new(AtomicUsize::new(0));
        let html_rate_hits = Arc::new(AtomicUsize::new(0));
        let ch_count = Arc::clone(&challenge_hits);
        let pl_count = Arc::clone(&plain_hits);
        let hr_count = Arc::clone(&html_rate_hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let ch_count = Arc::clone(&ch_count);
                let pl_count = Arc::clone(&pl_count);
                let hr_count = Arc::clone(&hr_count);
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
                    let (status, extra_hdr, ct, body) = match path {
                        "/challenge-429" => {
                            ch_count.fetch_add(1, Ordering::SeqCst);
                            (
                                "429 Too Many Requests",
                                "Retry-After: 0\r\n",
                                "text/html; charset=utf-8",
                                "<html><body><p>Verify you are human. Complete the challenge below.</p></body></html>",
                            )
                        }
                        "/rate-429" => {
                            if pl_count.fetch_add(1, Ordering::SeqCst) == 0 {
                                (
                                    "429 Too Many Requests",
                                    "Retry-After: 0\r\n",
                                    "application/json",
                                    r#"{"error":"rate_limited"}"#,
                                )
                            } else {
                                (
                                    "200 OK",
                                    "",
                                    "text/html; charset=utf-8",
                                    "<html><body><main><h1>Recovered</h1><p>Retried cleanly.</p></main></body></html>",
                                )
                            }
                        }
                        "/html-rate-429" => {
                            if hr_count.fetch_add(1, Ordering::SeqCst) == 0 {
                                (
                                    "429 Too Many Requests",
                                    "Retry-After: 0\r\n",
                                    "text/html; charset=utf-8",
                                    "<html><body><h1>Too Many Requests</h1><p>Please slow down.</p></body></html>",
                                )
                            } else {
                                (
                                    "200 OK",
                                    "",
                                    "text/html; charset=utf-8",
                                    "<html><body><main><h1>Recovered HTML</h1><p>Retried cleanly.</p></main></body></html>",
                                )
                            }
                        }
                        _ => ("404 Not Found", "", "text/plain", "not found"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\n{extra_hdr}Content-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
            ..Default::default()
        })
        .unwrap();

        let err = fetch_document(
            &ctx,
            &format!("http://{addr}/challenge-429"),
            &FetchOptions {
                render: RenderMode::Cronet,
                ..Default::default()
            },
        )
        .await
        .expect_err("HTML verification 429 must fail immediately as Challenge");
        assert!(
            matches!(err, FetchError::Challenge { status: 429, .. }),
            "expected Challenge(429), got {err:?}"
        );
        assert_eq!(
            challenge_hits.load(Ordering::SeqCst),
            1,
            "429 challenge must NOT be retried"
        );

        let ok_plain = fetch_document(
            &ctx,
            &format!("http://{addr}/rate-429"),
            &FetchOptions {
                render: RenderMode::Cronet,
                ..Default::default()
            },
        )
        .await
        .expect("ordinary JSON 429 with Retry-After: 0 must retry and succeed");
        assert!(ok_plain.content.contains("Retried cleanly."));
        assert_eq!(plain_hits.load(Ordering::SeqCst), 2);

        let ok_html = fetch_document(
            &ctx,
            &format!("http://{addr}/html-rate-429"),
            &FetchOptions {
                render: RenderMode::Cronet,
                ..Default::default()
            },
        )
        .await
        .expect("ordinary HTML 429 without challenge must retry and succeed");
        assert!(ok_html.content.contains("Recovered HTML"));
        assert_eq!(html_rate_hits.load(Ordering::SeqCst), 2);

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn download_probe_handles_untyped_zip_large_html_and_200_challenges() {
        let make_resp = |status: u16, content_type: Option<&str>, body: Vec<u8>| {
            crate::transport::HttpResponse {
                status,
                final_url: "https://example.org/asset".to_string(),
                content_type: content_type.map(str::to_string),
                link_header: None,
                location_header: None,
                set_cookies: Vec::new(),
                diagnostics: Default::default(),
                cache_evidence: Default::default(),
                body,
            }
        };

        // 1. Untyped ZIP 200 skips HTML/DOM inspection cleanly.
        let mut zip_bytes = b"PK\x03\x04\x14\x00\x00\x00\x08\x00".to_vec();
        zip_bytes.extend_from_slice(&vec![0xAA; 64 * 1024]);
        assert!(acquire::reject_download_probe_challenge(&make_resp(200, None, zip_bytes)).is_ok());

        // 2. Body-only 200 HTML challenge still fails with FetchError::Challenge.
        let challenge_html =
            b"<html><body><p>Verify you are human. Complete the challenge below.</p></body></html>"
                .to_vec();
        let err = acquire::reject_download_probe_challenge(&make_resp(
            200,
            Some("text/html; charset=utf-8"),
            challenge_html,
        ))
        .expect_err("200 HTML challenge must fail");
        assert!(matches!(err, FetchError::Challenge { status: 200, .. }));

        // 3. Large (>2 MiB) legitimate HTML passes cleanly without DOM parsing.
        let mut huge_html = String::with_capacity(2_200_000);
        huge_html.push_str("<!doctype html><html><body><main>");
        while huge_html.len() < 2_100_000 {
            huge_html.push_str("<p>Legitimate technical documentation paragraph content.</p>");
        }
        huge_html.push_str("</main></body></html>");
        assert!(acquire::reject_download_probe_challenge(&make_resp(
            200,
            Some("text/html; charset=utf-8"),
            huge_html.into_bytes(),
        ))
        .is_ok());

        // 4. Legitimate article mentioning CAPTCHA/challenge phrases stays Ok (no false positive).
        let prose = "Modern anti-bot engineering compares cryptographic attestation against interactive challenges. ".repeat(12);
        let article = format!(
            "<!doctype html><html><body><main><article><h1>Verify you are human</h1>\
             <p>When a site asks you to complete the challenge below, inspect headers.</p>\
             <p>{prose}</p></article></main></body></html>"
        );
        assert!(acquire::reject_download_probe_challenge(&make_resp(
            200,
            Some("text/html; charset=utf-8"),
            article.into_bytes(),
        ))
        .is_ok());
    }

    #[tokio::test]
    async fn offline_vtt_srt_and_untyped_webvtt_inference_preserves_explicit_html_rejection() {
        let vtt = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n<v Alice>First caption\n";
        let srt = b"1\n00:00:01,000 --> 00:00:02,000\nSubRip caption\n";

        // 1. Extension & URL path mapping for .vtt and .srt.
        assert_eq!(infer_offline_content_type(Some("vtt"), "/"), "text/vtt");
        assert_eq!(
            infer_offline_content_type(None, "/talks/keynote.vtt"),
            "text/vtt"
        );
        assert_eq!(
            infer_offline_content_type(Some("srt"), "/"),
            "application/x-subrip"
        );
        assert_eq!(
            infer_offline_content_type(None, "/talks/keynote.srt"),
            "application/x-subrip"
        );

        // 2. Untyped WEBVTT signature is inferred as text/vtt before text/html fallback,
        //    while positive HTML prefixes and .html/.csv extensions are never hijacked.
        assert_eq!(
            infer_offline_content_type_for_bytes(None, "/", vtt),
            "text/vtt"
        );
        assert_eq!(
            infer_offline_content_type_for_bytes(None, "/", b"\xEF\xBB\xBFWEBVTT\r\n"),
            "text/vtt"
        );
        assert_eq!(
            infer_offline_content_type_for_bytes(
                None,
                "/",
                b"<!doctype html><html><body>WEBVTT</body></html>"
            ),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            infer_offline_content_type_for_bytes(Some("html"), "/", vtt),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            infer_offline_content_type_for_bytes(None, "/page.html", vtt),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            infer_offline_content_type_for_bytes(Some("csv"), "/", b"WEBVTT\na\nb\n"),
            "text/csv"
        );

        // 3. Offline extraction via .vtt URL and untyped stdin both preserve <v Alice> for --find.
        let find_alice = ExtractOptions {
            find: Some("Alice".into()),
            ..Default::default()
        };
        for (url_str, ct) in [
            (
                "https://example.org/talk.vtt",
                infer_offline_content_type_for_bytes(None, "/talk.vtt", vtt),
            ),
            (
                "https://example.org/captions",
                infer_offline_content_type_for_bytes(None, "/captions", vtt),
            ),
        ] {
            let parsed = url::Url::parse(url_str).unwrap();
            let res = extract_offline_bytes(vtt, &parsed, ct.to_string(), &find_alice, false, None)
                .await
                .ok()
                .expect("offline VTT extraction must succeed");
            assert_eq!(res.content_type, "text/vtt");
            let find = res.document.find_result.as_ref().unwrap();
            assert_eq!(find.total_matches, 1, "url={url_str} find={find:?}");
            assert!(!find.certified_absent);
            assert!(find.complete);
        }

        // 4. Offline .srt extraction cleans timestamps.
        let srt_url = url::Url::parse("https://example.org/talk.srt").unwrap();
        let srt_ct = infer_offline_content_type_for_bytes(None, srt_url.path(), srt);
        let srt_res = extract_offline_bytes(
            srt,
            &srt_url,
            srt_ct.to_string(),
            &ExtractOptions::default(),
            false,
            None,
        )
        .await
        .ok()
        .expect("offline SRT extraction must succeed");
        assert_eq!(srt_res.document.content, "[00:01] SubRip caption");

        // 5. Explicitly declared text/html and positive HTML prefix on .vtt are NOT parsed as VTT.
        let explicit_html = extract_offline_bytes(
            vtt,
            &url::Url::parse("https://example.org/talk.vtt").unwrap(),
            "text/html".to_string(),
            &find_alice,
            false,
            None,
        )
        .await
        .ok()
        .expect("explicit text/html stays HTML");
        assert_eq!(
            explicit_html
                .document
                .find_result
                .as_ref()
                .unwrap()
                .total_matches,
            0,
            "explicit text/html must not parse <v Alice> as a WebVTT speaker"
        );
        let disguised_html = extract_offline_bytes(
            b"<html><body><h1>Sign in</h1></body></html>",
            &url::Url::parse("https://example.org/talk.vtt").unwrap(),
            "text/vtt".to_string(),
            &ExtractOptions::default(),
            false,
            None,
        )
        .await
        .ok()
        .expect("positive HTML prefix overrides .vtt");
        assert!(disguised_html.content_type.starts_with("text/html"));
        assert!(disguised_html.document.content.contains("Sign in"));
    }

    #[tokio::test]
    async fn transcript_subresource_stages_real_json3_and_xml_mimes_and_rejects_non_captions() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-transcript-stage-mime",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        ensure_private_dir(&state_dir).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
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
                    let (ct, body) = match path {
                        "/page" => (
                            "text/html; charset=utf-8",
                            r#"<html><body><main><h1>Talk</h1>
                                <video>
                                    <track kind="captions" src="/captions.vtt" label="JSON3">
                                    <track kind="captions" src="/timedtext.vtt" label="XML">
                                    <track kind="captions" src="/bad.vtt" label="Bad">
                                </video>
                                <p>Summary.</p></main></body></html>"#,
                        ),
                        "/captions.vtt" => (
                            "text/plain; charset=utf-8",
                            r#"{"events":[{"tStartMs":1200,"segs":[{"utf8":"JSON3 staged caption"}]}]}"#,
                        ),
                        "/timedtext.vtt" => (
                            "text/xml; charset=utf-8",
                            r#"<?xml version="1.0"?><transcript><text start="2.0" dur="1.0">XML staged caption</text></transcript>"#,
                        ),
                        "/bad.vtt" => ("text/plain; charset=utf-8", "Not a caption payload"),
                        _ => ("text/plain", "not found"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
            ..Default::default()
        })
        .unwrap();

        let out = fetch_document(
            &ctx,
            &format!("http://{addr}/page"),
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                stage_resources: vec![
                    format!("http://{addr}/captions.vtt"),
                    format!("http://{addr}/timedtext.vtt"),
                    format!("http://{addr}/bad.vtt"),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(out.content.contains("[00:01] JSON3 staged caption"));
        assert!(out.content.contains("[00:02] XML staged caption"));
        assert!(!out.content.contains("Not a caption payload"));

        let json3_res = out
            .resources
            .iter()
            .find(|r| r.url.ends_with("/captions.vtt"))
            .expect("json3 resource");
        assert_eq!(
            json3_res.content_type.as_deref(),
            Some("application/json"),
            "JSON3 caption must record real MIME: {json3_res:?}"
        );
        assert!(
            json3_res
                .staged_path
                .as_deref()
                .is_some_and(|p| p.ends_with(".json")),
            "JSON3 caption must stage with .json extension: {json3_res:?}"
        );

        let xml_res = out
            .resources
            .iter()
            .find(|r| r.url.ends_with("/timedtext.vtt"))
            .expect("xml resource");
        assert_eq!(xml_res.content_type.as_deref(), Some("text/xml"));
        assert!(
            xml_res
                .staged_path
                .as_deref()
                .is_some_and(|p| p.ends_with(".xml")),
            "XML caption must stage with .xml extension: {xml_res:?}"
        );

        let bad_res = out
            .resources
            .iter()
            .find(|r| r.url.ends_with("/bad.vtt"))
            .expect("bad resource");
        assert!(
            bad_res.staged_path.is_none(),
            "non-caption 200 payload must not be staged: {bad_res:?}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn public_evidence_capture_429_no_store_challenge_precedes_refusal() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-evidence-429-precedence",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        ensure_private_dir(&state_dir).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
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
                    let reply = match path {
                        "/robots.txt" => {
                            let body = "User-agent: *\nAllow: /\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/challenge-429" => {
                            let body = "<html><head><title>Verify you are human</title></head><body><p>Verify you are human. Complete the challenge below.</p></body></html>";
                            format!(
                                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/plain-429" => {
                            let body = "<html><body><h1>429 Too Many Requests</h1><p>Please slow down.</p></body></html>";
                            format!(
                                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            use_daemon: false,
            no_web_bot_auth: true,
            allow_local_mcp_batch_for_tests: true,
            allow_local_page_cache_for_tests: true,
            ..Default::default()
        })
        .unwrap();

        let challenge_req = PublicFetchRequest::new(
            &ctx,
            &format!("http://{addr}/challenge-429"),
            FetchOptions {
                public_only: false,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let ch_err = acquire_public_representation_for_evidence(&ctx, &challenge_req)
            .await
            .expect_err("429 + no-store + verification HTML must classify as Challenge");
        assert!(
            matches!(ch_err, FetchError::Challenge { status: 429, .. }),
            "expected Challenge(status=429), got {ch_err:?}"
        );
        assert_eq!(ch_err.exit_code(), 2);

        let plain_req = PublicFetchRequest::new(
            &ctx,
            &format!("http://{addr}/plain-429"),
            FetchOptions {
                public_only: false,
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let plain_err = acquire_public_representation_for_evidence(&ctx, &plain_req)
            .await
            .expect_err("plain 429 + no-store must retain public capture refusal");
        assert!(
            matches!(plain_err, FetchError::InvalidInput(ref msg) if msg.contains("no_store")),
            "expected public capture no_store refusal, got {plain_err:?}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn stale_markdown_mirror_rediscovers_via_html_and_preserves_source_literal_isolation() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use crate::policy::SourceMode;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-stale-mirror-literal",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        ensure_private_dir(&state_dir).unwrap();

        let guide_hits = Arc::new(AtomicUsize::new(0));
        let md_hits = Arc::new(AtomicUsize::new(0));
        let md_markdown_accepts = Arc::new(AtomicUsize::new(0));
        let guide_hits_srv = Arc::clone(&guide_hits);
        let md_hits_srv = Arc::clone(&md_hits);
        let md_accept_srv = Arc::clone(&md_markdown_accepts);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let guide_hits = Arc::clone(&guide_hits_srv);
                let md_hits = Arc::clone(&md_hits_srv);
                let md_markdown_accepts = Arc::clone(&md_accept_srv);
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
                    let accepts_markdown = req.lines().any(|l| {
                        let lower = l.to_ascii_lowercase();
                        lower.starts_with("accept:") && lower.contains("text/markdown")
                    });
                    let reply = match path {
                        "/guide" => {
                            guide_hits.fetch_add(1, Ordering::SeqCst);
                            let body = "<html><head><title>HTML Guide</title><link rel=\"alternate\" type=\"text/markdown\" href=\"/guide.md\"></head><body><main><h1>HTML Guide</h1><p>Original HTML guide content.</p></main></body></html>";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/guide.md" => {
                            if accepts_markdown {
                                md_markdown_accepts.fetch_add(1, Ordering::SeqCst);
                            }
                            let hit = md_hits.fetch_add(1, Ordering::SeqCst);
                            if hit == 0 {
                                let body = "# Markdown Guide v1\n\nMirror body version one.\n";
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nCache-Control: public, max-age=0\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            } else {
                                let body = "# Markdown Guide v2\n\nMirror body version two.\n";
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nCache-Control: public, max-age=300\r\nETag: \"v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            use_daemon: false,
            no_web_bot_auth: true,
            allow_local_page_cache_for_tests: true,
            ..Default::default()
        })
        .unwrap();

        let guide_url = format!("http://{addr}/guide");

        // 1. Initial auto fetch: /guide advertises /guide.md (max-age=0, ETag "v1").
        let first = fetch_document(&ctx, &guide_url, &FetchOptions::default())
            .await
            .unwrap();
        assert_eq!(first.strategy, "markdown_mirror");
        assert!(first.content.contains("Mirror body version one."));

        // 2. Repeat auto fetch: stale markdown_mirror must rediscover through /guide
        //    rather than conditionally revalidating /guide.md under the HTML cache key.
        let second = fetch_document(&ctx, &guide_url, &FetchOptions::default())
            .await
            .unwrap();
        assert_eq!(second.strategy, "markdown_mirror");
        assert_eq!(
            second.representation_url.as_deref(),
            Some(format!("http://{addr}/guide.md").as_str())
        );
        assert!(second.content.contains("Mirror body version two."));
        assert_eq!(
            guide_hits.load(Ordering::SeqCst),
            2,
            "stale markdown_mirror must re-fetch /guide HTML to rediscover the mirror"
        );
        assert_eq!(
            md_markdown_accepts.load(Ordering::SeqCst),
            2,
            "/guide.md must only be fetched via mirror rediscovery (Accept: text/markdown), never via HTML key revalidation"
        );

        // 3. `--source literal` fetch of /guide MUST return the HTML page, NOT the cached Markdown mirror.
        let literal = fetch_document(
            &ctx,
            &guide_url,
            &FetchOptions {
                source: SourceMode::Literal,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_ne!(literal.strategy, "markdown_mirror");
        assert!(
            literal.content.contains("Original HTML guide content."),
            "expected literal HTML content, got: {}",
            literal.content
        );
        assert!(
            !literal.content.contains("Mirror body version two."),
            "literal fetch must not serve markdown mirror bytes: {}",
            literal.content
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn inlined_transcript_escapes_md_link_brackets_for_find_while_preserving_text_and_staging(
    ) {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use crate::extract::OutputFormat;
        use crate::policy::ResourcePolicy;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-transcript-md-escape",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        ensure_private_dir(&state_dir).unwrap();

        let raw_vtt =
            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nDispatch via callbacks[i](payload) now.\n";
        let vtt_body = raw_vtt.to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let vtt_body = vtt_body.clone();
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
                    let (ct, body) = match path {
                        "/video" => (
                            "text/html; charset=utf-8",
                            r#"<html><body><main><h1>Talk</h1><video><track kind="captions" src="/talk.vtt" label="English"></video><p>Intro.</p></main></body></html>"#,
                        ),
                        "/talk.vtt" => ("text/vtt; charset=utf-8", vtt_body.as_str()),
                        _ => ("text/plain", "not found"),
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                });
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();
        let url = format!("http://{addr}/video");

        // 1. Markdown + --find payload finds the inlined caption token cleanly.
        let found = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    format: OutputFormat::Markdown,
                    find: Some("payload".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let find = found.find_result.as_ref().expect("find_result");
        assert_eq!(find.total_matches, 1, "expected 1 match, got {find:?}");
        assert!(!find.certified_absent);

        // 2. Markdown without --find escapes the link-forming brackets, while staged raw bytes stay untouched.
        let md = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                stage_resources: vec![format!("http://{addr}/talk.vtt")],
                extract: ExtractOptions {
                    format: OutputFormat::Markdown,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(md.content.contains(r"callbacks\[i\](payload)"));
        let staged_path = md
            .resources
            .iter()
            .find_map(|r| r.staged_path.as_deref())
            .expect("staged transcript path");
        assert_eq!(std::fs::read_to_string(staged_path).unwrap(), raw_vtt);

        // 3. Plain-text output keeps literal unescaped brackets.
        let plain = fetch_document(
            &ctx,
            &url,
            &FetchOptions {
                resources: ResourcePolicy::Transcripts,
                extract: ExtractOptions {
                    format: OutputFormat::Text,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(plain.content.contains("callbacks[i](payload)"));
        assert!(!plain.content.contains(r"callbacks\[i\]"));

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn unified_fetch_error_advice_table_preserves_exits_kinds_and_typed_transport_hints() {
        use crate::arguments::Surface;
        use crate::transport::{
            PublicCaptureDisallowedError, ResponseTooLargeError, TransportError, TransportErrorKind,
        };

        type AdviceCase<'a> = (
            FetchError,
            i32,
            &'a str,
            Option<BlockReason>,
            &'a str,
            &'a str,
        );
        let cases: Vec<AdviceCase<'_>> = vec![
            (
                FetchError::InvalidInput("bad arg".into()),
                6,
                "invalid_input",
                None,
                recovery_hint("invalid_input"),
                recovery_hint("invalid_input"),
            ),
            (
                FetchError::InvalidUrl("bad url".into()),
                6,
                "invalid_url",
                None,
                recovery_hint("invalid_url"),
                recovery_hint("invalid_url"),
            ),
            (
                FetchError::RobotsDisallowed {
                    host: "example.com".into(),
                    url: "https://example.com/private".into(),
                },
                2,
                "robots_disallowed",
                None,
                recovery_hint("robots_disallowed"),
                recovery_hint("robots_disallowed"),
            ),
            (
                FetchError::Blocked {
                    url: "https://example.com/app".into(),
                    status: 401,
                    reason: BlockReason::LoginWall,
                    detail: "login required".into(),
                },
                2,
                "blocked",
                Some(BlockReason::LoginWall),
                recovery_hint("blocked"),
                recovery_hint("blocked"),
            ),
            (
                FetchError::Challenge {
                    url: "https://example.com/".into(),
                    status: 403,
                    block_reason: BlockReason::BotChallenge,
                    reason: "turnstile".into(),
                },
                2,
                "challenge",
                Some(BlockReason::BotChallenge),
                recovery_hint("challenge"),
                recovery_hint("challenge"),
            ),
            (
                FetchError::HttpError {
                    url: "https://example.com/missing".into(),
                    status: 404,
                },
                3,
                "http_error",
                None,
                NOT_FOUND_HINT,
                NOT_FOUND_HINT,
            ),
            (
                FetchError::HttpError {
                    url: "https://example.com/err".into(),
                    status: 500,
                },
                3,
                "http_error",
                None,
                recovery_hint("http_error"),
                recovery_hint("http_error"),
            ),
            (
                FetchError::UnsupportedContentType {
                    url: "https://example.com/file.bin".into(),
                    content_type: Some("application/octet-stream".into()),
                    byte_count: 100,
                    reason: UnsupportedContentReason::BinaryPayload,
                },
                5,
                "unsupported_content_type",
                None,
                CLI_UNSUPPORTED_CONTENT_HINT,
                recovery_hint("unsupported_content_type"),
            ),
            (
                FetchError::UnsupportedContentType {
                    url: "https://example.com/file.bin".into(),
                    content_type: Some("text/html".into()),
                    byte_count: 100,
                    reason: UnsupportedContentReason::DownloadTypeMismatch,
                },
                5,
                "unsupported_content_type",
                None,
                recovery_hint("unsupported_content_type"),
                recovery_hint("unsupported_content_type"),
            ),
            (
                FetchError::DigestMismatch {
                    expected: "aaa".into(),
                    actual: "bbb".into(),
                },
                8,
                "digest_mismatch",
                None,
                recovery_hint("digest_mismatch"),
                recovery_hint("digest_mismatch"),
            ),
            (
                FetchError::ResponseTooLarge {
                    url: "https://example.com/big".into(),
                    limit_bytes: 1024,
                },
                8,
                "response_too_large",
                None,
                recovery_hint("response_too_large"),
                recovery_hint("response_too_large"),
            ),
            (
                FetchError::CefUnavailable("missing".into()),
                8,
                "cef_unavailable",
                None,
                recovery_hint("cef_unavailable"),
                recovery_hint("cef_unavailable"),
            ),
            (
                FetchError::CdpUnavailable("unreachable".into()),
                8,
                "cdp_unavailable",
                None,
                recovery_hint("cdp_unavailable"),
                recovery_hint("cdp_unavailable"),
            ),
            (
                FetchError::Timeout {
                    url: "https://example.com/slow".into(),
                    detail: "timed out".into(),
                },
                7,
                "timeout",
                None,
                recovery_hint("timeout"),
                recovery_hint("timeout"),
            ),
            // Typed TransportErrorKind overrides: never misguide with generic connectivity advice.
            (
                FetchError::Transport(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::InvalidSelector,
                    "arbitrary message text",
                ))),
                1,
                "transport",
                None,
                CLI_INVALID_SELECTOR_HINT,
                MCP_INVALID_SELECTOR_HINT,
            ),
            (
                FetchError::Transport(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::RedirectBlocked,
                    "arbitrary message text",
                ))),
                1,
                "transport",
                None,
                REDIRECT_BLOCKED_HINT,
                REDIRECT_BLOCKED_HINT,
            ),
            (
                FetchError::Transport(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::Canceled,
                    "arbitrary message text",
                ))),
                1,
                "transport",
                None,
                CANCELED_HINT,
                CANCELED_HINT,
            ),
            (
                FetchError::Transport(anyhow::Error::new(PublicCaptureDisallowedError::new(
                    crate::policy::page_cache::PublicCaptureRefusal::Private,
                    Some("text/html"),
                ))),
                1,
                "transport",
                None,
                PUBLIC_CAPTURE_DISALLOWED_HINT,
                PUBLIC_CAPTURE_DISALLOWED_HINT,
            ),
            (
                FetchError::Transport(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::ProtocolMismatch,
                    "version mismatch",
                ))),
                1,
                "transport",
                None,
                PROTOCOL_MISMATCH_HINT,
                PROTOCOL_MISMATCH_HINT,
            ),
            (
                FetchError::Transport(anyhow::Error::new(ResponseTooLargeError {
                    limit_bytes: 512,
                })),
                8,
                "transport",
                None,
                recovery_hint("response_too_large"),
                recovery_hint("response_too_large"),
            ),
            (
                FetchError::Transport(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::Network,
                    "connection reset",
                ))),
                7,
                "transport",
                None,
                recovery_hint("transport"),
                recovery_hint("transport"),
            ),
            (
                FetchError::Transport(anyhow::anyhow!("untyped internal error")),
                1,
                "transport",
                None,
                recovery_hint("transport"),
                recovery_hint("transport"),
            ),
        ];

        for (err, expected_exit, expected_kind, expected_reason, expected_cli, expected_mcp) in
            cases
        {
            assert_eq!(err.exit_code(), expected_exit, "exit_code for {err:?}");
            assert_eq!(err.kind(), expected_kind, "kind for {err:?}");
            assert_eq!(err.block_reason(), expected_reason, "reason for {err:?}");
            assert_eq!(
                fetch_error_advice(&err, false, Surface::CliFetch),
                expected_cli,
                "cli advice for {err:?}"
            );
            assert_eq!(
                fetch_error_advice(&err, false, Surface::McpFetch),
                expected_mcp,
                "mcp advice for {err:?}"
            );
        }

        // Changing diagnostic text while holding TransportErrorKind fixed never alters advice or exit.
        let sel_a = FetchError::Transport(anyhow::Error::new(TransportError::new(
            TransportErrorKind::InvalidSelector,
            "connection timed out pretending to be network",
        )));
        let sel_b = FetchError::Transport(anyhow::Error::new(TransportError::new(
            TransportErrorKind::InvalidSelector,
            "completely different text",
        )));
        assert_eq!(sel_a.exit_code(), sel_b.exit_code());
        assert_eq!(
            fetch_error_advice(&sel_a, false, Surface::McpFetch),
            MCP_INVALID_SELECTOR_HINT
        );
        assert_eq!(
            fetch_error_advice(&sel_b, false, Surface::McpFetch),
            MCP_INVALID_SELECTOR_HINT
        );

        // Authenticated LoginWall switches to AUTH_LOGIN_WALL_HINT; other authenticated blocks do not.
        let login = FetchError::Blocked {
            url: "https://app.example.com".into(),
            status: 401,
            reason: BlockReason::LoginWall,
            detail: "expired".into(),
        };
        assert_eq!(
            fetch_error_advice(&login, true, Surface::CliFetch),
            AUTH_LOGIN_WALL_HINT
        );
        assert_eq!(
            fetch_error_advice(&login, false, Surface::CliFetch),
            recovery_hint("blocked")
        );
    }

    #[tokio::test]
    async fn http_406_markdown_negotiation_challenge_exits_2_without_retry() {
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = "<!doctype html><html><head><title>Just a moment...</title></head><body><div id=\"cf-wrapper\">Checking your browser before accessing example.com.</div></body></html>";
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 406 Not Acceptable\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        static SEQ: AtomicUsize = AtomicUsize::new(9200);
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state_dir.clone(),
            use_daemon: false,
            no_web_bot_auth: true,
            ..Default::default()
        })
        .unwrap();

        let err = fetch_document(
            &ctx,
            &format!("http://{addr}/article"),
            &FetchOptions {
                render: RenderMode::Cronet,
                ..Default::default()
            },
        )
        .await
        .expect_err("HTTP 406 challenge body must abort with FetchError::Challenge");
        assert_eq!(err.exit_code(), 2, "expected exit code 2, got {err:?}");
        assert!(matches!(err, FetchError::Challenge { status: 406, .. }));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "HTTP 406 challenge must not retry without Accept: text/markdown"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
