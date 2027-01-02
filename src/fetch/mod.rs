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

fn distinct_clean_representation(
    final_url: &str,
    representation_url: Option<&str>,
) -> Option<(String, String)> {
    let rep = representation_url?;
    let clean_final = final_url.replace(['\r', '\n'], " ");
    let clean_rep = rep.replace(['\r', '\n'], " ");
    (clean_rep != clean_final).then_some((clean_final, clean_rep))
}

/// Relationship between a delivered `representation_url` and the canonical publisher `final_url`
/// (`docs/89` §5.3). Prevents metadata APIs or partial feeds from being mislabeled as mirrors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepresentationRelation {
    EquivalentMirror,
    RawSource,
    MetadataApi,
    PartialFeed,
}

/// Classify the representation relationship for an acquisition `strategy`.
pub fn representation_relation(strategy: &str) -> RepresentationRelation {
    match strategy {
        "raw_source" => RepresentationRelation::RawSource,
        "structured_api" => RepresentationRelation::MetadataApi,
        "feed_rewrite" => RepresentationRelation::PartialFeed,
        _ => RepresentationRelation::EquivalentMirror,
    }
}

/// Formats a concise representation cue when a mirror or alternate representation URL differs
/// from the canonical publisher `final_url`, keeping citations accurate.
pub fn format_representation_line(
    final_url: &str,
    representation_url: Option<&str>,
) -> Option<String> {
    format_representation_line_for_strategy("markdown_mirror", final_url, representation_url)
}

/// Strategy-aware variant of [`format_representation_line`] honoring [`RepresentationRelation`].
pub fn format_representation_line_for_strategy(
    strategy: &str,
    final_url: &str,
    representation_url: Option<&str>,
) -> Option<String> {
    let (_, clean_rep) = distinct_clean_representation(final_url, representation_url)?;
    Some(match representation_relation(strategy) {
        RepresentationRelation::EquivalentMirror => {
            format!("Representation: {clean_rep} (cite canonical URL)")
        }
        RepresentationRelation::RawSource => {
            format!("Representation: {clean_rep} (raw source; cite canonical URL)")
        }
        RepresentationRelation::MetadataApi => {
            format!("Representation: {clean_rep} (metadata API; cite API URL for quoted fields, canonical URL for page)")
        }
        RepresentationRelation::PartialFeed => {
            format!("Representation: {clean_rep} (partial feed; may omit full page/comments)")
        }
    })
}

/// Formats a structured JSON citation cue when `representation_url` differs from canonical
/// `final_url`, discouraging direct fetches or citations of mirror URLs.
pub fn format_representation_note(
    final_url: &str,
    representation_url: Option<&str>,
) -> Option<String> {
    format_representation_note_for_strategy("markdown_mirror", final_url, representation_url)
}

/// Strategy-aware variant of [`format_representation_note`] honoring [`RepresentationRelation`].
pub fn format_representation_note_for_strategy(
    strategy: &str,
    final_url: &str,
    representation_url: Option<&str>,
) -> Option<String> {
    let (clean_final, clean_rep) = distinct_clean_representation(final_url, representation_url)?;
    Some(match representation_relation(strategy) {
        RepresentationRelation::EquivalentMirror => {
            if clean_final.len() <= 240 {
                format!(
                    "Mirror of {clean_final}; fetch and cite canonical URL, not representation_url."
                )
            } else {
                "Mirror representation; fetch and cite canonical final_url (or url), not representation_url."
                    .to_string()
            }
        }
        RepresentationRelation::RawSource => {
            if clean_final.len() <= 240 {
                format!(
                    "Raw source file ({clean_rep}) for {clean_final}; cite canonical URL for the publisher page."
                )
            } else {
                "Raw source representation; cite canonical final_url for the publisher page."
                    .to_string()
            }
        }
        RepresentationRelation::MetadataApi => {
            if clean_final.len() <= 200 && clean_rep.len() <= 200 {
                format!(
                    "Structured API representation ({clean_rep}) escalated from JS shell at {clean_final}; cite {clean_rep} for quoted API fields and {clean_final} for the publisher page. API may omit page README prose."
                )
            } else {
                "Structured API representation escalated from JS shell; cite representation_url for quoted API fields and final_url for the publisher page. API may omit page README prose."
                    .to_string()
            }
        }
        RepresentationRelation::PartialFeed => {
            if clean_final.len() <= 200 && clean_rep.len() <= 200 {
                format!(
                    "Partial feed representation ({clean_rep}) for {clean_final}; feed may omit comments, replies, or full page prose."
                )
            } else {
                "Partial feed representation; feed may omit comments, replies, or full page prose."
                    .to_string()
            }
        }
    })
}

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

use crate::artifacts;
pub use crate::artifacts::StagedArtifact;
use crate::auth::storage_state::{CanonicalOrigin, RequestPurpose, SiteKey};
use crate::extract::{self, ExtractOptions, OutputFormat, ParsedHtml, ResourceKind};
use crate::runtime::{Acquisition, RuntimeContext};
use crate::transport::web_bot_auth::{execute_guarded_get, execute_signed_get, GuardedGetRequest};
use crate::usage::{
    record_failure_async, record_stats_async, sanitize_capture_origin, FailureOp, FetchOutcomeKind,
    PendingFailure, StatsEvent, SurgicalFlags,
};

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
    /// A browser shows the PDF in its viewer, which holds none of its text.
    PdfViewer,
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
            Self::PdfViewer => f.write_str("PDF open in the browser's viewer"),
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
    saved_file: Option<&StagedArtifact>,
) -> String {
    let ct = content_type.unwrap_or("unknown");
    let url = diagnostic_path(url);
    let mut message = match reason {
        UnsupportedContentReason::PdfViewer => {
            format!("the browser's PDF viewer holds none of the text of {url}")
        }
        reason if reason.is_download_rejection() => {
            format!("download rejected ({reason}, {ct}) on {url} ({byte_count} bytes)")
        }
        UnsupportedContentReason::BinaryPayload => {
            format!("unsupported binary content ({ct}) on {url} ({byte_count} bytes)")
        }
        other => format!("unsupported content ({other}, {ct}) on {url} ({byte_count} bytes)"),
    };
    if let Some(file) = saved_file {
        message.push_str(&format!("; saved to {}", file.path.display()));
    }
    message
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

    #[error("{}", format_unsupported_content(url, content_type.as_deref(), *byte_count, *reason, saved_file.as_deref()))]
    UnsupportedContentType {
        url: String,
        content_type: Option<String>,
        byte_count: usize,
        reason: UnsupportedContentReason,
        /// The file itself, for tools that can read it.
        saved_file: Option<Box<StagedArtifact>>,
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

/// Admit CPU work before handing it to the blocking pool. No runtime,
/// browser, storage or network handles are needed for a projection.
async fn run_projection<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, FetchError> + Send + 'static,
) -> Result<T, FetchError> {
    crate::work::admit_cpu()
        .await
        .map_err(projection_worker_error)?
        .run(job)
        .await
        .map_err(projection_worker_error)?
}

/// Move the original bytes into the worker. Classification and digest checks
/// return the same response, including all redirect and custody observations.
async fn inspect_response<T: Send + 'static>(
    response: HttpResponse,
    inspect: impl FnOnce(&HttpResponse) -> Result<T, FetchError> + Send + 'static,
) -> Result<(HttpResponse, T), FetchError> {
    run_projection(move || {
        let result = inspect(&response)?;
        Ok((response, result))
    })
    .await
}

async fn body_digest(bytes: &mut Vec<u8>) -> Result<String, FetchError> {
    // Bound the synchronous fast path to a single small read.
    if bytes.len() <= 16 * 1024 {
        return Ok(sha256_hex(bytes));
    }
    let input = std::mem::take(bytes);
    let (input, digest) = run_projection(move || {
        let digest = sha256_hex(&input);
        Ok((input, digest))
    })
    .await?;
    *bytes = input;
    Ok(digest)
}

fn projection_checkpoint() -> Result<(), FetchError> {
    crate::work::checkpoint().map_err(projection_worker_error)
}

fn projection_worker_error(error: std::io::Error) -> FetchError {
    use crate::transport::{TransportError, TransportErrorKind};
    let (kind, message) = if error.kind() == std::io::ErrorKind::Interrupted {
        (
            TransportErrorKind::Canceled,
            "document projection cancelled",
        )
    } else {
        (
            TransportErrorKind::LoadError,
            "document projection worker unavailable",
        )
    };
    FetchError::Transport(TransportError::new(kind, message).into())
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

    pub fn error_url(&self) -> Option<&str> {
        match self {
            Self::RobotsDisallowed { url, .. }
            | Self::Blocked { url, .. }
            | Self::Challenge { url, .. }
            | Self::HttpError { url, .. }
            | Self::UnsupportedContentType { url, .. }
            | Self::Timeout { url, .. }
            | Self::ResponseTooLarge { url, .. } => Some(url.as_str()),
            _ => None,
        }
    }

    pub fn block_reason(&self) -> Option<BlockReason> {
        match self {
            Self::Blocked { reason, .. } => Some(*reason),
            Self::Challenge { block_reason, .. } => Some(*block_reason),
            _ => None,
        }
    }

    /// The file that a failed read left behind for other tools.
    pub fn saved_file(&self) -> Option<&StagedArtifact> {
        match self {
            Self::UnsupportedContentType { saved_file, .. } => saved_file.as_deref(),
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
    /// Internal guard disabling automatic URL-fragment window-starting (e.g. `--metadata-only`,
    /// `--save-evidence`, `crawl`, or `map`).
    #[doc(hidden)]
    pub suppress_fragment: bool,
    /// Keeps a file that pleb cannot read in `<state_dir>/artifacts/` and names it in the error.
    /// Off for crawls and evidence, which read many pages that nobody asked for by name.
    pub save_unsupported: bool,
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
            suppress_fragment: false,
            save_unsupported: false,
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
        "yaml" | "yml" => Some("application/yaml"),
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

pub(super) fn offline_html_outcome(
    decoded: &str,
    parsed: &mut Option<ParsedHtml>,
) -> ContentOutcome {
    if matches!(
        crate::classify::classify_response_with_parsed(200, true, decoded, parsed),
        crate::classify::ResponseClassification::JavaScriptShell { .. }
    ) {
        ContentOutcome::IncompleteShell
    } else {
        ContentOutcome::Complete
    }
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

fn try_extract_prepared_non_pdf(
    raw_bytes: &[u8],
    utf8_text: Option<&str>,
    parsed_url: &url::Url,
    prepared: &PreparedOfflineInput,
    extract_opts: &ExtractOptions,
    include_resource_manifest: bool,
) -> Option<std::result::Result<OfflineExtractResult, OfflineExtractError>> {
    debug_assert!(
        extract_opts.validate_projection().is_ok(),
        "unvalidated projection"
    );
    (!prepared.is_pdf).then(|| {
        extract_offline_non_pdf_inner(
            raw_bytes,
            utf8_text,
            parsed_url,
            prepared.content_type.clone(),
            prepared.acquired_sha256.clone(),
            extract_opts,
            include_resource_manifest,
        )
    })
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
    try_extract_prepared_non_pdf(
        raw_bytes,
        None,
        parsed_url,
        prepared,
        extract_opts,
        include_resource_manifest,
    )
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
    try_extract_prepared_non_pdf(
        text.as_bytes(),
        Some(text),
        parsed_url,
        prepared,
        extract_opts,
        include_resource_manifest,
    )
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
    let recipe = representation::document_recipe(
        raw_bytes,
        parsed_url,
        Some(parsed_url.to_string()),
        Some(&content_type),
    );
    let (draft, html_outcome) = representation::prepare_representation_draft(
        &recipe,
        raw_bytes,
        Some(&content_type),
        extract_opts,
        representation::RepresentationInputs {
            decoded: utf8_decoded.map(|d| (d, false)),
            override_base_url: Some(parsed_url),
            classify_html_shell: true,
            ..Default::default()
        },
    )
    .map_err(|err| OfflineExtractError::Extract(anyhow::anyhow!(err)))?;
    let content_outcome = html_outcome.unwrap_or(ContentOutcome::Complete);
    let document = draft.finish(
        extract_opts,
        &extract::ProjectionContext::acquired(
            content_outcome == ContentOutcome::Complete,
            Some(acquired_sha256.clone()),
            false,
            include_resource_manifest,
        ),
    );
    Ok(OfflineExtractResult {
        document,
        content_type,
        content_outcome,
        acquired_sha256,
    })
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
        let proj_ctx = extract::ProjectionContext::acquired(
            true,
            Some(prepared.acquired_sha256.clone()),
            false,
            false,
        );
        let pdf_res = extract::pdf::extract_pdf_for_document(
            raw_bytes,
            extract_opts,
            pdf_worker_executable,
            &proj_ctx,
        )
        .await
        .map_err(|worker_err| {
            let reason = pdf_worker_error_reason(worker_err);
            OfflineExtractError::UnsupportedContent(format!(
                "unsupported content ({reason}, application/pdf) in offline extract ({} bytes)",
                raw_bytes.len()
            ))
        })?;
        return Ok(OfflineExtractResult {
            document: pdf_res.document,
            content_type: prepared.content_type.clone(),
            content_outcome: pdf_res.content_outcome,
            acquired_sha256: prepared.acquired_sha256.clone(),
        });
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SavedEvidenceReceipt {
    pub collection: String,
    pub snapshot_id: String,
    pub citation: String,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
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
    pub fragment_matched: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_outcome: Option<crate::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_section: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find_result: Option<crate::extract::FindResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure: Option<extract::structure_view::StructureView>,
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

struct DocMeta<'a> {
    url: &'a str,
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
}

impl FetchOutput {
    /// Whether a browser (CEF or CDP) produced the delivered document.
    pub fn is_browser_rendered(&self) -> bool {
        matches!(self.strategy.as_str(), "cef" | "cdp" | "cdp_attach")
    }

    fn from_document(meta: DocMeta<'_>, document: extract::ExtractedDocument) -> Self {
        Self {
            url: meta.url.to_string(),
            final_url: meta.final_url,
            representation_url: meta.representation_url,
            status_code: meta.status_code,
            content_type: meta.content_type,
            title: document.title,
            author: document.author,
            published_date: document.published_date,
            content_bytes: document.content.len(),
            content: document.content,
            strategy: meta.strategy,
            content_outcome: meta.content_outcome,
            acquired_sha256: meta.acquired_sha256,
            escalated: meta.escalated,
            cached: meta.cached,
            truncated: document.truncated,
            next_offset: document.next_offset,
            feed_ends: document.feed_ends,
            slice_origin: document.slice_origin,
            pre_slice_sections: document.pre_slice_sections,
            timing_ms: meta.start.elapsed().as_millis() as u64,
            focus_outcome: document.focus_outcome,
            focus_section: document.focus_section,
            find_result: document.find_result,
            structure: document.structure_view,
            warning: document.warning,
            fragment_matched: document.fragment_matched,
            omitted_fields: document.omitted_fields,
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
    fragment_matched: Option<&'a str>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    omitted_fields: &'a [String],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus_outcome: Option<crate::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus_section: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    find_result: Option<&'a crate::extract::FindResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structure: Option<&'a extract::structure_view::StructureView>,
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
            structure: res.structure.as_ref(),
            warning: res.warning.as_deref(),
            fragment_matched: res.fragment_matched.as_deref(),
            omitted_fields: &res.omitted_fields,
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
    pub docs_index_hints: Vec<crate::docs_index::DocsIndexHint>,
    pub(crate) raw_bytes: usize,
    pub(crate) completeness: extract::CompletenessFlags,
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

/// One requested projection against a shared single-page acquisition (`docs/89` §4.4).
#[derive(Debug, Clone)]
pub struct SharedProjectionRequest {
    pub url: String,
    pub extract: ExtractOptions,
    /// Optional derived-query `--focus` fallback used only when `extract.fragment`
    /// misses (never re-fetches the origin).
    pub fallback_focus: Option<String>,
    pub metadata_only: bool,
}

impl SharedProjectionRequest {
    /// The options to read with instead if `document` does not have the requested fragment.
    fn fallback_options(&self, document: &extract::ExtractedDocument) -> Option<ExtractOptions> {
        let missed = self.extract.fragment.is_some() && document.fragment_matched.is_none();
        let focus = self.fallback_focus.as_ref().filter(|_| missed)?;
        Some(ExtractOptions {
            fragment: None,
            fragment_rejected: false,
            focus: Some(focus.clone()),
            ..self.extract.clone()
        })
    }
}

/// Acquires the underlying page once under `base_request`'s exact public/scoped/literal/no-cache
/// policy and projects it independently for each entry in `projections` (`docs/89` §4.4).
pub async fn fetch_public_shared_projections(
    ctx: &RuntimeContext,
    base_request: &PublicFetchRequest,
    projections: &[SharedProjectionRequest],
) -> std::result::Result<Vec<FetchOutput>, FetchError> {
    if projections.is_empty() {
        return Ok(Vec::new());
    }
    let start = Instant::now();
    let options = base_request.options();
    if options.public_only {
        PublicFetchRequest::validate_options(options)
            .map_err(|err| FetchError::InvalidInput(err.to_string()))?;
    }
    let scoped = (ctx as &dyn Acquisition)
        .scope(options.public_only)
        .map_err(|err| FetchError::InvalidInput(err.to_string()))?;
    let acq: &dyn Acquisition = &scoped;

    let (effective, _) = resolve_and_check_robots(
        acq,
        base_request.url(),
        options.applies_rewrites() && !acq.is_authenticated(),
        options.respect_robots,
        options.public_only,
    )
    .await?;

    let effective_source_mode = if options.source == SourceMode::Literal
        || options.extract.format == OutputFormat::Html
        || matches!(options.render, RenderMode::Cef | RenderMode::Cdp)
    {
        SourceMode::Literal
    } else {
        options.source
    };

    let acq_mode = if !options.search_site.is_empty() {
        acquire::AcquisitionMode::ScopedSearch(&options.search_site)
    } else {
        acquire::AcquisitionMode::Standard
    };

    let (mut representation, source) = 'acquire: {
        if effective_source_mode != SourceMode::Literal {
            if let Some(candidate) = resolve_raw_source_candidate(&effective) {
                if let Some(repr) = acquire::acquire_raw_source(
                    acq,
                    acquire::RawSourceRequest {
                        override_client: None,
                        original_url: base_request.url(),
                        effective_url: &effective,
                        candidate: &candidate,
                        options,
                        authorized_origin: None,
                        mode: acq_mode,
                    },
                )
                .await?
                {
                    break 'acquire (repr, SharedSource::RawFile(candidate.filename));
                }
            }
        }

        if effective_source_mode == SourceMode::Auto && !acq.is_authenticated() {
            if let Some(candidate) = resolve_feed_rewrite(&effective) {
                if let Some(page) =
                    try_fetch_feed_rewrite(acq, &effective, &candidate, options).await?
                {
                    let (repr, details) = page
                        .into_handoff(base_request.url(), options.expected_sha256.as_deref())
                        .await?;
                    break 'acquire (repr, SharedSource::Page(Box::new(details)));
                }
            }
        }

        let page = acquire_page(
            acq,
            AcquireRequest {
                override_client: None,
                parsed: &effective,
                render_mode: options.render,
                source_mode: effective_source_mode,
                wait_for_selector: options.wait_for_selector.as_deref(),
                respect_robots: options.respect_robots,
                reveal: extract::RevealPolicy::None,
                scroll_steps: 0,
                no_cache: options.no_cache
                    || url::Url::parse(base_request.url())
                        .is_ok_and(|u| crate::policy::page_cache::credential_query(&u)),
                public_only: options.public_only,
                authorized_origin: None,
                collect_links: false,
                expected_sha256: options.expected_sha256.as_deref(),
                mode: acq_mode,
                disable_structured_api: options.extract.find.is_some()
                    || options.extract.format == OutputFormat::Html,
                save_unsupported: options.save_unsupported,
            },
            None,
        )
        .await?;
        let (repr, details) = page
            .into_handoff(base_request.url(), options.expected_sha256.as_deref())
            .await?;
        (repr, SharedSource::Page(Box::new(details)))
    };

    if matches!(representation.recipe, ProjectionRecipe::Pdf) {
        let (page_warning, escalated) = match source {
            SharedSource::Page(page) => (page.warning, page.escalated),
            SharedSource::RawFile(_) => (None, false),
        };
        let base_pdf_opts = ExtractOptions {
            format: OutputFormat::Markdown,
            scope: extract::ExtractionScope::Clean,
            include_links: options.extract.include_links,
            ..Default::default()
        };
        let proj_ctx = extract::ProjectionContext::acquired(
            representation.content_outcome == ContentOutcome::Complete,
            Some(representation.acquired_sha256.clone()),
            false,
            false,
        );
        let pdf_res = match extract::pdf::extract_pdf_for_document(
            &representation.raw_bytes,
            &base_pdf_opts,
            acq.pdf_worker(),
            &proj_ctx,
        )
        .await
        {
            Ok(res) => res,
            Err(worker_err) => {
                if let Some(commit) = representation.pending_pdf_cache.take() {
                    acq.commit_page(crate::policy::page_cache::CacheCommit {
                        observation: commit.observation,
                        disposition: crate::policy::page_cache::CacheWriteDisposition::EvictOnly,
                    })
                    .await;
                }
                return Err(unreadable_pdf_error(
                    acq,
                    representation,
                    options.save_unsupported,
                    worker_err,
                )
                .await);
            }
        };
        if let Some(commit) = representation.pending_pdf_cache.take() {
            acq.commit_page(crate::policy::page_cache::CacheCommit {
                observation: commit.observation,
                disposition: crate::policy::page_cache::CacheWriteDisposition::Commit {
                    input: &crate::policy::PageCacheStoreInput {
                        request_url: commit.request_url,
                        final_url: representation.final_url.clone(),
                        extract_base_url: None,
                        navigational_links: None,
                        status_code: representation.status_code,
                        content_type: Some("application/pdf".to_string()),
                        strategy: representation.strategy.clone(),
                        content_outcome: pdf_res.content_outcome,
                        body: &representation.raw_bytes,
                    },
                    evidence: &commit.evidence,
                    now_unix: crate::calendar::now_unix_secs(),
                    body_sha256: &representation.acquired_sha256,
                    mirror_metadata: None,
                },
            })
            .await;
        }
        let mut outputs = Vec::with_capacity(projections.len());
        for request in projections {
            let mut document =
                extract::pdf::project_pdf_from_result(&pdf_res, &request.extract, &proj_ctx);
            if let Some(options) = request.fallback_options(&document) {
                document = extract::pdf::project_pdf_from_result(&pdf_res, &options, &proj_ctx);
            }
            let mut warning = page_warning.clone();
            merge_warning(&mut warning, document.warning.take());
            document.warning = warning;
            outputs.push(shared_output(
                &representation,
                request,
                document,
                pdf_res.content_outcome,
                escalated,
                start,
            ));
        }
        return Ok(outputs);
    }

    let projections = projections.to_vec();
    run_projection(move || project_shared_page(representation, source, &projections, start)).await
}

/// What a shared acquisition knows about the page beyond its bytes.
enum SharedSource {
    Page(Box<AcquiredPageDetails>),
    /// A file from a code host, named for documents without a title.
    RawFile(String),
}

/// The final address of a page acquired as `acquired_as`, if it had been requested as `requested`.
/// A redirect can name a fragment of its own. Any other one comes from the request, and so does
/// the one of a page that is requested at its final address.
fn final_url_for(final_url: &str, acquired_as: &str, requested: &str) -> String {
    if requested == acquired_as {
        return final_url.to_owned();
    }
    let parse = |raw| url::Url::parse(raw).ok();
    let (Some(mut url), Some(base), Some(own)) =
        (parse(final_url), parse(acquired_as), parse(requested))
    else {
        return final_url.to_owned();
    };
    let redirect_named_it = url.fragment() != base.fragment();
    url.set_fragment(own.fragment());
    if redirect_named_it && url != own {
        return final_url.to_owned();
    }
    url.into()
}

/// Project one acquired page for each request, with the result of a separate fetch of each.
fn project_shared_page(
    representation: AcquiredRepresentation,
    mut source: SharedSource,
    projections: &[SharedProjectionRequest],
    start: Instant,
) -> Result<Vec<FetchOutput>, FetchError> {
    let context = extract::ProjectionContext::acquired(
        representation.content_outcome == ContentOutcome::Complete,
        Some(representation.acquired_sha256.clone()),
        false,
        false,
    );
    let mut tree = None;
    let (page_warning, escalated, body_is_utf8) = match &mut source {
        SharedSource::Page(page) => {
            tree = page.parsed.take();
            (
                take_page_warning(page, false),
                page.escalated,
                page.body_is_utf8,
            )
        }
        SharedSource::RawFile(_) => (None, false, false),
    };
    // Structured data is decoded within its own size limit.
    let is_html = matches!(representation.recipe, ProjectionRecipe::Html { .. });
    let decoded = (is_html
        || body_is_utf8
        || matches!(
            representation.recipe,
            ProjectionRecipe::MarkdownMirror { .. }
                | ProjectionRecipe::NegotiatedMarkdown { .. }
                | ProjectionRecipe::RawForgeMarkdown { .. }
                | ProjectionRecipe::RawForgeCode { .. }
        ))
    .then(|| {
        decode_acquired_body(
            &representation.raw_bytes,
            representation.content_type.as_deref(),
            body_is_utf8,
        )
    });
    let decoded = decoded
        .as_ref()
        .map(|(text, lossy)| (text.as_ref(), *lossy));
    let draft_one = |options: &ExtractOptions, parsed| match &source {
        SharedSource::Page(page) => {
            draft_page(&representation, page, decoded, parsed, options, false)
        }
        SharedSource::RawFile(_) => {
            projection_checkpoint()?;
            representation::prepare_representation_draft(
                &representation.recipe,
                &representation.raw_bytes,
                representation.content_type.as_deref(),
                options,
                representation::RepresentationInputs {
                    decoded,
                    preserve_forge_structured_source: true,
                    ..Default::default()
                },
            )
            .map(|(draft, _)| draft)
        }
    };
    let mut outputs = Vec::with_capacity(projections.len());
    for (index, request) in projections.iter().enumerate() {
        // Rendering uses up a tree. Keep one only while other requests follow.
        let parsed = match decoded {
            Some((text, _)) if is_html && index + 1 < projections.len() => {
                projection_checkpoint()?;
                Some(tree.get_or_insert_with(|| ParsedHtml::parse(text)).clone())
            }
            _ => tree.take(),
        };
        let draft = draft_one(&request.extract, parsed)?;
        let spare = (request.fallback_focus.is_some() && draft.resolved_fragment.is_none())
            .then(|| draft.for_other_selection())
            .flatten();
        let mut document = draft.finish(&request.extract, &context);
        if let Some(options) = request.fallback_options(&document) {
            projection_checkpoint()?;
            let draft = match spare {
                Some(draft) => draft,
                None => draft_one(&options, tree.clone())?,
            };
            document = draft.finish(&options, &context);
        }
        if let SharedSource::RawFile(name) = &source {
            document.title = document.title.or_else(|| Some(name.clone()));
        }
        let mut warning = page_warning.clone();
        merge_warning(&mut warning, document.warning.take());
        document.warning = warning;
        outputs.push(shared_output(
            &representation,
            request,
            document,
            representation.content_outcome,
            escalated,
            start,
        ));
    }
    Ok(outputs)
}

fn shared_output(
    representation: &AcquiredRepresentation,
    request: &SharedProjectionRequest,
    document: extract::ExtractedDocument,
    content_outcome: ContentOutcome,
    escalated: bool,
    start: Instant,
) -> FetchOutput {
    let mut out = FetchOutput::from_document(
        DocMeta {
            url: &request.url,
            final_url: final_url_for(
                &representation.final_url,
                &representation.requested_url,
                &request.url,
            ),
            representation_url: representation.representation_url.clone(),
            status_code: representation.status_code,
            content_type: representation.content_type.clone(),
            strategy: representation.strategy.clone(),
            content_outcome,
            acquired_sha256: representation.acquired_sha256.clone(),
            escalated,
            cached: representation.cached,
            start,
        },
        document,
    );
    out.history_custody = representation.custody();
    out
}

// A navigation caller receives hints even when it opts out of outgoing links.
// Ordinary fetch only needs hints when a passive cache can accept them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NavigationRequest {
    None,
    Hints,
    LinksAndHints,
}

/// Shared acquisition entry point for multi-page exploration (`crawl`/`map`).
/// Shares canonical acquisition, RFC 9111 anonymous page caching, PDF worker
/// supervision, and structured-data projection with `fetch_document`, while
/// extracting outgoing HTML links before optional Markdown mirror substitution.
pub async fn fetch_document_with_links(
    ctx: &dyn Acquisition,
    url: &str,
    options: &FetchOptions,
    collect_links: bool,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    debug_assert!(
        options.extract.validate_projection().is_ok(),
        "unvalidated projection"
    );
    let start = Instant::now();

    let navigation = if collect_links {
        NavigationRequest::LinksAndHints
    } else {
        NavigationRequest::Hints
    };
    let result = fetch_navigated_with_links(ctx, url, options, start, navigation, None).await;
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

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct StagedAssetOutput {
    pub url: String,
    pub final_url: String,
    pub status_code: u16,
    pub content_type: Option<String>,
    pub byte_count: usize,
    pub acquired_sha256: String,
    pub staged_path: String,
    pub timing_ms: u64,
}

#[derive(Debug)]
pub(super) struct PendingPdfCacheCommit {
    pub(super) observation: crate::policy::page_cache::CacheObservation,
    pub(super) request_url: String,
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
    pub(super) navigation_clipped: bool,
    pub(super) acquisition_source: crate::history::AcquisitionSource,
    pub(super) cef_custody: Option<crate::transport::cef::CefCacheCustody>,
}

struct AcquiredPageDetails {
    mirror_metadata: Option<crate::policy::page_cache::MirrorMetadata>,
    navigation_clipped: bool,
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
    pub(super) fn new(
        body: Vec<u8>,
        final_url: String,
        status_code: u16,
        content_type: Option<String>,
        strategy: String,
        cache_evidence: Option<crate::transport::HttpCacheEvidence>,
    ) -> Self {
        Self {
            cache_evidence,
            body,
            body_is_utf8: false,
            acquired_sha256: None,
            final_url,
            extract_base_url: None,
            status_code,
            content_type,
            strategy,
            content_outcome: ContentOutcome::Complete,
            escalated: false,
            cached: false,
            warning: None,
            parsed: None,
            capture_meta: Default::default(),
            pending_pdf_cache: None,
            mirror_metadata: None,
            navigational_links: Vec::new(),
            navigation_clipped: false,
            acquisition_source: crate::history::AcquisitionSource::Network,
            cef_custody: None,
        }
    }

    async fn into_handoff(
        mut self,
        requested_url: &str,
        expected_sha256: Option<&str>,
    ) -> Result<(AcquiredRepresentation, AcquiredPageDetails), FetchError> {
        let acquired_sha256 = match self.acquired_sha256 {
            Some(digest) => verify_acquired_digest(digest, expected_sha256)?,
            None => verify_acquired_digest(body_digest(&mut self.body).await?, expected_sha256)?,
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
            self.mirror_metadata
                .as_ref()
                .is_some_and(|m| m.is_paid_content),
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
                mirror_metadata: self.mirror_metadata,
                navigation_clipped: self.navigation_clipped,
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
    fn custody(&self) -> crate::history::AcquisitionCustody {
        crate::history::AcquisitionCustody {
            verified_public_egress: self.cache_evidence.verified_public_egress,
            acquisition_source: self.acquisition_source,
            transport_used_cookies: self.cache_evidence.transport_used_cookies,
            is_passive_cdp: self.strategy == "cdp_attach",
            is_navigated_cdp: self.strategy == "cdp",
            redirect_urls: self.cache_evidence.redirect_urls.clone(),
        }
    }

    fn into_output(
        self,
        outcome: ContentOutcome,
        escalated: bool,
        start: Instant,
        document: extract::ExtractedDocument,
    ) -> FetchOutput {
        let custody = self.custody();
        let mut out = FetchOutput::from_document(
            DocMeta {
                url: &self.requested_url,
                final_url: self.final_url,
                representation_url: self.representation_url,
                status_code: self.status_code,
                content_type: self.content_type,
                strategy: self.strategy,
                content_outcome: outcome,
                acquired_sha256: self.acquired_sha256,
                escalated,
                cached: self.cached,
                start,
            },
            document,
        );
        out.history_custody = custody;
        out
    }
}

/// The canonical body can be moved directly into the response. Only a PDF
/// with no other selection may additionally consume a display byte limit.
fn can_reuse_canonical_projection(
    acquired: &AcquiredRepresentation,
    canonical_projected: &ProjectedRepresentation,
    extract: &ExtractOptions,
) -> bool {
    let canonical = extract::CanonicalExtractOptions::canonical();
    acquired.content_outcome == ContentOutcome::Complete
        && representation::matches_canonical_body(extract)
        && (extract.max_bytes.is_none()
            || (acquired.recipe == ProjectionRecipe::Pdf
                && matches!(canonical_projected.units_hint, ProjectionUnitsHint::Pdf { .. })
                && canonical_projected.content_outcome == ContentOutcome::Complete))
        // `matches_canonical_body` also admits `RevealPolicy::None` so legacy snapshots replay
        // offline; live reuse must match the canonical `RevealPolicy::Auto` projection.
        && extract.reveal == canonical.reveal
        // The offline canonical rendering cannot advertise the CLI's raw
        // download action. User-authored prose is never an admission signal.
        && !(extract.source_access == extract::SourceAccess::OriginalBytes
            && canonical_projected.document.includes_svg_guidance)
}

/// Projects an already-acquired public representation into a [`FetchOutput`] using the caller's
/// extraction options without issuing a second network request. When `canonical_projected` is
/// supplied and [`can_reuse_canonical_projection`] holds, reuse the committed body
/// without re-running extraction or spawning a second supervised PDF worker.
pub(crate) async fn project_acquired_to_fetch_output(
    ctx: &dyn Acquisition,
    acquired: AcquiredRepresentation,
    canonical_projected: Option<ProjectedRepresentation>,
    extract: &ExtractOptions,
    start: Instant,
) -> Result<FetchOutput, FetchError> {
    let mut projected = match canonical_projected {
        Some(mut projected) if can_reuse_canonical_projection(&acquired, &projected, extract) => {
            if extract.max_bytes.is_some() {
                extract::pdf::cap_canonical_document(&mut projected.document, extract);
            }
            projected
        }
        _ => {
            representation::project_representation_with_options(
                ctx.pdf_worker(),
                &acquired.raw_bytes,
                &acquired.recipe,
                acquired.content_type.as_deref(),
                extract,
                acquired.content_outcome == ContentOutcome::Complete,
                Some(&acquired.acquired_sha256),
            )
            .await?
        }
    };
    if extract.find.is_some()
        && find_missed(projected.document.find_result.as_ref())
        && acquired.status_code == 200
        && !matches!(acquired.strategy.as_str(), "cef" | "cdp" | "cdp_attach")
        && extract::is_html_content_type(acquired.content_type.as_deref())
    {
        let raw = acquired.raw_bytes.clone();
        let ct = acquired.content_type.clone();
        let ((), flagged) = run_projection(move || {
            let (decoded, _) = decode_acquired_body(&raw, ct.as_deref(), false);
            let flagged = ParsedHtml::parse(&decoded)
                .text_metrics()
                .has_large_hydration_payload;
            Ok(((), flagged))
        })
        .await?;
        if flagged {
            if let Some(fr) = projected.document.find_result.as_mut() {
                fr.revoke_certification();
            }
            merge_warning(
                &mut projected.document.warning,
                Some(UNRENDERED_HYDRATION_FIND_WARNING_NO_CEF.to_string()),
            );
        }
    }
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

/// Recovery hint for an MCP HTTP 404 or 410. The core profile has no `pleb_map`.
pub const MCP_NOT_FOUND_HINT: &str =
    "Check the URL, or find the page with pleb_search and site set to this host.";

/// Recovery hint for a CLI HTTP 404 or 410.
pub const NOT_FOUND_HINT: &str =
    "Check the URL or use pleb map on the site root to find available pages.";

/// Recovery hint when an authenticated session hits a login wall.
pub const AUTH_LOGIN_WALL_HINT: &str =
    "Session cookies expired or rejected; refresh --storage-state or --cookie-header.";

/// Recovery hint for CLI unsupported binary/non-text responses that can be staged or downloaded.
pub const CLI_UNSUPPORTED_CONTENT_HINT: &str =
    "Use --stage to save this asset or --raw -o <path> to download the response.";

/// Recovery hint for an MCP response of a type that pleb cannot read and did not save.
pub const MCP_UNSUPPORTED_CONTENT_HINT: &str =
    "pleb cannot read this file type; look for the same content as HTML, PDF, CSV or JSON.";

/// Recovery hint when the unreadable file was saved.
pub const SAVED_FILE_HINT: &str =
    "pleb cannot read this file; open the saved file with a tool that can.";

/// Recovery hint when the attached browser tab shows a PDF.
pub const CLI_PDF_VIEWER_HINT: &str = "Fetch the PDF by its URL, without --no-navigate.";
pub const MCP_PDF_VIEWER_HINT: &str = "Fetch the PDF by its URL, without no_navigate.";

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

/// Recovery hint when TLS certificate validation fails (fail-closed, no retry or browser escalation).
pub const TLS_CERTIFICATE_HINT: &str =
    "TLS certificate validation failed; origin may omit an intermediate CA certificate.";

/// Authority and surface context governing wall-triage recovery hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorAdviceContext {
    CliFetch { authenticated: bool },
    CliAttachCdp,
    CliTraversal { authenticated: bool },
    CliEvidence,
    McpFetch { public_only: bool },
    McpAttachCdp,
    McpTraversal,
    McpEvidence,
}

impl ErrorAdviceContext {
    pub const fn from_surface(surface: crate::surface::Surface, authenticated: bool) -> Self {
        use crate::surface::Surface;
        match surface {
            Surface::CliFetch | Surface::CliExtract | Surface::CliSearch => {
                Self::CliFetch { authenticated }
            }
            Surface::McpCrawl | Surface::McpMap => Self::McpTraversal,
            Surface::McpFetch | Surface::McpExtract | Surface::McpSearch | Surface::McpStatus => {
                Self::McpFetch { public_only: false }
            }
        }
    }

    pub const fn is_command_line(self) -> bool {
        matches!(
            self,
            Self::CliFetch { .. }
                | Self::CliAttachCdp
                | Self::CliTraversal { .. }
                | Self::CliEvidence
        )
    }
}

/// Authority- and surface-safe static recovery hint for a typed [`BlockReason`].
pub const fn block_reason_hint(reason: BlockReason, ctx: ErrorAdviceContext) -> &'static str {
    match reason {
        BlockReason::RateLimited => match ctx {
            ErrorAdviceContext::CliFetch {
                authenticated: false,
            }
            | ErrorAdviceContext::CliTraversal {
                authenticated: false,
            } => "Rate limited by origin; pause before retrying, or pivot to another domain via pleb search --exclude-site or official APIs.",
            ErrorAdviceContext::CliFetch {
                authenticated: true,
            }
            | ErrorAdviceContext::CliTraversal {
                authenticated: true,
            } => "Rate limited by origin; pause before retrying rather than sending private URLs to external search.",
            ErrorAdviceContext::CliAttachCdp | ErrorAdviceContext::McpAttachCdp => {
                "Rate limited on the attached browser tab; pause before retrying rather than sending tab context to external search."
            }
            ErrorAdviceContext::CliEvidence | ErrorAdviceContext::McpEvidence => {
                "Rate limited by origin; pause before retrying or capture an alternate permitted public source."
            }
            ErrorAdviceContext::McpFetch { .. } | ErrorAdviceContext::McpTraversal => {
                "Rate limited by origin; pause before retrying, or pivot to another domain via pleb_search (exclude_site) or official APIs."
            }
        },
        BlockReason::LoginWall => match ctx {
            ErrorAdviceContext::CliFetch {
                authenticated: true,
            }
            | ErrorAdviceContext::CliTraversal {
                authenticated: true,
            } => AUTH_LOGIN_WALL_HINT,
            ErrorAdviceContext::CliFetch {
                authenticated: false,
            } => "Use a public API/source, or if authorized pass --storage-state <file> --cookie-domain <host> or save locally for pleb extract <file>.",
            ErrorAdviceContext::CliTraversal {
                authenticated: false,
            } => "Use a public API/source, or if authorized fetch with pleb fetch --storage-state <file> --cookie-domain <host> or save locally for pleb extract <file>.",
            ErrorAdviceContext::CliAttachCdp => {
                "Sign-in required in the attached browser tab; sign in directly in that tab or save locally for pleb extract <file> (do not send private URLs to external search)."
            }
            ErrorAdviceContext::McpAttachCdp => {
                "Sign-in required in the attached browser tab; sign in directly in that browser tab rather than sending tab context to external search."
            }
            ErrorAdviceContext::CliEvidence => {
                "Public capture cannot fetch walled pages; pivot to a permitted public source, or use local-only pleb evidence import for authorized files."
            }
            ErrorAdviceContext::McpEvidence => {
                "Public capture cannot fetch walled pages; pivot to a permitted public source."
            }
            ErrorAdviceContext::McpFetch { public_only: false } => {
                "Use a public API/source, or if user-authorized read via an interactive signed-in browser."
            }
            ErrorAdviceContext::McpFetch { public_only: true }
            | ErrorAdviceContext::McpTraversal => {
                "Origin requires authentication; pivot to an authorized public source via pleb_search or official APIs."
            }
        },
        BlockReason::CookieWall => match ctx {
            ErrorAdviceContext::CliFetch {
                authenticated: true,
            }
            | ErrorAdviceContext::CliTraversal {
                authenticated: true,
            } => "Session or consent cookies were rejected; refresh --storage-state <file> --cookie-domain <host> or read a saved file with pleb extract <file>.",
            _ => access_gate_hint(ctx),
        },
        BlockReason::CloudflareChallenge
        | BlockReason::BotChallenge
        | BlockReason::EdgeWafBlock
        | BlockReason::OriginForbidden => access_gate_hint(ctx),
    }
}

const fn access_gate_hint(ctx: ErrorAdviceContext) -> &'static str {
    match ctx {
        ErrorAdviceContext::CliFetch {
            authenticated: false,
        }
        | ErrorAdviceContext::CliTraversal {
            authenticated: false,
        } => "Pivot to another source via pleb search --exclude-site or official APIs, or open in a browser and read a saved file with pleb extract <file>.",
        ErrorAdviceContext::CliFetch {
            authenticated: true,
        }
        | ErrorAdviceContext::CliTraversal {
            authenticated: true,
        } => "Access blocked for this authenticated target; do not send private URLs to external search—save locally for pleb extract <file>.",
        ErrorAdviceContext::CliAttachCdp => {
            "Blocked in the attached browser tab; resolve directly in that tab or save locally for pleb extract <file> (do not send private URLs to external search)."
        }
        ErrorAdviceContext::McpAttachCdp => {
            "Blocked in the attached browser tab; resolve directly in that browser tab rather than sending tab context to external search."
        }
        ErrorAdviceContext::CliEvidence => {
            "Public capture cannot fetch walled pages; pivot to a permitted public source, or use local-only pleb evidence import for authorized files."
        }
        ErrorAdviceContext::McpEvidence => {
            "Public capture cannot fetch walled pages; pivot to a permitted public source."
        }
        ErrorAdviceContext::McpFetch { public_only: false } => {
            "Pivot to another source via pleb_search (exclude_site) or official APIs, or for user-trusted URLs hand off to an interactive browser."
        }
        ErrorAdviceContext::McpFetch { public_only: true } | ErrorAdviceContext::McpTraversal => {
            "Pivot to another public source via pleb_search (exclude_site) or official APIs; do not hand untrusted URLs to a signed-in browser."
        }
    }
}

const fn payment_required_hint(ctx: ErrorAdviceContext) -> &'static str {
    match ctx {
        ErrorAdviceContext::CliFetch {
            authenticated: false,
        }
        | ErrorAdviceContext::CliTraversal {
            authenticated: false,
        } => "Origin requires payment (HTTP 402). Pivot to open primary sources via pleb search, or if subscribed save locally for pleb extract <file>.",
        ErrorAdviceContext::CliFetch {
            authenticated: true,
        }
        | ErrorAdviceContext::CliTraversal {
            authenticated: true,
        } => "Origin requires payment (HTTP 402); do not send private URLs to external search—if subscribed save locally for pleb extract <file>.",
        ErrorAdviceContext::CliAttachCdp => {
            "Origin requires payment (HTTP 402) in the attached tab; if subscribed resolve in that tab or save locally for pleb extract <file>."
        }
        ErrorAdviceContext::McpAttachCdp => {
            "Origin requires payment (HTTP 402) in the attached tab; if subscribed resolve in that browser tab."
        }
        ErrorAdviceContext::CliEvidence => {
            "Public capture cannot fetch walled pages; pivot to a permitted public source, or use local-only pleb evidence import for authorized files."
        }
        ErrorAdviceContext::McpEvidence => {
            "Public capture cannot fetch walled pages; pivot to a permitted public source."
        }
        ErrorAdviceContext::McpFetch { public_only: false } => {
            "Origin requires payment (HTTP 402). Pivot to open primary sources via pleb_search, or if subscribed use an interactive browser."
        }
        ErrorAdviceContext::McpFetch { public_only: true } | ErrorAdviceContext::McpTraversal => {
            "Origin requires payment (HTTP 402). Pivot to open public primary sources via pleb_search."
        }
    }
}

/// Specific recovery hint for one fetch error under an explicit [`ErrorAdviceContext`].
/// Returns `None` when [`recovery_hint`] for `err.kind()` is already accurate.
pub fn fetch_error_hint_for_context(
    err: &FetchError,
    ctx: ErrorAdviceContext,
) -> Option<&'static str> {
    if let Some(reason) = err.block_reason() {
        return Some(block_reason_hint(reason, ctx));
    }
    match err {
        FetchError::HttpError { status: 401, .. } => {
            Some(block_reason_hint(BlockReason::LoginWall, ctx))
        }
        FetchError::HttpError { status: 402, .. } => Some(payment_required_hint(ctx)),
        FetchError::HttpError {
            status: 404 | 410, ..
        } => Some(if ctx.is_command_line() {
            NOT_FOUND_HINT
        } else {
            MCP_NOT_FOUND_HINT
        }),
        FetchError::UnsupportedContentType {
            saved_file: Some(_),
            ..
        } => Some(SAVED_FILE_HINT),
        FetchError::UnsupportedContentType {
            reason: UnsupportedContentReason::PdfViewer,
            ..
        } => Some(if ctx.is_command_line() {
            CLI_PDF_VIEWER_HINT
        } else {
            MCP_PDF_VIEWER_HINT
        }),
        FetchError::UnsupportedContentType { .. } if !ctx.is_command_line() => {
            Some(MCP_UNSUPPORTED_CONTENT_HINT)
        }
        FetchError::UnsupportedContentType { reason, .. }
            if matches!(
                ctx,
                ErrorAdviceContext::CliFetch { .. } | ErrorAdviceContext::CliAttachCdp
            ) && !reason.is_download_rejection() =>
        {
            Some(CLI_UNSUPPORTED_CONTENT_HINT)
        }
        FetchError::Transport(inner) => match transport_error_kind(inner) {
            Some(TransportErrorKind::InvalidSelector) => Some(if ctx.is_command_line() {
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
            Some(TransportErrorKind::TlsCertificate) => Some(TLS_CERTIFICATE_HINT),
            Some(TransportErrorKind::ResponseTooLarge) => Some(recovery_hint("response_too_large")),
            Some(TransportErrorKind::ChallengeBlocked) => {
                Some(block_reason_hint(BlockReason::BotChallenge, ctx))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Specific recovery hint for one fetch error when its `kind` alone would mislead or omit
/// surface-appropriate next steps. Returns `None` when [`recovery_hint`] for `err.kind()`
/// is already accurate.
pub fn fetch_error_hint_for(
    err: &FetchError,
    authenticated: bool,
    surface: crate::surface::Surface,
) -> Option<&'static str> {
    fetch_error_hint_for_context(
        err,
        ErrorAdviceContext::from_surface(surface, authenticated),
    )
}

/// Specific recovery hint for one unauthenticated MCP fetch error when its kind alone would mislead.
pub fn fetch_error_hint(err: &FetchError) -> Option<&'static str> {
    fetch_error_hint_for_context(err, ErrorAdviceContext::McpFetch { public_only: false })
}

/// Final recovery advice string for a [`FetchError`] under `ctx`.
pub fn fetch_error_advice_for_context(err: &FetchError, ctx: ErrorAdviceContext) -> &'static str {
    fetch_error_hint_for_context(err, ctx).unwrap_or_else(|| recovery_hint(err.kind()))
}

/// Final recovery advice string for a [`FetchError`] on `surface`.
pub fn fetch_error_advice(
    err: &FetchError,
    authenticated: bool,
    surface: crate::surface::Surface,
) -> &'static str {
    fetch_error_advice_for_context(
        err,
        ErrorAdviceContext::from_surface(surface, authenticated),
    )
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
            "The document changed since pinning (common on live dynamic or rendered pages); inspect a fresh outline with the new acquired_sha256, or omit expected_sha256 to read fresh content."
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

fn carries_credentials(url: &url::Url) -> bool {
    !url.username().is_empty()
        || url.password().is_some()
        || crate::policy::page_cache::credential_query(url)
        || url.query_pairs().any(|(key, _)| {
            key.eq_ignore_ascii_case("sig") || key.eq_ignore_ascii_case("signature")
        })
}

fn sensitive_url(url: &url::Url) -> bool {
    url.fragment().is_some() || carries_credentials(url)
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

pub use crate::usage::diagnostic_path;

/// Returns only the normalized `scheme://host[:port]` origin for allowlisted
/// authenticated diagnostics (stripping paths, queries, fragments, userinfo).
pub use crate::auth::sanitize_diagnostic_origin;

enum SanitizeScope {
    Authenticated,
    PublicCapture,
}

fn sanitize_fetch_error(err: FetchError, scope: SanitizeScope) -> FetchError {
    let is_auth = matches!(scope, SanitizeScope::Authenticated);
    let pick = |auth: &str, pub_s: &str| if is_auth { auth } else { pub_s }.to_string();
    let san = |raw: &str| {
        if is_auth {
            sanitize_diagnostic_origin(raw)
        } else {
            sanitize_capture_origin(raw)
        }
    };
    match err {
        FetchError::InvalidInput(_) | FetchError::DigestMismatch { .. } => err,
        FetchError::InvalidUrl(_) => FetchError::InvalidUrl(pick(
            "invalid authenticated target URL",
            "invalid public capture URL",
        )),
        FetchError::RobotsDisallowed { host, url } => FetchError::RobotsDisallowed {
            host,
            url: if is_auth {
                sanitize_diagnostic_origin(&url)
            } else {
                robots_diagnostic(&url)
            },
        },
        FetchError::Blocked {
            url,
            status,
            reason,
            ..
        } => FetchError::Blocked {
            url: san(&url),
            status,
            reason,
            detail: format!(
                "{} blocked ({reason})",
                pick("authenticated request", "public capture")
            ),
        },
        FetchError::Challenge {
            url,
            status,
            block_reason,
            reason,
        } => FetchError::Challenge {
            url: san(&url),
            status,
            block_reason,
            reason,
        },
        FetchError::HttpError { url, status } => FetchError::HttpError {
            url: san(&url),
            status,
        },
        FetchError::UnsupportedContentType {
            url,
            byte_count,
            reason,
            ..
        } => FetchError::UnsupportedContentType {
            url: san(&url),
            content_type: None,
            byte_count,
            reason,
            saved_file: None,
        },
        FetchError::CefUnavailable(_) => FetchError::CefUnavailable(pick(
            "CEF renderer is disabled in authenticated mode",
            "CEF renderer is disabled in public capture",
        )),
        FetchError::CdpUnavailable(_) => FetchError::CdpUnavailable(pick(
            "authenticated CDP session failed or is unsupported",
            "CDP renderer is disabled in public capture",
        )),
        FetchError::Timeout { url, .. } => FetchError::Timeout {
            url: san(&url),
            detail: pick(
                "authenticated request timed out",
                "public capture request timed out",
            ),
        },
        FetchError::ResponseTooLarge { url, limit_bytes } => FetchError::ResponseTooLarge {
            url: san(&url),
            limit_bytes,
        },
        FetchError::Transport(e) => match transport_error_kind(&e) {
            Some(kind) => {
                FetchError::Transport(anyhow::Error::new(crate::transport::TransportError::new(
                    kind,
                    format!(
                        "{} transport error ({})",
                        pick("authenticated", "public capture"),
                        kind.as_str()
                    ),
                )))
            }
            None => FetchError::Transport(anyhow::anyhow!(
                "{}",
                pick(
                    "authenticated transport error (transport)",
                    "public capture transport error"
                )
            )),
        },
    }
}

/// Enforces the Milestone 9 §4.3 diagnostic allowlist on `FetchError` values
/// produced inside `AuthenticatedRuntime` (operation, normalized origin, HTTP
/// status, typed reason / kind, and numeric backend code only).
pub fn sanitize_authenticated_error(err: FetchError) -> FetchError {
    sanitize_fetch_error(err, SanitizeScope::Authenticated)
}

/// Maps `ContentOutcome` to its usage-ledger enum.
fn content_outcome_kind(outcome: ContentOutcome) -> FetchOutcomeKind {
    match outcome {
        ContentOutcome::Complete => FetchOutcomeKind::Complete,
        ContentOutcome::IncompleteShell => FetchOutcomeKind::IncompleteShell,
        ContentOutcome::ImageOnlyDocument => FetchOutcomeKind::ImageOnlyDocument,
    }
}

/// Classifies a `FetchError` into a bounded, non-PII usage-ledger error tag using typed variants only.
pub(crate) fn fetch_error_kind(err: &FetchError) -> &'static str {
    match err {
        FetchError::Blocked { reason, .. } => reason.as_str(),
        FetchError::Challenge { block_reason, .. } => block_reason.as_str(),
        FetchError::RobotsDisallowed { .. } => "robots_disallowed",
        FetchError::HttpError { status, .. } => match *status {
            401 => "http_401",
            403 => "http_403",
            404 => "http_404",
            429 => "rate_limited",
            400..=499 => "http_4xx",
            _ => "http_5xx",
        },
        FetchError::UnsupportedContentType { .. } => "unsupported_content",
        FetchError::ResponseTooLarge { .. } => "response_too_large",
        FetchError::DigestMismatch { .. } => "digest_mismatch",
        FetchError::CefUnavailable(_) => "cef_unavailable",
        FetchError::CdpUnavailable(_) => "cdp_unavailable",
        FetchError::InvalidInput(_) | FetchError::InvalidUrl(_) => "invalid_input",
        FetchError::Timeout { .. } => "timeout",
        FetchError::Transport(inner) => {
            transport_error_kind(inner).map_or("transport", TransportErrorKind::as_str)
        }
    }
}

/// Extracts a structured HTTP status code from `FetchError`, when present.
fn fetch_error_status(err: &FetchError) -> Option<u16> {
    match err {
        FetchError::Blocked { status, .. }
        | FetchError::Challenge { status, .. }
        | FetchError::HttpError { status, .. } => Some(*status),
        _ => None,
    }
}

fn fetch_error_target_url<'a>(err: &'a FetchError, requested: Option<&'a str>) -> Option<&'a str> {
    match err {
        FetchError::RobotsDisallowed { url, .. }
        | FetchError::Blocked { url, .. }
        | FetchError::Challenge { url, .. }
        | FetchError::HttpError { url, .. }
        | FetchError::UnsupportedContentType { url, .. }
        | FetchError::Timeout { url, .. }
        | FetchError::ResponseTooLarge { url, .. } => Some(url.as_str()),
        FetchError::InvalidUrl(_) => None,
        _ => requested,
    }
}

fn pending_fetch_failure(
    surface: crate::surface::CallerSurface,
    err: &FetchError,
    requested_url: Option<&str>,
    strategy: Option<&str>,
    escalated: bool,
    timing_ms: u64,
) -> PendingFailure {
    let (raw_detail, detail_is_presanitized) = match err {
        FetchError::Blocked { detail, .. } => (Some(detail.clone()), false),
        FetchError::Challenge { reason, .. } => (Some(reason.clone()), false),
        FetchError::HttpError { .. } | FetchError::RobotsDisallowed { .. } => (None, true),
        FetchError::UnsupportedContentType {
            content_type,
            reason,
            ..
        } => {
            let raw = match content_type.as_deref() {
                Some(ct) => format!("{ct} ({reason})"),
                None => reason.to_string(),
            };
            (Some(raw), false)
        }
        FetchError::ResponseTooLarge { limit_bytes, .. } => {
            (Some(format!("exceeded {limit_bytes} byte limit")), true)
        }
        FetchError::DigestMismatch { .. } => {
            (Some("representation SHA-256 mismatch".to_string()), true)
        }
        FetchError::CefUnavailable(msg) | FetchError::CdpUnavailable(msg) => {
            (Some(msg.clone()), false)
        }
        FetchError::InvalidUrl(_) => (Some("invalid URL".to_string()), true),
        FetchError::InvalidInput(msg) => (Some(msg.clone()), false),
        FetchError::Timeout { detail, .. } => (Some(detail.clone()), false),
        FetchError::Transport(inner) => (Some(inner.to_string()), false),
    };
    let mut pending =
        PendingFailure::new(surface, FailureOp::Fetch, fetch_error_kind(err), timing_ms);
    pending.status = fetch_error_status(err);
    pending.strategy = strategy.map(str::to_string);
    pending.escalated = escalated;
    pending.raw_target = fetch_error_target_url(err, requested_url).map(str::to_string);
    pending.raw_detail = raw_detail;
    pending.detail_is_presanitized = detail_is_presanitized;
    pending
}

struct FetchFailureRecord<'a> {
    err: &'a FetchError,
    requested_url: Option<&'a str>,
    strategy: Option<&'a str>,
    escalated: bool,
    timing_ms: u64,
}

async fn record_fetch_telemetry(
    ctx: &dyn Acquisition,
    event: StatsEvent,
    failure: Option<FetchFailureRecord<'_>>,
) {
    record_stats_async(ctx, event).await;
    if let Some(f) = failure {
        record_failure_async(ctx, |surface| {
            pending_fetch_failure(
                surface,
                f.err,
                f.requested_url,
                f.strategy,
                f.escalated,
                f.timing_ms,
            )
        })
        .await;
    }
}

/// Redacts public evidence capture errors so redirected signed URLs, credentials,
/// and raw response headers (such as `WWW-Authenticate`) never leak into CLI or
/// MCP diagnostics while preserving origin, HTTP status, typed reason, and exit code.
pub(crate) fn sanitize_public_capture_error(err: FetchError) -> FetchError {
    sanitize_fetch_error(err, SanitizeScope::PublicCapture)
}

fn validate_authenticated_origin(
    ctx: &dyn Acquisition,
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

pub(super) struct CtxHttpGetRequest<'a> {
    pub(super) timeout: Duration,
    pub(super) max_body_bytes: usize,
    pub(super) opts: &'a RequestHeaderOptions,
    pub(super) purpose: RequestPurpose,
    pub(super) authorized_origin: Option<&'a CanonicalOrigin>,
    pub(super) explicit_initiating_site: Option<&'a SiteKey>,
}

async fn execute_ctx_http_get(
    ctx: &dyn Acquisition,
    client: &TransportClient,
    url: &str,
    req: CtxHttpGetRequest<'_>,
) -> anyhow::Result<HttpResponse> {
    if let Some(session) = ctx.auth_session() {
        let origin = match req.authorized_origin {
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
            GuardedGetRequest {
                timeout: req.timeout,
                max_body_bytes: req.max_body_bytes,
                opts: req.opts,
                session,
                purpose: req.purpose,
                authorized_origin: &origin,
                explicit_initiating_site: req.explicit_initiating_site,
            },
        )
        .await;
    }

    let parsed = url::Url::parse(url)?;
    let signer = ctx.resolve_web_bot_auth_signer_for_url(&parsed).await?;
    execute_signed_get(
        client,
        url,
        req.timeout,
        req.max_body_bytes,
        req.opts,
        signer.as_deref(),
    )
    .await
}

async fn stage_for_ctx(
    ctx: &dyn Acquisition,
    source_url: &url::Url,
    content_type: Option<&str>,
    bytes: Vec<u8>,
    expected_kind: Option<ResourceKind>,
) -> anyhow::Result<StagedArtifact> {
    let destination = if let Some(session) = ctx.auth_session() {
        let Some(ref out_dir) = session.output_dir else {
            anyhow::bail!("authenticated staging requires an explicit private --output-dir <DIR>");
        };
        artifacts::Destination::PrivateOutput(out_dir.clone())
    } else {
        let ctx = ctx
            .anonymous()
            .ok_or_else(|| anyhow::anyhow!("no anonymous staging directory"))?;
        artifacts::Destination::Cache(ctx.config.state_dir.clone())
    };
    let source_url = source_url.clone();
    let content_type = content_type.map(str::to_owned);
    // A disconnected caller must not free its slot in the middle of a
    // publication. Check cancellation once before validation and staging.
    crate::work::spawn_blocking(move || {
        crate::work::checkpoint()?;
        artifacts::stage(
            destination,
            &source_url,
            content_type.as_deref(),
            &bytes,
            expected_kind,
        )
    })
    .await?
}

/// Saves a file that pleb received but cannot read, so that other tools can. Files that arrived
/// with cookies, credentials or a refusal to be stored are not saved.
async fn save_unsupported_file(
    ctx: &dyn Acquisition,
    [requested_url, final_url]: [&str; 2],
    content_type: Option<&str>,
    bytes: Vec<u8>,
    evidence: &crate::transport::HttpCacheEvidence,
) -> Option<Box<StagedArtifact>> {
    ctx.anonymous()?;
    crate::http_evidence::CustodyAdmission::check(evidence).ok()?;
    let final_url = url::Url::parse(final_url).ok()?;
    let requested_url = url::Url::parse(requested_url).ok()?;
    if [&requested_url, &final_url]
        .into_iter()
        .any(carries_credentials)
    {
        return None;
    }
    match stage_for_ctx(ctx, &final_url, content_type, bytes, None).await {
        Ok(file) => Some(Box::new(file)),
        Err(err) => {
            crate::log::debug!("could not save the unsupported file: {err}");
            None
        }
    }
}

async fn unreadable_pdf_error(
    ctx: &dyn Acquisition,
    representation: AcquiredRepresentation,
    save: bool,
    worker_err: extract::pdf::PdfWorkerError,
) -> FetchError {
    let byte_count = representation.raw_bytes.len();
    let saved_file = if save {
        save_unsupported_file(
            ctx,
            [&representation.requested_url, &representation.final_url],
            representation.content_type.as_deref(),
            representation.raw_bytes,
            &representation.cache_evidence,
        )
        .await
    } else {
        None
    };
    FetchError::UnsupportedContentType {
        url: representation.final_url,
        content_type: representation.content_type,
        byte_count,
        reason: pdf_worker_error_reason(worker_err),
        saved_file,
    }
}

pub async fn fetch_document(
    ctx: &dyn Acquisition,
    url: &str,
    options: &FetchOptions,
) -> std::result::Result<FetchOutput, FetchError> {
    fetch_target(ctx, FetchTarget::Navigate(url.to_string()), options).await
}

pub async fn fetch_target(
    ctx: &dyn Acquisition,
    target: FetchTarget,
    options: &FetchOptions,
) -> std::result::Result<FetchOutput, FetchError> {
    debug_assert!(
        options.extract.validate_projection().is_ok(),
        "unvalidated projection"
    );
    let start = Instant::now();
    // Passive CDP inspection never participates in history, including its config probe.
    let hist_ticket = match &target {
        FetchTarget::Navigate(_) => ctx.capture_history_ticket_async().await,
        FetchTarget::AttachCdp { .. } => crate::history::HistoryTicket::DISABLED,
    };

    let surgical = SurgicalFlags {
        focus: options.extract.focus.is_some(),
        sections: !options.extract.sections.is_empty(),
        find: options.extract.find.is_some(),
        outline: options.extract.outline,
        offset: options.extract.offset > 0,
    };

    let mut trace = FetchAttemptTrace::default();
    let result = match target {
        FetchTarget::Navigate(ref url) => {
            fetch_navigated_with_links(
                ctx,
                url,
                options,
                start,
                NavigationRequest::None,
                Some(&mut trace),
            )
            .await
        }
        FetchTarget::AttachCdp {
            ref expected_origin,
        } => {
            if options.public_only {
                return Err(FetchError::InvalidInput(
                    "public-only requests cannot attach to a browser".into(),
                ));
            }
            trace.set_strategy("cdp_attach");
            let Some(ctx) = ctx.anonymous() else {
                return Err(FetchError::CdpUnavailable(
                    "--no-navigate cannot be combined with --storage-state or --cookie-header"
                        .to_string(),
                ));
            };
            fetch_attached_cdp(ctx, expected_origin.as_deref(), options, start).await
        }
    };
    let (ok, strategy, cached, escalated, outcome, error_kind, raw_bytes, output_bytes, timing_ms) =
        match &result {
            Ok(nav) => (
                true,
                Some(nav.output.strategy.clone()),
                nav.output.cached,
                nav.output.escalated,
                Some(content_outcome_kind(nav.output.content_outcome)),
                None,
                nav.raw_bytes as u64,
                nav.output.content_bytes as u64,
                nav.output.timing_ms,
            ),
            Err(err) => (
                false,
                trace.strategy.clone(),
                false,
                trace.escalated,
                None,
                Some(fetch_error_kind(err).to_string()),
                0,
                0,
                start.elapsed().as_millis() as u64,
            ),
        };
    let requested_url = match &target {
        FetchTarget::Navigate(url) => Some(url.as_str()),
        FetchTarget::AttachCdp { expected_origin } => expected_origin.as_deref(),
    };
    record_fetch_telemetry(
        ctx,
        StatsEvent::Fetch {
            surface: ctx.caller_surface(),
            ok,
            raw: false,
            staged: false,
            strategy,
            cached,
            escalated,
            outcome,
            error_kind: error_kind.clone(),
            raw_bytes,
            output_bytes,
            timing_ms,
            surgical,
        },
        result.as_ref().err().map(|err| FetchFailureRecord {
            err,
            requested_url,
            strategy: trace.strategy.as_deref(),
            escalated: trace.escalated,
            timing_ms,
        }),
    )
    .await;
    match &result {
        Ok(nav) if hist_ticket.is_enabled() => {
            let obs = build_fetch_history_observation(&nav.output, nav.raw_bytes as u64, options);
            ctx.record_history_with_ticket_async(hist_ticket, move |rec| rec.record_fetch(&obs))
                .await;
        }
        Err(err) => {
            if hist_ticket.is_enabled() {
                if let Some(req_url) = requested_url {
                    let obs = crate::history::FetchObservation {
                        request_url: req_url.to_string(),
                        ok: false,
                        delivery: crate::history::DeliveryStatus::Failed,
                        status_code: fetch_error_status(err),
                        strategy: trace.strategy.clone(),
                        escalated: trace.escalated,
                        timing_ms,
                        surgical: surgical_from_options(options),
                        error_kind,
                        custody: crate::history::AcquisitionCustody {
                            verified_public_egress: options.public_only,
                            is_navigated_cdp: trace.strategy.as_deref() == Some("cdp"),
                            ..Default::default()
                        },
                        parent_id: options.history_parent_id.clone(),
                        group_id: options.history_group_id.clone(),
                        batch_index: options.history_batch_index,
                        ..Default::default()
                    };
                    ctx.record_history_with_ticket_async(hist_ticket, move |rec| {
                        rec.record_fetch(&obs)
                    })
                    .await;
                }
            }
        }
        Ok(_) => {}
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

/// Parameters for recording a finalized `pleb fetch --save-evidence` receipt.
pub(crate) struct SaveEvidenceHistoryInput<'a> {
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
pub(crate) async fn record_save_evidence_fetch_history(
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
    let origin = expected_origin.map(str::to_owned);
    let page = run_projection(move || classify_cdp_attach_result(origin.as_deref(), res)).await?;
    extract_and_finalize_page_with_links(
        ctx,
        &requested_url,
        page,
        options,
        None,
        start,
        NavigationRequest::None,
    )
    .await
}

fn static_reveal_can_escalate(error: &FetchError) -> bool {
    matches!(error, FetchError::Blocked { reason, .. } if reason.allows_browser_fallback())
}

async fn fetch_navigated_with_links(
    ctx: &dyn Acquisition,
    url: &str,
    options: &FetchOptions,
    start: Instant,
    navigation: NavigationRequest,
    mut trace: Option<&mut FetchAttemptTrace>,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let collect_links = navigation == NavigationRequest::LinksAndHints;
    let mut effective_options_owned;
    let options = if !collect_links
        && !options.suppress_fragment
        && options.extract.fragment_window_eligible()
        && options.extract.fragment.is_none()
        && !options.extract.fragment_rejected
    {
        match url::Url::parse(url)
            .ok()
            .map(|u| extract::parse_url_fragment(u.fragment()))
        {
            Some(extract::FragmentParse::Valid(target)) => {
                effective_options_owned = options.clone();
                effective_options_owned.extract.fragment = Some(target);
                &effective_options_owned
            }
            Some(extract::FragmentParse::InvalidOrRedacted) => {
                effective_options_owned = options.clone();
                effective_options_owned.extract.fragment_rejected = true;
                &effective_options_owned
            }
            _ => options,
        }
    } else {
        options
    };
    if options.public_only {
        PublicFetchRequest::validate_options(options)
            .map_err(|err| FetchError::InvalidInput(err.to_string()))?;
    }
    let scoped = ctx
        .scope(options.public_only)
        .map_err(|err| FetchError::InvalidInput(err.to_string()))?;
    let ctx: &dyn Acquisition = &scoped;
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
                if (ctx.anonymous().is_some_and(|a| a.config.prefer_cdp) && cdp_available)
                    || (!cef_available && cdp_available)
                {
                    RenderMode::Cdp
                } else if cef_available {
                    RenderMode::Cef
                } else {
                    if let Some(t) = trace.as_deref_mut() {
                        t.set_strategy("cef");
                    }
                    if ctx.anonymous().is_some_and(|a| a.cef.is_available()) {
                        if let Err(reason) = ctx.proxy().cef_proxy_arg() {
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
                    docs_index_hints: Vec::new(),
                    raw_bytes,
                    completeness: extract::CompletenessFlags::empty(),
                });
            }
        }
    }

    if !collect_links && effective_source_mode == SourceMode::Auto && !ctx.is_authenticated() {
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
                    navigation,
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
        disable_structured_api: options.extract.find.is_some()
            || options.extract.format == OutputFormat::Html,
        save_unsupported: options.save_unsupported,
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
                let extract = options.extract.clone();
                run_projection(move || {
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
                            .satisfies_reveal(&extract);
                    Ok(complete.then_some(page))
                })
                .await?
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
            let render = if (ctx.anonymous().is_some_and(|a| a.config.prefer_cdp)
                || !ctx.cef_usable())
                && ctx.cdp_renderer().is_some()
            {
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
                trace.as_deref_mut(),
            )
            .await?;
            page.escalated = true;
            page
        }
    } else {
        result?
    };
    fetch_page_with_find_hydration_guard(
        ctx,
        FinalizePageContext {
            url,
            options,
            authorized_origin: authorized_origin.as_ref(),
            start,
            navigation,
        },
        page,
        build_request,
        trace,
    )
    .await
}

const UNRENDERED_HYDRATION_FIND_WARNING: &str =
    "Static HTML carries a large client-side hydration payload and was not browser-rendered; absence is not certified. Retry with render=\"cef\" (MCP) or --render cef (CLI).";
const UNRENDERED_HYDRATION_FIND_WARNING_NO_CEF: &str =
    "Static HTML carries a large client-side hydration payload and was not browser-rendered; absence is not certified (browser rendering is unavailable under the current fetch restrictions).";
const RENDERED_FIND_REGRESSION_WARNING: &str =
    "Browser-rendered escalation did not preserve all static find matches; absence is not certified.";

fn find_missed(find: Option<&crate::extract::FindResult>) -> bool {
    find.is_some_and(|fr| {
        fr.total_matches == 0 || fr.terms.iter().any(|term| term.total_matches == 0)
    })
}

async fn has_unrendered_hydration_payload(
    page: &mut AcquiredPage,
) -> std::result::Result<bool, FetchError> {
    if page.status_code != 200
        || matches!(page.strategy.as_str(), "cef" | "cdp" | "cdp_attach")
        || !extract::is_html_content_type(page.content_type.as_deref())
    {
        return Ok(false);
    }
    let mut page_owned = std::mem::replace(
        page,
        AcquiredPage::new(Vec::new(), String::new(), 0, None, String::new(), None),
    );
    let (returned, flagged) = run_projection(move || {
        let flagged = page_owned
            .parsed
            .get_or_insert_with(|| {
                let (decoded, _) = decode_acquired_body(
                    &page_owned.body,
                    page_owned.content_type.as_deref(),
                    page_owned.body_is_utf8,
                );
                ParsedHtml::parse(&decoded)
            })
            .text_metrics()
            .has_large_hydration_payload;
        Ok((page_owned, flagged))
    })
    .await?;
    *page = returned;
    Ok(flagged)
}

struct FinalizePageContext<'a> {
    url: &'a str,
    options: &'a FetchOptions,
    authorized_origin: Option<&'a CanonicalOrigin>,
    start: Instant,
    navigation: NavigationRequest,
}

async fn fetch_page_with_find_hydration_guard<'a>(
    ctx: &dyn Acquisition,
    fin: FinalizePageContext<'_>,
    mut page: AcquiredPage,
    build_request: impl FnOnce(RenderMode, extract::RevealPolicy) -> AcquireRequest<'a>,
    mut trace: Option<&mut FetchAttemptTrace>,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let hydration_candidate = if fin.options.extract.find.is_some() {
        has_unrendered_hydration_payload(&mut page).await?
    } else {
        false
    };
    let mut fetched = extract_and_finalize_page_with_links(
        ctx,
        fin.url,
        page,
        fin.options,
        fin.authorized_origin,
        fin.start,
        fin.navigation,
    )
    .await?;
    if !hydration_candidate || !find_missed(fetched.output.find_result.as_ref()) {
        return Ok(fetched);
    }
    let browser_permitted = !fin.options.public_only
        && !ctx.is_authenticated()
        && fin.options.expected_sha256.is_none()
        && fin.options.search_site.is_empty();
    let static_term_hits: Vec<usize> = fetched
        .output
        .find_result
        .as_ref()
        .map(|fr| fr.terms.iter().map(|t| t.total_matches).collect())
        .unwrap_or_default();
    let can_escalate = fin.options.render == RenderMode::Auto
        && browser_permitted
        && (ctx.cef_usable() || ctx.cdp_renderer().is_some());
    if can_escalate {
        let render = if (ctx.anonymous().is_some_and(|a| a.config.prefer_cdp) || !ctx.cef_usable())
            && ctx.cdp_renderer().is_some()
        {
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
        match acquire_page(
            ctx,
            build_request(render, fin.options.extract.reveal.browser()),
            trace,
        )
        .await
        {
            Ok(mut rendered_page) => {
                rendered_page.escalated = true;
                let mut rendered_doc = extract_and_finalize_page_with_links(
                    ctx,
                    fin.url,
                    rendered_page,
                    fin.options,
                    fin.authorized_origin,
                    fin.start,
                    fin.navigation,
                )
                .await?;
                let lost_static_match =
                    rendered_doc.output.find_result.as_ref().is_some_and(|fr| {
                        fr.terms
                            .iter()
                            .zip(static_term_hits.iter())
                            .any(|(term, &static_hits)| static_hits > 0 && term.total_matches == 0)
                    });
                if lost_static_match {
                    if let Some(fr) = rendered_doc.output.find_result.as_mut() {
                        fr.revoke_certification();
                    }
                    merge_warning(
                        &mut rendered_doc.output.warning,
                        Some(RENDERED_FIND_REGRESSION_WARNING.to_string()),
                    );
                }
                if rendered_doc.output.content_outcome != ContentOutcome::Complete
                    || rendered_doc
                        .completeness
                        .contains(extract::CompletenessFlags::PAYWALL_TRUNCATED)
                {
                    if let Some(fr) = rendered_doc.output.find_result.as_mut() {
                        fr.revoke_certification();
                    }
                }
                return Ok(rendered_doc);
            }
            Err(err) if acquire::is_non_fallback_render_error(&err) => return Err(err),
            Err(err) => {
                crate::log::warn!(
                    "find-miss browser escalation failed for {}: {}; withholding absence certification",
                    failure_url(fin.url),
                    err
                );
            }
        }
    }
    if let Some(fr) = fetched.output.find_result.as_mut() {
        fr.revoke_certification();
    }
    let warning = if browser_permitted {
        UNRENDERED_HYDRATION_FIND_WARNING
    } else {
        UNRENDERED_HYDRATION_FIND_WARNING_NO_CEF
    };
    merge_warning(&mut fetched.output.warning, Some(warning.to_string()));
    Ok(fetched)
}

async fn extract_and_finalize_page_with_links(
    ctx: &dyn Acquisition,
    url: &str,
    page: AcquiredPage,
    options: &FetchOptions,
    authorized_origin: Option<&CanonicalOrigin>,
    start: Instant,
    navigation: NavigationRequest,
) -> std::result::Result<FetchedNavigationDocument, FetchError> {
    let (mut representation, mut page) = page
        .into_handoff(url, options.expected_sha256.as_deref())
        .await?;
    if matches!(representation.recipe, ProjectionRecipe::Pdf) {
        let proj_ctx = extract::ProjectionContext::acquired(
            page.content_outcome == ContentOutcome::Complete,
            Some(representation.acquired_sha256.clone()),
            ctx.is_authenticated(),
            false,
        );
        let mut pdf_res = match extract::pdf::extract_pdf_for_document(
            &representation.raw_bytes,
            &options.extract,
            ctx.pdf_worker(),
            &proj_ctx,
        )
        .await
        {
            Ok(res) => res,
            Err(worker_err) => {
                if let Some(commit) = representation.pending_pdf_cache.take() {
                    ctx.commit_page(crate::policy::page_cache::CacheCommit {
                        observation: commit.observation,
                        disposition: crate::policy::page_cache::CacheWriteDisposition::EvictOnly,
                    })
                    .await;
                }
                return Err(unreadable_pdf_error(
                    ctx,
                    representation,
                    options.save_unsupported,
                    worker_err,
                )
                .await);
            }
        };
        if let Some(commit) = representation.pending_pdf_cache.take() {
            ctx.commit_page(crate::policy::page_cache::CacheCommit {
                observation: commit.observation,
                disposition: crate::policy::page_cache::CacheWriteDisposition::Commit {
                    input: &crate::policy::PageCacheStoreInput {
                        request_url: commit.request_url,
                        final_url: representation.final_url.clone(),
                        extract_base_url: None,
                        navigational_links: None,
                        status_code: representation.status_code,
                        content_type: Some("application/pdf".to_string()),
                        strategy: representation.strategy.clone(),
                        content_outcome: pdf_res.content_outcome,
                        body: &representation.raw_bytes,
                    },
                    evidence: &commit.evidence,
                    now_unix: crate::calendar::now_unix_secs(),
                    body_sha256: &representation.acquired_sha256,
                    mirror_metadata: None,
                },
            })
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
        let completeness = pdf_res.document.completeness;
        return Ok(FetchedNavigationDocument {
            output: representation.into_output(
                page.content_outcome,
                page.escalated,
                start,
                pdf_res.document,
            ),
            discovered_links_with_titles: Vec::new(),
            docs_index_hints: Vec::new(),
            raw_bytes,
            completeness,
        });
    }

    let needs_resources = !matches!(
        options.resources,
        ResourcePolicy::None | ResourcePolicy::Manifest
    ) || !options.stage_resources.is_empty();
    let authenticated = ctx.is_authenticated();
    let verified_public_egress = representation.cache_evidence.verified_public_egress;
    let passive = if representation.status_code == 200
        && representation.content_outcome == ContentOutcome::Complete
        && matches!(representation.recipe, ProjectionRecipe::Html { .. })
    {
        passive_docs_recipient(ctx, options, &page.final_url, verified_public_egress)
            .map(|anon| (anon, page.final_url.clone()))
    } else {
        None
    };
    let return_hints = navigation != NavigationRequest::None;
    let requested = if !return_hints && passive.is_some() {
        NavigationRequest::Hints
    } else {
        navigation
    };
    let manifest = options.resources == ResourcePolicy::Manifest;
    let extraction = options.extract.clone();
    let step = run_projection(move || {
        let draft = prepare_live_projection(
            representation,
            page,
            extraction,
            requested,
            authenticated,
            manifest,
        )?;
        if needs_resources {
            Ok(ProjectionStep::Resources(Box::new(draft)))
        } else {
            Ok(ProjectionStep::Ready(Box::new(draft.finish(start)?)))
        }
    })
    .await?;
    let mut result = match step {
        ProjectionStep::Ready(result) => *result,
        ProjectionStep::Resources(mut pending) => {
            // No CPU slot is held while fetching resources. Only pages with an
            // explicit enrichment request need to return for another CPU turn.
            let extracted = &mut pending.draft.document;
            let enriched = enrich_document_resources(
                ctx,
                &pending.final_url,
                authorized_origin,
                &mut extracted.content,
                &mut extracted.resources,
                &mut pending.warning,
                options,
            )
            .await?;
            extracted.mark_incomplete(enriched.completeness);
            merge_warning(
                &mut pending.warning,
                missing_resources_warning(&enriched.missing_explicit, authenticated),
            );
            run_projection(move || pending.finish(start)).await?
        }
    };
    if let Some((anon, final_url)) = passive {
        if result.output.content_outcome == ContentOutcome::Complete
            && !result.docs_index_hints.is_empty()
        {
            let hints = if return_hints {
                result.docs_index_hints.clone()
            } else {
                std::mem::take(&mut result.docs_index_hints)
            };
            crate::docs_index::record_passive_hints_direct(
                anon,
                &final_url,
                hints,
                verified_public_egress,
            )
            .await;
        }
    }
    Ok(result)
}

fn passive_docs_recipient<'a>(
    ctx: &'a dyn Acquisition,
    options: &FetchOptions,
    final_url: &url::Url,
    verified_public_egress: bool,
) -> Option<&'a RuntimeContext> {
    if options.no_cache {
        return None;
    }
    let anon = ctx.anonymous()?;
    let allow_record = verified_public_egress
        || anon.config.allow_local_page_cache_for_tests
        || (!anon.config.proxy.is_active()
            && final_url
                .host_str()
                .is_some_and(|h| !crate::policy::is_local_or_private_host(h)));
    allow_record.then_some(anon)
}

enum ProjectionStep {
    Ready(Box<FetchedNavigationDocument>),
    Resources(Box<LiveProjection>),
}

struct LiveProjection {
    representation: AcquiredRepresentation,
    draft: extract::ExtractedDocumentDraft,
    final_url: url::Url,
    escalated: bool,
    warning: Option<String>,
    links: NavigationLinks,
    docs_index_hints: Vec<crate::docs_index::DocsIndexHint>,
    options: ExtractOptions,
    context: extract::ProjectionContext,
}

impl LiveProjection {
    fn finish(mut self, start: Instant) -> Result<FetchedNavigationDocument, FetchError> {
        projection_checkpoint()?;
        let mut extracted = self.draft.finish(&self.options, &self.context);
        merge_warning(&mut self.warning, extracted.warning.take());
        extracted.warning = self.warning;
        let outcome = self.representation.content_outcome;
        let raw_bytes = self.representation.raw_bytes.len();
        let completeness = extracted.completeness;
        Ok(FetchedNavigationDocument {
            output: self
                .representation
                .into_output(outcome, self.escalated, start, extracted),
            discovered_links_with_titles: self.links,
            docs_index_hints: self.docs_index_hints,
            raw_bytes,
            completeness,
        })
    }
}

fn prepare_live_projection(
    mut representation: AcquiredRepresentation,
    mut page: AcquiredPageDetails,
    options: ExtractOptions,
    request: NavigationRequest,
    authenticated: bool,
    manifest: bool,
) -> Result<LiveProjection, FetchError> {
    let final_url_parsed = &page.final_url;
    let extract_url = page.extract_base_url.as_ref().unwrap_or(final_url_parsed);
    let mut decoded_body_cache: Option<(std::borrow::Cow<'_, str>, bool)> = None;
    let decode_body = || {
        decode_acquired_body(
            &representation.raw_bytes,
            representation.content_type.as_deref(),
            page.body_is_utf8,
        )
    };
    // Preserve the acquired charset and lossy-decode status for extraction
    // even when there is no consumer for hints.
    let docs_index_hints = if !authenticated
        && representation.status_code == 200
        && matches!(&representation.recipe, ProjectionRecipe::Html { .. })
    {
        let (body_text, _) = decoded_body_cache.get_or_insert_with(decode_body);
        if request == NavigationRequest::None {
            Vec::new()
        } else if page.parsed.is_some()
            && page.body_is_utf8
            && representation.raw_bytes.starts_with(&[0xef, 0xbb, 0xbf])
        {
            // Browser classification can include the BOM stripped by decode_acquired_body.
            crate::docs_index::detect_html_docs_hints(final_url_parsed, body_text)
        } else {
            crate::docs_index::discover_html_docs_hints(
                final_url_parsed,
                body_text,
                &mut page.parsed,
            )
        }
    } else {
        Vec::new()
    };

    let navigation = if request == NavigationRequest::LinksAndHints {
        match &representation.recipe {
            ProjectionRecipe::MarkdownMirror { .. } => extract::dom::NavigationOutput {
                links: std::mem::take(&mut representation.navigational_links),
                omitted: page.navigation_clipped,
            },
            ProjectionRecipe::Html { .. } => {
                let (body_text, _) = decoded_body_cache.get_or_insert_with(decode_body);
                let parsed = page
                    .parsed
                    .get_or_insert_with(|| ParsedHtml::parse(body_text));
                parsed.navigation(final_url_parsed, extract::dom::Navigation::default())
            }
            ProjectionRecipe::NegotiatedMarkdown { .. } => {
                let (body_text, _) = decoded_body_cache.get_or_insert_with(decode_body);
                let mut output = extract_markdown_links_with_titles(
                    body_text,
                    extract_url,
                    std::mem::take(&mut representation.navigational_links),
                );
                output.omitted |= page.navigation_clipped;
                output
            }
            _ => Default::default(),
        }
    } else {
        Default::default()
    };
    let discovered_links_with_titles = navigation.links;
    if decoded_body_cache.is_none() && (page.parsed.is_some() || page.body_is_utf8) {
        decoded_body_cache = Some(decode_body());
    }
    let parsed = page.parsed.take();
    let mut draft = draft_page(
        &representation,
        &page,
        decoded_body_cache
            .as_ref()
            .map(|(text, lossy)| (text.as_ref(), *lossy)),
        parsed,
        &options,
        authenticated,
    )?;
    draft
        .document
        .note_expansion_limits(navigation.omitted, false);
    if authenticated {
        sanitize_authenticated_extraction_warning(&mut draft.document);
    }
    let warning = take_page_warning(&mut page, authenticated);
    let context = extract::ProjectionContext::acquired(
        page.content_outcome == ContentOutcome::Complete,
        Some(representation.acquired_sha256.clone()),
        authenticated,
        manifest,
    );
    Ok(LiveProjection {
        representation,
        draft,
        final_url: page.final_url,
        escalated: page.escalated,
        warning,
        links: discovered_links_with_titles,
        docs_index_hints,
        options,
        context,
    })
}

/// Render an acquired page with everything observed while acquiring it.
/// Without `parsed`, an HTML body is parsed from `decoded` or the raw bytes.
fn draft_page(
    representation: &AcquiredRepresentation,
    page: &AcquiredPageDetails,
    decoded: Option<(&str, bool)>,
    parsed: Option<ParsedHtml>,
    options: &ExtractOptions,
    authenticated: bool,
) -> Result<extract::ExtractedDocumentDraft, FetchError> {
    projection_checkpoint()?;
    let extract_url = page.extract_base_url.as_ref().unwrap_or(&page.final_url);
    let formatted = (representation.strategy == "structured_api"
        && options.scope != extract::ExtractionScope::Full
        && options.format != OutputFormat::Html
        && options.fields.is_empty()
        && options.sections.is_empty()
        && options.focus.is_none()
        && !options.outline)
        .then(|| extract::spa_api::detect_spa_formatter(extract_url))
        .flatten()
        .and_then(|kind| {
            extract::spa_api::format_spa_api_draft(kind, &representation.raw_bytes, options)
        });
    let mut draft = match formatted {
        Some(draft) => draft,
        None => {
            representation::prepare_representation_draft(
                &representation.recipe,
                &representation.raw_bytes,
                representation.content_type.as_deref(),
                options,
                representation::RepresentationInputs {
                    decoded,
                    parsed,
                    override_base_url: Some(extract_url),
                    ..Default::default()
                },
            )?
            .0
        }
    };
    let extracted = &mut draft.document;
    if let Some(meta) = &page.mirror_metadata {
        extracted.title = extracted.title.take().or_else(|| meta.title.clone());
        extracted.author = extracted.author.take().or_else(|| meta.author.clone());
        extracted.published_date = extracted
            .published_date
            .take()
            .or_else(|| meta.published_date.clone());
        if meta.is_paid_content
            && options.format != OutputFormat::Html
            && extract::looks_paywall_truncated(&extracted.content)
        {
            extracted.mark_incomplete_if(true, extract::CompletenessFlags::PAYWALL_TRUNCATED);
            merge_warning(
                &mut extracted.warning,
                Some(extract::PAYWALL_TRUNCATED_WARNING.to_string()),
            );
        }
    }

    projection_checkpoint()?;
    // The renderer sets both flags so that releases without `still_loading` also see a partial page.
    let still_loading = page.capture_meta.still_loading;
    let reveal_capped = page.capture_meta.reveal_capped && !still_loading;
    if !page.capture_meta.revealed_panels.is_empty() || reveal_capped {
        extract::merge_revealed_panels(
            extracted,
            &page.capture_meta.revealed_panels,
            reveal_capped,
            extract_url,
            options,
        );
    }
    extracted.mark_incomplete_if(reveal_capped, extract::CompletenessFlags::REVEAL_CAPPED);
    extracted.mark_incomplete_if(still_loading, extract::CompletenessFlags::STILL_LOADING);
    extracted.mark_incomplete_if(
        matches!(
            representation.strategy.as_str(),
            "feed_rewrite" | "structured_api"
        ),
        extract::CompletenessFlags::ALTERNATE_SUBSET,
    );

    // Spec §4.2: disable passive XHR dataset indexing by default when
    // authenticated so opaque token-bearing API URLs are never promoted.
    if !authenticated {
        crate::transport::reveal::filter_and_index_xhr_datasets(
            &page.final_url,
            &page.capture_meta.datasets,
            &mut extracted.resources,
        );
    }
    extracted.filter_resources(&options.resource_kinds);
    Ok(draft)
}

fn take_page_warning(page: &mut AcquiredPageDetails, authenticated: bool) -> Option<String> {
    let mut warning = page.warning.take();
    let mut reveal = page.capture_meta.reveal_warning.take();
    if authenticated {
        warning = warning.map(|_| "authenticated page returned with advisory warning".to_string());
        reveal = reveal.map(|_| "authenticated reveal completed with advisory warning".to_string());
    }
    merge_warning(&mut warning, reveal);
    warning
}

pub type NavigationLinks = Vec<(url::Url, Option<String>, extract::dom::LinkPriority)>;

/// Extract fence-aware navigation links from a Markdown representation.
fn extract_markdown_links_with_titles(
    markdown: &str,
    base: &url::Url,
    additional: NavigationLinks,
) -> extract::dom::NavigationOutput {
    let mut links = extract::dom::Navigation::default();
    crate::extract::native_markdown::visit_inline_links(markdown, |label, href| {
        links.add(href, base, extract::dom::LinkPriority::Normal, || {
            crate::extract::normalize_navigation_title(label)
        });
    });
    links.merge(additional);
    links.finish()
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
    ctx: &dyn Acquisition,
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
        use crate::classify::ResponseClassification;

        let reject = |reason| FetchError::UnsupportedContentType {
            url: response.final_url.clone(),
            content_type: response.content_type.clone(),
            byte_count: response.body.len(),
            reason,
            saved_file: None,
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

struct DownloadReq<'a> {
    url: &'a str,
    respect_robots: bool,
    req_opts: &'a RequestHeaderOptions,
    purpose: RequestPurpose,
    initiating_site: Option<&'a SiteKey>,
    require_200: bool,
}

async fn download_checked(
    ctx: &dyn Acquisition,
    dl: DownloadReq<'_>,
    transport_name: &mut Option<String>,
) -> Result<(url::Url, HttpResponse), FetchError> {
    let (parsed, host) =
        resolve_and_check_robots(ctx, dl.url, false, dl.respect_robots, false).await?;
    let authorized_origin = validate_authenticated_origin(ctx, &parsed)?;
    let max_bytes = ctx
        .max_response_bytes()
        .unwrap_or(DEFAULT_RAW_MAX_RESPONSE_BYTES);
    let client = ctx.client().map_err(FetchError::Transport)?;
    *transport_name = Some(client.transport_name().to_string());
    let resp = execute_ctx_http_get(
        ctx,
        &client,
        parsed.as_str(),
        CtxHttpGetRequest {
            timeout: ctx.timeout(),
            max_body_bytes: max_bytes,
            opts: dl.req_opts,
            purpose: dl.purpose,
            authorized_origin: authorized_origin.as_ref(),
            explicit_initiating_site: dl.initiating_site,
        },
    )
    .await
    .map_err(|e| map_transport_error(parsed.as_str(), e, max_bytes))?;
    acquire::definitive_header_challenge(&resp)?;
    let (resp, ()) = inspect_response(resp, acquire::reject_download_probe_challenge).await?;
    if dl.respect_robots && resp.final_url != parsed.as_str() {
        let robots_client = ctx.robots_client().map_err(FetchError::Transport)?;
        if !ctx
            .robots()
            .is_allowed(&robots_client, &resp.final_url)
            .await
        {
            return Err(FetchError::RobotsDisallowed {
                host: url::Url::parse(&resp.final_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or(host),
                url: resp.final_url,
            });
        }
    }
    if resp.status >= 400 || resp.status == 206 || (dl.require_200 && resp.status != 200) {
        return Err(FetchError::HttpError {
            url: resp.final_url,
            status: resp.status,
        });
    }
    ctx.forget_site(&crate::policy::SiteCache::key(&parsed));
    Ok((parsed, resp))
}

struct DownloadLog<'a> {
    url: &'a str,
    start: Instant,
    raw: bool,
    staged: bool,
    fallback_strategy: &'static str,
    transport_name: Option<String>,
    hist_ticket: crate::history::HistoryTicket,
}

async fn finish_download<T>(
    ctx: &dyn Acquisition,
    log: DownloadLog<'_>,
    inner: Result<(T, DownloadSuccess), FetchError>,
) -> Result<T, FetchError> {
    let outcome = inner.as_ref().map(|(_, s)| s);
    let (ok, error_kind, strat, timing_ms, raw_bytes) = match outcome {
        Ok(res) => (
            true,
            None,
            log.transport_name
                .or_else(|| Some(log.fallback_strategy.to_string())),
            res.timing_ms,
            res.bytes,
        ),
        Err(err) => (
            false,
            Some(fetch_error_kind(err).to_string()),
            log.transport_name,
            log.start.elapsed().as_millis() as u64,
            0,
        ),
    };
    record_fetch_telemetry(
        ctx,
        StatsEvent::Fetch {
            surface: ctx.caller_surface(),
            ok,
            raw: log.raw,
            staged: log.staged,
            strategy: strat.clone(),
            cached: false,
            escalated: false,
            outcome: None,
            error_kind: error_kind.clone(),
            raw_bytes,
            output_bytes: raw_bytes,
            timing_ms,
            surgical: SurgicalFlags::default(),
        },
        outcome.err().map(|err| FetchFailureRecord {
            err,
            requested_url: Some(log.url),
            strategy: strat.as_deref().or(Some(log.fallback_strategy)),
            escalated: false,
            timing_ms,
        }),
    )
    .await;
    if log.hist_ticket.is_enabled() {
        let obs = match outcome {
            Ok(res) => crate::history::FetchObservation {
                request_url: log.url.to_string(),
                final_url: Some(res.final_url.clone()),
                ok: true,
                delivery: crate::history::DeliveryStatus::Returned,
                status_code: Some(res.status_code),
                content_type: res.content_type.clone(),
                strategy: strat,
                raw: log.raw,
                staged: log.staged,
                acquired_sha256: res.acquired_sha256.clone(),
                raw_bytes: res.bytes,
                output_bytes: res.bytes,
                timing_ms,
                custody: res.custody.clone(),
                ..Default::default()
            },
            Err(err) => crate::history::FetchObservation {
                request_url: log.url.to_string(),
                ok: false,
                delivery: crate::history::DeliveryStatus::Failed,
                status_code: fetch_error_status(err),
                strategy: strat.or_else(|| Some(log.fallback_strategy.to_string())),
                raw: log.raw,
                staged: log.staged,
                timing_ms,
                error_kind,
                ..Default::default()
            },
        };
        ctx.record_history_with_ticket_async(log.hist_ticket, move |rec| rec.record_fetch(&obs))
            .await;
    }
    let result = inner.map(|(val, _)| val);
    if ctx.is_authenticated() {
        result.map_err(sanitize_authenticated_error)
    } else {
        result
    }
}

pub async fn fetch_raw_with_checks(
    ctx: &dyn Acquisition,
    url: &str,
    respect_robots: bool,
    checks: Option<DownloadChecks<'_>>,
) -> Result<FetchRawResult, FetchError> {
    let start = Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let mut transport_name = None;
    let inner = async {
        let req_opts = RequestHeaderOptions::default();
        let (_, resp) = download_checked(
            ctx,
            DownloadReq {
                url,
                respect_robots,
                req_opts: &req_opts,
                purpose: RequestPurpose::TopLevelNavigation,
                initiating_site: None,
                require_200: checks.is_some(),
            },
            &mut transport_name,
        )
        .await?;
        let timing_ms = start.elapsed().as_millis() as u64;
        let (resp, acquired_sha256) = if let Some(checks) = checks {
            let requested = url.to_owned();
            let expected_sha256 = checks.expected_sha256.map(str::to_owned);
            let expected_content_type = checks.expected_content_type.map(str::to_owned);
            let (resp, digest) = inspect_response(resp, move |resp| {
                DownloadChecks {
                    expected_sha256: expected_sha256.as_deref(),
                    expected_content_type: expected_content_type.as_deref(),
                }
                .verify(&requested, resp)
            })
            .await?;
            (resp, Some(digest))
        } else {
            (resp, None)
        };
        let summary = DownloadSuccess {
            final_url: resp.final_url.clone(),
            status_code: resp.status,
            content_type: resp.content_type.clone(),
            acquired_sha256: acquired_sha256.clone(),
            bytes: resp.body.len() as u64,
            timing_ms,
            custody: custody_from_response_evidence(&resp.cache_evidence),
        };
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
            summary,
        ))
    }
    .await;
    finish_download(
        ctx,
        DownloadLog {
            url,
            start,
            raw: true,
            staged: false,
            fallback_strategy: "raw",
            transport_name,
            hist_ticket,
        },
        inner,
    )
    .await
}

pub async fn fetch_staged_asset(
    ctx: &dyn Acquisition,
    url: &str,
    referer: Option<&str>,
    respect_robots: bool,
) -> std::result::Result<StagedAssetOutput, FetchError> {
    let start = Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let mut transport_name = None;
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
            DownloadReq {
                url,
                respect_robots,
                req_opts: &req_opts,
                purpose: RequestPurpose::Subresource,
                initiating_site: initiating_site.as_ref(),
                require_200: false,
            },
            &mut transport_name,
        )
        .await?;
        let timing_ms = start.elapsed().as_millis() as u64;
        let final_url_parsed = url::Url::parse(&resp.final_url).unwrap_or_else(|_| parsed.clone());
        let staged = stage_for_ctx(
            ctx,
            &final_url_parsed,
            resp.content_type.as_deref(),
            resp.body,
            None,
        )
        .await
        .map_err(FetchError::Transport)?;
        let summary = DownloadSuccess {
            final_url: resp.final_url.clone(),
            status_code: resp.status,
            content_type: staged.content_type.clone(),
            acquired_sha256: Some(staged.acquired_sha256.clone()),
            bytes: staged.byte_count as u64,
            timing_ms,
            custody: custody_from_response_evidence(&resp.cache_evidence),
        };
        Ok((
            StagedAssetOutput {
                url: url.to_string(),
                final_url: resp.final_url,
                status_code: resp.status,
                content_type: staged.content_type,
                byte_count: staged.byte_count,
                acquired_sha256: staged.acquired_sha256,
                staged_path: staged.path.display().to_string(),
                timing_ms,
            },
            summary,
        ))
    }
    .await;
    finish_download(
        ctx,
        DownloadLog {
            url,
            start,
            raw: false,
            staged: true,
            fallback_strategy: "staged",
            transport_name,
            hist_ticket,
        },
        inner,
    )
    .await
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

// Cache observations are issued only by the runtime that owns the
// corresponding generation. No authenticated path can observe or publish.
impl dyn Acquisition + '_ {
    async fn lookup_page(
        &self,
        key: String,
        now: u64,
    ) -> Option<(crate::policy::PageCacheLookup, u64, Option<u64>)> {
        self.anonymous()?
            .page_cache
            .lookup_for_acquisition_async(key, now)
            .await
    }
    async fn commit_page(&self, commit: crate::policy::page_cache::CacheCommit<'_>) {
        if let Some(ctx) = self.anonymous() {
            ctx.page_cache.commit_or_evict_async(commit).await;
        }
    }
    fn forget_site(&self, key: &str) {
        if let Some(ctx) = self.anonymous() {
            ctx.site_cache.forget(key);
        }
    }
}

fn resolve_target_url(ctx: &dyn Acquisition, parsed: &url::Url, apply_rewrites: bool) -> url::Url {
    if !apply_rewrites {
        return parsed.clone();
    }
    ctx.anonymous()
        .and_then(|a| a.rules.rewrite_url(parsed))
        .unwrap_or_else(|| parsed.clone())
}

#[cfg(test)]
mod tests;
