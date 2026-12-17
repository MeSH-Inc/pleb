pub mod cdp;
pub mod cef;
#[cfg(feature = "cronet")]
mod cronet;
#[cfg(feature = "cronet")]
mod cronet_ffi;
pub(crate) mod encoding;
pub(crate) mod http1;
#[doc(hidden)]
pub use http1::fuzz_parse_http1_bytes;
pub mod proxy;
pub mod reveal;
pub mod web_bot_auth;

pub use proxy::{NoProxyRule, ProxyPolicy};

pub use reveal::{
    BrowserCaptureMetadata, CapturedDataset, RevealedPanelKind, RevealedPanelSnapshot,
};

use crate::policy::page_cache::{classify_hop_evidence_refusal, PublicCaptureRefusal};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const CHROME_MAJOR: usize = 154;
const CHROME_FULL: &str = "154.0.8037.49";
pub const MARKDOWN_ACCEPT_HEADER: &str =
    "text/markdown, text/x-markdown;q=0.95, text/html;q=0.9, application/xhtml+xml;q=0.8, */*;q=0.7";
pub const IMAGE_ACCEPT_HEADER: &str =
    "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8";
pub const ASSET_ACCEPT_HEADER: &str = "*/*";
pub const DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_PDF_MAX_RESPONSE_BYTES: usize = 20 * 1024 * 1024;
pub const DEFAULT_RAW_MAX_RESPONSE_BYTES: usize = 128 * 1024 * 1024;

const MAX_CACHE_ETAG_BYTES: usize = 256;
const MAX_CACHE_HEADER_BYTES: usize = 128;
const MAX_CACHE_CONTROL_HEADER_BYTES: usize = 512;
const MAX_CACHE_HEADER_ENTRIES: usize = 16;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiagnosticHeaders {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cf_mitigated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cf_ray: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub www_authenticate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waf_action: Option<String>,
}

fn sanitize_header_value(raw: &str) -> Option<String> {
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= 128 {
        return Some(trimmed.to_string());
    }
    let mut end = 128;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    Some(trimmed[..end].to_string())
}

fn sanitize_bounded_cache_header(raw: &str, max_bytes: usize) -> Option<String> {
    let trimmed = raw.trim_matches([' ', '\t']);
    if trimmed.is_empty()
        || trimmed.len() > max_bytes
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn min_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Per-hop HTTP cache-policy evidence captured from transport headers without
/// persisting any cookie values.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HttpCacheEvidence {
    // Only the in-process DNS-pinned transport can attest to public egress.
    #[serde(skip)]
    pub verified_public_egress: bool,
    #[serde(skip)]
    pub markdown_discovery_checked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirect_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache_control: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vary: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chain_expires_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub had_set_cookie_any_hop: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub any_no_store: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disqualified_any_hop: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_refusal: Option<PublicCaptureRefusal>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transport_used_cookies: bool,
    /// An ordinary request with verified absent credentials. Evidence captures
    /// retain their stricter Vary policy even for anonymous requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub anonymous_cache_request: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_evidence_complete: bool,
}

impl HttpCacheEvidence {
    /// Initial neutral accumulator for a multi-hop chain before the first response.
    pub(crate) fn hop_accumulator(verified_public_egress: bool) -> Self {
        Self {
            verified_public_egress,
            cache_evidence_complete: true,
            ..Default::default()
        }
    }

    pub(crate) fn has_no_store_any_hop(&self) -> bool {
        self.any_no_store
            || matches!(
                self.first_refusal,
                Some(PublicCaptureRefusal::NoStore | PublicCaptureRefusal::InvalidCacheControl)
            )
            || (!self.cache_control.is_empty()
                && crate::policy::page_cache::cache_control_forbids_digest_buffer(
                    &self.cache_control,
                ))
    }

    /// Merge an earlier hop's policy evidence into `self` (the later/current response).
    /// Freshness headers stay with `self`, while earlier hop explicit freshness deadlines fold
    /// monotonically into `max_chain_expires_at_unix`, alongside chain-wide disqualifiers,
    /// completeness, cookie usage, `no-store`, public-egress attestation, and redirect history
    /// with earlier refusals taking precedence.
    #[doc(hidden)]
    pub fn merge_hop(&mut self, previous: &Self) {
        self.first_refusal =
            classify_hop_evidence_refusal(previous).or_else(|| classify_hop_evidence_refusal(self));
        self.disqualified_any_hop = self.first_refusal.is_some();
        self.verified_public_egress &= previous.verified_public_egress;
        if !previous.redirect_urls.is_empty() {
            self.redirect_urls
                .splice(..0, previous.redirect_urls.iter().cloned());
        }
        let prev_now = previous
            .received_at_unix
            .unwrap_or_else(crate::policy::page_cache::now_unix_secs);
        let prev_deadline = min_opt(
            previous.max_chain_expires_at_unix,
            crate::policy::page_cache::explicit_hop_deadline_unix(previous, prev_now),
        );
        self.max_chain_expires_at_unix = min_opt(self.max_chain_expires_at_unix, prev_deadline);
        self.cache_evidence_complete &= previous.cache_evidence_complete;
        self.had_set_cookie_any_hop |= previous.had_set_cookie_any_hop;
        self.any_no_store = self.has_no_store_any_hop() || previous.has_no_store_any_hop();
        self.transport_used_cookies |= previous.transport_used_cookies;
    }

    pub fn record_refusal(&mut self, refusal: PublicCaptureRefusal) {
        if matches!(
            refusal,
            PublicCaptureRefusal::NoStore | PublicCaptureRefusal::InvalidCacheControl
        ) {
            self.any_no_store = true;
        }
        self.first_refusal.get_or_insert(refusal);
        self.disqualified_any_hop = true;
    }

    pub fn capture_header(&mut self, name: &str, value: &str) {
        self.received_at_unix
            .get_or_insert_with(crate::policy::page_cache::now_unix_secs);
        if name.eq_ignore_ascii_case("set-cookie") {
            self.had_set_cookie_any_hop = true;
        } else if name.eq_ignore_ascii_case("etag") {
            if self.etag.is_none() {
                self.etag = sanitize_bounded_cache_header(value, MAX_CACHE_ETAG_BYTES);
            }
        } else if name.eq_ignore_ascii_case("last-modified") {
            if self.last_modified.is_none() {
                self.last_modified = sanitize_bounded_cache_header(value, MAX_CACHE_HEADER_BYTES);
            }
        } else if name.eq_ignore_ascii_case("cache-control") {
            if self.cache_control.len() < MAX_CACHE_HEADER_ENTRIES {
                if let Some(clean) =
                    sanitize_bounded_cache_header(value, MAX_CACHE_CONTROL_HEADER_BYTES)
                {
                    self.cache_control.push(clean);
                } else if !value.trim().is_empty() {
                    self.cache_evidence_complete = false;
                }
            } else {
                self.cache_evidence_complete = false;
            }
        } else if name.eq_ignore_ascii_case("vary") {
            if self.vary.len() < MAX_CACHE_HEADER_ENTRIES {
                if let Some(clean) =
                    sanitize_bounded_cache_header(value, MAX_CACHE_CONTROL_HEADER_BYTES)
                {
                    self.vary.push(clean);
                } else if !value.trim().is_empty() {
                    self.cache_evidence_complete = false;
                }
            } else {
                self.cache_evidence_complete = false;
            }
        } else if name.eq_ignore_ascii_case("expires") {
            if self.expires.is_none() {
                if let Some(clean) = sanitize_bounded_cache_header(value, MAX_CACHE_HEADER_BYTES) {
                    self.expires = Some(clean);
                } else {
                    self.cache_evidence_complete = false;
                }
            } else {
                self.cache_evidence_complete = false;
            }
        } else if name.eq_ignore_ascii_case("date") {
            if self.date.is_none() {
                if let Some(clean) = sanitize_bounded_cache_header(value, MAX_CACHE_HEADER_BYTES) {
                    self.date = Some(clean);
                } else {
                    self.cache_evidence_complete = false;
                }
            } else {
                self.cache_evidence_complete = false;
            }
        } else if name.eq_ignore_ascii_case("age") {
            if self.age_secs.is_some() {
                self.cache_evidence_complete = false;
            } else {
                let trimmed = value.trim();
                if let Ok(secs) = trimmed.parse::<u64>() {
                    self.age_secs = Some(secs);
                } else {
                    // Reject both empty and non-numeric Age headers (fail closed).
                    self.cache_evidence_complete = false;
                }
            }
        }
    }
}

pub(crate) const fn status_defers_public_capture_refusal(status: u16) -> bool {
    matches!(status, 403 | 429 | 503)
}

pub(crate) fn is_cache_policy_header_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("cache-control")
        || name.eq_ignore_ascii_case("vary")
        || name.eq_ignore_ascii_case("expires")
        || name.eq_ignore_ascii_case("date")
        || name.eq_ignore_ascii_case("age")
        || name.eq_ignore_ascii_case("etag")
        || name.eq_ignore_ascii_case("last-modified")
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BodySizeLimits {
    pub base: usize,
    pub pdf: Option<usize>,
}

pub(crate) fn effective_response_body_limit(
    limits: BodySizeLimits,
    content_type: Option<&str>,
    final_url: &str,
) -> usize {
    let Some(pdf_cap) = limits.pdf else {
        return limits.base;
    };
    let mime = crate::extract::extract_mime(content_type);
    let is_pdf_ct = matches!(
        mime.as_deref(),
        Some("application/pdf" | "application/x-pdf")
    );
    let is_octet_or_none = matches!(mime.as_deref(), None | Some("application/octet-stream"));
    let is_pdf_url = is_octet_or_none
        && url::Url::parse(final_url)
            .ok()
            .is_some_and(|u| crate::extract::url_path_ends_with_pdf(u.path()));
    if is_pdf_ct || is_pdf_url {
        pdf_cap
    } else {
        limits.base
    }
}

impl DiagnosticHeaders {
    pub fn is_empty(&self) -> bool {
        self.server.is_none()
            && self.cf_mitigated.is_none()
            && self.cf_ray.is_none()
            && self.retry_after.is_none()
            && self.www_authenticate.is_none()
            && self.waf_action.is_none()
    }

    pub fn capture_header(&mut self, name: &str, value: &str) {
        let Some(sanitized) = sanitize_header_value(value) else {
            return;
        };
        if name.eq_ignore_ascii_case("server") {
            if self.server.is_none() {
                self.server = Some(sanitized);
            }
        } else if name.eq_ignore_ascii_case("cf-mitigated") {
            if self.cf_mitigated.is_none() {
                self.cf_mitigated = Some(sanitized);
            }
        } else if name.eq_ignore_ascii_case("cf-ray") {
            if self.cf_ray.is_none() {
                self.cf_ray = Some(sanitized);
            }
        } else if name.eq_ignore_ascii_case("retry-after") {
            if self.retry_after.is_none() {
                self.retry_after = Some(sanitized);
            }
        } else if name.eq_ignore_ascii_case("www-authenticate") {
            if self.www_authenticate.is_none() {
                self.www_authenticate = Some(sanitized);
            }
        } else if name.eq_ignore_ascii_case("x-amzn-waf-action") {
            if self
                .waf_action
                .as_deref()
                .is_none_or(|v| !v.starts_with("aws-waf:"))
            {
                self.waf_action = sanitize_header_value(&format!("aws-waf:{sanitized}"));
            }
        } else if name.eq_ignore_ascii_case("x-datadome") {
            if self.waf_action.is_none() {
                self.waf_action = Some("datadome".to_string());
            }
        } else if name.eq_ignore_ascii_case("x-sucuri-id") {
            if self.waf_action.is_none() {
                self.waf_action = Some("sucuri".to_string());
            }
        } else if name.eq_ignore_ascii_case("x-iinfo") && self.waf_action.is_none() {
            self.waf_action = Some("imperva".to_string());
        }
    }

    pub fn is_edge_waf(&self) -> bool {
        if self.cf_ray.is_some() || self.cf_mitigated.is_some() || self.waf_action.is_some() {
            return true;
        }
        self.server.as_deref().is_some_and(|s| {
            let lower = s.to_ascii_lowercase();
            [
                "cloudflare",
                "akamai",
                "cloudfront",
                "fastly",
                "sucuri",
                "imperva",
                "incapsula",
                "ddos-guard",
                "datadome",
                "varnish",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
        })
    }

    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(ref v) = self.server {
            parts.push(format!("server={v}"));
        }
        if let Some(ref v) = self.cf_mitigated {
            parts.push(format!("cf-mitigated={v}"));
        }
        if let Some(ref v) = self.cf_ray {
            parts.push(format!("cf-ray={v}"));
        }
        if let Some(ref v) = self.waf_action {
            parts.push(format!("waf={v}"));
        }
        if let Some(ref v) = self.retry_after {
            parts.push(format!("retry-after={v}"));
        }
        if let Some(ref v) = self.www_authenticate {
            parts.push(format!("www-authenticate={v}"));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubresourceDest {
    Image,
    Asset,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WebBotAuthHeaders {
    pub signature: String,
    pub signature_input: String,
    pub signature_agent: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RequestHeaderOptions {
    #[serde(default)]
    pub accept_markdown: bool,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub subresource_dest: Option<SubresourceDest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_bot_auth: Option<WebBotAuthHeaders>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_redirects: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_none_match: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_modified_since: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stateless_anonymous: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub public_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_public_capture_headers: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force_http1: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_max_body_bytes: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportErrorKind {
    Timeout,
    LoadError,
    InvalidSelector,
    ResponseTooLarge,
    Canceled,
    ProtocolMismatch,
    RedirectBlocked,
    PublicCaptureDisallowed,
    ChallengeBlocked,
    Network,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct TransportError {
    pub kind: TransportErrorKind,
    pub message: String,
    pub retryable: bool,
}

impl TransportError {
    pub fn new(kind: TransportErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable: false,
        }
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

#[derive(Debug, thiserror::Error)]
#[error("HTTP {status} challenge: {reason}")]
pub(crate) struct ChallengeTransportError {
    pub(crate) url: String,
    pub(crate) status: u16,
    pub(crate) block_reason: crate::policy::BlockReason,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{refusal}")]
pub(crate) struct PublicCaptureDisallowedError {
    pub(crate) refusal: PublicCaptureRefusal,
    pub(crate) mime: Option<String>,
}

impl PublicCaptureDisallowedError {
    pub(crate) fn new(refusal: PublicCaptureRefusal, content_type: Option<&str>) -> Self {
        // Keep only a bounded MIME essence, never arbitrary response parameters.
        let mime = content_type
            .and_then(|raw| raw.split(';').next())
            .map(str::trim)
            .filter(|s| {
                s.len() <= 128
                    && s.split_once('/').is_some_and(|(a, b)| {
                        [a, b].iter().all(|part| {
                            !part.is_empty()
                                && part
                                    .bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || b".+-_".contains(&c))
                        })
                    })
            })
            .map(str::to_owned);
        Self { refusal, mime }
    }
}

pub fn is_retryable_network_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TransportError>()
        .is_some_and(|te| te.kind == TransportErrorKind::Network && te.retryable)
}

pub fn transport_error_kind(err: &anyhow::Error) -> Option<TransportErrorKind> {
    if let Some(te) = err.downcast_ref::<TransportError>() {
        return Some(te.kind);
    }
    if err.is::<ChallengeTransportError>() {
        return Some(TransportErrorKind::ChallengeBlocked);
    }
    if err.is::<PublicCaptureDisallowedError>() {
        return Some(TransportErrorKind::PublicCaptureDisallowed);
    }
    if err.is::<ResponseTooLargeError>() {
        return Some(TransportErrorKind::ResponseTooLarge);
    }
    if err.is::<cef::CefTimeoutError>() {
        return Some(TransportErrorKind::Timeout);
    }
    if err.is::<cef::CefProtocolError>() {
        return Some(TransportErrorKind::ProtocolMismatch);
    }
    if err.is::<cef::CefSandboxError>() || err.is::<cef::CefStartupError>() {
        return Some(TransportErrorKind::LoadError);
    }
    if err.is::<crate::daemon::protocol::DaemonTruncatedFrameError>() {
        return Some(TransportErrorKind::Network);
    }
    None
}

#[derive(Debug, thiserror::Error)]
#[error("response body exceeded {limit_bytes} byte limit")]
pub struct ResponseTooLargeError {
    pub limit_bytes: usize,
}

#[derive(Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub final_url: String,
    pub content_type: Option<String>,
    pub link_header: Option<String>,
    pub location_header: Option<String>,
    pub set_cookies: Vec<String>,
    pub diagnostics: DiagnosticHeaders,
    pub cache_evidence: HttpCacheEvidence,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("final_url", &self.final_url)
            .field("content_type", &self.content_type)
            .field("set_cookie_count", &self.set_cookies.len())
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl HttpResponse {
    pub fn text(&self) -> String {
        crate::extract::decode_text_bytes(&self.body, self.content_type.as_deref())
    }

    pub fn is_html(&self) -> bool {
        crate::extract::is_html_content_type(self.content_type.as_deref())
    }
}

enum TransportBackend {
    #[cfg(feature = "cronet")]
    Cronet { engine: cronet::Engine },
    Http1 {
        client: http1::Http1Client,
        cookie_jar: Option<Arc<std::sync::Mutex<SessionCookieJar>>>,
    },
    #[cfg(unix)]
    Daemon {
        state_dir: PathBuf,
        proxy: Option<String>,
        idle_timeout: Duration,
        verbose: bool,
        daemon_executable: Option<PathBuf>,
    },
}

/// Network transport client backed by Cronet/HTTP/1.1 directly or the warm daemon.
pub struct TransportClient {
    backend: TransportBackend,
    default_timeout: Duration,
    has_explicit_proxy: bool,
}

/// Process-wide cached native root CA store loaded once from the OS trust store.
pub(crate) fn shared_native_root_store() -> Result<Arc<rustls::RootCertStore>> {
    static ROOT_STORE: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    if let Some(store) = ROOT_STORE.get() {
        return Ok(Arc::clone(store));
    }

    let mut root_store = rustls::RootCertStore::empty();
    let cert_res = rustls_native_certs::load_native_certs();
    if !cert_res.errors.is_empty() {
        crate::log::warn!(
            "native root CA certificate loading errors: {:?}",
            cert_res.errors
        );
    }
    let (added, invalid) = root_store.add_parsable_certificates(cert_res.certs);
    if added == 0 {
        let detail = if !cert_res.errors.is_empty() {
            cert_res
                .errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        } else if invalid > 0 {
            "zero valid certificates found in native root store".to_string()
        } else {
            "no native root CA certificates available".to_string()
        };
        return Err(anyhow::anyhow!("{detail}"));
    }

    let arc_store = Arc::new(root_store);
    let _ = ROOT_STORE.set(Arc::clone(&arc_store));
    Ok(ROOT_STORE.get().map(Arc::clone).unwrap_or(arc_store))
}

static HTTP1_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();

/// Returns the cached HTTP/1.1 TLS config if already initialized, without loading native roots.
pub(crate) fn cached_http1_tls_config() -> Option<Arc<rustls::ClientConfig>> {
    HTTP1_TLS_CONFIG.get().map(Arc::clone)
}

/// Process-wide cached `rustls::ClientConfig` for HTTP/1.1 clients.
pub(crate) fn shared_http1_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    if let Some(cfg) = HTTP1_TLS_CONFIG.get() {
        return Ok(Arc::clone(cfg));
    }

    let root_store = shared_native_root_store()?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("failed to initialize HTTP TLS protocol versions: {e}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let arc_cfg = Arc::new(cfg);
    let _ = HTTP1_TLS_CONFIG.set(Arc::clone(&arc_cfg));
    Ok(HTTP1_TLS_CONFIG.get().map(Arc::clone).unwrap_or(arc_cfg))
}

/// Process-wide cached `rustls::ClientConfig` for `wss://` CDP WebSocket connections.
pub(crate) fn shared_cdp_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    static CDP_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if let Some(cfg) = CDP_TLS_CONFIG.get() {
        return Ok(Arc::clone(cfg));
    }

    let root_store = shared_native_root_store()?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("failed to initialize CDP TLS protocol versions: {e}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    let arc_cfg = Arc::new(cfg);
    let _ = CDP_TLS_CONFIG.set(Arc::clone(&arc_cfg));
    Ok(CDP_TLS_CONFIG.get().map(Arc::clone).unwrap_or(arc_cfg))
}

fn build_http1_client(proxy: ProxyPolicy) -> Result<http1::Http1Client> {
    let builder = http1::Http1Client::builder_lazy()
        .user_agent(chrome_user_agent())
        .redirect_policy(http1::RedirectPolicy::None)
        .proxy_policy(proxy);

    Ok(builder.build()?)
}

fn shared_pinned_http1_client() -> Result<http1::Http1Client> {
    static CLIENT: OnceLock<http1::Http1Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = build_http1_client(ProxyPolicy::Direct)?;
    let _ = CLIENT.set(client.clone());
    Ok(CLIENT.get().cloned().unwrap_or(client))
}

impl TransportClient {
    pub fn new_direct(storage_path: &Path, proxy: Option<&str>, timeout: Duration) -> Result<Self> {
        Self::new_direct_with_policy(storage_path, ProxyPolicy::from_explicit_opt(proxy), timeout)
    }

    pub fn new_direct_with_policy(
        storage_path: &Path,
        proxy: ProxyPolicy,
        timeout: Duration,
    ) -> Result<Self> {
        // Cronet's prebuilt library ignores experimental "proxy_rules" and would silently
        // fail open to direct egress. Route any active proxy policy to the owned HTTP/1.1
        // client so proxy routing is enforced and fails closed when the proxy is unreachable.
        if proxy.is_active() {
            return Self::new_http1_inner(proxy, timeout, true);
        }
        #[cfg(feature = "cronet")]
        {
            let engine = cronet::Engine::new(storage_path, &chrome_user_agent())?;
            Ok(Self {
                backend: TransportBackend::Cronet { engine },
                default_timeout: timeout,
                has_explicit_proxy: false,
            })
        }
        #[cfg(not(feature = "cronet"))]
        {
            let _ = storage_path;
            Self::new_http1_inner(proxy, timeout, true)
        }
    }

    /// Build a direct owned HTTP/1.1 client used as a bounded fallback when
    /// primary HTTP/2 or QUIC connections reset across retries.
    pub fn new_http1(proxy: Option<&str>, timeout: Duration) -> Result<Self> {
        Self::new_http1_with_policy(ProxyPolicy::from_explicit_opt(proxy), timeout)
    }

    pub fn new_http1_with_policy(proxy: ProxyPolicy, timeout: Duration) -> Result<Self> {
        Self::new_http1_inner(proxy, timeout, true)
    }

    /// Build an invocation-owned ephemeral direct transport (`HTTP_CACHE_MODE_DISABLED`
    /// Cronet engine without `storage_path`, or cookieless single-hop HTTP/1.1 client)
    /// for authenticated sessions.
    pub fn new_ephemeral_direct(proxy: Option<&str>, timeout: Duration) -> Result<Self> {
        Self::new_ephemeral_direct_with_policy(ProxyPolicy::from_explicit_opt(proxy), timeout)
    }

    pub fn new_ephemeral_direct_with_policy(proxy: ProxyPolicy, timeout: Duration) -> Result<Self> {
        if proxy.is_active() {
            return Self::new_ephemeral_http1_with_policy(proxy, timeout);
        }
        #[cfg(feature = "cronet")]
        {
            let engine = cronet::Engine::new_ephemeral(&chrome_user_agent())?;
            Ok(Self {
                backend: TransportBackend::Cronet { engine },
                default_timeout: timeout,
                has_explicit_proxy: false,
            })
        }
        #[cfg(not(feature = "cronet"))]
        {
            Self::new_ephemeral_http1_with_policy(proxy, timeout)
        }
    }

    /// Build an invocation-owned cookieless, single-hop HTTP/1.1 client
    /// for authenticated sessions.
    pub fn new_ephemeral_http1(proxy: Option<&str>, timeout: Duration) -> Result<Self> {
        Self::new_ephemeral_http1_with_policy(ProxyPolicy::from_explicit_opt(proxy), timeout)
    }

    pub fn new_ephemeral_http1_with_policy(proxy: ProxyPolicy, timeout: Duration) -> Result<Self> {
        Self::new_http1_inner(proxy, timeout, false)
    }

    /// Build a separate anonymous cookieless HTTP/1.1 client (with standard
    /// safe redirect policy) for `robots.txt` lookups under authenticated mode.
    pub fn new_anonymous_cookieless(proxy: Option<&str>, timeout: Duration) -> Result<Self> {
        Self::new_ephemeral_http1_with_policy(ProxyPolicy::from_explicit_opt(proxy), timeout)
    }

    fn new_http1_inner(proxy: ProxyPolicy, timeout: Duration, cookie_store: bool) -> Result<Self> {
        let has_explicit_proxy = proxy.is_active();
        let client = build_http1_client(proxy)?;
        let cookie_jar =
            cookie_store.then(|| Arc::new(std::sync::Mutex::new(SessionCookieJar::default())));

        Ok(Self {
            backend: TransportBackend::Http1 { client, cookie_jar },
            default_timeout: timeout,
            has_explicit_proxy,
        })
    }

    #[cfg(unix)]
    pub fn new_daemon(
        state_dir: PathBuf,
        proxy: Option<String>,
        timeout: Duration,
        idle_timeout: Duration,
        verbose: bool,
    ) -> Self {
        crate::daemon::record_startup_executable_identity();
        let has_explicit_proxy = proxy
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        Self {
            backend: TransportBackend::Daemon {
                state_dir,
                proxy,
                idle_timeout,
                verbose,
                daemon_executable: None,
            },
            default_timeout: timeout,
            has_explicit_proxy,
        }
    }

    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    #[cfg(unix)]
    pub fn with_daemon_executable(mut self, daemon_executable: Option<PathBuf>) -> Self {
        let prepared = daemon_executable.map(crate::daemon::prepare_override_executable);
        if let TransportBackend::Daemon {
            daemon_executable: ref mut slot,
            ..
        } = self.backend
        {
            *slot = prepared;
        }
        self
    }

    pub fn transport_name(&self) -> &'static str {
        match self.backend {
            #[cfg(feature = "cronet")]
            TransportBackend::Cronet { .. } => "cronet",
            TransportBackend::Http1 { .. } => "http1",
            #[cfg(unix)]
            TransportBackend::Daemon { .. } => {
                if cfg!(feature = "cronet") {
                    "cronet"
                } else {
                    "http1"
                }
            }
        }
    }

    pub(crate) fn has_dynamic_proxy_routing(&self) -> bool {
        match &self.backend {
            TransportBackend::Http1 { client, .. } => client.has_dynamic_proxy_routing(),
            _ => false,
        }
    }

    pub(crate) fn is_proxied_for_url(&self, url: &url::Url) -> bool {
        match &self.backend {
            #[cfg(feature = "cronet")]
            TransportBackend::Cronet { .. } => false,
            TransportBackend::Http1 { client, .. } => client.is_proxied_for_url(url),
            #[cfg(unix)]
            TransportBackend::Daemon { .. } => self.has_explicit_proxy,
        }
    }

    pub(crate) fn has_session_cookies_for(&self, url: &url::Url) -> bool {
        match &self.backend {
            TransportBackend::Http1 {
                cookie_jar: Some(jar),
                ..
            } => {
                let mut guard = jar.lock().unwrap_or_else(|e| e.into_inner());
                guard.has_cookie_for(url, SessionCookieJar::now_unix_secs())
            }
            _ => false,
        }
    }

    pub async fn get(&self, url: &str) -> Result<HttpResponse> {
        self.get_with_options(
            url,
            self.default_timeout,
            DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
            false,
        )
        .await
    }

    pub async fn get_with_request_options(
        &self,
        url: &str,
        timeout: Duration,
        max_body_bytes: usize,
        opts: &RequestHeaderOptions,
    ) -> Result<HttpResponse> {
        if let Some(ref wba) = opts.web_bot_auth {
            validate_web_bot_auth_headers(wba)?;
        }
        if opts.require_public_capture_headers && opts.web_bot_auth.is_some() {
            return Err(anyhow::Error::new(PublicCaptureDisallowedError::new(
                PublicCaptureRefusal::AuthenticatedRequest,
                None,
            )));
        }

        if opts.public_only {
            if self.has_explicit_proxy {
                return Err(anyhow::Error::new(TransportError::new(
                    TransportErrorKind::RedirectBlocked,
                    "public-only fetch is unsupported when an explicit proxy is configured",
                )));
            }
            let headers = request_headers_http1(url, opts)?;
            let disable_redirects = opts.disable_redirects
                || opts.web_bot_auth.is_some()
                || opts.if_none_match.is_some()
                || opts.if_modified_since.is_some();
            return execute_public_only_get(
                url,
                headers,
                timeout,
                max_body_bytes,
                opts,
                disable_redirects,
            )
            .await;
        }
        let has_conditional_validators =
            opts.if_none_match.is_some() || opts.if_modified_since.is_some();
        match &self.backend {
            #[cfg(unix)]
            TransportBackend::Daemon {
                state_dir,
                proxy,
                idle_timeout,
                verbose,
                daemon_executable,
            } => {
                if opts.require_public_capture_headers {
                    return Err(anyhow::Error::new(PublicCaptureDisallowedError::new(
                        PublicCaptureRefusal::IncompleteHeaders,
                        None,
                    )));
                }
                let mut effective_opts = opts.clone();
                if has_conditional_validators {
                    effective_opts.disable_redirects = true;
                }
                crate::daemon::client::daemon_http_get_with_request_options(
                    state_dir,
                    proxy.as_deref(),
                    timeout,
                    max_body_bytes,
                    &effective_opts,
                    *idle_timeout,
                    *verbose,
                    url,
                    daemon_executable.as_deref(),
                )
                .await
            }
            #[cfg(feature = "cronet")]
            TransportBackend::Cronet { engine } => {
                let headers = request_header_pairs(true, url, opts)?;
                let disable_redirects = opts.disable_redirects
                    || opts.web_bot_auth.is_some()
                    || has_conditional_validators;
                let resp = engine
                    .get_with_redirects_and_pdf_limit(
                        url,
                        &headers,
                        timeout,
                        max_body_bytes,
                        opts.pdf_max_body_bytes,
                        disable_redirects,
                        opts.require_public_capture_headers,
                    )
                    .await?;
                Ok(HttpResponse {
                    status: resp.status_code,
                    final_url: resp.final_url,
                    content_type: resp.content_type,
                    link_header: resp.link_header,
                    location_header: resp.location_header,
                    set_cookies: resp.set_cookies,
                    diagnostics: resp.diagnostics,
                    cache_evidence: resp.cache_evidence,
                    body: resp.body,
                })
            }
            TransportBackend::Http1 { client, cookie_jar } => {
                let headers = request_headers_http1(url, opts)?;
                if opts.stateless_anonymous {
                    let stateless_no_redirects =
                        opts.disable_redirects || opts.web_bot_auth.is_some();
                    execute_http1_hops(
                        client,
                        None,
                        url,
                        headers,
                        timeout,
                        max_body_bytes,
                        opts,
                        stateless_no_redirects,
                    )
                    .await
                } else {
                    let no_redirects = opts.disable_redirects
                        || opts.web_bot_auth.is_some()
                        || has_conditional_validators;
                    execute_http1_hops(
                        client,
                        cookie_jar.as_deref(),
                        url,
                        headers,
                        timeout,
                        max_body_bytes,
                        opts,
                        no_redirects,
                    )
                    .await
                }
            }
        }
    }

    /// Executes a single-hop, direct HTTP GET with an optional unserializable
    /// `EphemeralAuthHeader` (`Cookie`). Redirects are always disabled and
    /// daemon IPC is forbidden.
    pub async fn get_ephemeral_hop(
        &self,
        url: &str,
        timeout: Duration,
        max_body_bytes: usize,
        opts: &RequestHeaderOptions,
        auth_header: Option<&crate::auth::storage_state::EphemeralAuthHeader>,
    ) -> Result<HttpResponse> {
        if opts.require_public_capture_headers {
            if auth_header.is_some() {
                return Err(anyhow::Error::new(PublicCaptureDisallowedError::new(
                    PublicCaptureRefusal::TransportUsedCookies,
                    None,
                )));
            }
            if opts.web_bot_auth.is_some() {
                return Err(anyhow::Error::new(PublicCaptureDisallowedError::new(
                    PublicCaptureRefusal::AuthenticatedRequest,
                    None,
                )));
            }
        }
        match &self.backend {
            #[cfg(unix)]
            TransportBackend::Daemon { .. } => Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "authenticated requests must not use daemon IPC",
            ))),
            #[cfg(feature = "cronet")]
            TransportBackend::Cronet { engine } => {
                let mut headers = request_header_pairs(true, url, opts)?;
                if let Some(auth) = auth_header {
                    headers.push(("Cookie", auth.as_str().to_string()));
                }
                let mut resp = engine
                    .get_with_redirects_and_pdf_limit(
                        url,
                        &headers,
                        timeout,
                        max_body_bytes,
                        opts.pdf_max_body_bytes,
                        true,
                        opts.require_public_capture_headers,
                    )
                    .await?;
                if auth_header.is_some() {
                    resp.cache_evidence.transport_used_cookies = true;
                }
                Ok(HttpResponse {
                    status: resp.status_code,
                    final_url: resp.final_url,
                    content_type: resp.content_type,
                    link_header: resp.link_header,
                    location_header: resp.location_header,
                    set_cookies: resp.set_cookies,
                    diagnostics: resp.diagnostics,
                    cache_evidence: resp.cache_evidence,
                    body: resp.body,
                })
            }
            TransportBackend::Http1 { client, cookie_jar } => {
                let parsed_url = url::Url::parse(url).map_err(|e| {
                    map_http1_send_error(http1::Http1Error::Builder(format!(
                        "invalid request URL: {e}"
                    )))
                })?;
                let mut headers = request_headers_http1(url, opts)?;
                if let Some(auth) = auth_header {
                    let val = auth.to_sensitive_header_value().map_err(|e| {
                        TransportError::new(TransportErrorKind::Network, e.to_string())
                    })?;
                    headers.insert(http1::header::COOKIE, val);
                }
                execute_http1_get(
                    client,
                    &parsed_url,
                    headers,
                    timeout,
                    BodySizeLimits {
                        base: max_body_bytes,
                        pdf: opts.pdf_max_body_bytes,
                    },
                    ResponseHeaderPolicy {
                        transport_used_cookies: cookie_jar.is_some() || auth_header.is_some(),
                        single_hop: true,
                        require_public_capture_headers: opts.require_public_capture_headers,
                    },
                    None,
                )
                .await
            }
        }
    }

    pub async fn get_with_options(
        &self,
        url: &str,
        timeout: Duration,
        max_body_bytes: usize,
        accept_markdown: bool,
    ) -> Result<HttpResponse> {
        let opts = RequestHeaderOptions {
            accept_markdown,
            ..Default::default()
        };
        self.get_with_request_options(url, timeout, max_body_bytes, &opts)
            .await
    }
}

pub fn chrome_user_agent() -> String {
    let os_token = if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else if cfg!(target_os = "linux") {
        "X11; Linux x86_64"
    } else {
        "Windows NT 10.0; Win64; x64"
    };

    format!(
        "Mozilla/5.0 ({os_token}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{CHROME_FULL} Safari/537.36"
    )
}

fn sec_ch_ua_value() -> String {
    sec_ch_ua_for_major(CHROME_MAJOR)
}

fn sec_ch_ua_for_major(major: usize) -> String {
    const GREASE_CHARS: [char; 11] = [' ', '(', ':', '-', '.', '/', ')', ';', '=', '?', '_'];
    const GREASE_VERSIONS: [&str; 3] = ["8", "99", "24"];
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let major_str = major.to_string();
    let grease_brand = format!(
        "Not{}A{}Brand",
        GREASE_CHARS[major % GREASE_CHARS.len()],
        GREASE_CHARS[(major + 1) % GREASE_CHARS.len()]
    );
    let brands = [
        (
            grease_brand.as_str(),
            GREASE_VERSIONS[major % GREASE_VERSIONS.len()],
        ),
        ("Chromium", major_str.as_str()),
        ("Google Chrome", major_str.as_str()),
    ];
    let order = ORDERS[major % ORDERS.len()];
    let mut shuffled = [("", ""); 3];
    for (idx, &slot) in order.iter().enumerate() {
        shuffled[slot] = brands[idx];
    }
    shuffled
        .iter()
        .map(|(brand, ver)| format!(r#""{brand}";v="{ver}""#))
        .collect::<Vec<_>>()
        .join(", ")
}

fn sec_ch_ua_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "\"macOS\""
    } else if cfg!(target_os = "linux") {
        "\"Linux\""
    } else {
        "\"Windows\""
    }
}

fn compute_sec_fetch_site(referer: Option<&str>, target_url: &str) -> &'static str {
    let Some(referer_str) = referer.filter(|s| !s.is_empty()) else {
        return "none";
    };
    let (Ok(ref_url), Ok(tgt_url)) = (url::Url::parse(referer_str), url::Url::parse(target_url))
    else {
        return "none";
    };
    if ref_url.origin() == tgt_url.origin() {
        return "same-origin";
    }
    if ref_url.scheme() == tgt_url.scheme() {
        if let (Some(ref_host), Some(tgt_host)) = (ref_url.host_str(), tgt_url.host_str()) {
            if crate::policy::source::same_origin_or_parent_domain(ref_host, tgt_host) {
                return "same-site";
            }
        }
    }
    "cross-site"
}

fn validate_web_bot_auth_headers(wba: &WebBotAuthHeaders) -> Result<()> {
    for value in [&wba.signature, &wba.signature_input, &wba.signature_agent] {
        if value.bytes().any(|b| b.is_ascii_control() || !b.is_ascii()) {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Network,
                "Web Bot Auth header contains disallowed control or non-ASCII characters",
            )));
        }
    }
    Ok(())
}

fn request_header_pairs(
    include_zstd: bool,
    url: &str,
    opts: &RequestHeaderOptions,
) -> Result<Vec<(&'static str, String)>> {
    let accept_encoding = if include_zstd {
        "gzip, deflate, br, zstd"
    } else {
        "gzip, deflate"
    };
    let mut pairs = if let Some(dest) = opts.subresource_dest {
        let (accept, sec_fetch_dest) = match dest {
            SubresourceDest::Image => (IMAGE_ACCEPT_HEADER, "image"),
            SubresourceDest::Asset => (ASSET_ACCEPT_HEADER, "empty"),
        };
        vec![
            ("Accept", accept.to_string()),
            ("Accept-Language", "en-US,en;q=0.9".to_string()),
            ("Accept-Encoding", accept_encoding.to_string()),
            ("Sec-Ch-Ua", sec_ch_ua_value()),
            ("Sec-Ch-Ua-Mobile", "?0".to_string()),
            ("Sec-Ch-Ua-Platform", sec_ch_ua_platform().to_string()),
            ("Sec-Fetch-Dest", sec_fetch_dest.to_string()),
            ("Sec-Fetch-Mode", "no-cors".to_string()),
            (
                "Sec-Fetch-Site",
                compute_sec_fetch_site(opts.referer.as_deref(), url).to_string(),
            ),
        ]
    } else {
        let mut nav = chrome_header_pairs(include_zstd);
        if opts.accept_markdown {
            if let Some((_, value)) = nav.iter_mut().find(|(name, _)| *name == "Accept") {
                *value = MARKDOWN_ACCEPT_HEADER.to_string();
            }
        }
        nav
    };

    if let Some(referer) = opts.referer.as_deref().filter(|s| !s.is_empty()) {
        pairs.push(("Referer", referer.to_string()));
    }
    if let Some(ref etag) = opts.if_none_match {
        if let Some(clean) = sanitize_bounded_cache_header(etag, MAX_CACHE_ETAG_BYTES) {
            if clean.is_ascii() {
                pairs.push(("If-None-Match", clean));
            }
        }
    }
    if let Some(ref last_mod) = opts.if_modified_since {
        if let Some(clean) = sanitize_bounded_cache_header(last_mod, MAX_CACHE_HEADER_BYTES) {
            if clean.is_ascii() {
                pairs.push(("If-Modified-Since", clean));
            }
        }
    }
    if let Some(ref wba) = opts.web_bot_auth {
        validate_web_bot_auth_headers(wba)?;
        pairs.push(("Signature", wba.signature.clone()));
        pairs.push(("Signature-Input", wba.signature_input.clone()));
        pairs.push(("Signature-Agent", wba.signature_agent.clone()));
    }
    Ok(pairs)
}

fn chrome_header_pairs(include_zstd: bool) -> Vec<(&'static str, String)> {
    let accept_encoding = if include_zstd {
        "gzip, deflate, br, zstd"
    } else {
        "gzip, deflate"
    };
    vec![
        (
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8"
                .to_string(),
        ),
        ("Accept-Language", "en-US,en;q=0.9".to_string()),
        ("Accept-Encoding", accept_encoding.to_string()),
        ("Cache-Control", "max-age=0".to_string()),
        ("Sec-Ch-Ua", sec_ch_ua_value()),
        ("Sec-Ch-Ua-Mobile", "?0".to_string()),
        ("Sec-Ch-Ua-Platform", sec_ch_ua_platform().to_string()),
        ("Sec-Fetch-Dest", "document".to_string()),
        ("Sec-Fetch-Mode", "navigate".to_string()),
        ("Sec-Fetch-Site", "none".to_string()),
        ("Sec-Fetch-User", "?1".to_string()),
        ("Upgrade-Insecure-Requests", "1".to_string()),
    ]
}

struct ResponseHeaderPolicy {
    transport_used_cookies: bool,
    single_hop: bool,
    require_public_capture_headers: bool,
}

async fn execute_http1_get(
    client: &http1::Http1Client,
    url: &url::Url,
    headers: http1::header::HeaderMap,
    timeout: Duration,
    limits: BodySizeLimits,
    policy: ResponseHeaderPolicy,
    pinned_addrs: Option<Vec<std::net::SocketAddr>>,
) -> Result<HttpResponse> {
    let authenticated_request = headers.contains_key(http1::header::AUTHORIZATION)
        || headers.contains_key("signature")
        || !url.username().is_empty()
        || url.password().is_some();
    let mut req = client
        .get_url(url.clone())
        .headers(headers)
        .timeout(timeout);
    if let Some(addrs) = pinned_addrs {
        req = req.pinned_addrs(addrs);
    }
    let mut resp = req.send().await.map_err(map_http1_send_error)?;
    let final_url = resp.url().to_string();
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(http1::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let link_values: Vec<&str> = resp
        .headers()
        .get_all(http1::header::LINK)
        .filter_map(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .collect();
    let link_header = (!link_values.is_empty()).then(|| link_values.join(", "));
    let location_header = if (300..400).contains(&status) {
        resp.headers()
            .get(http1::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    } else {
        None
    };
    let set_cookies: Vec<String> = resp
        .headers()
        .get_all(http1::header::SET_COOKIE)
        .filter_map(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let mut diagnostics = DiagnosticHeaders::default();
    let mut cache_evidence = HttpCacheEvidence {
        anonymous_cache_request: !authenticated_request
            && !policy.transport_used_cookies
            && !policy.require_public_capture_headers,
        transport_used_cookies: policy.transport_used_cookies,
        cache_evidence_complete: policy.single_hop || final_url == url.as_str(),
        ..Default::default()
    };
    if authenticated_request {
        cache_evidence.record_refusal(PublicCaptureRefusal::AuthenticatedRequest);
    }
    for (name, value) in resp.headers() {
        if let Ok(val_str) = value.to_str() {
            diagnostics.capture_header(name.as_str(), val_str);
            cache_evidence.capture_header(name.as_str(), val_str);
        } else if name.as_str().eq_ignore_ascii_case("set-cookie") {
            cache_evidence.had_set_cookie_any_hop = true;
        } else if is_cache_policy_header_name(name.as_str()) {
            cache_evidence.cache_evidence_complete = false;
        }
    }
    if let Some(challenge) =
        crate::policy::classify::classify_definitive_challenge_headers(status, &diagnostics)
    {
        return Err(ChallengeTransportError {
            url: final_url,
            status,
            block_reason: challenge.block_reason(),
            reason: challenge.to_string(),
        }
        .into());
    }
    let refusal = if policy.require_public_capture_headers {
        classify_hop_evidence_refusal(&cache_evidence)
    } else {
        None
    };
    if let Some(refusal) = refusal.filter(|_| !status_defers_public_capture_refusal(status)) {
        return Err(PublicCaptureDisallowedError::new(refusal, content_type.as_deref()).into());
    }
    let effective_limit =
        effective_response_body_limit(limits, content_type.as_deref(), &final_url);
    let body = encoding::read_http1_body_bounded(&mut resp, effective_limit)
        .await
        .map_err(|error| match refusal {
            Some(refusal) => {
                PublicCaptureDisallowedError::new(refusal, content_type.as_deref()).into()
            }
            None => match error {
                encoding::BodyReadError::Transport(err) => map_http1_send_error(err),
                encoding::BodyReadError::TooLarge { limit_bytes } => {
                    anyhow::Error::new(ResponseTooLargeError { limit_bytes })
                }
                encoding::BodyReadError::Decode(msg) => {
                    anyhow::Error::new(TransportError::new(TransportErrorKind::Network, msg))
                }
                encoding::BodyReadError::UnsupportedEncoding(msg) => anyhow::Error::new(
                    TransportError::new(TransportErrorKind::ProtocolMismatch, msg),
                ),
            },
        })?;
    Ok(HttpResponse {
        status,
        final_url,
        content_type,
        link_header,
        location_header,
        set_cookies,
        diagnostics,
        cache_evidence,
        body,
    })
}

use proxy::unbracket_host;

const MAX_SESSION_COOKIES: usize = 1024;

#[derive(Debug, Clone)]
struct SessionCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    expires: Option<f64>,
    secure: bool,
    order: u64,
}

/// Bounded in-memory RFC 6265 cookie jar for unauthenticated HTTP/1.1 sessions.
#[derive(Debug, Default)]
struct SessionCookieJar {
    cookies: Vec<SessionCookie>,
    next_order: u64,
}

impl SessionCookieJar {
    fn now_unix_secs() -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    }

    fn store_from_url(&mut self, url: &url::Url, raw_headers: &[String], now_unix: f64) {
        if raw_headers.is_empty() {
            return;
        }
        let Some(raw_host) = url.host_str() else {
            return;
        };
        let req_host = unbracket_host(raw_host).to_ascii_lowercase();
        let is_https = url.scheme().eq_ignore_ascii_case("https");
        let req_path = url.path();
        for header in raw_headers {
            self.store_single(&req_host, is_https, req_path, header, now_unix);
        }
    }

    fn store_single(
        &mut self,
        req_host: &str,
        is_https: bool,
        req_path: &str,
        raw_header: &str,
        now_unix: f64,
    ) {
        use crate::auth::storage_state::{
            domain_matches, is_valid_cookie_name, is_valid_cookie_path, is_valid_cookie_value,
            parse_rfc6265_http_date, rfc6265_default_path, rfc6265_path_matches,
        };

        let mut parts = raw_header.split(';');
        let Some(name_value) = parts.next() else {
            return;
        };
        let Some((raw_name, raw_value)) = name_value.split_once('=') else {
            return;
        };
        let name = raw_name.trim();
        let value = raw_value.trim();
        if !is_valid_cookie_name(name) || !is_valid_cookie_value(value) {
            return;
        }

        let mut domain_attr: Option<&str> = None;
        let mut path_attr: Option<&str> = None;
        let mut max_age: Option<i64> = None;
        let mut expires_attr: Option<f64> = None;
        let mut secure = false;

        for attr in parts {
            let trimmed = attr.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (raw_k, raw_v) = match trimmed.split_once('=') {
                Some((k, v)) => (k.trim(), Some(v.trim())),
                None => (trimmed, None),
            };
            if raw_k.eq_ignore_ascii_case("secure") {
                secure = true;
            } else if let Some(v) = raw_v {
                if raw_k.eq_ignore_ascii_case("domain") {
                    if !v.is_empty() {
                        domain_attr = Some(v);
                    }
                } else if raw_k.eq_ignore_ascii_case("path") {
                    if v.starts_with('/') && is_valid_cookie_path(v) {
                        path_attr = Some(v);
                    }
                } else if raw_k.eq_ignore_ascii_case("max-age") {
                    if let Ok(secs) = v.parse::<i64>() {
                        max_age = Some(secs);
                    }
                } else if raw_k.eq_ignore_ascii_case("expires") {
                    if let Some(ts) = parse_rfc6265_http_date(v) {
                        expires_attr = Some(ts);
                    }
                }
            }
        }

        if secure && !is_https {
            return;
        }

        let (domain, host_only) = if let Some(raw_dom) = domain_attr {
            let dom = raw_dom
                .strip_prefix('.')
                .unwrap_or(raw_dom)
                .to_ascii_lowercase();
            if dom.is_empty()
                || dom == "localhost"
                || dom == "amazonaws.com"
                || req_host.parse::<std::net::IpAddr>().is_ok()
                || dom.parse::<std::net::IpAddr>().is_ok()
                || crate::policy::public_suffix::registrable_domain(&dom).is_none()
                || !domain_matches(req_host, &dom)
            {
                return;
            }
            (dom, false)
        } else {
            (req_host.to_string(), true)
        };

        let explicit_root = path_attr == Some("/");
        let path = match path_attr {
            Some(p) => p.to_string(),
            None => rfc6265_default_path(req_path),
        };

        if name.len() >= 9 && name[..9].eq_ignore_ascii_case("__secure-") && !secure {
            return;
        }
        if name.len() >= 7
            && name[..7].eq_ignore_ascii_case("__host-")
            && (!secure || !host_only || !explicit_root)
        {
            return;
        }

        let expires = if let Some(secs) = max_age {
            if secs <= 0 {
                Some(0.0)
            } else {
                Some(now_unix + secs as f64)
            }
        } else {
            expires_attr
        };

        self.cookies
            .retain(|c| c.expires.is_none_or(|exp| exp > now_unix));

        if !is_https {
            let shadows_secure = self.cookies.iter().any(|existing| {
                existing.secure
                    && existing.name == name
                    && (domain_matches(&domain, &existing.domain)
                        || domain_matches(&existing.domain, &domain))
                    && (rfc6265_path_matches(&path, &existing.path)
                        || rfc6265_path_matches(&existing.path, &path))
            });
            if shadows_secure {
                return;
            }
        }

        let existing_idx = self
            .cookies
            .iter()
            .position(|c| c.name == name && c.domain == domain && c.path == path);

        if expires.is_some_and(|exp| exp <= now_unix) {
            if let Some(idx) = existing_idx {
                self.cookies.remove(idx);
            }
            return;
        }

        if let Some(idx) = existing_idx {
            let preserved_order = self.cookies[idx].order;
            self.cookies[idx] = SessionCookie {
                name: name.to_string(),
                value: value.to_string(),
                domain,
                host_only,
                path,
                expires,
                secure,
                order: preserved_order,
            };
        } else {
            if self.cookies.len() >= MAX_SESSION_COOKIES {
                if let Some((oldest_idx, _)) =
                    self.cookies.iter().enumerate().min_by_key(|(_, c)| c.order)
                {
                    self.cookies.remove(oldest_idx);
                }
            }
            let order = self.next_order;
            self.next_order += 1;
            self.cookies.push(SessionCookie {
                name: name.to_string(),
                value: value.to_string(),
                domain,
                host_only,
                path,
                expires,
                secure,
                order,
            });
        }
    }

    fn has_cookie_for(&mut self, url: &url::Url, now_unix: f64) -> bool {
        let Some(raw_host) = url.host_str() else {
            return false;
        };
        self.cookies
            .retain(|c| c.expires.is_none_or(|exp| exp > now_unix));
        if self.cookies.is_empty() {
            return false;
        }
        let req_host = unbracket_host(raw_host).to_ascii_lowercase();
        let is_https = url.scheme().eq_ignore_ascii_case("https");
        let req_path = url.path();
        self.cookies
            .iter()
            .any(|c| cookie_matches_url(c, &req_host, is_https, req_path))
    }

    fn cookie_header_for(&mut self, url: &url::Url, now_unix: f64) -> Option<String> {
        let raw_host = url.host_str()?;
        let req_host = unbracket_host(raw_host).to_ascii_lowercase();
        let is_https = url.scheme().eq_ignore_ascii_case("https");
        let req_path = url.path();

        self.cookies
            .retain(|c| c.expires.is_none_or(|exp| exp > now_unix));

        let mut matched: Vec<&SessionCookie> = self
            .cookies
            .iter()
            .filter(|c| cookie_matches_url(c, &req_host, is_https, req_path))
            .collect();

        if matched.is_empty() {
            return None;
        }

        matched.sort_by(|a, b| b.path.len().cmp(&a.path.len()).then(a.order.cmp(&b.order)));
        let mut out = String::new();
        for (idx, c) in matched.iter().enumerate() {
            if idx > 0 {
                out.push_str("; ");
            }
            out.push_str(&c.name);
            out.push('=');
            out.push_str(&c.value);
        }
        Some(out)
    }
}

fn cookie_matches_url(
    cookie: &SessionCookie,
    req_host: &str,
    is_https: bool,
    req_path: &str,
) -> bool {
    use crate::auth::storage_state::{domain_matches, rfc6265_path_matches};

    if cookie.secure && !is_https {
        return false;
    }
    let dom_ok = if cookie.host_only {
        req_host == cookie.domain
    } else {
        domain_matches(req_host, &cookie.domain)
    };
    dom_ok && rfc6265_path_matches(req_path, &cookie.path)
}

pub(crate) fn proxy_route_boundary_error() -> anyhow::Error {
    anyhow::Error::new(TransportError::new(
        TransportErrorKind::RedirectBlocked,
        "redirect crossed proxy/direct boundary with credentials active",
    ))
}

#[allow(clippy::too_many_arguments)]
async fn execute_http1_hops(
    no_redirect_client: &http1::Http1Client,
    cookie_jar: Option<&std::sync::Mutex<SessionCookieJar>>,
    url: &str,
    mut headers: http1::header::HeaderMap,
    timeout: Duration,
    max_body_bytes: usize,
    opts: &RequestHeaderOptions,
    disable_redirects: bool,
) -> Result<HttpResponse> {
    let deadline = tokio::time::Instant::now() + timeout;
    let origin_url = url::Url::parse(url).map_err(|e| {
        map_http1_send_error(http1::Http1Error::Builder(format!(
            "invalid request URL: {e}"
        )))
    })?;
    let mut current_url = origin_url.clone();
    let mut chain_evidence = HttpCacheEvidence::hop_accumulator(false);

    for hop in 0..=10 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                format!("request timed out after {:?}", timeout),
            )));
        }
        let mut hop_headers = headers.clone();
        if let Some(jar) = cookie_jar {
            if !hop_headers.contains_key(http1::header::COOKIE) {
                let cookie_val = {
                    let mut guard = jar.lock().unwrap_or_else(|e| e.into_inner());
                    guard.cookie_header_for(&current_url, SessionCookieJar::now_unix_secs())
                };
                if let Some(val) = cookie_val {
                    if let Ok(hv) = http1::header::HeaderValue::from_str(&val) {
                        hop_headers.insert(http1::header::COOKIE, hv);
                    }
                }
            }
        }
        let hop_headers_had_cookie = hop_headers.contains_key(http1::header::COOKIE);
        let mut resp = execute_http1_get(
            no_redirect_client,
            &current_url,
            hop_headers,
            remaining,
            BodySizeLimits {
                base: max_body_bytes,
                pdf: opts.pdf_max_body_bytes,
            },
            ResponseHeaderPolicy {
                transport_used_cookies: cookie_jar.is_some(),
                single_hop: true,
                require_public_capture_headers: opts.require_public_capture_headers,
            },
            None,
        )
        .await?;
        if let Some(jar) = cookie_jar {
            if !resp.set_cookies.is_empty() {
                let mut guard = jar.lock().unwrap_or_else(|e| e.into_inner());
                guard.store_from_url(
                    &current_url,
                    &resp.set_cookies,
                    SessionCookieJar::now_unix_secs(),
                );
            }
        }
        resp.cache_evidence.merge_hop(&chain_evidence);

        let is_redirect = matches!(resp.status, 301 | 302 | 303 | 307 | 308);
        if disable_redirects || !is_redirect {
            return Ok(resp);
        }
        let Some(loc) = resp.location_header.as_deref() else {
            return Ok(resp);
        };
        if hop >= 10 {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Network,
                "too many redirects",
            )));
        }
        let target = current_url
            .join(loc)
            .ok()
            .or_else(|| url::Url::parse(loc).ok());
        let Some(target) = target else {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {loc}"),
            )));
        };
        let safe = crate::policy::is_safe_redirect_url(&origin_url, &target)
            && crate::policy::is_safe_redirect_url(&current_url, &target);
        if !safe {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {target}"),
            )));
        }
        if no_redirect_client.has_dynamic_proxy_routing() {
            let prev_proxied = no_redirect_client.is_proxied_for_url(&current_url);
            let next_proxied = no_redirect_client.is_proxied_for_url(&target);
            if prev_proxied != next_proxied {
                let has_jar_cookie = cookie_jar.is_some_and(|jar| {
                    let mut guard = jar.lock().unwrap_or_else(|e| e.into_inner());
                    let now = SessionCookieJar::now_unix_secs();
                    guard.has_cookie_for(&current_url, now) || guard.has_cookie_for(&target, now)
                });
                if hop_headers_had_cookie
                    || headers.contains_key(http1::header::AUTHORIZATION)
                    || has_jar_cookie
                {
                    return Err(proxy_route_boundary_error());
                }
            }
        }
        // Never carry old representation validators across a redirect hop.
        headers.remove(http1::header::IF_NONE_MATCH);
        headers.remove(http1::header::IF_MODIFIED_SINCE);
        if current_url.origin() != target.origin() {
            headers.remove(http1::header::AUTHORIZATION);
        }
        chain_evidence = resp.cache_evidence;
        chain_evidence.redirect_urls.push(target.to_string());
        current_url = target;
    }
    unreachable!("redirect loop exits within 10 hops")
}

/// Strictly public-only outbound GET (used for MCP public batch fetches).
/// Rejects local/private hostnames, userinfo, and any DNS answer pointing to a
/// non-public IP address, binding the single-hop `Http1Client` to the
/// verified public socket addresses via `resolve_to_addrs`.
async fn execute_public_only_get(
    url: &str,
    mut headers: http1::header::HeaderMap,
    timeout: Duration,
    max_body_bytes: usize,
    opts: &RequestHeaderOptions,
    disable_redirects: bool,
) -> Result<HttpResponse> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut current_url = url.to_string();
    let mut chain_evidence = HttpCacheEvidence::hop_accumulator(true);

    for hop in 0..=10 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                format!("request timed out after {:?}", timeout),
            )));
        }
        let parsed = url::Url::parse(&current_url).map_err(|_| {
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked invalid public-only URL: {current_url}"),
            ))
        })?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe public-only URL: {current_url}"),
            )));
        }
        let Some(host) = parsed.host_str().map(unbracket_host) else {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked hostless public-only URL: {current_url}"),
            )));
        };
        if crate::policy::is_local_or_private_host(host) {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked non-public host {host} in public-only fetch"),
            )));
        }
        let Some(port) = parsed.port_or_known_default() else {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked URL without known port: {current_url}"),
            )));
        };

        let resolved: Vec<std::net::SocketAddr> =
            tokio::time::timeout(remaining, tokio::net::lookup_host((host, port)))
                .await
                .map_err(|_| {
                    anyhow::Error::new(TransportError::new(
                        TransportErrorKind::Timeout,
                        format!("DNS resolution timed out after {:?}", timeout),
                    ))
                })?
                .map_err(|e| {
                    anyhow::Error::new(
                        TransportError::new(
                            TransportErrorKind::Network,
                            format!("DNS lookup failed for {host}: {e}"),
                        )
                        .with_retryable(true),
                    )
                })?
                .collect();
        if !crate::policy::source::resolved_addresses_are_public(&resolved) {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked non-public resolved address for host {host}"),
            )));
        }

        let remaining_after_dns = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_after_dns.is_zero() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                format!("request timed out after {:?}", timeout),
            )));
        }

        let pinned_client = shared_pinned_http1_client()?;

        let mut resp = execute_http1_get(
            &pinned_client,
            &parsed,
            headers.clone(),
            remaining_after_dns,
            BodySizeLimits {
                base: max_body_bytes,
                pdf: opts.pdf_max_body_bytes,
            },
            ResponseHeaderPolicy {
                transport_used_cookies: false,
                single_hop: true,
                require_public_capture_headers: opts.require_public_capture_headers,
            },
            Some(resolved),
        )
        .await?;
        resp.cache_evidence.verified_public_egress = true;
        resp.cache_evidence.merge_hop(&chain_evidence);

        let is_redirect = matches!(resp.status, 301 | 302 | 303 | 307 | 308);
        if disable_redirects || !is_redirect {
            return Ok(resp);
        }
        let Some(loc) = resp.location_header.as_deref() else {
            return Ok(resp);
        };
        if hop >= 10 {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Network,
                "too many redirects",
            )));
        }
        let Some(target) = parsed.join(loc).ok().or_else(|| url::Url::parse(loc).ok()) else {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {loc}"),
            )));
        };
        if !crate::policy::is_safe_redirect_url(&parsed, &target) {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {target}"),
            )));
        }
        headers.remove(http1::header::IF_NONE_MATCH);
        headers.remove(http1::header::IF_MODIFIED_SINCE);
        chain_evidence = resp.cache_evidence;
        chain_evidence.redirect_urls.push(target.to_string());
        current_url = target.into();
    }
    unreachable!("public-only redirect loop exits within 10 hops")
}

fn request_headers_http1(
    url: &str,
    opts: &RequestHeaderOptions,
) -> Result<http1::header::HeaderMap> {
    use http1::header::{HeaderMap, HeaderName, HeaderValue};
    let mut headers = HeaderMap::new();
    for (name, value) in request_header_pairs(false, url, opts)? {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(&value)?,
        );
    }
    Ok(headers)
}

fn map_http1_send_error(err: http1::Http1Error) -> anyhow::Error {
    if err.is_timeout() {
        return anyhow::Error::new(TransportError::new(
            TransportErrorKind::Timeout,
            err.to_string(),
        ));
    }
    let retryable = !err.is_builder() && !err.is_connect();
    anyhow::Error::new(
        TransportError::new(TransportErrorKind::Network, err.to_string()).with_retryable(retryable),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn public_ipv6_url_literal_resolves_as_a_socket_address() {
        let url = url::Url::parse("https://[2606:4700:4700::1111]:8443/").unwrap();
        let host = unbracket_host(url.host_str().unwrap());
        let resolved: Vec<_> = tokio::net::lookup_host((host, url.port().unwrap()))
            .await
            .unwrap()
            .collect();
        assert_eq!(resolved, ["[2606:4700:4700::1111]:8443".parse().unwrap()]);
        assert!(crate::policy::source::resolved_addresses_are_public(
            &resolved
        ));
        assert_eq!(unbracket_host("example.com"), "example.com");
    }

    #[test]
    fn cache_control_header_capture_trims_only_http_ows() {
        use crate::policy::page_cache::{classify_single_hop_refusal, PublicCaptureRefusal};

        let mut evidence = HttpCacheEvidence {
            cache_evidence_complete: true,
            ..Default::default()
        };
        evidence.capture_header("Cache-Control", " \tpublic, max-age=300, hint=value\t ");
        assert_eq!(classify_single_hop_refusal(&evidence), None);
        evidence.capture_header("Cache-Control", "hint=value\u{a0}");
        assert_eq!(
            classify_single_hop_refusal(&evidence),
            Some(PublicCaptureRefusal::InvalidCacheControl)
        );
    }

    #[test]
    fn merge_hop_propagates_all_chain_invariants_monotonically() {
        let mut hop1 = HttpCacheEvidence::hop_accumulator(true);
        hop1.received_at_unix = Some(1000);
        hop1.capture_header("Set-Cookie", "sid=1");
        hop1.capture_header("Cache-Control", "no-store");
        hop1.cache_evidence_complete = false;
        hop1.transport_used_cookies = true;
        hop1.redirect_urls.push("https://example.org/step1".into());

        let mut hop2 = HttpCacheEvidence::hop_accumulator(true);
        hop2.received_at_unix = Some(1005);
        hop2.capture_header("Cache-Control", "public, max-age=300");
        hop2.capture_header("ETag", "\"v2\"");
        hop2.redirect_urls.push("https://example.org/step2".into());

        hop2.merge_hop(&hop1);
        assert_eq!(
            hop2.first_refusal,
            Some(PublicCaptureRefusal::TransportUsedCookies)
        );
        assert!(hop2.disqualified_any_hop);
        assert!(!hop2.cache_evidence_complete);
        assert!(hop2.had_set_cookie_any_hop);
        assert!(hop2.any_no_store);
        assert!(hop2.transport_used_cookies);
        assert!(hop2.verified_public_egress);
        assert_eq!(
            hop2.redirect_urls,
            vec!["https://example.org/step1", "https://example.org/step2"]
        );
        assert_eq!(hop2.etag.as_deref(), Some("\"v2\""));
        assert_eq!(hop2.cache_control, vec!["public, max-age=300"]);

        let mut hop3 = HttpCacheEvidence::hop_accumulator(false);
        hop3.merge_hop(&hop2);
        assert!(!hop3.verified_public_egress);
        assert!(!hop3.cache_evidence_complete);
        assert!(hop3.any_no_store);
        assert_eq!(hop3.max_chain_expires_at_unix, Some(1000));

        // Explicit freshness bounds on redirect hops fold monotonically into
        // max_chain_expires_at_unix anchored at each hop's receipt time, while bare
        // redirect hops without explicit freshness headers leave it unbounded (None).
        let bare = HttpCacheEvidence::hop_accumulator(true);
        let mut after_bare = HttpCacheEvidence::hop_accumulator(true);
        after_bare.capture_header("Cache-Control", "public, max-age=600");
        after_bare.merge_hop(&bare);
        assert_eq!(after_bare.max_chain_expires_at_unix, None);

        let mut short_hop = HttpCacheEvidence::hop_accumulator(true);
        short_hop.received_at_unix = Some(1000);
        short_hop.capture_header("Cache-Control", "max-age=30");
        short_hop.capture_header("Age", "10");
        let mut mid_hop = HttpCacheEvidence::hop_accumulator(true);
        mid_hop.received_at_unix = Some(1004);
        mid_hop.capture_header("Cache-Control", "max-age=120");
        mid_hop.merge_hop(&short_hop);
        assert_eq!(mid_hop.max_chain_expires_at_unix, Some(1020));

        let mut final_hop = HttpCacheEvidence::hop_accumulator(true);
        final_hop.received_at_unix = Some(1010);
        final_hop.capture_header("Cache-Control", "public, max-age=600");
        final_hop.merge_hop(&mid_hop);
        assert_eq!(final_hop.max_chain_expires_at_unix, Some(1020));

        // Elapsed fetch time between redirect receipt and destination arrival preserves the
        // redirect's absolute expiry deadline rather than extending it from final receipt time.
        let mut delayed_redirect = HttpCacheEvidence::hop_accumulator(true);
        delayed_redirect.received_at_unix = Some(100);
        delayed_redirect.capture_header("Cache-Control", "max-age=5, must-revalidate");
        delayed_redirect.capture_header("Age", "3");
        let mut slow_destination = HttpCacheEvidence::hop_accumulator(true);
        slow_destination.received_at_unix = Some(104);
        slow_destination.capture_header("Cache-Control", "public, max-age=600");
        slow_destination.merge_hop(&delayed_redirect);
        assert_eq!(slow_destination.max_chain_expires_at_unix, Some(102));

        let mut no_cache_hop = HttpCacheEvidence::hop_accumulator(true);
        no_cache_hop.received_at_unix = Some(2000);
        no_cache_hop.capture_header("Cache-Control", "no-cache");
        let mut after_no_cache = HttpCacheEvidence::hop_accumulator(true);
        after_no_cache.received_at_unix = Some(2001);
        after_no_cache.capture_header("Cache-Control", "public, max-age=600");
        after_no_cache.merge_hop(&no_cache_hop);
        assert_eq!(after_no_cache.max_chain_expires_at_unix, Some(2000));
    }

    #[cfg(not(feature = "cronet"))]
    #[tokio::test]
    async fn http1_blocks_ssrf_redirects_and_allows_same_host_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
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
                    let resp = match path {
                        "/ok" => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        "/redir-ok" => "HTTP/1.1 302 Found\r\nLocation: /ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        "/redir-imds" => "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    };
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = TransportClient::new_direct(Path::new("/tmp"), None, Duration::from_secs(5))
            .expect("http1 client should build");
        let ok = client
            .get(&format!("http://{addr}/redir-ok"))
            .await
            .expect("same-host local redirect should succeed");
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"ok");

        let err = client
            .get(&format!("http://{addr}/redir-imds"))
            .await
            .expect_err("IMDS redirect must be blocked");
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::RedirectBlocked)
        );
        server.abort();
    }

    #[test]
    fn generates_chromium_greased_sec_ch_ua_for_chrome_154() {
        assert_eq!(
            sec_ch_ua_for_major(154),
            r#""Chromium";v="154", "Google Chrome";v="154", "Not A(Brand";v="99""#
        );
    }

    #[test]
    fn computes_sec_fetch_site_for_same_origin_same_site_cross_site_and_none() {
        assert_eq!(
            compute_sec_fetch_site(None, "https://cdn.example.com/a.png"),
            "none"
        );
        assert_eq!(
            compute_sec_fetch_site(
                Some("https://docs.example.com/guide"),
                "https://docs.example.com/img/arch.png"
            ),
            "same-origin"
        );
        assert_eq!(
            compute_sec_fetch_site(
                Some("https://docs.example.com/"),
                "https://cdn.example.com/img/arch.png"
            ),
            "same-site"
        );
        assert_eq!(
            compute_sec_fetch_site(
                Some("http://docs.example.com/"),
                "https://cdn.example.com/img/arch.png"
            ),
            "cross-site"
        );
        assert_eq!(
            compute_sec_fetch_site(
                Some("https://a.github.io/"),
                "https://b.github.io/diagram.png"
            ),
            "cross-site"
        );
        assert_eq!(
            compute_sec_fetch_site(
                Some("https://example.com/"),
                "https://user-images.githubusercontent.com/123/arch.png"
            ),
            "cross-site"
        );
    }

    #[test]
    fn diagnostic_headers_captures_sanitizes_and_detects_waf() {
        let mut diag = DiagnosticHeaders::default();
        assert!(diag.is_empty());

        diag.capture_header("Server", "  cloudflare\r\n  ");
        diag.capture_header("CF-Ray", "90123abc-SJC");
        diag.capture_header("CF-Mitigated", "challenge");
        diag.capture_header("Retry-After", " 15 ");
        diag.capture_header("WWW-Authenticate", "Bearer");
        diag.capture_header("X-Amzn-Waf-Action", "captcha");
        // First-seen wins for duplicate server header and oversized value truncates at char boundary <= 128 bytes.
        diag.capture_header("Server", "nginx");
        let mut long_diag = DiagnosticHeaders::default();
        let long_val = "é".repeat(80);
        long_diag.capture_header("Server", &long_val);
        assert!(long_diag.server.as_ref().unwrap().len() <= 128);

        assert!(!diag.is_empty());
        assert!(diag.is_edge_waf());
        assert_eq!(diag.server.as_deref(), Some("cloudflare"));
        assert_eq!(diag.cf_ray.as_deref(), Some("90123abc-SJC"));
        assert_eq!(diag.cf_mitigated.as_deref(), Some("challenge"));
        assert_eq!(diag.retry_after.as_deref(), Some("15"));
        assert_eq!(diag.www_authenticate.as_deref(), Some("Bearer"));
        assert_eq!(diag.waf_action.as_deref(), Some("aws-waf:captcha"));
        let summary = diag.summary().unwrap();
        assert!(summary.contains("server=cloudflare"));
        assert!(summary.contains("cf-mitigated=challenge"));
        assert!(summary.contains("cf-ray=90123abc-SJC"));
        assert!(summary.contains("waf=aws-waf:captcha"));
        assert!(summary.contains("retry-after=15"));

        let mut origin_only = DiagnosticHeaders::default();
        origin_only.capture_header("Server", "nginx/1.26");
        assert!(!origin_only.is_edge_waf());

        let mut datadome = DiagnosticHeaders::default();
        datadome.capture_header("X-DataDome", "protected");
        assert!(datadome.is_edge_waf());
        assert_eq!(datadome.waf_action.as_deref(), Some("datadome"));
    }

    #[cfg(not(feature = "cronet"))]
    #[tokio::test]
    async fn http1_persists_session_cookie_across_redirect_to_avoid_403() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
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
                    let has_cookie = req.lines().any(|l| {
                        l.to_ascii_lowercase().starts_with("cookie:") && l.contains("pleb_sess=ok")
                    });
                    let resp = match path {
                        "/start" => "HTTP/1.1 302 Found\r\nLocation: /protected\r\nSet-Cookie: pleb_sess=ok; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        "/protected" if has_cookie => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nServer: cloudflare\r\nContent-Length: 10\r\nConnection: close\r\n\r\ncookie_ok\n",
                        "/protected" => "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nServer: cloudflare\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden",
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    };
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = TransportClient::new_direct(Path::new("/tmp"), None, Duration::from_secs(5))
            .expect("http1 client should build");
        let resp = client
            .get(&format!("http://{addr}/start"))
            .await
            .expect("cookie redirect should succeed");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"cookie_ok\n");
        assert_eq!(resp.diagnostics.server.as_deref(), Some("cloudflare"));
        server.abort();
    }

    #[tokio::test]
    async fn http1_fallback_client_enforces_redirects_and_classifies_retryable_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    match path {
                        "/h1" => {
                            assert!(
                                first_line.ends_with("HTTP/1.1"),
                                "expected HTTP/1.1 request line, got: {first_line}"
                            );
                            let _ = socket
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nh1")
                                .await;
                        }
                        "/drop" => drop(socket),
                        "/redir-imds" => {
                            let _ = socket
                                .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                        _ => {
                            let _ = socket
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });

        let h1 = TransportClient::new_http1(None, Duration::from_secs(5))
            .expect("http1 fallback client should build");
        assert_eq!(h1.transport_name(), "http1");

        let ok = h1.get(&format!("http://{addr}/h1")).await.unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"h1");

        let blocked_redir = h1
            .get(&format!("http://{addr}/redir-imds"))
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&blocked_redir),
            Some(TransportErrorKind::RedirectBlocked)
        );
        assert!(!is_retryable_network_error(&blocked_redir));

        let drop_err = h1.get(&format!("http://{addr}/drop")).await.unwrap_err();
        assert_eq!(
            transport_error_kind(&drop_err),
            Some(TransportErrorKind::Network)
        );
        assert!(is_retryable_network_error(&drop_err));

        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let refused_err = h1
            .get(&format!("http://{closed_addr}/refused"))
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&refused_err),
            Some(TransportErrorKind::Network)
        );
        assert!(
            !is_retryable_network_error(&refused_err),
            "connection refused must not be marked retryable"
        );

        server.abort();
    }

    #[tokio::test]
    async fn stateless_anonymous_tracks_redirect_set_cookie_and_strips_validators() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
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
                    let saw_inm = req
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("if-none-match:"));
                    let resp = match path {
                        "/start" => "HTTP/1.1 302 Found\r\nLocation: /final\r\nSet-Cookie: sid=abc; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/final" => {
                            let body = if saw_inm { "LEAKED_INM" } else { "CLEAN" };
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nETag: \"v1\"\r\nCache-Control: public, max-age=60\r\nVary: Accept\r\nVary: Accept-Encoding\r\nAge: 12\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();
        let resp = client
            .get_with_request_options(
                &format!("http://{addr}/start"),
                Duration::from_secs(5),
                64 * 1024,
                &RequestHeaderOptions {
                    if_none_match: Some("\"stale\"".to_string()),
                    stateless_anonymous: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"CLEAN");
        assert!(resp.cache_evidence.had_set_cookie_any_hop);
        assert!(!resp.cache_evidence.transport_used_cookies);
        assert!(resp.cache_evidence.cache_evidence_complete);
        assert_eq!(resp.cache_evidence.etag.as_deref(), Some("\"v1\""));
        assert_eq!(resp.cache_evidence.age_secs, Some(12));
        assert_eq!(resp.cache_evidence.vary, vec!["Accept", "Accept-Encoding"]);
        server.abort();
    }

    #[test]
    fn session_cookie_jar_enforces_domain_psl_secure_path_and_expiry() {
        let mut jar = SessionCookieJar::default();
        let now = 1_700_000_000.0;
        let https_url = url::Url::parse("https://app.example.com/docs/page").unwrap();
        let http_url = url::Url::parse("http://app.example.com/docs/page").unwrap();
        let sub_url = url::Url::parse("https://sub.example.com/docs/page").unwrap();

        jar.store_from_url(
            &https_url,
            &[
                "sid=abc; Path=/docs; Secure".to_string(),
                "shared=1; Domain=example.com; Path=/".to_string(),
                "badpsl=1; Domain=co.uk; Path=/".to_string(),
                "cross=1; Domain=other.org; Path=/".to_string(),
            ],
            now,
        );

        assert_eq!(
            jar.cookie_header_for(&https_url, now).as_deref(),
            Some("sid=abc; shared=1")
        );
        // Secure cookie withheld over plain HTTP.
        assert_eq!(
            jar.cookie_header_for(&http_url, now).as_deref(),
            Some("shared=1")
        );
        // Domain cookie shared with sibling subdomain; host-only cookie withheld.
        assert_eq!(
            jar.cookie_header_for(&sub_url, now).as_deref(),
            Some("shared=1")
        );
        // Max-Age=0 deletes existing cookie.
        jar.store_from_url(
            &https_url,
            &["sid=gone; Path=/docs; Max-Age=0; Secure".to_string()],
            now + 1.0,
        );
        assert_eq!(
            jar.cookie_header_for(&https_url, now + 1.0).as_deref(),
            Some("shared=1")
        );
    }

    #[tokio::test]
    async fn execute_http1_hops_evaluates_env_proxy_per_hop_and_blocks_auth_boundary_crossings() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let direct_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let direct_hits_srv = Arc::clone(&direct_hits);
        let direct_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = direct_listener.accept().await {
                let hits = Arc::clone(&direct_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let path = first.split_whitespace().nth(1).unwrap_or("/");
                    assert!(
                        !req.lines()
                            .any(|l| l.to_ascii_lowercase().starts_with("proxy-authorization:")),
                        "direct server received Proxy-Authorization: {req}"
                    );
                    let resp = if path == "/to-proxied" {
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:65432/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhop-direct"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let proxy_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let direct_port = direct_addr.port();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let has_auth = req.lines().any(|l| {
                        l.to_ascii_lowercase()
                            .starts_with("proxy-authorization: basic ")
                    });
                    assert!(has_auth, "proxy hop missing Proxy-Authorization: {req}");
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{direct_port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let policy = ProxyPolicy::from_env_vars(
            Some(&format!("http://user:pass@{proxy_addr}")),
            None,
            Some(&format!("127.0.0.1:{}", direct_addr.port())),
        );

        // 1. Unauthenticated redirect from proxied -> NO_PROXY direct succeeds cleanly without leaking Proxy-Authorization.
        let client =
            TransportClient::new_http1_with_policy(policy.clone(), Duration::from_secs(5)).unwrap();
        let ok = client
            .get("http://127.0.0.1:65432/start")
            .await
            .expect("unauthenticated proxy->direct redirect should succeed");
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"hop-direct");
        assert_eq!(direct_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 2. public_only fails closed on Env proxy policy.
        let pub_err = client
            .get_with_request_options(
                "https://example.com/",
                Duration::from_secs(5),
                64 * 1024,
                &RequestHeaderOptions {
                    public_only: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&pub_err),
            Some(TransportErrorKind::RedirectBlocked)
        );

        // 3. Authenticated (Authorization header) proxy->direct AND direct->proxy redirects fail closed with RedirectBlocked.
        let raw_h1 = build_http1_client(policy).unwrap();
        let mut auth_headers = http1::header::HeaderMap::new();
        auth_headers.insert(
            http1::header::AUTHORIZATION,
            http1::header::HeaderValue::from_static("Bearer secret"),
        );
        let p2d = execute_http1_hops(
            &raw_h1,
            None,
            "http://127.0.0.1:65432/start",
            auth_headers.clone(),
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions::default(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            transport_error_kind(&p2d),
            Some(TransportErrorKind::RedirectBlocked)
        );
        // Direct target must NOT have been contacted after proxy->direct refusal.
        assert_eq!(direct_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let d2p = execute_http1_hops(
            &raw_h1,
            None,
            &format!("http://{direct_addr}/to-proxied"),
            auth_headers,
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions::default(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            transport_error_kind(&d2p),
            Some(TransportErrorKind::RedirectBlocked)
        );

        proxy_srv.abort();
        direct_srv.abort();
    }

    #[tokio::test]
    async fn execute_http1_hops_blocks_session_cookie_crossing_proxy_direct_boundary() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let direct_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let direct_hits_srv = Arc::clone(&direct_hits);
        let direct_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = direct_listener.accept().await {
                let hits = Arc::clone(&direct_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let path = first.split_whitespace().nth(1).unwrap_or("/");
                    let resp = match path {
                        "/seed" => {
                            "HTTP/1.1 200 OK\r\nSet-Cookie: sid=direct_jar; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        }
                        "/to-proxied" => {
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:65432/next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        }
                        _ => {
                            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect"
                        }
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let proxy_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let proxy_hits_srv = Arc::clone(&proxy_hits);
        let proxy_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let hits = Arc::clone(&proxy_hits_srv);
                let direct_port = direct_addr.port();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let resp = if first.contains("/to-https") {
                        format!(
                            "HTTP/1.1 302 Found\r\nSet-Cookie: sid=abc; Path=/\r\nLocation: https://127.0.0.1:{direct_port}/secure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if first.contains("/to-noproxy-port") {
                        format!(
                            "HTTP/1.1 302 Found\r\nSet-Cookie: sid=abc; Path=/\r\nLocation: http://127.0.0.1:{direct_port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if first.contains("/to-noproxy-suffix") {
                        "HTTP/1.1 302 Found\r\nSet-Cookie: sid=abc; Domain=example.test; Path=/\r\nLocation: http://direct.internal.example.test/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nproxy"
                            .to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 1. HTTP_PROXY set, HTTPS_PROXY unset: proxied HTTP Set-Cookie -> direct HTTPS must fail closed.
        let http_only_policy =
            ProxyPolicy::from_env_vars(Some(&format!("http://{proxy_addr}")), None, None);
        let client_https =
            TransportClient::new_http1_with_policy(http_only_policy, Duration::from_secs(5))
                .unwrap();
        let err_https = client_https
            .get(&format!("http://127.0.0.1:{}/to-https", direct_addr.port()))
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&err_https),
            Some(TransportErrorKind::RedirectBlocked),
            "proxied HTTP Set-Cookie -> direct HTTPS must fail closed: {err_https:?}"
        );
        assert_eq!(
            direct_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "second hop must never contact direct target"
        );
        assert!(client_https.has_session_cookies_for(
            &url::Url::parse(&format!("https://127.0.0.1:{}/secure", direct_addr.port())).unwrap()
        ));

        // 2. NO_PROXY port and domain-suffix transitions with Set-Cookie must fail closed with zero second-hop requests.
        let noproxy_policy = ProxyPolicy::from_env_vars(
            Some(&format!("http://{proxy_addr}")),
            None,
            Some(&format!(
                "127.0.0.1:{}, .internal.example.test",
                direct_addr.port()
            )),
        );
        let client_noproxy =
            TransportClient::new_http1_with_policy(noproxy_policy, Duration::from_secs(5)).unwrap();

        let err_port = client_noproxy
            .get("http://127.0.0.1:65432/to-noproxy-port")
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&err_port),
            Some(TransportErrorKind::RedirectBlocked),
            "proxied Set-Cookie -> NO_PROXY port must fail closed: {err_port:?}"
        );
        assert_eq!(direct_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        let err_suffix = client_noproxy
            .get("http://edge.example.test/to-noproxy-suffix")
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&err_suffix),
            Some(TransportErrorKind::RedirectBlocked),
            "proxied Set-Cookie -> NO_PROXY suffix must fail closed: {err_suffix:?}"
        );
        assert_eq!(direct_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 3. Direct hop sending a previously stored jar cookie -> proxied redirect must fail closed without touching proxy.
        let seed_ok = client_noproxy
            .get(&format!("http://{direct_addr}/seed"))
            .await
            .unwrap();
        assert_eq!(seed_ok.status, 200);
        let proxy_hits_before = proxy_hits.load(std::sync::atomic::Ordering::SeqCst);
        let err_d2p = client_noproxy
            .get(&format!("http://{direct_addr}/to-proxied"))
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&err_d2p),
            Some(TransportErrorKind::RedirectBlocked),
            "direct jar cookie -> proxied redirect must fail closed: {err_d2p:?}"
        );
        assert_eq!(
            proxy_hits.load(std::sync::atomic::Ordering::SeqCst),
            proxy_hits_before,
            "second hop must never contact proxy after direct->proxy cookie refusal"
        );

        proxy_srv.abort();
        direct_srv.abort();
    }

    #[tokio::test]
    async fn intermediate_oversized_cache_control_propagates_incompleteness_across_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let oversized_cc = format!("public, max-age=60, ext={}, no-store", "a".repeat(600));
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let cc = oversized_cc.clone();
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
                        "/start" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: /final\r\nSet-Cookie: sid=1\r\nCache-Control: {cc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        _ => "HTTP/1.1 200 OK\r\nCache-Control: private, max-age=60\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string(),
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let client = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();
        let resp = client.get(&format!("http://{addr}/start")).await.unwrap();
        assert_eq!(resp.status, 200);
        assert!(
            !resp.cache_evidence.cache_evidence_complete,
            "intermediate oversized Cache-Control header must keep cache_evidence_complete=false across redirect: {:?}",
            resp.cache_evidence
        );

        server.abort();
    }
}
