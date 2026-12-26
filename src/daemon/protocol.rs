use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::extract::RevealPolicy;
use crate::transport::cef::CefStartupFailureKind;
use crate::transport::{
    DiagnosticHeaders, HttpCacheEvidence, SubresourceDest, TransportErrorKind, WebBotAuthHeaders,
};

pub const PROTOCOL_VERSION: u32 = 7;
pub const BUILD_ID: &str = env!("PLEB_BUILD_ID");
pub const SOCKET_NAME: &str = "daemon.sock";
pub const LOCK_NAME: &str = "daemon.lock";
pub const LOG_NAME: &str = "daemon.log";
pub const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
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

pub fn storage_key(proxy: Option<&str>) -> String {
    let trimmed = proxy.map(str::trim).filter(|s| !s.is_empty());
    let Some(proxy_url) = trimmed else {
        return "direct".to_string();
    };
    let hash = crate::fnv1a_64_extend(crate::FNV1A_64_OFFSET_BASIS, proxy_url.as_bytes());
    format!("proxy-{hash:016x}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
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

    pub(crate) fn is_idempotent(&self) -> bool {
        match self {
            Self::SearchHttp { method, .. } => {
                method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
            }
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
        match self {
            Self::Ping => f.write_str("DaemonRequest::Ping"),
            Self::Shutdown { expected_build_id } => f
                .debug_struct("DaemonRequest::Shutdown")
                .field("expected_build_id", expected_build_id)
                .finish(),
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
                expected_protocol_version,
                expected_build_id,
            } => {
                let redacted_proxy = proxy
                    .as_deref()
                    .map(crate::transport::proxy::ParsedProxyUrl::sanitize_for_display);
                f.debug_struct("DaemonRequest::HttpGet")
                    .field("url", url)
                    .field("proxy", &redacted_proxy)
                    .field("timeout_ms", timeout_ms)
                    .field("max_body_bytes", max_body_bytes)
                    .field("accept_markdown", accept_markdown)
                    .field("referer", referer)
                    .field("subresource_dest", subresource_dest)
                    .field("web_bot_auth", &web_bot_auth.as_ref().map(|_| "[REDACTED]"))
                    .field("disable_redirects", disable_redirects)
                    .field("if_none_match", if_none_match)
                    .field("if_modified_since", if_modified_since)
                    .field("stateless_anonymous", stateless_anonymous)
                    .field("named_host", named_host)
                    .field("pdf_max_body_bytes", pdf_max_body_bytes)
                    .field("expected_protocol_version", expected_protocol_version)
                    .field("expected_build_id", expected_build_id)
                    .finish()
            }
            Self::CefRender {
                url,
                wait_for_selector,
                proxy,
                timeout_ms,
                reveal,
                scroll_steps,
                expected_protocol_version,
                expected_build_id,
            } => {
                let redacted_proxy = proxy
                    .as_deref()
                    .map(crate::transport::proxy::ParsedProxyUrl::sanitize_for_display);
                f.debug_struct("DaemonRequest::CefRender")
                    .field("url", url)
                    .field("wait_for_selector", wait_for_selector)
                    .field("proxy", &redacted_proxy)
                    .field("timeout_ms", timeout_ms)
                    .field("reveal", reveal)
                    .field("scroll_steps", scroll_steps)
                    .field("expected_protocol_version", expected_protocol_version)
                    .field("expected_build_id", expected_build_id)
                    .finish()
            }
            Self::DigestLookup {
                proxy_key,
                request_url,
                class_key,
                sha256,
                expected_protocol_version,
                expected_build_id,
            } => f
                .debug_struct("DaemonRequest::DigestLookup")
                .field("proxy_key", proxy_key)
                .field("request_url", request_url)
                .field("class_key", class_key)
                .field("sha256", sha256)
                .field("expected_protocol_version", expected_protocol_version)
                .field("expected_build_id", expected_build_id)
                .finish(),
            Self::DigestStore {
                proxy_key,
                request_url,
                class_key,
                sha256,
                body_bytes,
                meta_bytes,
                expected_protocol_version,
                expected_build_id,
            } => f
                .debug_struct("DaemonRequest::DigestStore")
                .field("proxy_key", proxy_key)
                .field("request_url", request_url)
                .field("class_key", class_key)
                .field("sha256", sha256)
                .field("body_bytes", body_bytes)
                .field("meta_bytes", meta_bytes)
                .field("expected_protocol_version", expected_protocol_version)
                .field("expected_build_id", expected_build_id)
                .finish(),
            Self::SearchHttp {
                method,
                url,
                headers,
                body_bytes,
                timeout_ms,
                max_body_bytes,
                expected_protocol_version,
                expected_build_id,
            } => {
                let redacted_url = url.split_once('?').map_or(url.as_str(), |(base, _)| base);
                f.debug_struct("DaemonRequest::SearchHttp")
                    .field("method", method)
                    .field("url", &redacted_url)
                    .field(
                        "headers",
                        &format!("[REDACTED; {} header(s)]", headers.len()),
                    )
                    .field("body_bytes", body_bytes)
                    .field("timeout_ms", timeout_ms)
                    .field("max_body_bytes", max_body_bytes)
                    .field("expected_protocol_version", expected_protocol_version)
                    .field("expected_build_id", expected_build_id)
                    .finish()
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DaemonTruncatedFrameError(pub String);

#[derive(Debug, Serialize, Deserialize)]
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
            pid: None,
            active_requests: None,
            uptime_secs: None,
            daemon_exe_current: None,
            cronet_slots: None,
            cef_renderers_alive: None,
            status_code: None,
            final_url: None,
            content_type: None,
            link_header: None,
            location_header: None,
            diagnostics: DiagnosticHeaders::default(),
            response_headers: Vec::new(),
            cache_evidence: None,
            body_bytes: 0,
            meta_bytes: 0,
            error: None,
            error_kind: None,
            block_reason: None,
            cef_startup_failure: None,
            error_retryable: false,
            version_rejected_before_exec: false,
            limit_bytes: None,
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
        if let Some(too_large) = err.downcast_ref::<crate::transport::ResponseTooLargeError>() {
            let mut hdr = Self::err(
                err.to_string(),
                Some(TransportErrorKind::ResponseTooLarge),
                Some(too_large.limit_bytes),
            );
            if cef {
                hdr = hdr
                    .with_cef_startup_failure(crate::transport::cef::cef_startup_failure_kind(err));
            }
            return hdr;
        }
        if !cef {
            if let Some(challenge) = err.downcast_ref::<crate::transport::ChallengeTransportError>()
            {
                return Self::challenge(challenge);
            }
        }
        let startup_failure = if cef {
            crate::transport::cef::cef_startup_failure_kind(err)
        } else {
            None
        };
        let kind = if startup_failure.is_some() {
            TransportErrorKind::LoadError
        } else {
            crate::transport::transport_error_kind(err).unwrap_or(TransportErrorKind::Network)
        };
        let mut hdr = Self::err(err.to_string(), Some(kind), None);
        if cef {
            hdr = hdr.with_cef_startup_failure(startup_failure);
        } else {
            hdr = hdr.with_retryable(crate::transport::is_retryable_network_error(err));
        }
        hdr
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
                return Err(anyhow::Error::new(DaemonTruncatedFrameError(format!(
                    "daemon closed connection mid-response header: {err}"
                ))));
            }
            Err(err) => return Err(err.into()),
        };
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(anyhow::Error::new(DaemonTruncatedFrameError(
                "daemon closed connection mid-response header (unexpected EOF before newline)"
                    .to_string(),
            )));
        }
        if let Some(nl_pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + nl_pos > max_bytes {
                bail!("daemon frame header exceeded {max_bytes} byte limit");
            }
            buf.extend_from_slice(&chunk[..nl_pos]);
            reader.consume(nl_pos + 1);
            break;
        }
        if buf.len() + chunk.len() > max_bytes {
            bail!("daemon frame header exceeded {max_bytes} byte limit");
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

pub async fn write_frame_slices<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &DaemonResponseHeader,
    slices: &[&[u8]],
) -> Result<()> {
    let total_bytes: usize = slices.iter().map(|s| s.len()).sum();
    debug_assert_eq!(total_bytes, header.body_bytes);
    let mut encoded = serde_json::to_string(header)?;
    encoded.push('\n');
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
    let Some(line) = read_bounded_line(reader, MAX_HEADER_LINE_BYTES).await? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed connection without a response",
        )
        .into());
    };
    let header: DaemonResponseHeader = serde_json::from_str(line.trim()).map_err(|err| {
        anyhow::Error::new(DaemonTruncatedFrameError(format!(
            "daemon returned malformed response header: {err}"
        )))
    })?;
    let effective_limit = max_body_bytes.min(MAX_FRAME_BODY_BYTES);
    if header.body_bytes > effective_limit {
        bail!(
            "daemon response body exceeded {} byte frame limit ({} bytes)",
            effective_limit,
            header.body_bytes
        );
    }
    let mut body = vec![0u8; header.body_bytes];
    if header.body_bytes > 0 {
        reader.read_exact(&mut body).await.map_err(|err| {
            anyhow::Error::new(DaemonTruncatedFrameError(format!(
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
        assert!(err.is::<DaemonTruncatedFrameError>());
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
        assert!(err.is::<DaemonTruncatedFrameError>());
        assert_eq!(
            crate::transport::transport_error_kind(&err),
            Some(TransportErrorKind::Network)
        );
    }
}
