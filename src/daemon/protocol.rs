use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::extract::RevealPolicy;
use crate::transport::cef::{CefCacheCustody, CefStartupFailureKind};
use crate::transport::{
    DiagnosticHeaders, HttpCacheEvidence, SubresourceDest, TransportError, TransportErrorKind,
    WebBotAuthHeaders,
};

pub const PROTOCOL_VERSION: u32 = 7;
pub const BUILD_ID: &str = env!("PLEB_BUILD_ID");
pub const SOCKET_NAME: &str = "daemon.sock";
pub const LOCK_NAME: &str = "daemon.lock";
pub const LOG_NAME: &str = "daemon.log";
pub const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
/// Maximum JSON-encoded daemon response header line bytes.
///
/// Sized above worst-case JSON-escaped 64 KiB HTTP/1 response header blocks
/// (`\u00XX` = 6x expansion) plus `DiagnosticHeaders`, `HttpCacheEvidence`,
/// and framing fields so headers accepted by local HTTP/1 never fail framing
/// over daemon IPC.
pub const MAX_RESPONSE_HEADER_LINE_BYTES: usize = 512 * 1024;
const _: () = assert!(
    MAX_RESPONSE_HEADER_LINE_BYTES
        >= crate::transport::http1::MAX_HEADER_BLOCK_BYTES * 6 + 128 * 1024
);
// A rendered page's custody record arrives in the renderer's own header line.
const _: () = assert!(
    MAX_RESPONSE_HEADER_LINE_BYTES
        >= crate::transport::cef::MAX_RENDER_HEADER_LINE_BYTES + 128 * 1024
);
pub const MAX_FRAME_BODY_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_DIGEST_ENTRY_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_DIGEST_META_BYTES: usize = 256 * 1024;
pub const MAX_SEARCH_REQUEST_BODY_BYTES: usize = 256 * 1024;
pub const MAX_SEARCH_HEADER_COUNT: usize = 16;
pub const DEFAULT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DigestBufferMetadata {
    pub request_url: String,
    pub final_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_base_url: Option<String>,
    pub status_code: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub strategy: String,
    #[serde(default)]
    pub verified_public_egress: bool,
    #[serde(default)]
    pub transport_used_cookies: bool,
    #[serde(default)]
    pub markdown_discovery_checked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirect_urls: Vec<String>,
    #[serde(default)]
    pub had_redirects: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_metadata: Option<crate::policy::page_cache::MirrorMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigational_links: Option<crate::policy::page_cache::CachedNavigationLinks>,
    #[serde(default)]
    pub capture_meta: crate::transport::BrowserCaptureMetadata,
}

pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SOCKET_NAME)
}

pub fn lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(LOCK_NAME)
}

pub fn log_path(state_dir: &Path) -> PathBuf {
    state_dir.join(LOG_NAME)
}

pub use crate::net_identity::storage_key;

#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema)]
pub struct DaemonStatus {
    pub pid: u32,
    pub protocol_version: u32,
    pub build_id: String,
    pub active_requests: usize,
    pub cronet_slots: usize,
    pub cef_renderers_alive: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Shutdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_build_id: Option<String>,
    },
    HttpGet {
        url: String,
        proxy: Option<String>,
        timeout_ms: u64,
        max_body_bytes: usize,
        #[serde(default)]
        accept_markdown: bool,
        #[serde(default)]
        referer: Option<String>,
        #[serde(default)]
        subresource_dest: Option<SubresourceDest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        web_bot_auth: Option<WebBotAuthHeaders>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        disable_redirects: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_none_match: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_modified_since: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stateless_anonymous: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        named_host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pdf_max_body_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        product_user_agent: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_protocol_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_build_id: Option<String>,
    },
    CefRender {
        url: String,
        wait_for_selector: Option<String>,
        proxy: Option<String>,
        timeout_ms: u64,
        #[serde(default)]
        reveal: RevealPolicy,
        #[serde(default)]
        scroll_steps: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_protocol_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_build_id: Option<String>,
    },
    DigestLookup {
        proxy_key: String,
        request_url: String,
        class_key: String,
        sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_protocol_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_build_id: Option<String>,
    },
    DigestStore {
        proxy_key: String,
        request_url: String,
        class_key: String,
        sha256: String,
        body_bytes: usize,
        meta_bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_protocol_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_build_id: Option<String>,
    },
    SearchHttp {
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        #[serde(default)]
        body_bytes: usize,
        timeout_ms: u64,
        max_body_bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_protocol_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_build_id: Option<String>,
    },
}

impl DaemonRequest {
    pub(crate) fn set_expected_build_id(&mut self, build_id: Option<String>) {
        match self {
            Self::Ping => {}
            Self::Shutdown { expected_build_id }
            | Self::HttpGet {
                expected_build_id, ..
            }
            | Self::CefRender {
                expected_build_id, ..
            }
            | Self::DigestLookup {
                expected_build_id, ..
            }
            | Self::DigestStore {
                expected_build_id, ..
            }
            | Self::SearchHttp {
                expected_build_id, ..
            } => {
                *expected_build_id = build_id;
            }
        }
    }

    pub(crate) fn expected_version(&self) -> Option<(Option<u32>, Option<&str>, bool)> {
        match self {
            Self::Ping | Self::Shutdown { .. } => None,
            Self::HttpGet {
                expected_protocol_version: v,
                expected_build_id: b,
                ..
            }
            | Self::CefRender {
                expected_protocol_version: v,
                expected_build_id: b,
                ..
            }
            | Self::SearchHttp {
                expected_protocol_version: v,
                expected_build_id: b,
                ..
            } => Some((*v, b.as_deref(), true)),
            Self::DigestLookup {
                expected_protocol_version: v,
                expected_build_id: b,
                ..
            }
            | Self::DigestStore {
                expected_protocol_version: v,
                expected_build_id: b,
                ..
            } => Some((*v, b.as_deref(), false)),
        }
    }

    pub(crate) fn permits_replay(&self) -> bool {
        match self {
            // A provider GET can consume a credit just like a POST.
            Self::SearchHttp { .. } => false,
            Self::Ping
            | Self::Shutdown { .. }
            | Self::HttpGet { .. }
            | Self::CefRender { .. }
            | Self::DigestLookup { .. }
            | Self::DigestStore { .. } => true,
        }
    }
}

impl std::fmt::Debug for DaemonRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        macro_rules! dbg_fields {
            ($name:literal $(, $k:ident $(=> $v:expr)?)* $(,)?) => {{
                let mut d = f.debug_struct($name);
                $(dbg_fields!(@one d $k $(=> $v)?);)*
                d.finish()
            }};
            (@one $d:ident $k:ident => $v:expr) => { $d.field(stringify!($k), &$v); };
            (@one $d:ident $k:ident) => { $d.field(stringify!($k), $k); };
        }
        let rp = |p: &Option<String>| {
            p.as_deref()
                .map(crate::transport::proxy::ParsedProxyUrl::sanitize_for_display)
        };
        match self {
            Self::Ping => f.write_str("DaemonRequest::Ping"),
            Self::Shutdown { expected_build_id } => {
                dbg_fields!("DaemonRequest::Shutdown", expected_build_id)
            }
            Self::HttpGet {
                url,
                proxy,
                timeout_ms,
                max_body_bytes,
                accept_markdown,
                referer,
                subresource_dest,
                web_bot_auth,
                disable_redirects,
                if_none_match,
                if_modified_since,
                stateless_anonymous,
                named_host,
                pdf_max_body_bytes,
                product_user_agent,
                expected_protocol_version,
                expected_build_id,
            } => dbg_fields!(
                "DaemonRequest::HttpGet", url, proxy => rp(proxy), timeout_ms, max_body_bytes,
                accept_markdown, referer, subresource_dest,
                web_bot_auth => web_bot_auth.as_ref().map(|_| "[REDACTED]"),
                disable_redirects, if_none_match, if_modified_since, stateless_anonymous,
                named_host, pdf_max_body_bytes, product_user_agent, expected_protocol_version, expected_build_id
            ),
            Self::CefRender {
                url,
                wait_for_selector,
                proxy,
                timeout_ms,
                reveal,
                scroll_steps,
                expected_protocol_version,
                expected_build_id,
            } => dbg_fields!(
                "DaemonRequest::CefRender", url, wait_for_selector, proxy => rp(proxy),
                timeout_ms, reveal, scroll_steps, expected_protocol_version, expected_build_id
            ),
            Self::DigestLookup {
                proxy_key,
                request_url,
                class_key,
                sha256,
                expected_protocol_version,
                expected_build_id,
            } => dbg_fields!(
                "DaemonRequest::DigestLookup",
                proxy_key,
                request_url,
                class_key,
                sha256,
                expected_protocol_version,
                expected_build_id
            ),
            Self::DigestStore {
                proxy_key,
                request_url,
                class_key,
                sha256,
                body_bytes,
                meta_bytes,
                expected_protocol_version,
                expected_build_id,
            } => dbg_fields!(
                "DaemonRequest::DigestStore",
                proxy_key,
                request_url,
                class_key,
                sha256,
                body_bytes,
                meta_bytes,
                expected_protocol_version,
                expected_build_id
            ),
            Self::SearchHttp {
                method,
                url,
                headers,
                body_bytes,
                timeout_ms,
                max_body_bytes,
                expected_protocol_version,
                expected_build_id,
            } => dbg_fields!(
                "DaemonRequest::SearchHttp", method,
                url => url.split_once('?').map_or(url.as_str(), |(base, _)| base),
                headers => format!("[REDACTED; {} header(s)]", headers.len()),
                body_bytes, timeout_ms, max_body_bytes, expected_protocol_version, expected_build_id
            ),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DaemonResponseHeader {
    pub ok: bool,
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(default)]
    pub build_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cef_policy_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cronet_enabled: Option<bool>,
    /// The daemon looks up host names chosen by a page. Older daemons do not send this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checks_named_host: bool,
    /// Older daemons could replay a provider GET on a stale pooled connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub search_single_dispatch: bool,
    /// Explicit server evidence that no provider request was attempted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub search_unsent: bool,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub active_requests: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_exe_current: Option<bool>,
    #[serde(default)]
    pub cronet_slots: Option<usize>,
    #[serde(default)]
    pub cef_renderers_alive: Option<usize>,
    #[serde(default)]
    pub status_code: Option<u16>,
    #[serde(default)]
    pub final_url: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub link_header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_header: Option<String>,
    #[serde(default, skip_serializing_if = "DiagnosticHeaders::is_empty")]
    pub diagnostics: DiagnosticHeaders,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_evidence: Option<HttpCacheEvidence>,
    /// Without this record the client may not reuse a rendered page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cef_cache_custody: Option<CefCacheCustody>,
    #[serde(default)]
    pub body_bytes: usize,
    #[serde(default)]
    pub meta_bytes: usize,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_kind: Option<TransportErrorKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<crate::policy::BlockReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cef_startup_failure: Option<CefStartupFailureKind>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error_retryable: bool,
    /// True only when the daemon rejected the request's `expected_protocol_version` or
    /// `expected_build_id` BEFORE executing any upstream HTTP or CEF work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub version_rejected_before_exec: bool,
    #[serde(default)]
    pub limit_bytes: Option<usize>,
}

impl DaemonResponseHeader {
    /// Reject cross-operation fields before interpreting the frame, especially
    /// before trusting a claim that a metered operation was never dispatched.
    fn validate_for(&self, request: &DaemonRequest) -> Result<()> {
        let invalid = || {
            TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "daemon response fields contradict the requested operation",
            )
        };
        let has_payload = self.body_bytes != 0 || self.meta_bytes != 0;
        let response_observed = self.status_code.is_some()
            || self.final_url.is_some()
            || self.content_type.is_some()
            || self.location_header.is_some()
            || self.link_header.is_some()
            || self.cache_evidence.is_some()
            || self.cef_cache_custody.is_some()
            || !self.response_headers.is_empty()
            || !self.diagnostics.is_empty();
        let valid_status = self
            .status_code
            .is_some_and(|code| (100..=599).contains(&code));
        if !self.ok {
            let kind = self.error_kind.ok_or_else(invalid)?;
            if has_payload || self.error.is_none() {
                return Err(invalid().into());
            }
            if self.search_unsent {
                let before_send = matches!(
                    kind,
                    TransportErrorKind::Timeout
                        | TransportErrorKind::Network
                        | TransportErrorKind::Canceled
                        | TransportErrorKind::ProtocolMismatch
                );
                if !self.search_single_dispatch
                    || !before_send
                    || !matches!(request, DaemonRequest::SearchHttp { .. })
                {
                    return Err(invalid().into());
                }
            }
            if self.version_rejected_before_exec && kind != TransportErrorKind::ProtocolMismatch {
                return Err(invalid().into());
            }
            let has_execution_evidence = response_observed
                || self.limit_bytes.is_some()
                || self.block_reason.is_some()
                || self.cef_startup_failure.is_some();
            if (self.search_unsent || self.version_rejected_before_exec) && has_execution_evidence {
                return Err(invalid().into());
            }
            if kind == TransportErrorKind::ChallengeBlocked
                && (!valid_status || self.final_url.is_none())
                || kind == TransportErrorKind::ResponseTooLarge && self.limit_bytes.is_none()
                || self.cef_startup_failure.is_some()
                    && !matches!(request, DaemonRequest::CefRender { .. })
            {
                return Err(invalid().into());
            }
            return Ok(());
        }
        if self.error.is_some()
            || self.error_kind.is_some()
            || self.error_retryable
            || self.search_unsent
            || self.version_rejected_before_exec
            || self.limit_bytes.is_some()
            || self.cef_startup_failure.is_some()
            || self.block_reason.is_some()
            || self.meta_bytes > self.body_bytes
            || self.cef_cache_custody.is_some()
                && !matches!(request, DaemonRequest::CefRender { .. })
        {
            return Err(invalid().into());
        }
        let valid = match request {
            DaemonRequest::HttpGet { .. } | DaemonRequest::CefRender { .. } => {
                let document =
                    valid_status && self.final_url.as_deref().is_some_and(|url| !url.is_empty());
                if matches!(request, DaemonRequest::CefRender { .. }) {
                    document
                        && self.meta_bytes <= crate::transport::reveal::MAX_TOTAL_REVEAL_META_BYTES
                        && self.body_bytes - self.meta_bytes
                            <= crate::transport::cef::MAX_HTML_BYTES
                } else {
                    document && self.meta_bytes == 0
                }
            }
            DaemonRequest::SearchHttp { .. } => {
                valid_status && self.meta_bytes == 0 && self.final_url.is_none()
            }
            DaemonRequest::DigestLookup { .. } => {
                !response_observed
                    && (!has_payload
                        || (self.meta_bytes > 0
                            && self.meta_bytes <= MAX_DIGEST_META_BYTES
                            && self.body_bytes - self.meta_bytes <= MAX_DIGEST_ENTRY_BYTES))
            }
            DaemonRequest::Ping
            | DaemonRequest::Shutdown { .. }
            | DaemonRequest::DigestStore { .. } => !response_observed && !has_payload,
        };
        if !valid {
            return Err(invalid().into());
        }
        Ok(())
    }

    pub(super) fn take_document_identity(&mut self, initial: &str) -> Result<(u16, String)> {
        let missing = || {
            TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "daemon document reply lacks a valid URL or status",
            )
        };
        let status = self
            .status_code
            .filter(|status| (100..=599).contains(status))
            .ok_or_else(missing)?;
        let target = self.final_url.take().ok_or_else(missing)?;
        let origin = url::Url::parse(initial).map_err(|_| missing())?;
        let final_url = url::Url::parse(&target).map_err(|_| missing())?;
        if !crate::policy::is_safe_redirect_url(&origin, &final_url) {
            return Err(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "blocked unsafe daemon final URL",
            )
            .into());
        }
        Ok((status, target))
    }

    pub(crate) fn challenge(error: &crate::transport::ChallengeTransportError) -> Self {
        let mut header = Self::err(
            error.reason.clone(),
            Some(TransportErrorKind::ChallengeBlocked),
            None,
        );
        header.status_code = Some(error.status);
        header.final_url = Some(error.url.clone());
        header.block_reason = Some(error.block_reason);
        header
    }

    pub fn ok_empty() -> Self {
        Self {
            ok: true,
            protocol_version: PROTOCOL_VERSION,
            build_id: BUILD_ID.to_string(),
            cef_policy_revision: Some(crate::transport::cef::EXPECTED_POLICY_REVISION.to_string()),
            cronet_enabled: Some(cfg!(feature = "cronet")),
            checks_named_host: true,
            search_single_dispatch: true,
            ..Default::default()
        }
    }

    pub fn err(
        message: impl Into<String>,
        kind: Option<TransportErrorKind>,
        limit_bytes: Option<usize>,
    ) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            error_kind: kind,
            limit_bytes,
            ..Self::ok_empty()
        }
    }

    pub fn version_mismatch(message: impl Into<String>) -> Self {
        let mut header = Self::err(message, Some(TransportErrorKind::ProtocolMismatch), None);
        header.version_rejected_before_exec = true;
        header
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.error_retryable = retryable;
        self
    }

    pub fn with_cef_startup_failure(mut self, failure: Option<CefStartupFailureKind>) -> Self {
        self.cef_startup_failure = failure;
        self
    }

    pub fn from_error(err: &anyhow::Error, cef: bool) -> Self {
        let startup = cef
            .then(|| crate::transport::cef::cef_startup_failure_kind(err))
            .flatten();
        if let Some(too_large) = err.downcast_ref::<crate::transport::ResponseTooLargeError>() {
            return Self::err(
                err.to_string(),
                Some(TransportErrorKind::ResponseTooLarge),
                Some(too_large.limit_bytes),
            )
            .with_cef_startup_failure(startup);
        }
        if let Some(ch) = err.downcast_ref::<crate::transport::ChallengeTransportError>() {
            return Self::challenge(ch);
        }
        let kind = if startup.is_some() {
            TransportErrorKind::LoadError
        } else {
            crate::transport::transport_error_kind(err).unwrap_or(TransportErrorKind::Network)
        };
        let hdr = Self::err(err.to_string(), Some(kind), None);
        if cef {
            hdr.with_cef_startup_failure(startup)
        } else {
            hdr.with_retryable(crate::transport::is_retryable_network_error(err))
        }
    }
}

pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let chunk = match reader.fill_buf().await {
            Ok(chunk) => chunk,
            Err(err) if !buf.is_empty() => {
                return Err(anyhow::Error::new(crate::transport::TruncatedFrameError(
                    format!("daemon closed connection mid-response header: {err}"),
                )));
            }
            Err(err) => return Err(err.into()),
        };
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(anyhow::Error::new(crate::transport::TruncatedFrameError(
                "daemon closed connection mid-response header (unexpected EOF before newline)"
                    .to_string(),
            )));
        }
        if let Some(nl_pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + nl_pos > max_bytes {
                return Err(anyhow::Error::new(crate::transport::TransportError::new(
                    TransportErrorKind::ProtocolMismatch,
                    format!("daemon frame header exceeded {max_bytes} byte limit"),
                )));
            }
            buf.extend_from_slice(&chunk[..nl_pos]);
            reader.consume(nl_pos + 1);
            break;
        }
        if buf.len() + chunk.len() > max_bytes {
            return Err(anyhow::Error::new(crate::transport::TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                format!("daemon frame header exceeded {max_bytes} byte limit"),
            )));
        }
        buf.extend_from_slice(chunk);
        let consumed = chunk.len();
        reader.consume(consumed);
    }

    while buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let line = String::from_utf8(buf)?;
    Ok(Some(line))
}

fn encode_response_header_line(header: &DaemonResponseHeader) -> Result<String> {
    let mut encoded = serde_json::to_string(header)?;
    if encoded.len() > MAX_RESPONSE_HEADER_LINE_BYTES {
        return Err(anyhow::Error::new(crate::transport::TransportError::new(
            TransportErrorKind::ProtocolMismatch,
            format!(
                "daemon response header exceeded {MAX_RESPONSE_HEADER_LINE_BYTES} byte limit ({} bytes)",
                encoded.len()
            ),
        )));
    }
    encoded.push('\n');
    Ok(encoded)
}

pub async fn write_frame_slices<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &DaemonResponseHeader,
    slices: &[&[u8]],
) -> Result<()> {
    let total_bytes: usize = slices.iter().map(|s| s.len()).sum();
    debug_assert_eq!(total_bytes, header.body_bytes);
    let encoded = encode_response_header_line(header)?;
    writer.write_all(encoded.as_bytes()).await?;
    for slice in slices {
        if !slice.is_empty() {
            writer.write_all(slice).await?;
        }
    }
    writer.flush().await?;
    Ok(())
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &DaemonResponseHeader,
    body: &[u8],
) -> Result<()> {
    write_frame_slices(writer, header, &[body]).await
}

pub async fn write_frame_slices_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &DaemonResponseHeader,
    slices: &[&[u8]],
    timeout: std::time::Duration,
) -> Result<()> {
    tokio::time::timeout(timeout, write_frame_slices(writer, header, slices))
        .await
        .map_err(|_| anyhow::anyhow!("timed out writing daemon response after {:?}", timeout))?
}

pub async fn write_frame_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &DaemonResponseHeader,
    body: &[u8],
    timeout: std::time::Duration,
) -> Result<()> {
    write_frame_slices_with_timeout(writer, header, &[body], timeout).await
}

pub async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    read_frame_bounded(reader, MAX_FRAME_BODY_BYTES).await
}

pub async fn read_frame_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_body_bytes: usize,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    read_frame_for(reader, max_body_bytes, None).await
}

pub(super) async fn read_frame_for<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_body_bytes: usize,
    request: Option<&DaemonRequest>,
) -> Result<(DaemonResponseHeader, Vec<u8>)> {
    let Some(line) = read_bounded_line(reader, MAX_RESPONSE_HEADER_LINE_BYTES).await? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed connection without a response",
        )
        .into());
    };
    let header: DaemonResponseHeader = serde_json::from_str(line.trim()).map_err(|err| {
        anyhow::Error::new(crate::transport::TruncatedFrameError(format!(
            "daemon returned malformed response header: {err}"
        )))
    })?;
    if let Some(request) = request {
        header.validate_for(request)?;
    }
    let effective_limit = max_body_bytes.min(MAX_FRAME_BODY_BYTES);
    if header.body_bytes > effective_limit {
        return Err(TransportError::new(
            TransportErrorKind::ProtocolMismatch,
            format!(
                "daemon response body exceeded {effective_limit} byte frame limit ({} bytes)",
                header.body_bytes
            ),
        )
        .into());
    }
    let mut body = vec![0u8; header.body_bytes];
    if header.body_bytes > 0 {
        reader.read_exact(&mut body).await.map_err(|err| {
            anyhow::Error::new(crate::transport::TruncatedFrameError(format!(
                "daemon closed connection mid-response body (expected {} bytes): {err}",
                header.body_bytes
            )))
        })?;
    }
    Ok((header, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn malformed_replies_are_rejected_before_payload_or_replay() {
        let request = DaemonRequest::SearchHttp {
            method: "GET".into(),
            url: "https://example.org".into(),
            headers: vec![],
            body_bytes: 0,
            timeout_ms: 1000,
            max_body_bytes: 1024,
            expected_protocol_version: Some(PROTOCOL_VERSION),
            expected_build_id: Some(BUILD_ID.into()),
        };
        let missing_status = DaemonResponseHeader::ok_empty();
        let mut contradictory =
            DaemonResponseHeader::err("failure", Some(TransportErrorKind::Network), None);
        contradictory.search_unsent = true;
        contradictory.status_code = Some(200);
        let mut rejected = DaemonResponseHeader::version_mismatch("rejected");
        rejected.body_bytes = 4096;
        let mut false_success = DaemonResponseHeader::ok_empty();
        false_success.status_code = Some(200);
        false_success.error_kind = Some(TransportErrorKind::Timeout);
        let mut custody_without_render = DaemonResponseHeader::ok_empty();
        custody_without_render.status_code = Some(200);
        custody_without_render.cef_cache_custody = Some(CefCacheCustody::default());
        for invalid in [
            missing_status,
            contradictory,
            rejected,
            false_success,
            custody_without_render,
        ] {
            let encoded = format!("{}\n", serde_json::to_string(&invalid).unwrap());
            let mut reader = tokio::io::BufReader::new(encoded.as_bytes());
            let error = read_frame_for(&mut reader, 8192, Some(&request))
                .await
                .unwrap_err();
            assert_eq!(
                crate::transport::transport_error_kind(&error),
                Some(TransportErrorKind::ProtocolMismatch)
            );
        }
    }

    #[tokio::test]
    async fn read_frame_bounded_rejects_oversized_body_before_allocation() {
        let mut hdr = DaemonResponseHeader::ok_empty();
        hdr.body_bytes = usize::MAX / 2;
        let line = format!("{}\n", serde_json::to_string(&hdr).unwrap());
        let mut reader = tokio::io::BufReader::new(line.as_bytes());
        let err = read_frame_bounded(&mut reader, 1024)
            .await
            .expect_err("oversized body_bytes must fail before allocating");
        assert!(err.to_string().contains("1024 byte frame limit"));
    }

    #[tokio::test]
    async fn read_frame_bounded_wraps_partial_body_eof_as_non_io_transport_error() {
        let mut hdr = DaemonResponseHeader::ok_empty();
        hdr.body_bytes = 64;
        let mut raw = format!("{}\n", serde_json::to_string(&hdr).unwrap()).into_bytes();
        raw.extend_from_slice(b"only-10-by");
        let mut reader = tokio::io::BufReader::new(raw.as_slice());
        let err = read_frame_bounded(&mut reader, 1024)
            .await
            .expect_err("truncated body must fail");
        assert!(
            err.downcast_ref::<std::io::Error>().is_none(),
            "mid-body EOF must not surface as raw io::Error (would trigger pre-response replay): {err:?}"
        );
        assert!(err.is::<crate::transport::TruncatedFrameError>());
        assert_eq!(
            crate::transport::transport_error_kind(&err),
            Some(TransportErrorKind::Network)
        );
        assert!(!crate::transport::is_retryable_network_error(&err));
    }

    #[tokio::test]
    async fn read_frame_bounded_wraps_partial_header_eof_as_truncated_frame_error() {
        let partial_header = b"{\"ok\":true,\"status_code\":200";
        let mut reader = tokio::io::BufReader::new(partial_header.as_slice());
        let err = read_frame_bounded(&mut reader, 1024)
            .await
            .expect_err("truncated header without newline must fail");
        assert!(err.downcast_ref::<std::io::Error>().is_none());
        assert!(err.is::<crate::transport::TruncatedFrameError>());
        assert_eq!(
            crate::transport::transport_error_kind(&err),
            Some(TransportErrorKind::Network)
        );
    }

    #[tokio::test]
    async fn f12_write_frame_slices_enforces_shared_response_header_bound() {
        let mut hdr = DaemonResponseHeader::ok_empty();
        hdr.link_header = Some("a".repeat(MAX_RESPONSE_HEADER_LINE_BYTES + 1));
        let mut sink = Vec::new();
        let err = write_frame_slices(&mut sink, &hdr, &[])
            .await
            .expect_err("oversized response header must fail before writing");
        assert!(sink.is_empty(), "writer must reject before emitting bytes");
        assert_eq!(
            crate::transport::transport_error_kind(&err),
            Some(TransportErrorKind::ProtocolMismatch)
        );
    }
}
