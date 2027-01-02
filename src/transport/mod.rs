pub mod cdp;
pub mod cef;
pub(crate) mod child;
#[cfg(feature = "cronet")]
mod cronet;
#[cfg(feature = "cronet")]
mod cronet_ffi;
mod destination;
pub(crate) mod encoding;
pub(crate) mod http1;
#[doc(hidden)]
pub use encoding::fuzz_decode_encoding;
#[doc(hidden)]
pub use http1::fuzz_parse_http1_bytes;
pub mod proxy;
pub mod reveal;
mod roots;
pub mod web_bot_auth;

pub use proxy::{NoProxyRule, ProxyPolicy};

pub use reveal::{
    BrowserCaptureMetadata, CapturedDataset, RevealedPanelKind, RevealedPanelSnapshot,
};

use crate::fs_private::HeldLock;
use crate::http_evidence::{
    classify_hop_evidence_refusal, sanitize_bounded_cache_header, PublicCaptureRefusal,
    MAX_CACHE_ETAG_BYTES, MAX_CACHE_HEADER_BYTES,
};
pub(crate) use crate::http_evidence::{
    is_cache_policy_header_name, status_defers_public_capture_refusal,
};
pub use crate::http_evidence::{DiagnosticHeaders, HttpCacheEvidence};
use anyhow::Result;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

tokio::task_local! {
    /// A daemon frame stays charged through reply transmission. Native
    /// callbacks and detached I/O workers clone this guard on handoff.
    pub(crate) static DAEMON_BODY_CAPACITY: Option<Arc<tokio::sync::OwnedSemaphorePermit>>;
}

pub(crate) fn daemon_body_capacity() -> Option<Arc<tokio::sync::OwnedSemaphorePermit>> {
    DAEMON_BODY_CAPACITY.try_with(Clone::clone).ok().flatten()
}

const CHROME_MAJOR: usize = 154;
const CHROME_FULL: &str = "154.0.8037.49";
pub const MARKDOWN_ACCEPT_HEADER: &str =
    "text/markdown, text/x-markdown;q=0.95, text/html;q=0.9, application/xhtml+xml;q=0.8, */*;q=0.7";
pub const IMAGE_ACCEPT_HEADER: &str =
    "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8";
pub const ASSET_ACCEPT_HEADER: &str = "*/*";
pub const DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub use crate::extract::pdf::DEFAULT_PDF_MAX_RESPONSE_BYTES;
pub const DEFAULT_RAW_MAX_RESPONSE_BYTES: usize = 128 * 1024 * 1024;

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
    let is_pdf_ct = crate::extract::is_pdf_content_type(content_type);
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
    /// The host the caller named, when a page chose this request's URL. Any other host may lead
    /// to a local address only if the named one does. `None` means the URL's own host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_host: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_public_capture_headers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_max_body_bytes: Option<usize>,
    /// Identify as honest `pleb/<version>` with `Accept: application/json` (for escalated APIs).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub product_user_agent: bool,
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
    TlsCertificate,
    Network,
}

impl TransportErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::LoadError => "load_error",
            Self::InvalidSelector => "invalid_selector",
            Self::ResponseTooLarge => "response_too_large",
            Self::Canceled => "canceled",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::RedirectBlocked => "redirect_blocked",
            Self::PublicCaptureDisallowed => "public_capture_disallowed",
            Self::ChallengeBlocked => "challenge",
            Self::TlsCertificate => "tls_certificate",
            Self::Network => "network",
        }
    }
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

/// Boxed `Send` future returned by injected remote transport executors.
pub type TransportFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Request descriptor passed to an injected [`RemoteHttpExecutor`].
#[derive(Debug, Clone)]
pub struct RemoteHttpGetRequest<'a> {
    pub url: &'a str,
    pub timeout: Duration,
    pub max_body_bytes: usize,
    pub opts: &'a RequestHeaderOptions,
}

/// Strategy hook allowing higher layers (such as the daemon module) to execute HTTP GET
/// requests remotely without `transport` depending on the daemon module.
pub trait RemoteHttpExecutor: Send + Sync {
    fn http_get<'a>(
        &'a self,
        req: RemoteHttpGetRequest<'a>,
    ) -> TransportFuture<'a, Result<HttpResponse>>;
}

/// Non-retryable framing failure emitted when an IPC stream closes mid-header,
/// mid-body, or yields malformed header JSON.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct TruncatedFrameError(pub(crate) String);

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
    if err.is::<TruncatedFrameError>() {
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

/// The channel owns the lock until both the supervisor and every storage
/// user have exited. The last worker wakes the supervisor without opening
/// a window for stop, restart or clear before the final lifecycle record.
#[derive(Clone)]
pub(crate) struct DaemonStorage {
    _owner: tokio::sync::watch::Receiver<Arc<HeldLock>>,
}

pub(crate) struct DaemonDrain(tokio::sync::watch::Sender<Arc<HeldLock>>);

impl DaemonStorage {
    pub(crate) fn new(lock: HeldLock) -> (Self, DaemonDrain) {
        let (drain, owner) = tokio::sync::watch::channel(Arc::new(lock));
        (Self { _owner: owner }, DaemonDrain(drain))
    }

    #[cfg(feature = "cronet")]
    fn into_lock(self) -> Arc<HeldLock> {
        // Releasing the receiver lets the supervisor exit even when native
        // teardown failed and it is unsafe to hand storage to the next owner.
        Arc::clone(&self._owner.borrow())
    }
}

impl DaemonDrain {
    pub(crate) async fn closed(&self) {
        self.0.closed().await;
    }
}

enum TransportBackend {
    // No alternate engine, proxy, cookie jar or unpinned fallback is reachable
    // from a public acquisition, even when a child builds fresh headers.
    PublicOnly,
    #[cfg(feature = "cronet")]
    Cronet {
        engine: cronet::Engine,
    },
    Http1 {
        client: http1::Http1Client,
        cookie_jar: Option<Arc<std::sync::Mutex<SessionCookieJar>>>,
    },
    Remote {
        executor: Arc<dyn RemoteHttpExecutor>,
        transport_name: &'static str,
    },
}

/// Network transport client backed by Cronet/HTTP/1.1 directly or an injected remote executor.
pub struct TransportClient {
    politeness: Option<crate::politeness::OriginPoliteness>,
    backend: TransportBackend,
    default_timeout: Duration,
    has_explicit_proxy: bool,
}

static HTTP1_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();

/// Returns the cached HTTP/1.1 TLS config if already initialized, without loading native roots.
pub(crate) fn cached_http1_tls_config() -> Option<Arc<rustls::ClientConfig>> {
    HTTP1_TLS_CONFIG.get().map(Arc::clone)
}

fn build_shared_tls_config(
    slot: &'static OnceLock<Arc<rustls::ClientConfig>>,
    alpn: &[&[u8]],
    label: &str,
) -> Result<Arc<rustls::ClientConfig>> {
    if let Some(cfg) = slot.get() {
        return Ok(Arc::clone(cfg));
    }

    let root_store = roots::shared_native_root_store()?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("failed to initialize {label} TLS protocol versions: {e}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    if !alpn.is_empty() {
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    }
    let arc_cfg = Arc::new(cfg);
    let _ = slot.set(Arc::clone(&arc_cfg));
    Ok(slot.get().map(Arc::clone).unwrap_or(arc_cfg))
}

/// Process-wide cached `rustls::ClientConfig` for HTTP/1.1 clients.
pub(crate) fn shared_http1_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    build_shared_tls_config(&HTTP1_TLS_CONFIG, &[b"http/1.1"], "HTTP")
}

/// Process-wide cached `rustls::ClientConfig` for `wss://` CDP WebSocket connections.
pub(crate) fn shared_cdp_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    static CDP_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    build_shared_tls_config(&CDP_TLS_CONFIG, &[], "CDP")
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
    pub(crate) fn public_only(
        timeout: Duration,
        limiter: &crate::politeness::OriginPoliteness,
    ) -> Self {
        Self {
            backend: TransportBackend::PublicOnly,
            politeness: Some(limiter.clone()),
            default_timeout: timeout,
            has_explicit_proxy: false,
        }
    }

    pub(crate) fn with_politeness(mut self, limiter: &crate::politeness::OriginPoliteness) -> Self {
        self.politeness = Some(limiter.clone());
        self
    }

    #[cfg(feature = "cronet")]
    pub(crate) fn retain_daemon_storage(&self, storage: DaemonStorage) {
        if let TransportBackend::Cronet { engine } = &self.backend {
            engine.retain_daemon_storage(storage);
        }
    }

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
                politeness: None,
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
                politeness: None,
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
            politeness: None,
            backend: TransportBackend::Http1 { client, cookie_jar },
            default_timeout: timeout,
            has_explicit_proxy,
        })
    }

    pub fn new_remote(
        executor: Arc<dyn RemoteHttpExecutor>,
        timeout: Duration,
        has_explicit_proxy: bool,
    ) -> Self {
        Self {
            politeness: None,
            backend: TransportBackend::Remote {
                executor,
                transport_name: if cfg!(feature = "cronet") {
                    "cronet"
                } else {
                    "http1"
                },
            },
            default_timeout: timeout,
            has_explicit_proxy,
        }
    }

    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    pub fn transport_name(&self) -> &'static str {
        match self.backend {
            #[cfg(feature = "cronet")]
            TransportBackend::Cronet { .. } => "cronet",
            TransportBackend::PublicOnly | TransportBackend::Http1 { .. } => "http1",
            TransportBackend::Remote { transport_name, .. } => transport_name,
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
            TransportBackend::PublicOnly => false,
            TransportBackend::Remote { .. } => self.has_explicit_proxy,
        }
    }

    /// Refuses `url`, chosen by a page on `named_host`, if it leads to a local address.
    ///
    /// The request itself checks this too. This is for callers that contact the host first in
    /// another way, such as for its robots.txt.
    pub(crate) async fn check_destination(&self, url: &url::Url, named_host: &str) -> Result<()> {
        if self.is_proxied_for_url(url) {
            return Ok(());
        }
        destination::check(url, named_host, self.default_timeout)
            .await
            .map(drop)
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
        // An owned runtime coordinates the remote and native transports one
        // hop at a time. Keep the named destination fixed on the entire chain.
        // HTTP/1.1 has a separate loop for pinned addresses and cookie policy.
        if self.politeness.is_none()
            || opts.public_only
            || matches!(
                self.backend,
                TransportBackend::Http1 { .. } | TransportBackend::PublicOnly
            )
            || opts.disable_redirects
            || opts.web_bot_auth.is_some()
            || opts.if_none_match.is_some()
            || opts.if_modified_since.is_some()
        {
            return self.dispatch_get(url, timeout, max_body_bytes, opts).await;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let origin = url::Url::parse(url)?;
        let mut current = origin.clone();
        let mut single = opts.clone();
        single.disable_redirects = true;
        if single.named_host.is_none() {
            single.named_host = origin.host_str().map(str::to_owned);
        }
        let mut chain = HttpCacheEvidence::hop_accumulator(false);
        for hop in 0..=10 {
            let remaining = remaining_time(deadline)?;
            let mut response = self
                .dispatch_get(current.as_str(), remaining, max_body_bytes, &single)
                .await?;
            response.cache_evidence.merge_hop(&chain);
            let Some(location) = response
                .location_header
                .as_deref()
                .filter(|_| matches!(response.status, 301 | 302 | 303 | 307 | 308))
            else {
                return Ok(response);
            };
            if hop == 10 {
                return Err(
                    TransportError::new(TransportErrorKind::Network, "too many redirects").into(),
                );
            }
            let target = redirect_target(&current, location)
                .ok()
                .filter(|target| {
                    crate::policy::is_safe_redirect_url(&origin, target)
                        && crate::policy::is_safe_redirect_url(&current, target)
                })
                .ok_or_else(|| {
                    TransportError::new(
                        TransportErrorKind::RedirectBlocked,
                        "blocked unsafe redirect",
                    )
                })?;
            chain = response.cache_evidence;
            chain.redirect_urls.push(target.to_string());
            current = target;
        }
        unreachable!("redirect loop exits within 10 hops")
    }

    async fn dispatch_get(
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

        let has_conditional_validators =
            opts.if_none_match.is_some() || opts.if_modified_since.is_some();
        match (&self.backend, opts.public_only) {
            (TransportBackend::PublicOnly, _) | (_, true) => {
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
                execute_public_only_get(
                    self.politeness.as_ref(),
                    url,
                    headers,
                    timeout,
                    max_body_bytes,
                    opts,
                    disable_redirects,
                )
                .await
            }
            (TransportBackend::Remote { executor, .. }, false) => {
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
                let deadline = tokio::time::Instant::now() + timeout;
                let _permit =
                    acquire_origin(self.politeness.as_ref(), &url::Url::parse(url)?, deadline)
                        .await?;
                let timeout = remaining_time(deadline)?;
                executor
                    .http_get(RemoteHttpGetRequest {
                        url,
                        timeout,
                        max_body_bytes,
                        opts: &effective_opts,
                    })
                    .await
            }
            #[cfg(feature = "cronet")]
            (TransportBackend::Cronet { engine }, false) => {
                let headers = request_header_pairs(true, url, opts)?;
                let disable_redirects = opts.disable_redirects
                    || opts.web_bot_auth.is_some()
                    || has_conditional_validators;
                engine
                    .get_with_request_options(cronet::CronetRequestOptions {
                        politeness: self.politeness.as_ref(),
                        url,
                        headers: &headers,
                        timeout,
                        limits: BodySizeLimits {
                            base: max_body_bytes,
                            pdf: opts.pdf_max_body_bytes,
                        },
                        disable_redirects,
                        require_public_capture_headers: opts.require_public_capture_headers,
                        named_host: opts.named_host.as_deref(),
                    })
                    .await
            }
            (TransportBackend::Http1 { client, cookie_jar }, false) => {
                let headers = request_headers_http1(url, opts)?;
                let (jar, disable_redirects) = if opts.stateless_anonymous {
                    (None, opts.disable_redirects || opts.web_bot_auth.is_some())
                } else {
                    (
                        cookie_jar.as_deref(),
                        opts.disable_redirects
                            || opts.web_bot_auth.is_some()
                            || has_conditional_validators,
                    )
                };
                execute_http1_hops(
                    client,
                    jar,
                    Http1HopRequest {
                        politeness: self.politeness.as_ref(),
                        url,
                        headers,
                        timeout,
                        max_body_bytes,
                        opts,
                        disable_redirects,
                    },
                )
                .await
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
        if opts.public_only {
            return Err(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "ephemeral authentication cannot use public-only routing",
            )
            .into());
        }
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
            TransportBackend::PublicOnly => Err(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                "public-only clients do not support ephemeral authentication",
            )
            .into()),
            TransportBackend::Remote { .. } => Err(anyhow::Error::new(TransportError::new(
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
                    .get_with_request_options(cronet::CronetRequestOptions {
                        politeness: self.politeness.as_ref(),
                        url,
                        headers: &headers,
                        timeout,
                        limits: BodySizeLimits {
                            base: max_body_bytes,
                            pdf: opts.pdf_max_body_bytes,
                        },
                        disable_redirects: true,
                        require_public_capture_headers: opts.require_public_capture_headers,
                        named_host: opts.named_host.as_deref(),
                    })
                    .await?;
                if auth_header.is_some() {
                    resp.cache_evidence.transport_used_cookies = true;
                }
                Ok(resp)
            }
            TransportBackend::Http1 { client, cookie_jar } => {
                let parsed_url = url::Url::parse(url).map_err(|e| {
                    map_http1_send_error(http1::Http1Error::Builder(format!(
                        "invalid request URL: {e}"
                    )))
                })?;
                let deadline = tokio::time::Instant::now() + timeout;
                let _permit =
                    acquire_origin(self.politeness.as_ref(), &parsed_url, deadline).await?;
                let timeout = remaining_time(deadline)?;
                let mut headers = request_headers_http1(url, opts)?;
                if let Some(auth) = auth_header {
                    let mut val =
                        http1::header::HeaderValue::from_str(auth.as_str()).map_err(|_| {
                            TransportError::new(
                                TransportErrorKind::Network,
                                "cookie header contains invalid HTTP header octets",
                            )
                        })?;
                    val.set_sensitive(true);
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
                        transport_used_cookies: auth_header.is_some()
                            || (opts.require_public_capture_headers && cookie_jar.is_some()),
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
        "gzip, deflate, br"
    };
    let mut pairs = if opts.product_user_agent {
        vec![
            (
                "User-Agent",
                concat!("pleb/", env!("CARGO_PKG_VERSION")).to_string(),
            ),
            ("Accept", "application/json".to_string()),
            ("Accept-Encoding", accept_encoding.to_string()),
        ]
    } else if let Some(dest) = opts.subresource_dest {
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
        "gzip, deflate, br"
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
        cache_evidence_complete: true,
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
    cache_evidence
        .received_at_unix
        .get_or_insert_with(crate::calendar::now_unix_secs);
    if let Some(challenge) =
        crate::classify::classify_definitive_challenge_headers(status, &diagnostics)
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
}

/// Bounded in-memory RFC 6265 cookie jar for unauthenticated HTTP/1.1 sessions.
///
/// Creation order is maintained implicitly by `Vec` position via append,
/// in-place replacement, stable `retain`, and order-preserving `remove`
/// (never `swap_remove`).
#[derive(Debug, Default)]
struct SessionCookieJar {
    cookies: Vec<SessionCookie>,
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
            cookie_shadows_secure, domain_matches, rfc6265_default_path, validate_cookie_prefixes,
            ParsedSetCookie,
        };

        let Some(parsed) = ParsedSetCookie::parse(raw_header) else {
            return;
        };

        if parsed.secure && !is_https {
            return;
        }

        let (domain, host_only) = if let Some(raw_dom) = parsed.domain {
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

        let explicit_root = parsed.path == Some("/");
        let path = match parsed.path {
            Some(p) => p.to_string(),
            None => rfc6265_default_path(req_path),
        };

        if parsed.name.len() >= 7
            && parsed.name[..7].eq_ignore_ascii_case("__host-")
            && !explicit_root
        {
            return;
        }
        if validate_cookie_prefixes(parsed.name, parsed.secure, host_only, &path).is_err() {
            return;
        }

        let expires = parsed.resolve_expiry(now_unix);

        self.cookies
            .retain(|c| c.expires.is_none_or(|exp| exp > now_unix));

        if !is_https
            && self.cookies.iter().any(|existing| {
                cookie_shadows_secure(
                    existing.secure,
                    &existing.name,
                    &existing.domain,
                    &existing.path,
                    parsed.name,
                    &domain,
                    &path,
                )
            })
        {
            return;
        }

        let existing_idx = self
            .cookies
            .iter()
            .position(|c| c.name == parsed.name && c.domain == domain && c.path == path);

        if expires.is_some_and(|exp| exp <= now_unix) {
            if let Some(idx) = existing_idx {
                self.cookies.remove(idx);
            }
            return;
        }

        if let Some(idx) = existing_idx {
            self.cookies[idx] = SessionCookie {
                name: parsed.name.to_string(),
                value: parsed.value.to_string(),
                domain,
                host_only,
                path,
                expires,
                secure: parsed.secure,
            };
        } else {
            if self.cookies.len() >= MAX_SESSION_COOKIES {
                // Index 0 is always the oldest cookie because insertion order is preserved.
                self.cookies.remove(0);
            }
            self.cookies.push(SessionCookie {
                name: parsed.name.to_string(),
                value: parsed.value.to_string(),
                domain,
                host_only,
                path,
                expires,
                secure: parsed.secure,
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

        // `sort_by_key` is stable, preserving creation order within equal path lengths.
        matched.sort_by_key(|a| std::cmp::Reverse(a.path.len()));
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

enum Http1RedirectMode<'a> {
    Standard {
        client: &'a http1::Http1Client,
        cookie_jar: Option<&'a std::sync::Mutex<SessionCookieJar>>,
        named_host: String,
    },
    PublicOnly,
}

fn remaining_time(deadline: tokio::time::Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(
            TransportError::new(TransportErrorKind::Timeout, "request deadline expired").into(),
        );
    }
    Ok(remaining)
}

async fn acquire_origin(
    limiter: Option<&crate::politeness::OriginPoliteness>,
    url: &url::Url,
    deadline: tokio::time::Instant,
) -> Result<Option<crate::politeness::OriginPermit>> {
    let Some(limiter) = limiter else {
        return Ok(None);
    };
    tokio::time::timeout_at(deadline, limiter.acquire_hop(url))
        .await
        .map_err(|_| {
            TransportError::new(TransportErrorKind::Timeout, "origin admission timed out").into()
        })
}

struct Http1HopRequest<'a> {
    politeness: Option<&'a crate::politeness::OriginPoliteness>,
    url: &'a str,
    headers: http1::header::HeaderMap,
    timeout: Duration,
    max_body_bytes: usize,
    opts: &'a RequestHeaderOptions,
    disable_redirects: bool,
}

/// Where a redirect from `current` leads. A `Location` without a fragment keeps the one of
/// the request (RFC 9110 section 10.2.2).
pub(crate) fn redirect_target(
    current: &url::Url,
    location: &str,
) -> std::result::Result<url::Url, url::ParseError> {
    let mut target = current.join(location)?;
    if target.fragment().is_none() {
        target.set_fragment(current.fragment());
    }
    Ok(target)
}

async fn execute_http1_redirect_loop(
    mode: Http1RedirectMode<'_>,
    req: Http1HopRequest<'_>,
) -> Result<HttpResponse> {
    let Http1HopRequest {
        politeness,
        url,
        mut headers,
        timeout,
        max_body_bytes,
        opts,
        disable_redirects,
    } = req;
    let deadline = tokio::time::Instant::now() + timeout;
    let is_public_only = matches!(mode, Http1RedirectMode::PublicOnly);
    let origin_url = url::Url::parse(url).map_err(|e| {
        if is_public_only {
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked invalid public-only URL: {url}"),
            ))
        } else {
            map_http1_send_error(http1::Http1Error::Builder(format!(
                "invalid request URL: {e}"
            )))
        }
    })?;
    let mut current_url = origin_url.clone();
    let mut chain_evidence = HttpCacheEvidence::hop_accumulator(is_public_only);
    let limiter = match politeness {
        Some(limiter) => limiter,
        None => crate::politeness::global_origin_politeness(),
    };

    for hop in 0..=10 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                format!("request timed out after {:?}", timeout),
            )));
        }

        let (hop_client, pinned_addrs, hop_headers, hop_had_cookie, used_cookies) = match &mode {
            Http1RedirectMode::Standard {
                client,
                cookie_jar,
                named_host,
            } => {
                // A proxy looks names up itself, on its own network.
                let pinned = if client.is_proxied_for_url(&current_url) {
                    None
                } else {
                    destination::check(&current_url, named_host, remaining).await?
                };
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
                let had_cookie = hop_headers.contains_key(http1::header::COOKIE);
                let used_cookies =
                    had_cookie || (opts.require_public_capture_headers && cookie_jar.is_some());
                (
                    (*client).clone(),
                    pinned,
                    hop_headers,
                    had_cookie,
                    used_cookies,
                )
            }
            Http1RedirectMode::PublicOnly => {
                if !matches!(current_url.scheme(), "http" | "https")
                    || !current_url.username().is_empty()
                    || current_url.password().is_some()
                {
                    return Err(anyhow::Error::new(TransportError::new(
                        TransportErrorKind::RedirectBlocked,
                        format!("blocked unsafe public-only URL: {current_url}"),
                    )));
                }
                let Some(host) = current_url.host_str().map(unbracket_host) else {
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
                let Some(port) = current_url.port_or_known_default() else {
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
                let pinned_client = shared_pinned_http1_client()?;
                (pinned_client, Some(resolved), headers.clone(), false, false)
            }
        };

        let _permit = acquire_origin(Some(limiter), &current_url, deadline).await?;
        let remaining_after_permit = remaining_time(deadline)?;

        let mut resp = execute_http1_get(
            &hop_client,
            &current_url,
            hop_headers,
            remaining_after_permit,
            BodySizeLimits {
                base: max_body_bytes,
                pdf: opts.pdf_max_body_bytes,
            },
            ResponseHeaderPolicy {
                transport_used_cookies: used_cookies,
                require_public_capture_headers: opts.require_public_capture_headers,
            },
            pinned_addrs,
        )
        .await?;

        match &mode {
            Http1RedirectMode::Standard { cookie_jar, .. } => {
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
            }
            Http1RedirectMode::PublicOnly => {
                resp.cache_evidence.verified_public_egress = true;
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
        let Ok(target) = redirect_target(&current_url, loc) else {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {loc}"),
            )));
        };
        let safe = if is_public_only {
            crate::policy::is_safe_redirect_url(&current_url, &target)
        } else {
            crate::policy::is_safe_redirect_url(&origin_url, &target)
                && crate::policy::is_safe_redirect_url(&current_url, &target)
        };
        if !safe {
            return Err(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {target}"),
            )));
        }
        if let Http1RedirectMode::Standard {
            client, cookie_jar, ..
        } = &mode
        {
            if client.has_dynamic_proxy_routing() {
                let prev_proxied = client.is_proxied_for_url(&current_url);
                let next_proxied = client.is_proxied_for_url(&target);
                if prev_proxied != next_proxied {
                    let has_jar_cookie = cookie_jar.is_some_and(|jar| {
                        let mut guard = jar.lock().unwrap_or_else(|e| e.into_inner());
                        let now = SessionCookieJar::now_unix_secs();
                        guard.has_cookie_for(&current_url, now)
                            || guard.has_cookie_for(&target, now)
                    });
                    if hop_had_cookie
                        || headers.contains_key(http1::header::AUTHORIZATION)
                        || has_jar_cookie
                    {
                        return Err(proxy_route_boundary_error());
                    }
                }
            }
            if current_url.origin() != target.origin() {
                headers.remove(http1::header::AUTHORIZATION);
            }
        }
        // Never carry old representation validators across a redirect hop.
        headers.remove(http1::header::IF_NONE_MATCH);
        headers.remove(http1::header::IF_MODIFIED_SINCE);
        chain_evidence = resp.cache_evidence;
        chain_evidence.redirect_urls.push(target.to_string());
        current_url = target;
    }
    unreachable!("redirect loop exits within 10 hops")
}

async fn execute_http1_hops(
    no_redirect_client: &http1::Http1Client,
    cookie_jar: Option<&std::sync::Mutex<SessionCookieJar>>,
    req: Http1HopRequest<'_>,
) -> Result<HttpResponse> {
    let origin_url = url::Url::parse(req.url).map_err(|e| {
        map_http1_send_error(http1::Http1Error::Builder(format!(
            "invalid request URL: {e}"
        )))
    })?;
    let named_host = req
        .opts
        .named_host
        .as_deref()
        .or(origin_url.host_str())
        .unwrap_or_default()
        .to_string();
    execute_http1_redirect_loop(
        Http1RedirectMode::Standard {
            client: no_redirect_client,
            cookie_jar,
            named_host,
        },
        req,
    )
    .await
}

/// Strictly public-only outbound GET (used for MCP public batch fetches).
/// Rejects local/private hostnames, userinfo, and any DNS answer pointing to a
/// non-public IP address, binding the single-hop `Http1Client` to the
/// verified public socket addresses via `resolve_to_addrs`.
async fn execute_public_only_get(
    politeness: Option<&crate::politeness::OriginPoliteness>,
    url: &str,
    headers: http1::header::HeaderMap,
    timeout: Duration,
    max_body_bytes: usize,
    opts: &RequestHeaderOptions,
    disable_redirects: bool,
) -> Result<HttpResponse> {
    execute_http1_redirect_loop(
        Http1RedirectMode::PublicOnly,
        Http1HopRequest {
            politeness,
            url,
            headers,
            timeout,
            max_body_bytes,
            opts,
            disable_redirects,
        },
    )
    .await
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
    if err.is_tls_certificate() {
        return anyhow::Error::new(
            TransportError::new(TransportErrorKind::TlsCertificate, err.to_string())
                .with_retryable(false),
        );
    }
    let retryable = !err.is_builder() && !err.is_connect();
    anyhow::Error::new(
        TransportError::new(TransportErrorKind::Network, err.to_string()).with_retryable(retryable),
    )
}

impl crate::policy::robots::RobotsFetcher for TransportClient {
    async fn fetch_robots<'a>(
        &'a self,
        url: &'a str,
        max_bytes: usize,
        public_only: bool,
    ) -> Option<crate::policy::robots::RobotsResponse> {
        let opts = RequestHeaderOptions {
            public_only,
            ..Default::default()
        };
        let resp = self
            .get_with_request_options(url, self.default_timeout(), max_bytes, &opts)
            .await
            .ok()?;
        Some(crate::policy::robots::RobotsResponse {
            status: resp.status,
            body: resp.text(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn daemon_lock_covers_both_final_reporting_and_cancelled_supervisors() {
        use crate::daemon::try_acquire_daemon_lock;
        let state = crate::test_state::TempStateDir::new();
        let acquire = || try_acquire_daemon_lock(state.path()).unwrap();

        let (worker, supervisor) = DaemonStorage::new(acquire().unwrap());
        drop(worker);
        tokio::time::timeout(std::time::Duration::from_secs(1), supervisor.closed())
            .await
            .unwrap();
        // The last storage user exited. Stop and clear must still wait for
        // the supervisor's synchronous final log write.
        assert!(acquire().is_none(), "lock lost before final reporting");
        drop(supervisor);

        let (worker, supervisor) = DaemonStorage::new(acquire().unwrap());
        drop(supervisor);
        assert!(
            acquire().is_none(),
            "cancelled supervisor orphaned a worker"
        );
        drop(worker);
        assert!(acquire().is_some());
    }

    #[cfg(feature = "cronet")]
    #[tokio::test]
    async fn failed_native_teardown_can_finish_drain_without_unlocking_storage() {
        use crate::daemon::try_acquire_daemon_lock;
        let state = crate::test_state::TempStateDir::new();
        let acquire = || try_acquire_daemon_lock(state.path()).unwrap();
        let (worker, supervisor) = DaemonStorage::new(acquire().unwrap());
        let retained = worker.into_lock();
        tokio::time::timeout(std::time::Duration::from_secs(1), supervisor.closed())
            .await
            .unwrap();
        drop(supervisor);
        assert!(acquire().is_none());
        drop(retained);
        assert!(acquire().is_some());
    }

    #[tokio::test]
    async fn mixed_clients_share_two_slots_until_the_response_body_finishes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let limiter = crate::politeness::OriginPoliteness::new();
        let timeout = Duration::from_secs(5);
        let clients = [
            TransportClient::new_ephemeral_direct(None, timeout).unwrap(),
            TransportClient::new_http1(None, timeout).unwrap(),
            TransportClient::new_ephemeral_http1(None, timeout).unwrap(),
        ];
        let mut tasks = tokio::task::JoinSet::new();
        for client in clients {
            let client = client.with_politeness(&limiter);
            let url = url.clone();
            tasks.spawn(async move { client.get(&url).await.unwrap().body });
        }
        let accept = || async {
            let (mut stream, _) = tokio::time::timeout(timeout, listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut buf = [0; 4096];
            assert_ne!(stream.read(&mut buf).await.unwrap(), 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\no")
                .await
                .unwrap();
            stream
        };
        let mut first = accept().await;
        let mut second = accept().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(80), listener.accept())
                .await
                .is_err()
        );
        first.write_all(b"k").await.unwrap();
        let mut third = accept().await;
        second.write_all(b"k").await.unwrap();
        third.write_all(b"k").await.unwrap();
        while let Some(result) = tasks.join_next().await {
            assert_eq!(result.unwrap(), b"ok");
        }
    }

    #[tokio::test]
    async fn redirects_charge_each_dispatch_and_preserve_hop_evidence() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for native in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let limiter = crate::politeness::OriginPoliteness::with_max_concurrent(1);
            limiter.record_crawl_delay(&origin, Duration::from_millis(150));
            let server = tokio::spawn(async move {
                let mut start = None;
                for response in [
                    "HTTP/1.1 302 Found\r\nLocation: /end\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                ] {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut buf = [0; 4096];
                    assert_ne!(stream.read(&mut buf).await.unwrap(), 0);
                    start.get_or_insert_with(std::time::Instant::now);
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
                start.unwrap().elapsed()
            });
            let timeout = Duration::from_secs(5);
            let client = if native {
                TransportClient::new_ephemeral_direct(None, timeout)
            } else {
                TransportClient::new_http1(None, timeout)
            }
            .unwrap()
            .with_politeness(&limiter);
            let response = client.get(&format!("{origin}/start")).await.unwrap();
            assert_eq!(response.body, b"ok");
            assert_eq!(
                response.cache_evidence.redirect_urls,
                [format!("{origin}/end")]
            );
            assert!(response.cache_evidence.has_no_store_any_hop());
            assert!(server.await.unwrap() >= Duration::from_millis(100));
        }
    }

    #[tokio::test]
    async fn redirects_keep_the_requested_fragment_unless_they_name_one() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0; 4096];
                let read = stream.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..read]);
                let (status, location) = match request.split(' ').nth(1).unwrap() {
                    "/twice" => ("302 Found", "Location: /once\r\n"),
                    "/once" => ("302 Found", "Location: /end\r\n"),
                    "/named" => ("302 Found", "Location: /end#own\r\n"),
                    "/end" => ("200 OK", ""),
                    other => panic!("unexpected request target {other}"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{location}Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let timeout = Duration::from_secs(5);
        let limiter = crate::politeness::OriginPoliteness::with_max_concurrent(1);
        for client in [
            TransportClient::new_http1(None, timeout).unwrap(),
            TransportClient::new_ephemeral_direct(None, timeout).unwrap(),
            TransportClient::new_ephemeral_direct(None, timeout)
                .unwrap()
                .with_politeness(&limiter),
        ] {
            for (request, landed) in [
                ("/twice#part", "/end#part"),
                ("/named#part", "/end#own"),
                ("/twice", "/end"),
            ] {
                let response = client.get(&format!("{origin}{request}")).await.unwrap();
                assert_eq!(response.final_url, format!("{origin}{landed}"), "{request}");
            }
        }
    }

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
        use crate::http_evidence::{classify_single_hop_refusal, PublicCaptureRefusal};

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
        let default_opts = RequestHeaderOptions::default();
        let p2d = execute_http1_hops(
            &raw_h1,
            None,
            Http1HopRequest {
                politeness: None,
                url: "http://127.0.0.1:65432/start",
                headers: auth_headers.clone(),
                timeout: Duration::from_secs(5),
                max_body_bytes: 64 * 1024,
                opts: &default_opts,
                disable_redirects: false,
            },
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
            Http1HopRequest {
                politeness: None,
                url: &format!("http://{direct_addr}/to-proxied"),
                headers: auth_headers,
                timeout: Duration::from_secs(5),
                max_body_bytes: 64 * 1024,
                opts: &default_opts,
                disable_redirects: false,
            },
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

    #[tokio::test]
    async fn http1_transport_used_cookies_tracks_sent_cookies_and_public_capture_veto() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
                        "/clean" => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nConnection: close\r\n\r\nclean",
                        "/set" => "HTTP/1.1 200 OK\r\nSet-Cookie: sid=abc; Path=/\r\nContent-Type: text/plain\r\nContent-Length: 3\r\nConnection: close\r\n\r\nset",
                        _ => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let client = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();

        // 1. Clean non-stateless fetch with an empty jar sends zero cookies.
        let r1 = client.get(&format!("http://{addr}/clean")).await.unwrap();
        assert!(!r1.cache_evidence.transport_used_cookies);
        assert!(!r1.cache_evidence.had_set_cookie_any_hop);

        // 2. Public capture still refuses a cookie-jar-bearing non-stateless request even when the jar is empty.
        let err = client
            .get_with_request_options(
                &format!("http://{addr}/clean"),
                Duration::from_secs(5),
                4096,
                &RequestHeaderOptions {
                    require_public_capture_headers: true,
                    stateless_anonymous: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::PublicCaptureDisallowed)
        );
        assert!(err.to_string().contains("transport_used_cookies"));

        // 3. First response that sets a cookie still sent zero cookies on the wire,
        //    while marking had_set_cookie_any_hop=true.
        let r2 = client.get(&format!("http://{addr}/set")).await.unwrap();
        assert!(!r2.cache_evidence.transport_used_cookies);
        assert!(r2.cache_evidence.had_set_cookie_any_hop);

        // 4. Subsequent non-stateless request replays the stored cookie and marks transport_used_cookies=true.
        let r3 = client.get(&format!("http://{addr}/clean")).await.unwrap();
        assert!(r3.cache_evidence.transport_used_cookies);

        server.abort();
    }

    #[tokio::test]
    async fn f11_cross_origin_redirects_transfer_permits_and_cap_target_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let active_target = Arc::new(AtomicUsize::new(0));
        let max_active_target = Arc::new(AtomicUsize::new(0));
        let target_hits = Arc::new(AtomicUsize::new(0));

        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let active_c = Arc::clone(&active_target);
        let max_c = Arc::clone(&max_active_target);
        let hits_c = Arc::clone(&target_hits);
        let target_server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = target_listener.accept().await {
                let active_c = Arc::clone(&active_c);
                let max_c = Arc::clone(&max_c);
                let hits_c = Arc::clone(&hits_c);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    if sock.read(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                    max_c.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    active_c.fetch_sub(1, Ordering::SeqCst);
                    let reply = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        // Three distinct redirect origins converging on `target_addr`.
        let mut redirect_servers = Vec::new();
        let mut start_urls = Vec::new();
        for _ in 0..3 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let loc = format!("http://{target_addr}/final");
            start_urls.push(format!("http://{addr}/start"));
            redirect_servers.push(tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let loc = loc.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        if sock.read(&mut buf).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let reply = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(reply.as_bytes()).await;
                    });
                }
            }));
        }

        let client = Arc::new(TransportClient::new_http1(None, Duration::from_secs(5)).unwrap());
        let mut handles = Vec::new();
        for url in start_urls {
            let c = Arc::clone(&client);
            handles.push(tokio::spawn(async move { c.get(&url).await.unwrap() }));
        }
        for h in handles {
            let resp = h.await.unwrap();
            assert_eq!(resp.status, 200);
            assert_eq!(resp.final_url, format!("http://{target_addr}/final"));
        }

        assert_eq!(target_hits.load(Ordering::SeqCst), 3);
        assert!(
            max_active_target.load(Ordering::SeqCst)
                <= crate::politeness::DEFAULT_MAX_CONCURRENT_PER_ORIGIN,
            "target origin exceeded cap of 2 concurrent dispatches: max={}",
            max_active_target.load(Ordering::SeqCst)
        );

        target_server.abort();
        for s in redirect_servers {
            s.abort();
        }
    }

    #[test]
    fn tls_certificate_is_never_retryable() {
        let err = anyhow::Error::new(
            TransportError::new(TransportErrorKind::TlsCertificate, "bad cert")
                .with_retryable(true),
        );
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::TlsCertificate)
        );
        assert_eq!(
            TransportErrorKind::TlsCertificate.as_str(),
            "tls_certificate"
        );
        assert!(!is_retryable_network_error(&err));
    }

    #[tokio::test]
    async fn http1_tls_certificate_failures_are_typed_and_fail_closed_without_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_tls(
            acceptor: tokio_rustls::TlsAcceptor,
        ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_c = Arc::clone(&attempts);
            let handle = tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    attempts_c.fetch_add(1, Ordering::SeqCst);
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let Ok(mut tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let mut buf = [0u8; 2048];
                        if tls.read(&mut buf).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let _ = tls
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            )
                            .await;
                    });
                }
            });
            (format!("https://{addr}/doc"), attempts, handle)
        }

        let valid_chain = tls_test_certs::make_chain(
            b"pleb-valid-root",
            Some(b"pleb-valid-inter"),
            &[127, 0, 0, 1],
            Some(b"localhost"),
            b"200101000000Z",
            b"491231235959Z",
        );
        let client_cfg = tls_test_certs::client_config_trusting(&valid_chain.root_cert);
        let client = http1::Http1Client::builder(client_cfg)
            .redirect_policy(http1::RedirectPolicy::None)
            .build()
            .unwrap();

        // Positive control: full valid chain (leaf + intermediate) succeeds.
        let (ok_url, ok_attempts, ok_srv) = serve_tls(tls_test_certs::acceptor(
            vec![
                valid_chain.leaf_cert.clone(),
                valid_chain.intermediate_cert.clone().unwrap(),
            ],
            valid_chain.leaf_key_pkcs8.clone(),
        ))
        .await;
        let ok_resp = client.get(&ok_url).send().await.unwrap();
        assert_eq!(ok_resp.status().as_u16(), 200);
        assert_eq!(ok_attempts.load(Ordering::SeqCst), 1);
        ok_srv.abort();

        // Negative control 1: missing intermediate (leaf only) fails closed as TlsCertificate.
        // Proves zero hidden OS AIA / secondary egress.
        let (missing_url, missing_attempts, missing_srv) = serve_tls(tls_test_certs::acceptor(
            vec![valid_chain.leaf_cert.clone()],
            valid_chain.leaf_key_pkcs8.clone(),
        ))
        .await;
        let err = map_http1_send_error(
            client
                .get(&missing_url)
                .send()
                .await
                .err()
                .expect("missing intermediate must fail"),
        );
        let te = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(te.kind, TransportErrorKind::TlsCertificate);
        assert!(!te.retryable);
        assert_eq!(missing_attempts.load(Ordering::SeqCst), 1);
        missing_srv.abort();

        // Negative control 2: tampered intermediate signature.
        let mut tampered_inter = valid_chain.intermediate_cert.clone().unwrap();
        let last = tampered_inter.len() - 1;
        tampered_inter[last] ^= 0x01;
        let (tamp_url, tamp_attempts, tamp_srv) = serve_tls(tls_test_certs::acceptor(
            vec![valid_chain.leaf_cert.clone(), tampered_inter],
            valid_chain.leaf_key_pkcs8.clone(),
        ))
        .await;
        let err = map_http1_send_error(
            client
                .get(&tamp_url)
                .send()
                .await
                .err()
                .expect("tampered intermediate must fail"),
        );
        let te = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(te.kind, TransportErrorKind::TlsCertificate);
        assert!(!te.retryable);
        assert_eq!(tamp_attempts.load(Ordering::SeqCst), 1);
        tamp_srv.abort();

        // Negative control 3: expired leaf signed by the trusted root.
        let expired = tls_test_certs::make_leaf_signed_by(
            &valid_chain.root_name,
            &valid_chain.root_kp,
            &[127, 0, 0, 1],
            None,
            b"200101000000Z",
            b"200102000000Z",
            0x10,
        );
        let (exp_url, exp_attempts, exp_srv) =
            serve_tls(tls_test_certs::acceptor(vec![expired.0], expired.1)).await;
        let err = map_http1_send_error(
            client
                .get(&exp_url)
                .send()
                .await
                .err()
                .expect("expired cert must fail"),
        );
        let te = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(te.kind, TransportErrorKind::TlsCertificate);
        assert!(!te.retryable);
        assert_eq!(exp_attempts.load(Ordering::SeqCst), 1);
        exp_srv.abort();

        // Negative control 4: wrong hostname/IP SAN signed by the trusted root.
        let wrong_san = tls_test_certs::make_leaf_signed_by(
            &valid_chain.root_name,
            &valid_chain.root_kp,
            &[192, 0, 2, 1],
            Some(b"wrong.example"),
            b"200101000000Z",
            b"491231235959Z",
            0x11,
        );
        let (wrong_url, wrong_attempts, wrong_srv) =
            serve_tls(tls_test_certs::acceptor(vec![wrong_san.0], wrong_san.1)).await;
        let err = map_http1_send_error(
            client
                .get(&wrong_url)
                .send()
                .await
                .err()
                .expect("wrong SAN cert must fail"),
        );
        let te = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(te.kind, TransportErrorKind::TlsCertificate);
        assert!(!te.retryable);
        assert_eq!(wrong_attempts.load(Ordering::SeqCst), 1);
        wrong_srv.abort();

        // Negative control 5: untrusted root CA.
        let untrusted = tls_test_certs::make_chain(
            b"pleb-untrusted-root",
            None,
            &[127, 0, 0, 1],
            None,
            b"200101000000Z",
            b"491231235959Z",
        );
        let (untrusted_url, untrusted_attempts, untrusted_srv) = serve_tls(
            tls_test_certs::acceptor(vec![untrusted.leaf_cert], untrusted.leaf_key_pkcs8),
        )
        .await;
        let err = map_http1_send_error(
            client
                .get(&untrusted_url)
                .send()
                .await
                .err()
                .expect("untrusted root cert must fail"),
        );
        let te = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(te.kind, TransportErrorKind::TlsCertificate);
        assert!(!te.retryable);
        assert_eq!(untrusted_attempts.load(Ordering::SeqCst), 1);
        untrusted_srv.abort();

        // Negative control 6: self-signed leaf via default TransportClient::new_http1.
        let (self_cert, self_key) = tls_test_certs::make_self_signed_leaf(&[127, 0, 0, 1]);
        let (self_url, self_attempts, self_srv) =
            serve_tls(tls_test_certs::acceptor(vec![self_cert], self_key)).await;
        let default_h1 = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();
        let err = default_h1.get(&self_url).await.unwrap_err();
        let te = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(te.kind, TransportErrorKind::TlsCertificate);
        assert!(!te.retryable);
        assert!(!is_retryable_network_error(&err));
        assert_eq!(self_attempts.load(Ordering::SeqCst), 1);
        self_srv.abort();

        // Inverse control: non-certificate TLS failure (plain TCP close mid-handshake) stays Network.
        let drop_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let drop_addr = drop_listener.local_addr().unwrap();
        let drop_srv = tokio::spawn(async move {
            if let Ok((sock, _)) = drop_listener.accept().await {
                drop(sock);
            }
        });
        let drop_err = map_http1_send_error(
            client
                .get(&format!("https://{drop_addr}/drop"))
                .send()
                .await
                .err()
                .expect("mid-handshake close must fail"),
        );
        assert_eq!(
            transport_error_kind(&drop_err),
            Some(TransportErrorKind::Network)
        );
        drop_srv.abort();
    }
}

#[cfg(test)]
pub(crate) mod tls_test_certs {
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::sync::Arc;

    pub(super) struct TestChain {
        pub(super) root_name: Vec<u8>,
        pub(super) root_kp: EcdsaKeyPair,
        pub(super) root_cert: Vec<u8>,
        pub(super) intermediate_cert: Option<Vec<u8>>,
        pub(super) leaf_cert: Vec<u8>,
        pub(super) leaf_key_pkcs8: Vec<u8>,
    }

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 4);
        out.push(tag);
        if body.len() < 128 {
            out.push(body.len() as u8);
        } else if body.len() < 256 {
            out.push(0x81);
            out.push(body.len() as u8);
        } else {
            out.push(0x82);
            out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    // ecdsa-with-SHA256 (OID 1.2.840.10045.4.3.2), no parameters per RFC 5758 §3.2.
    fn ecdsa_p256_sig_alg_id() -> Vec<u8> {
        der_tlv(
            0x30,
            &der_tlv(0x06, &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02]),
        )
    }

    // id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7).
    fn ecdsa_p256_spki_alg_id() -> Vec<u8> {
        der_tlv(
            0x30,
            &[
                der_tlv(0x06, &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]),
                der_tlv(0x06, &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]),
            ]
            .concat(),
        )
    }

    fn generate_p256(rng: &SystemRandom) -> (EcdsaKeyPair, Vec<u8>) {
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, rng).unwrap();
        let kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), rng).unwrap();
        (kp, pkcs8.as_ref().to_vec())
    }

    fn cn_name(cn: &[u8]) -> Vec<u8> {
        let attr = der_tlv(
            0x30,
            &[der_tlv(0x06, &[0x55, 0x04, 0x03]), der_tlv(0x0C, cn)].concat(),
        );
        der_tlv(0x30, &der_tlv(0x31, &attr))
    }

    fn spki(kp: &EcdsaKeyPair) -> Vec<u8> {
        let mut bits = vec![0x00];
        bits.extend_from_slice(kp.public_key().as_ref());
        der_tlv(
            0x30,
            &[ecdsa_p256_spki_alg_id(), der_tlv(0x03, &bits)].concat(),
        )
    }

    fn sign_cert(tbs: Vec<u8>, signer: &EcdsaKeyPair, rng: &SystemRandom) -> Vec<u8> {
        let sig = signer.sign(rng, &tbs).unwrap();
        let mut sig_bits = vec![0x00];
        sig_bits.extend_from_slice(sig.as_ref());
        der_tlv(
            0x30,
            &[tbs, ecdsa_p256_sig_alg_id(), der_tlv(0x03, &sig_bits)].concat(),
        )
    }

    fn validity_der(not_before: &[u8], not_after: &[u8]) -> Vec<u8> {
        der_tlv(
            0x30,
            &[der_tlv(0x17, not_before), der_tlv(0x17, not_after)].concat(),
        )
    }

    fn ca_basic_constraints() -> Vec<u8> {
        let bc_val = der_tlv(0x30, &der_tlv(0x01, &[0xFF]));
        der_tlv(
            0x30,
            &[
                der_tlv(0x06, &[0x55, 0x1D, 0x13]),
                der_tlv(0x01, &[0xFF]),
                der_tlv(0x04, &bc_val),
            ]
            .concat(),
        )
    }

    fn san_ext(ip: &[u8], dns: Option<&[u8]>) -> Vec<u8> {
        let mut entries = der_tlv(0x87, ip);
        if let Some(d) = dns {
            entries.extend_from_slice(&der_tlv(0x82, d));
        }
        let san_val = der_tlv(0x30, &entries);
        der_tlv(
            0x30,
            &[der_tlv(0x06, &[0x55, 0x1D, 0x11]), der_tlv(0x04, &san_val)].concat(),
        )
    }

    pub(super) fn make_leaf_signed_by(
        issuer_name: &[u8],
        issuer_kp: &EcdsaKeyPair,
        ip: &[u8],
        dns: Option<&[u8]>,
        not_before: &[u8],
        not_after: &[u8],
        serial: u8,
    ) -> (Vec<u8>, Vec<u8>) {
        let rng = SystemRandom::new();
        let (leaf_kp, leaf_pkcs8) = generate_p256(&rng);
        let tbs = der_tlv(
            0x30,
            &[
                der_tlv(0xA0, &der_tlv(0x02, &[0x02])),
                der_tlv(0x02, &[serial]),
                ecdsa_p256_sig_alg_id(),
                issuer_name.to_vec(),
                validity_der(not_before, not_after),
                cn_name(dns.unwrap_or(b"127.0.0.1")),
                spki(&leaf_kp),
                der_tlv(0xA3, &der_tlv(0x30, &san_ext(ip, dns))),
            ]
            .concat(),
        );
        (sign_cert(tbs, issuer_kp, &rng), leaf_pkcs8)
    }

    pub(crate) fn make_self_signed_leaf(ip: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let rng = SystemRandom::new();
        let (kp, pkcs8) = generate_p256(&rng);
        let name = cn_name(b"self-signed");
        let tbs = der_tlv(
            0x30,
            &[
                der_tlv(0xA0, &der_tlv(0x02, &[0x02])),
                der_tlv(0x02, &[0x01]),
                ecdsa_p256_sig_alg_id(),
                name.clone(),
                validity_der(b"200101000000Z", b"491231235959Z"),
                name,
                spki(&kp),
                der_tlv(0xA3, &der_tlv(0x30, &san_ext(ip, None))),
            ]
            .concat(),
        );
        (sign_cert(tbs, &kp, &rng), pkcs8)
    }

    pub(super) fn make_chain(
        root_cn: &[u8],
        intermediate_cn: Option<&[u8]>,
        ip: &[u8],
        dns: Option<&[u8]>,
        not_before: &[u8],
        not_after: &[u8],
    ) -> TestChain {
        let rng = SystemRandom::new();
        let (root_kp, _) = generate_p256(&rng);
        let root_name = cn_name(root_cn);
        let root_tbs = der_tlv(
            0x30,
            &[
                der_tlv(0xA0, &der_tlv(0x02, &[0x02])),
                der_tlv(0x02, &[0x01]),
                ecdsa_p256_sig_alg_id(),
                root_name.clone(),
                validity_der(b"200101000000Z", b"491231235959Z"),
                root_name.clone(),
                spki(&root_kp),
                der_tlv(0xA3, &der_tlv(0x30, &ca_basic_constraints())),
            ]
            .concat(),
        );
        let root_cert = sign_cert(root_tbs, &root_kp, &rng);

        let (intermediate_cert, leaf_cert, leaf_key_pkcs8) = if let Some(inter_cn) = intermediate_cn
        {
            let (inter_kp, _) = generate_p256(&rng);
            let inter_name = cn_name(inter_cn);
            let inter_tbs = der_tlv(
                0x30,
                &[
                    der_tlv(0xA0, &der_tlv(0x02, &[0x02])),
                    der_tlv(0x02, &[0x02]),
                    ecdsa_p256_sig_alg_id(),
                    root_name.clone(),
                    validity_der(b"200101000000Z", b"491231235959Z"),
                    inter_name.clone(),
                    spki(&inter_kp),
                    der_tlv(0xA3, &der_tlv(0x30, &ca_basic_constraints())),
                ]
                .concat(),
            );
            let inter_cert = sign_cert(inter_tbs, &root_kp, &rng);
            let (leaf, key) =
                make_leaf_signed_by(&inter_name, &inter_kp, ip, dns, not_before, not_after, 0x03);
            (Some(inter_cert), leaf, key)
        } else {
            let (leaf, key) =
                make_leaf_signed_by(&root_name, &root_kp, ip, dns, not_before, not_after, 0x02);
            (None, leaf, key)
        };

        TestChain {
            root_name,
            root_kp,
            root_cert,
            intermediate_cert,
            leaf_cert,
            leaf_key_pkcs8,
        }
    }

    pub(crate) fn acceptor(certs: Vec<Vec<u8>>, key_pkcs8: Vec<u8>) -> tokio_rustls::TlsAcceptor {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                certs.into_iter().map(CertificateDer::from).collect(),
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pkcs8)),
            )
            .unwrap();
        server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(server_cfg).into()
    }

    pub(super) fn client_config_trusting(root_der: &[u8]) -> Arc<rustls::ClientConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(root_der.to_vec())).unwrap();
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    }
}
