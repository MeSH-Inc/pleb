//! Owned async HTTP/1.1 client over `tokio` and `tokio-rustls`.
//!
//! Supports direct TCP/TLS connections, DNS-pinned `SocketAddr` dialing (for SSRF-safe
//! public-only fetches without per-hop client allocation), HTTP proxies (absolute-form
//! and `CONNECT` tunneling), SOCKS5/SOCKS5h proxies (RFC 1928 / RFC 1929), bounded
//! keep-alive connection pooling, and streaming chunked / `Content-Length` response reading.

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use crate::transport::proxy::{select_env_proxy, unbracket_host, ParsedProxyUrl, ProxyScheme};
use base64::Engine as _;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use url::Url;

pub(crate) const MAX_HEADER_BLOCK_BYTES: usize = 64 * 1024;
const MAX_HEADER_COUNT: usize = 256;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_CHUNK_LINE_BYTES: usize = 4 * 1024;
const MAX_TRAILER_BYTES: usize = 16 * 1024;
const MAX_PROXY_HEADER_BYTES: usize = 32 * 1024;
const READ_CHUNK_SIZE: usize = 16 * 1024;
const MAX_READY_FRAGMENTS: usize = 256;
const MAX_IDLE_PER_HOST: usize = 4;
const MAX_IDLE_TOTAL: usize = 32;
const IDLE_CONNECTION_TTL: Duration = Duration::from_secs(30);
/// How long a pooled TLS connection may take to digest bytes that arrived while it was idle.
const IDLE_TLS_DRAIN: Duration = Duration::from_millis(20);
/// Head start each address gets before the next one is dialed beside it (RFC 8305).
const CONNECT_STAGGER: Duration = Duration::from_millis(250);

pub mod header {
    use std::fmt;

    pub const ACCEPT_ENCODING: &str = "accept-encoding";
    pub const AUTHORIZATION: &str = "authorization";
    pub const CONTENT_ENCODING: &str = "content-encoding";
    pub const CONTENT_LENGTH: &str = "content-length";
    pub const CONTENT_TYPE: &str = "content-type";
    pub const COOKIE: &str = "cookie";
    pub const IF_MODIFIED_SINCE: &str = "if-modified-since";
    pub const IF_NONE_MATCH: &str = "if-none-match";
    pub const LINK: &str = "link";
    pub const LOCATION: &str = "location";
    pub const PROXY_AUTHORIZATION: &str = "proxy-authorization";
    pub const RETRY_AFTER: &str = "retry-after";
    pub const SET_COOKIE: &str = "set-cookie";

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct InvalidHeaderName;

    impl fmt::Display for InvalidHeaderName {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("invalid HTTP header name")
        }
    }

    impl std::error::Error for InvalidHeaderName {}

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct InvalidHeaderValue;

    impl fmt::Display for InvalidHeaderValue {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("invalid HTTP header value")
        }
    }

    impl std::error::Error for InvalidHeaderValue {}

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ToStrError;

    impl fmt::Display for ToStrError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("HTTP header value is not valid UTF-8")
        }
    }

    impl std::error::Error for ToStrError {}

    pub(crate) fn is_valid_header_name(bytes: &[u8]) -> bool {
        !bytes.is_empty()
            && bytes.iter().all(|&b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
    }

    pub(crate) fn is_valid_header_value(bytes: &[u8]) -> bool {
        bytes
            .iter()
            .all(|&b| b == b'\t' || (0x20..=0x7E).contains(&b) || b >= 0x80)
    }

    #[derive(Clone, PartialEq, Eq)]
    pub struct HeaderName(String);

    impl HeaderName {
        pub fn from_bytes(src: &[u8]) -> Result<Self, InvalidHeaderName> {
            if !is_valid_header_name(src) {
                return Err(InvalidHeaderName);
            }
            let s = std::str::from_utf8(src).map_err(|_| InvalidHeaderName)?;
            Ok(Self(s.to_owned()))
        }

        pub fn from_static(src: &'static str) -> Self {
            assert!(is_valid_header_name(src.as_bytes()), "invalid header name");
            Self(src.to_owned())
        }

        pub fn as_str(&self) -> &str {
            &self.0
        }
    }

    impl fmt::Debug for HeaderName {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Debug::fmt(&self.0, f)
        }
    }

    impl From<&'static str> for HeaderName {
        fn from(src: &'static str) -> Self {
            Self::from_static(src)
        }
    }

    #[derive(Clone, PartialEq, Eq)]
    pub struct HeaderValue {
        bytes: Vec<u8>,
        sensitive: bool,
    }

    impl HeaderValue {
        pub fn from_bytes(src: &[u8]) -> Result<Self, InvalidHeaderValue> {
            if !is_valid_header_value(src) {
                return Err(InvalidHeaderValue);
            }
            Ok(Self {
                bytes: src.to_vec(),
                sensitive: false,
            })
        }

        #[allow(clippy::should_implement_trait)]
        pub fn from_str(src: &str) -> Result<Self, InvalidHeaderValue> {
            Self::from_bytes(src.as_bytes())
        }

        pub fn from_static(src: &'static str) -> Self {
            Self::from_bytes(src.as_bytes()).expect("static header value must be valid")
        }

        pub fn set_sensitive(&mut self, sensitive: bool) {
            self.sensitive = sensitive;
        }

        pub fn as_bytes(&self) -> &[u8] {
            &self.bytes
        }

        pub fn to_str(&self) -> Result<&str, ToStrError> {
            std::str::from_utf8(&self.bytes).map_err(|_| ToStrError)
        }
    }

    impl fmt::Debug for HeaderValue {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            if self.sensitive {
                f.write_str("Sensitive([REDACTED])")
            } else {
                match std::str::from_utf8(&self.bytes) {
                    Ok(s) => fmt::Debug::fmt(s, f),
                    Err(_) => fmt::Debug::fmt(&self.bytes, f),
                }
            }
        }
    }

    #[derive(Clone, Default)]
    pub struct HeaderMap {
        entries: Vec<(HeaderName, HeaderValue)>,
    }

    impl HeaderMap {
        pub fn new() -> Self {
            Self {
                entries: Vec::new(),
            }
        }

        pub fn insert(&mut self, name: impl Into<HeaderName>, value: HeaderValue) {
            let name = name.into();
            self.entries
                .retain(|(existing, _)| !existing.as_str().eq_ignore_ascii_case(name.as_str()));
            self.entries.push((name, value));
        }

        pub fn append(&mut self, name: impl Into<HeaderName>, value: HeaderValue) {
            self.entries.push((name.into(), value));
        }

        pub(crate) fn append_raw(&mut self, name: String, bytes: Vec<u8>) {
            self.entries.push((
                HeaderName(name),
                HeaderValue {
                    bytes,
                    sensitive: false,
                },
            ));
        }

        pub fn remove(&mut self, name: &str) {
            self.entries
                .retain(|(existing, _)| !existing.as_str().eq_ignore_ascii_case(name));
        }

        pub fn contains_key(&self, name: &str) -> bool {
            self.entries
                .iter()
                .any(|(existing, _)| existing.as_str().eq_ignore_ascii_case(name))
        }

        pub fn get(&self, name: &str) -> Option<&HeaderValue> {
            self.entries
                .iter()
                .find(|(existing, _)| existing.as_str().eq_ignore_ascii_case(name))
                .map(|(_, val)| val)
        }

        pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a HeaderValue> {
            self.entries
                .iter()
                .filter(move |(existing, _)| existing.as_str().eq_ignore_ascii_case(name))
                .map(|(_, val)| val)
        }

        pub fn iter(&self) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
            self.entries.iter().map(|(k, v)| (k, v))
        }
    }

    impl<'a> IntoIterator for &'a HeaderMap {
        type Item = (&'a HeaderName, &'a HeaderValue);
        type IntoIter = std::iter::Map<
            std::slice::Iter<'a, (HeaderName, HeaderValue)>,
            fn(&'a (HeaderName, HeaderValue)) -> (&'a HeaderName, &'a HeaderValue),
        >;

        fn into_iter(self) -> Self::IntoIter {
            self.entries.iter().map(|(k, v)| (k, v))
        }
    }

    impl fmt::Debug for HeaderMap {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_map()
                .entries(self.entries.iter().map(|(k, v)| (k.as_str(), v)))
                .finish()
        }
    }
}

use header::{HeaderMap, HeaderName, HeaderValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Head,
}

impl Method {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Head => "HEAD",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusCode(u16);

impl StatusCode {
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    pub const fn is_success(self) -> bool {
        self.0 >= 200 && self.0 < 300
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SearchRedirectError {
    #[error("search redirect refused because the origin changed")]
    OriginChanged,
    #[error("search redirect refused to prevent a second provider request")]
    ReplayRefused,
    #[error("search redirect limit reached")]
    LimitReached,
}

#[derive(Debug)]
pub enum Http1Error {
    Builder(String),
    Timeout(String),
    Connect(String),
    TlsCertificate(String),
    Io(String),
    Protocol(String),
    Redirect(SearchRedirectError),
}

impl Http1Error {
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }

    pub fn is_connect(&self) -> bool {
        matches!(self, Self::Connect(_))
    }

    pub fn is_tls_certificate(&self) -> bool {
        matches!(self, Self::TlsCertificate(_))
    }

    pub fn is_builder(&self) -> bool {
        matches!(self, Self::Builder(_))
    }
}

impl fmt::Display for Http1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builder(msg)
            | Self::Timeout(msg)
            | Self::Connect(msg)
            | Self::TlsCertificate(msg)
            | Self::Io(msg)
            | Self::Protocol(msg) => f.write_str(msg),
            Self::Redirect(err) => write!(f, "error following redirect: {err}"),
        }
    }
}

impl std::error::Error for Http1Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Redirect(err) => Some(err),
            _ => None,
        }
    }
}

/// Build an HTTP/1.1 client for search API providers with origin-bound redirects
/// so API keys and authorization headers never leak cross-origin.
pub(crate) fn build_search_http_client(
    timeout: Duration,
    proxy: super::ProxyPolicy,
) -> Result<Http1Client, Http1Error> {
    let mut default_headers = header::HeaderMap::new();
    default_headers.insert(
        header::ACCEPT_ENCODING,
        header::HeaderValue::from_static("gzip, deflate, br"),
    );
    Http1Client::builder_lazy()
        .user_agent(concat!("pleb/", env!("CARGO_PKG_VERSION")))
        .default_headers(default_headers)
        .redirect_policy(RedirectPolicy::SameOrigin { max_hops: 5 })
        .timeout(timeout)
        .proxy_policy(proxy)
        .build()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectPolicy {
    None,
    SameOrigin { max_hops: usize },
}

#[derive(Clone)]
struct ProxyConfig {
    scheme: ProxyScheme,
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
    key: String,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "has_auth",
                &(self.username.is_some() || self.password.is_some()),
            )
            .field("key", &self.key)
            .finish()
    }
}

impl ProxyConfig {
    fn parse(raw: &str) -> Result<Self, Http1Error> {
        let parsed = ParsedProxyUrl::parse(raw).map_err(Http1Error::Builder)?;
        let key = parsed.endpoint_key();
        let username = parsed.raw_username.as_deref().map(percent_decode_str);
        let password = parsed.raw_password.as_deref().map(percent_decode_str);
        Ok(Self {
            scheme: parsed.scheme,
            host: parsed.host,
            port: parsed.port,
            username,
            password,
            key,
        })
    }

    fn basic_auth_header(&self) -> Option<String> {
        if self.username.is_none() && self.password.is_none() {
            return None;
        }
        let user = self.username.as_deref().unwrap_or("");
        let pass = self.password.as_deref().unwrap_or("");
        let creds = format!("{user}:{pass}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        Some(format!("Basic {encoded}"))
    }
}

fn percent_decode_str(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub enum MaybeTlsStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl MaybeTlsStream {
    /// Whether an idle pooled connection can carry another request. A server may close it at any
    /// time, and a POST that fails on it cannot be replayed, so this runs before any byte is sent.
    async fn is_reusable(&mut self) -> bool {
        let tcp = match self {
            Self::Plain(s) => &*s,
            Self::Tls(s) => s.get_ref().0,
        };
        match peek_now(tcp) {
            // A TLS close can be decrypted together with the previous response, which leaves
            // nothing on the socket.
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                std::future::poll_fn(|cx| {
                    let mut byte = [0u8; 1];
                    let read = Pin::new(&mut *self).poll_read(cx, &mut ReadBuf::new(&mut byte));
                    Poll::Ready(read.is_pending())
                })
                .await
            }
            Err(_) => false,
            Ok(0) => false,
            // Nothing was requested, so plaintext bytes are stray. TLS may have delivered a
            // session ticket, which the read consumes without returning data.
            Ok(_) => match self {
                Self::Plain(_) => false,
                Self::Tls(s) => tokio::time::timeout(IDLE_TLS_DRAIN, s.read(&mut [0u8; 1]))
                    .await
                    .is_err(),
            },
        }
    }
}

/// Peeks one byte straight from the socket: tokio's cached readiness can lag behind a close.
fn peek_now(tcp: &TcpStream) -> io::Result<usize> {
    let mut byte = 0u8;
    // SAFETY: the descriptor is open for the borrow and the buffer is one writable byte.
    let n = unsafe {
        libc::recv(
            tcp.as_raw_fd(),
            std::ptr::addr_of_mut!(byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PoolKey {
    https: bool,
    host: String,
    port: u16,
    proxy: Option<String>,
}

struct PooledConn {
    key: PoolKey,
    stream: MaybeTlsStream,
    idle_since: Instant,
}

#[derive(Default)]
struct ConnectionPool {
    conns: Mutex<VecDeque<PooledConn>>,
}

impl ConnectionPool {
    async fn checkout(&self, key: &PoolKey) -> Option<MaybeTlsStream> {
        loop {
            let mut stream = self.take(key)?;
            if stream.is_reusable().await {
                return Some(stream);
            }
        }
    }

    fn take(&self, key: &PoolKey) -> Option<MaybeTlsStream> {
        let now = Instant::now();
        let mut guard = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|c| now.saturating_duration_since(c.idle_since) < IDLE_CONNECTION_TTL);
        let pos = guard.iter().rposition(|c| &c.key == key)?;
        guard.remove(pos).map(|c| c.stream)
    }

    fn checkin(&self, key: PoolKey, stream: MaybeTlsStream) {
        let now = Instant::now();
        let mut guard = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|c| now.saturating_duration_since(c.idle_since) < IDLE_CONNECTION_TTL);
        let per_host = guard.iter().filter(|c| c.key == key).count();
        if per_host >= MAX_IDLE_PER_HOST {
            return;
        }
        while guard.len() >= MAX_IDLE_TOTAL {
            guard.pop_front();
        }
        guard.push_back(PooledConn {
            key,
            stream,
            idle_since: now,
        });
    }
}

#[derive(Clone, Debug)]
enum ResolvedProxyPolicy {
    Direct,
    Explicit(ProxyConfig),
    Env {
        http_proxy: Option<ProxyConfig>,
        https_proxy: Option<ProxyConfig>,
        no_proxy: Vec<crate::transport::NoProxyRule>,
    },
}

impl ResolvedProxyPolicy {
    fn is_dynamic(&self) -> bool {
        matches!(self, Self::Env { .. })
    }

    fn for_url(&self, url: &Url) -> Option<&ProxyConfig> {
        match self {
            Self::Direct => None,
            Self::Explicit(cfg) => Some(cfg),
            Self::Env {
                http_proxy,
                https_proxy,
                no_proxy,
            } => select_env_proxy(url, http_proxy.as_ref(), https_proxy.as_ref(), no_proxy),
        }
    }
}

#[derive(Clone)]
pub struct Http1Client {
    tls_config: Option<Arc<rustls::ClientConfig>>,
    user_agent: String,
    default_headers: HeaderMap,
    proxy_policy: Arc<ResolvedProxyPolicy>,
    redirect_policy: RedirectPolicy,
    default_timeout: Option<Duration>,
    pool: Arc<ConnectionPool>,
}

impl Http1Client {
    pub(crate) fn has_dynamic_proxy_routing(&self) -> bool {
        self.proxy_policy.is_dynamic()
    }

    pub(crate) fn is_proxied_for_url(&self, url: &Url) -> bool {
        self.proxy_policy.for_url(url).is_some()
    }

    #[cfg(test)]
    pub fn builder(tls_config: Arc<rustls::ClientConfig>) -> Http1ClientBuilder {
        Http1ClientBuilder {
            tls_config: Some(tls_config),
            user_agent: String::new(),
            default_headers: HeaderMap::new(),
            proxy_policy: crate::transport::ProxyPolicy::Direct,
            redirect_policy: RedirectPolicy::None,
            default_timeout: None,
        }
    }

    /// Creates a builder that initializes the shared native TLS root store lazily on the first
    /// HTTPS hop (off the async executor) so plain `http://` requests pay zero root-store cost.
    pub fn builder_lazy() -> Http1ClientBuilder {
        Http1ClientBuilder {
            tls_config: None,
            user_agent: String::new(),
            default_headers: HeaderMap::new(),
            proxy_policy: crate::transport::ProxyPolicy::Direct,
            redirect_policy: RedirectPolicy::None,
            default_timeout: None,
        }
    }

    pub fn get(&self, url: &str) -> Http1RequestBuilder {
        Http1RequestBuilder {
            client: self.clone(),
            method: Method::Get,
            url: Url::parse(url).map_err(|e| format!("invalid request URL: {e}")),
            headers: HeaderMap::new(),
            body: Vec::new(),
            timeout: self.default_timeout,
            pinned_addrs: None,
        }
    }

    pub(crate) fn get_url(&self, url: Url) -> Http1RequestBuilder {
        Http1RequestBuilder {
            client: self.clone(),
            method: Method::Get,
            url: Ok(url),
            headers: HeaderMap::new(),
            body: Vec::new(),
            timeout: self.default_timeout,
            pinned_addrs: None,
        }
    }

    pub fn post(&self, url: &str) -> Http1RequestBuilder {
        Http1RequestBuilder {
            client: self.clone(),
            method: Method::Post,
            url: Url::parse(url).map_err(|e| format!("invalid request URL: {e}")),
            headers: HeaderMap::new(),
            body: Vec::new(),
            timeout: self.default_timeout,
            pinned_addrs: None,
        }
    }
}

pub struct Http1ClientBuilder {
    tls_config: Option<Arc<rustls::ClientConfig>>,
    user_agent: String,
    default_headers: HeaderMap,
    proxy_policy: crate::transport::ProxyPolicy,
    redirect_policy: RedirectPolicy,
    default_timeout: Option<Duration>,
}

impl Http1ClientBuilder {
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    pub fn default_headers(mut self, headers: HeaderMap) -> Self {
        self.default_headers = headers;
        self
    }

    #[cfg(test)]
    pub fn proxy(mut self, proxy_url: impl Into<String>) -> Self {
        let raw = proxy_url.into();
        self.proxy_policy = crate::transport::ProxyPolicy::from_explicit_opt(Some(&raw));
        self
    }

    pub fn proxy_policy(mut self, policy: crate::transport::ProxyPolicy) -> Self {
        self.proxy_policy = policy;
        self
    }

    pub fn redirect_policy(mut self, policy: RedirectPolicy) -> Self {
        self.redirect_policy = policy;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = Some(timeout);
        self
    }

    pub fn build(self) -> Result<Http1Client, Http1Error> {
        if !self.user_agent.is_empty() && HeaderValue::from_str(&self.user_agent).is_err() {
            return Err(Http1Error::Builder(
                "user-agent contains invalid HTTP header octets".to_string(),
            ));
        }
        let proxy_policy = match self.proxy_policy {
            crate::transport::ProxyPolicy::Direct => ResolvedProxyPolicy::Direct,
            crate::transport::ProxyPolicy::Explicit(raw) => {
                ResolvedProxyPolicy::Explicit(ProxyConfig::parse(&raw)?)
            }
            crate::transport::ProxyPolicy::Env {
                http_proxy,
                https_proxy,
                no_proxy,
            } => ResolvedProxyPolicy::Env {
                http_proxy: http_proxy.as_deref().map(ProxyConfig::parse).transpose()?,
                https_proxy: https_proxy.as_deref().map(ProxyConfig::parse).transpose()?,
                no_proxy,
            },
        };
        Ok(Http1Client {
            tls_config: self.tls_config,
            user_agent: self.user_agent,
            default_headers: self.default_headers,
            proxy_policy: Arc::new(proxy_policy),
            redirect_policy: self.redirect_policy,
            default_timeout: self.default_timeout,
            pool: Arc::new(ConnectionPool::default()),
        })
    }
}

pub struct Http1RequestBuilder {
    client: Http1Client,
    method: Method,
    url: Result<Url, String>,
    headers: HeaderMap,
    body: Vec<u8>,
    timeout: Option<Duration>,
    pinned_addrs: Option<Vec<SocketAddr>>,
}

impl Http1RequestBuilder {
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    pub fn header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_ref().as_bytes()),
            HeaderValue::from_str(value.as_ref()),
        ) {
            self.headers.insert(n, v);
        }
        self
    }

    pub fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    pub fn pinned_addrs(mut self, addrs: Vec<SocketAddr>) -> Self {
        self.pinned_addrs = Some(addrs);
        self
    }

    pub async fn send(self) -> Result<Http1Response, Http1Error> {
        self.send_with_policy(None).await
    }

    /// Provider GETs can cost credits. Mark the first possible transmission and
    /// refuse any request that would follow it, including a same-origin redirect.
    async fn send_with_policy(
        self,
        single_dispatch: Option<&AtomicBool>,
    ) -> Result<Http1Response, Http1Error> {
        let deadline = self
            .timeout
            .map(|d| tokio::time::Instant::now() + d)
            .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(30));

        let mut method = self.method;
        let mut current_url = self.url.map_err(Http1Error::Builder)?;
        let origin_key = http_origin_owned(&current_url);
        let mut headers = self.headers;
        let mut body = self.body;

        let max_hops = match self.client.redirect_policy {
            RedirectPolicy::None => 0,
            RedirectPolicy::SameOrigin { max_hops } => max_hops,
        };

        for hop in 0..=max_hops {
            let mut resp = Box::pin(send_single_hop(
                &self.client,
                method,
                &current_url,
                &headers,
                &body,
                deadline,
                HopOptions {
                    pinned_addrs: self.pinned_addrs.as_deref(),
                    single_dispatch,
                },
            ))
            .await?;

            if self.client.redirect_policy == RedirectPolicy::None {
                return Ok(resp);
            }

            let status = resp.status().as_u16();
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Ok(resp);
            }
            let Some(location) = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
            else {
                return Ok(resp);
            };

            let target = current_url
                .join(&location)
                .map_err(|e| Http1Error::Protocol(format!("invalid redirect Location: {e}")))?;

            if http_origin_owned(&target) != origin_key {
                return Err(Http1Error::Redirect(SearchRedirectError::OriginChanged));
            }
            if single_dispatch.is_some() {
                return Err(Http1Error::Redirect(SearchRedirectError::ReplayRefused));
            }
            if hop >= max_hops {
                return Err(Http1Error::Redirect(SearchRedirectError::LimitReached));
            }

            // Drain/close the redirect response body cleanly before following.
            resp.drain_small_body().await;

            if matches!(status, 301..=303) && method == Method::Post {
                method = Method::Get;
                body.clear();
                headers.remove(header::CONTENT_TYPE);
                headers.remove(header::CONTENT_LENGTH);
            }
            current_url = target;
        }

        Err(Http1Error::Redirect(SearchRedirectError::LimitReached))
    }
}

fn http_origin_owned(url: &Url) -> (String, Option<String>, Option<u16>) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().map(|h| h.to_ascii_lowercase()),
        url.port_or_known_default(),
    )
}

pub(crate) const SEARCH_ERROR_BODY_LIMIT: usize = 8 * 1024;

pub(crate) struct SearchExchangeResponse {
    pub(crate) status_code: u16,
    pub(crate) content_type: Option<String>,
    pub(crate) response_headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum SearchDispatchError {
    /// Failure before the first possible provider write. No local charge.
    Unsent(String),
    /// Headers may have reached the provider. Transport failure alone cannot release a hold.
    Exchange(SearchExchangeError),
}

#[derive(Debug)]
pub(crate) enum SearchExchangeError {
    Timeout(String),
    Redirect(SearchRedirectError),
    TooLarge {
        status_code: u16,
        limit_bytes: usize,
    },
    Transport(String),
}

/// A single, non-replayable provider exchange. The caller owns the marker
/// across cancellation, including the wait for the daemon's reply.
pub(crate) struct SearchRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout: Duration,
    pub max_body_bytes: usize,
    pub transmitted: &'a AtomicBool,
}

pub(crate) async fn search_dispatch(
    client: &Http1Client,
    request: SearchRequest<'_>,
) -> Result<SearchExchangeResponse, SearchDispatchError> {
    let SearchRequest {
        method,
        url,
        headers,
        body,
        timeout,
        max_body_bytes,
        transmitted,
    } = request;
    let mut req_builder = match method {
        "POST" => client.post(url),
        "GET" => client.get(url),
        _ => return Err(SearchDispatchError::Unsent("invalid search method".into())),
    };
    req_builder = req_builder.timeout(timeout);
    for (name, value) in headers {
        req_builder = req_builder.header(name, value);
    }
    if !body.is_empty() {
        req_builder = req_builder.body(body);
    }

    let resp = req_builder
        .send_with_policy(Some(transmitted))
        .await
        .map_err(|err| {
            if !transmitted.load(Ordering::Relaxed) {
                return SearchDispatchError::Unsent(err.to_string());
            }
            SearchDispatchError::Exchange(match err {
                Http1Error::Redirect(redir) => SearchExchangeError::Redirect(redir),
                Http1Error::Timeout(msg) => SearchExchangeError::Timeout(msg),
                other => SearchExchangeError::Transport(other.to_string()),
            })
        })?;
    read_search_response(resp, max_body_bytes)
        .await
        .map_err(SearchDispatchError::Exchange)
}

/// The rate-limit fields form one observation. Silently dropping an
/// ambiguous reset could turn a bounded allowance into an undated one.
fn search_response_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(4);
    let mut append_unique = |name: &'static str| {
        let mut values = headers.get_all(name);
        let Some(value) = values.next() else {
            return true;
        };
        let Ok(value) = value.to_str() else {
            return false;
        };
        if values.next().is_some() {
            return false;
        }
        out.push((name.to_string(), value.to_string()));
        true
    };
    append_unique(header::RETRY_AFTER);
    if ![
        "x-ratelimit-limit",
        "x-ratelimit-remaining",
        "x-ratelimit-reset",
    ]
    .into_iter()
    .all(append_unique)
    {
        out.retain(|(name, _)| name == header::RETRY_AFTER);
    }
    out
}

async fn read_search_response(
    mut resp: Http1Response,
    max_body_bytes: usize,
) -> Result<SearchExchangeResponse, SearchExchangeError> {
    let status_code = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let response_headers = search_response_headers(resp.headers());

    let resp_body = if resp.status().is_success() {
        let is_encoded = super::encoding::parse_content_encodings(resp.headers())
            .ok()
            .flatten()
            .is_some();
        if !is_encoded
            && resp
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                .is_some_and(|len| len > max_body_bytes as u64)
        {
            return Err(SearchExchangeError::TooLarge {
                status_code,
                limit_bytes: max_body_bytes,
            });
        }
        super::encoding::read_http1_body_bounded(&mut resp, max_body_bytes)
            .await
            .map_err(|err| match err {
                super::encoding::BodyReadError::TooLarge { .. } => SearchExchangeError::TooLarge {
                    status_code,
                    limit_bytes: max_body_bytes,
                },
                super::encoding::BodyReadError::Transport(Http1Error::Timeout(msg)) => {
                    SearchExchangeError::Timeout(msg)
                }
                super::encoding::BodyReadError::Transport(err) => {
                    SearchExchangeError::Transport(err.to_string())
                }
                super::encoding::BodyReadError::Decode(msg)
                | super::encoding::BodyReadError::UnsupportedEncoding(msg) => {
                    SearchExchangeError::Transport(msg)
                }
            })?
    } else if status_code == 400 {
        super::encoding::read_http1_body_bounded(&mut resp, SEARCH_ERROR_BODY_LIMIT)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    Ok(SearchExchangeResponse {
        status_code,
        content_type,
        response_headers,
        body: resp_body,
    })
}

struct HopOptions<'a> {
    pinned_addrs: Option<&'a [SocketAddr]>,
    single_dispatch: Option<&'a AtomicBool>,
}

async fn send_single_hop(
    client: &Http1Client,
    method: Method,
    url: &Url,
    request_headers: &HeaderMap,
    body: &[u8],
    deadline: tokio::time::Instant,
    options: HopOptions<'_>,
) -> Result<Http1Response, Http1Error> {
    let HopOptions {
        pinned_addrs,
        single_dispatch,
    } = options;
    let is_https = match url.scheme() {
        "http" => false,
        "https" => true,
        other => {
            return Err(Http1Error::Builder(format!(
                "unsupported URL scheme '{other}'"
            )));
        }
    };
    let raw_host = url
        .host_str()
        .ok_or_else(|| Http1Error::Builder("request URL is missing host".to_string()))?;
    let host = unbracket_host(raw_host);
    let port = url
        .port_or_known_default()
        .ok_or_else(|| Http1Error::Builder("request URL is missing port".to_string()))?;

    let hop_proxy = if pinned_addrs.is_some() {
        None
    } else {
        client.proxy_policy.for_url(url)
    };
    if is_https && matches!(hop_proxy.map(|p| p.scheme), Some(ProxyScheme::Https)) {
        return Err(Http1Error::Connect(
            "TLS-in-TLS CONNECT tunneling through an https:// proxy is unsupported".to_string(),
        ));
    }
    let use_http_absolute_form = !is_https
        && matches!(
            hop_proxy.map(|p| p.scheme),
            Some(ProxyScheme::Http | ProxyScheme::Https)
        );
    let allow_keep_alive = pinned_addrs.is_none();

    let wire_request = serialize_request(
        client,
        Http1RequestSpec {
            method,
            url,
            raw_host,
            port,
            is_https,
            absolute_form: use_http_absolute_form,
            keep_alive: allow_keep_alive,
            hop_proxy,
            request_headers,
            body,
        },
    );

    let pool_key = PoolKey {
        https: is_https,
        host: host.to_ascii_lowercase(),
        port,
        proxy: hop_proxy.map(|p| p.key.clone()),
    };

    // Try a pooled keep-alive connection first (retrying once on stale-connection EOF for GET).
    if allow_keep_alive {
        if let Some(mut stream) = client.pool.checkout(&pool_key).await {
            if let Some(started) = single_dispatch {
                started.store(true, Ordering::Relaxed);
            }
            match exchange_on_stream(&mut stream, &wire_request, method, deadline).await {
                Ok(parsed) => {
                    return Ok(build_response(
                        url.clone(),
                        parsed,
                        stream,
                        deadline,
                        allow_keep_alive,
                        Some((Arc::clone(&client.pool), pool_key)),
                    ));
                }
                Err(ExchangeErr::StaleRetryable)
                    if method == Method::Get && single_dispatch.is_none() =>
                {
                    // Pooled socket was closed by server while idle; fall through to fresh dial.
                }
                Err(ExchangeErr::StaleRetryable) => {
                    return Err(Http1Error::Io(
                        "connection closed while sending request".to_string(),
                    ));
                }
                Err(ExchangeErr::Fatal(err)) => {
                    return Err(err);
                }
            }
        }
    }

    let mut stream = dial_target(
        client,
        hop_proxy,
        is_https,
        host,
        port,
        pinned_addrs,
        deadline,
    )
    .await?;

    if let Some(started) = single_dispatch {
        started.store(true, Ordering::Relaxed);
    }
    let parsed = match exchange_on_stream(&mut stream, &wire_request, method, deadline).await {
        Ok(parsed) => parsed,
        Err(ExchangeErr::Fatal(err)) => return Err(err),
        Err(ExchangeErr::StaleRetryable) => {
            return Err(Http1Error::Io(
                "connection closed before HTTP response status line".to_string(),
            ));
        }
    };

    Ok(build_response(
        url.clone(),
        parsed,
        stream,
        deadline,
        allow_keep_alive,
        allow_keep_alive.then(|| (Arc::clone(&client.pool), pool_key)),
    ))
}

struct Http1RequestSpec<'a> {
    method: Method,
    url: &'a Url,
    raw_host: &'a str,
    port: u16,
    is_https: bool,
    absolute_form: bool,
    keep_alive: bool,
    hop_proxy: Option<&'a ProxyConfig>,
    request_headers: &'a HeaderMap,
    body: &'a [u8],
}

fn serialize_request(client: &Http1Client, spec: Http1RequestSpec<'_>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(512 + spec.body.len());
    buf.extend_from_slice(spec.method.as_str().as_bytes());
    buf.push(b' ');

    if spec.absolute_form {
        // Strip fragment for HTTP proxy absolute-form target.
        let mut target_url = spec.url.clone();
        target_url.set_fragment(None);
        let _ = target_url.set_username("");
        let _ = target_url.set_password(None);
        buf.extend_from_slice(target_url.as_str().as_bytes());
    } else {
        buf.extend_from_slice(spec.url.path().as_bytes());
        if let Some(q) = spec.url.query() {
            buf.push(b'?');
            buf.extend_from_slice(q.as_bytes());
        }
    }
    buf.extend_from_slice(b" HTTP/1.1\r\n");

    let default_port = if spec.is_https { 443 } else { 80 };
    if !spec.request_headers.contains_key("host") {
        buf.extend_from_slice(b"Host: ");
        buf.extend_from_slice(spec.raw_host.as_bytes());
        if spec.port != default_port {
            buf.push(b':');
            buf.extend_from_slice(spec.port.to_string().as_bytes());
        }
        buf.extend_from_slice(b"\r\n");
    }

    if !client.user_agent.is_empty()
        && !spec.request_headers.contains_key("user-agent")
        && !client.default_headers.contains_key("user-agent")
    {
        buf.extend_from_slice(b"User-Agent: ");
        buf.extend_from_slice(client.user_agent.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }

    for (name, value) in &client.default_headers {
        if name
            .as_str()
            .eq_ignore_ascii_case(header::PROXY_AUTHORIZATION)
        {
            continue;
        }
        if !spec.request_headers.contains_key(name.as_str()) {
            buf.extend_from_slice(name.as_str().as_bytes());
            buf.extend_from_slice(b": ");
            buf.extend_from_slice(value.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
    }

    for (name, value) in spec.request_headers {
        if name
            .as_str()
            .eq_ignore_ascii_case(header::PROXY_AUTHORIZATION)
        {
            continue;
        }
        buf.extend_from_slice(name.as_str().as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }

    if spec.absolute_form {
        if let Some(auth) = spec.hop_proxy.and_then(ProxyConfig::basic_auth_header) {
            buf.extend_from_slice(b"Proxy-Authorization: ");
            buf.extend_from_slice(auth.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
    }

    if (!spec.body.is_empty() || spec.method == Method::Post)
        && !spec.request_headers.contains_key(header::CONTENT_LENGTH)
    {
        buf.extend_from_slice(b"Content-Length: ");
        buf.extend_from_slice(spec.body.len().to_string().as_bytes());
        buf.extend_from_slice(b"\r\n");
    }

    if !spec.request_headers.contains_key("connection") {
        if spec.keep_alive {
            buf.extend_from_slice(b"Connection: keep-alive\r\n");
        } else {
            buf.extend_from_slice(b"Connection: close\r\n");
        }
    }

    buf.extend_from_slice(b"\r\n");
    buf.extend_from_slice(spec.body);
    buf
}

fn remaining_timeout(deadline: tokio::time::Instant) -> Result<Duration, Http1Error> {
    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    if rem.is_zero() {
        Err(Http1Error::Timeout("request timed out".to_string()))
    } else {
        Ok(rem)
    }
}

async fn dial_tcp_addrs(
    addrs: &[SocketAddr],
    deadline: tokio::time::Instant,
) -> Result<TcpStream, Http1Error> {
    let stream = race_connects(addrs, deadline, TcpStream::connect).await?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Dials `addrs` in order and returns the first connection, dropping the others. The next address
/// starts after [`CONNECT_STAGGER`], or at once when an attempt fails, so an address that swallows
/// packets cannot use up the deadline.
async fn race_connects<T, F, Fut>(
    addrs: &[SocketAddr],
    deadline: tokio::time::Instant,
    connect: F,
) -> Result<T, Http1Error>
where
    T: Send + 'static,
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = io::Result<T>> + Send + 'static,
{
    remaining_timeout(deadline)?;
    let mut waiting = addrs.iter().copied().peekable();
    let mut attempts = tokio::task::JoinSet::new();
    let mut next_start = tokio::time::Instant::now();
    let mut last_err: Option<io::Error> = None;
    loop {
        if attempts.is_empty() || tokio::time::Instant::now() >= next_start {
            if let Some(addr) = waiting.next() {
                attempts.spawn(connect(addr));
                next_start = tokio::time::Instant::now() + CONNECT_STAGGER;
            }
        }
        tokio::select! {
            biased;
            finished = attempts.join_next() => match finished {
                Some(Ok(Ok(stream))) => return Ok(stream),
                Some(Ok(Err(err))) => {
                    last_err = Some(err);
                    next_start = tokio::time::Instant::now();
                }
                Some(Err(err)) => {
                    last_err = Some(io::Error::other(err));
                    next_start = tokio::time::Instant::now();
                }
                None => break,
            },
            () = tokio::time::sleep_until(deadline) => {
                return Err(Http1Error::Timeout("TCP connect timed out".to_string()));
            }
            () = tokio::time::sleep_until(next_start), if waiting.peek().is_some() => {}
        }
    }
    Err(Http1Error::Connect(format!(
        "TCP connect failed: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no resolved socket addresses".to_string())
    )))
}

async fn dial_tcp_host(
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
) -> Result<TcpStream, Http1Error> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return dial_tcp_addrs(&[SocketAddr::new(ip, port)], deadline).await;
    }
    let rem = remaining_timeout(deadline)?;
    let addrs: Vec<SocketAddr> = tokio::time::timeout(rem, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| Http1Error::Timeout("DNS lookup timed out".to_string()))?
        .map_err(|e| Http1Error::Connect(format!("DNS lookup failed: {e}")))?
        .collect();
    dial_tcp_addrs(&addrs, deadline).await
}

fn is_rustls_cert_error(io_err: &std::io::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = io_err
        .get_ref()
        .map(|e| e as &(dyn std::error::Error + 'static));
    while let Some(err) = current {
        if let Some(tls_err) = err.downcast_ref::<rustls::Error>() {
            return matches!(
                tls_err,
                rustls::Error::InvalidCertificate(_) | rustls::Error::InvalidCertRevocationList(_)
            );
        }
        current = err.source();
    }
    false
}

async fn wrap_tls(
    tcp: TcpStream,
    host: &str,
    client: &Http1Client,
    deadline: tokio::time::Instant,
) -> Result<TlsStream<TcpStream>, Http1Error> {
    let tls_config = match client.tls_config.as_ref() {
        Some(cfg) => Arc::clone(cfg),
        None => match crate::transport::cached_http1_tls_config() {
            Some(cfg) => cfg,
            None => tokio::task::spawn_blocking(crate::transport::shared_http1_tls_config)
                .await
                .map_err(|e| Http1Error::Builder(format!("TLS init task failed: {e}")))?
                .map_err(|e| Http1Error::Builder(e.to_string()))?,
        },
    };
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| Http1Error::Connect(format!("invalid TLS server name '{host}'")))?;
    let connector = TlsConnector::from(tls_config);
    let rem = remaining_timeout(deadline)?;
    tokio::time::timeout(rem, connector.connect(server_name, tcp))
        .await
        .map_err(|_| Http1Error::Timeout("TLS handshake timed out".to_string()))?
        .map_err(|e| {
            if is_rustls_cert_error(&e) {
                Http1Error::TlsCertificate(format!("TLS handshake failed: {e}"))
            } else {
                Http1Error::Connect(format!("TLS handshake failed: {e}"))
            }
        })
}

async fn dial_target(
    client: &Http1Client,
    hop_proxy: Option<&ProxyConfig>,
    target_https: bool,
    target_host: &str,
    target_port: u16,
    pinned_addrs: Option<&[SocketAddr]>,
    deadline: tokio::time::Instant,
) -> Result<MaybeTlsStream, Http1Error> {
    let (tcp, tls_host) = if let Some(addrs) = pinned_addrs {
        (
            dial_tcp_addrs(addrs, deadline).await?,
            target_https.then_some(target_host),
        )
    } else if let Some(proxy) = hop_proxy {
        match proxy.scheme {
            ProxyScheme::Http => {
                let mut tcp = dial_tcp_host(&proxy.host, proxy.port, deadline).await?;
                if target_https {
                    http_proxy_connect(&mut tcp, proxy, target_host, target_port, deadline).await?;
                }
                (tcp, target_https.then_some(target_host))
            }
            ProxyScheme::Https => {
                debug_assert!(
                    !target_https,
                    "send_single_hop rejects HTTPS targets through https:// proxies"
                );
                let tcp = dial_tcp_host(&proxy.host, proxy.port, deadline).await?;
                (tcp, Some(proxy.host.as_str()))
            }
            ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
                let mut tcp = dial_tcp_host(&proxy.host, proxy.port, deadline).await?;
                socks5_handshake(&mut tcp, proxy, target_host, target_port, deadline).await?;
                (tcp, target_https.then_some(target_host))
            }
        }
    } else {
        (
            dial_tcp_host(target_host, target_port, deadline).await?,
            target_https.then_some(target_host),
        )
    };

    match tls_host {
        Some(host) => Ok(MaybeTlsStream::Tls(Box::new(
            wrap_tls(tcp, host, client, deadline).await?,
        ))),
        None => Ok(MaybeTlsStream::Plain(tcp)),
    }
}

async fn http_proxy_connect<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
    deadline: tokio::time::Instant,
) -> Result<(), Http1Error> {
    let authority = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy.basic_auth_header() {
        req.push_str("Proxy-Authorization: ");
        req.push_str(&auth);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    let rem = remaining_timeout(deadline)?;
    tokio::time::timeout(rem, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| Http1Error::Timeout("proxy CONNECT write timed out".to_string()))?
        .map_err(|e| Http1Error::Connect(format!("proxy CONNECT write failed: {e}")))?;

    let mut buf = Vec::with_capacity(512);
    let mut scanned = 0usize;
    loop {
        if let Some(header_end) =
            bounded_delimiter(&buf, b"\r\n\r\n", &mut scanned, MAX_PROXY_HEADER_BYTES).map_err(
                |_| {
                    Http1Error::Connect("HTTP proxy CONNECT response headers exceeded limit".into())
                },
            )?
        {
            let status_line = std::str::from_utf8(&buf[..header_end])
                .ok()
                .and_then(|s| s.lines().next())
                .ok_or_else(|| {
                    Http1Error::Connect("malformed HTTP proxy CONNECT response".to_string())
                })?;
            let code = parse_status_code(status_line).ok_or_else(|| {
                Http1Error::Connect("invalid HTTP proxy CONNECT status line".to_string())
            })?;
            if !(200..300).contains(&code) {
                return Err(Http1Error::Connect(format!(
                    "HTTP proxy CONNECT rejected with status {code}"
                )));
            }
            if buf.len() > header_end + 4 {
                return Err(Http1Error::Connect(
                    "HTTP proxy sent unexpected trailing bytes after CONNECT response".to_string(),
                ));
            }
            return Ok(());
        }
        let allowance = MAX_PROXY_HEADER_BYTES + 4 - buf.len();
        buf.reserve(1024.min(allowance));
        let rem = remaining_timeout(deadline)?;
        let n = tokio::time::timeout(
            rem,
            (&mut *stream).take(allowance as u64).read_buf(&mut buf),
        )
        .await
        .map_err(|_| Http1Error::Timeout("proxy CONNECT response timed out".to_string()))?
        .map_err(|e| Http1Error::Connect(format!("proxy CONNECT read failed: {e}")))?;
        if n == 0 {
            return Err(Http1Error::Connect(
                "HTTP proxy closed connection during CONNECT handshake".to_string(),
            ));
        }
    }
}

async fn socks5_handshake(
    stream: &mut TcpStream,
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
    deadline: tokio::time::Instant,
) -> Result<(), Http1Error> {
    let has_auth = proxy.username.is_some() || proxy.password.is_some();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };

    write_all_deadline(stream, greeting, deadline, "SOCKS5 greeting")
        .await
        .map_err(as_connect_err)?;

    let mut method_resp = [0u8; 2];
    read_exact_deadline(stream, &mut method_resp, deadline, "SOCKS5 method reply")
        .await
        .map_err(as_connect_err)?;

    if method_resp[0] != 0x05 {
        return Err(Http1Error::Connect(
            "SOCKS5 proxy returned invalid protocol version".to_string(),
        ));
    }

    match method_resp[1] {
        0x00 => {}
        0x02 if has_auth => {
            let user = proxy.username.as_deref().unwrap_or("").as_bytes();
            let pass = proxy.password.as_deref().unwrap_or("").as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(Http1Error::Builder(
                    "SOCKS5 username or password exceeds 255 bytes".to_string(),
                ));
            }
            let mut auth_req = Vec::with_capacity(3 + user.len() + pass.len());
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user);
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass);
            write_all_deadline(stream, &auth_req, deadline, "SOCKS5 auth")
                .await
                .map_err(as_connect_err)?;

            let mut auth_resp = [0u8; 2];
            read_exact_deadline(stream, &mut auth_resp, deadline, "SOCKS5 auth reply")
                .await
                .map_err(as_connect_err)?;
            if auth_resp[0] != 0x01 || auth_resp[1] != 0x00 {
                return Err(Http1Error::Connect(
                    "SOCKS5 proxy authentication failed".to_string(),
                ));
            }
        }
        0xFF => {
            return Err(Http1Error::Connect(
                "SOCKS5 proxy rejected authentication methods".to_string(),
            ));
        }
        other => {
            return Err(Http1Error::Connect(format!(
                "SOCKS5 proxy selected unsupported auth method 0x{other:02x}"
            )));
        }
    }

    let mut connect_req = Vec::with_capacity(7 + target_host.len());
    connect_req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = target_host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                connect_req.push(0x01);
                connect_req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                connect_req.push(0x04);
                connect_req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let host_bytes = target_host.as_bytes();
        if host_bytes.len() > 255 {
            return Err(Http1Error::Builder(
                "target hostname exceeds SOCKS5 255-byte limit".to_string(),
            ));
        }
        connect_req.push(0x03);
        connect_req.push(host_bytes.len() as u8);
        connect_req.extend_from_slice(host_bytes);
    }
    connect_req.extend_from_slice(&target_port.to_be_bytes());

    write_all_deadline(stream, &connect_req, deadline, "SOCKS5 connect request")
        .await
        .map_err(as_connect_err)?;

    let mut hdr = [0u8; 4];
    read_exact_deadline(stream, &mut hdr, deadline, "SOCKS5 connect reply")
        .await
        .map_err(as_connect_err)?;
    if hdr[0] != 0x05 {
        return Err(Http1Error::Connect(
            "SOCKS5 proxy returned invalid reply version".to_string(),
        ));
    }
    if hdr[1] != 0x00 {
        return Err(Http1Error::Connect(format!(
            "SOCKS5 proxy connect failed with reply code 0x{:02x}",
            hdr[1]
        )));
    }
    let addr_len = match hdr[3] {
        0x01 => 4usize,
        0x04 => 16usize,
        0x03 => {
            let mut len_b = [0u8; 1];
            read_exact_deadline(stream, &mut len_b, deadline, "SOCKS5 bind domain len")
                .await
                .map_err(as_connect_err)?;
            usize::from(len_b[0])
        }
        other => {
            return Err(Http1Error::Connect(format!(
                "SOCKS5 proxy returned unknown address type 0x{other:02x}"
            )));
        }
    };
    let mut discard = vec![0u8; addr_len + 2];
    read_exact_deadline(stream, &mut discard, deadline, "SOCKS5 bind addr")
        .await
        .map_err(as_connect_err)?;
    Ok(())
}

fn as_connect_err(err: Http1Error) -> Http1Error {
    match err {
        Http1Error::Timeout(m) => Http1Error::Timeout(m),
        other => Http1Error::Connect(other.to_string()),
    }
}

async fn write_all_deadline<S: AsyncWrite + Unpin>(
    stream: &mut S,
    buf: &[u8],
    deadline: tokio::time::Instant,
    label: &str,
) -> Result<(), Http1Error> {
    let rem = remaining_timeout(deadline)?;
    tokio::time::timeout(rem, stream.write_all(buf))
        .await
        .map_err(|_| Http1Error::Timeout(format!("{label} timed out")))?
        .map_err(|e| Http1Error::Io(format!("{label} failed: {e}")))
}

async fn read_exact_deadline<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut [u8],
    deadline: tokio::time::Instant,
    label: &str,
) -> Result<(), Http1Error> {
    let rem = remaining_timeout(deadline)?;
    tokio::time::timeout(rem, stream.read_exact(buf))
        .await
        .map_err(|_| Http1Error::Timeout(format!("{label} timed out")))?
        .map_err(|e| Http1Error::Io(format!("{label} failed: {e}")))?;
    Ok(())
}

enum ExchangeErr {
    StaleRetryable,
    Fatal(Http1Error),
}

struct ParsedHead {
    status: u16,
    http11: bool,
    headers: HeaderMap,
    framing: BodyFraming,
    keep_alive: bool,
    leftover: Vec<u8>,
}

enum BodyFraming {
    Empty,
    ContentLength(u64),
    Chunked,
    UntilEof,
}

async fn exchange_on_stream(
    stream: &mut MaybeTlsStream,
    wire_request: &[u8],
    method: Method,
    deadline: tokio::time::Instant,
) -> Result<ParsedHead, ExchangeErr> {
    let rem = remaining_timeout(deadline).map_err(ExchangeErr::Fatal)?;
    match tokio::time::timeout(rem, stream.write_all(wire_request)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return Err(ExchangeErr::StaleRetryable),
        Err(_) => {
            return Err(ExchangeErr::Fatal(Http1Error::Timeout(
                "HTTP request write timed out".to_string(),
            )));
        }
    }
    let rem = remaining_timeout(deadline).map_err(ExchangeErr::Fatal)?;
    match tokio::time::timeout(rem, stream.flush()).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return Err(ExchangeErr::StaleRetryable),
        Err(_) => {
            return Err(ExchangeErr::Fatal(Http1Error::Timeout(
                "HTTP request flush timed out".to_string(),
            )));
        }
    }

    let mut raw = Vec::with_capacity(2048);
    let mut interim_count = 0usize;

    loop {
        let mut scanned = 0usize;
        let header_end = loop {
            if let Some(pos) =
                bounded_delimiter(&raw, b"\r\n\r\n", &mut scanned, MAX_HEADER_BLOCK_BYTES).map_err(
                    |_| {
                        ExchangeErr::Fatal(Http1Error::Protocol(
                            "HTTP response headers exceeded 64 KiB limit".into(),
                        ))
                    },
                )?
            {
                break pos;
            }
            let allowance = MAX_HEADER_BLOCK_BYTES + 4 - raw.len();
            raw.reserve(4096.min(allowance));
            let rem = remaining_timeout(deadline).map_err(ExchangeErr::Fatal)?;
            match tokio::time::timeout(
                rem,
                (&mut *stream).take(allowance as u64).read_buf(&mut raw),
            )
            .await
            {
                Ok(Ok(0)) => {
                    if raw.is_empty() && interim_count == 0 {
                        return Err(ExchangeErr::StaleRetryable);
                    }
                    return Err(ExchangeErr::Fatal(Http1Error::Io(
                        "unexpected EOF while reading HTTP response headers".to_string(),
                    )));
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    if raw.is_empty() && interim_count == 0 {
                        return Err(ExchangeErr::StaleRetryable);
                    }
                    return Err(ExchangeErr::Fatal(Http1Error::Io(format!(
                        "error reading HTTP response headers: {e}"
                    ))));
                }
                Err(_) => {
                    return Err(ExchangeErr::Fatal(Http1Error::Timeout(
                        "timed out reading HTTP response headers".to_string(),
                    )));
                }
            }
        };

        let head_bytes = &raw[..header_end];
        let leftover = raw[header_end + 4..].to_vec();
        let (status, http11, headers) =
            parse_response_head(head_bytes).map_err(ExchangeErr::Fatal)?;

        if (100..200).contains(&status) && status != 101 {
            interim_count += 1;
            if interim_count > MAX_INTERIM_RESPONSES {
                return Err(ExchangeErr::Fatal(Http1Error::Protocol(
                    "too many 1xx interim HTTP responses".to_string(),
                )));
            }
            raw = leftover;
            continue;
        }

        let (framing, framing_allows_keepalive) =
            determine_framing(method, status, &headers).map_err(ExchangeErr::Fatal)?;
        let conn_keep_alive = connection_allows_keepalive(http11, &headers);

        return Ok(ParsedHead {
            status,
            http11,
            headers,
            framing,
            keep_alive: framing_allows_keepalive && conn_keep_alive,
            leftover,
        });
    }
}

/// Scans `buf` for `delim`, resuming from `scanned_up_to` with `delim.len() - 1` overlap
/// so repeated calls while streaming data stay linear-time.
pub(crate) fn find_delim_incremental(
    buf: &[u8],
    delim: &[u8],
    scanned_up_to: &mut usize,
) -> Option<usize> {
    if delim.is_empty() || buf.len() < delim.len() {
        return None;
    }
    let start = (*scanned_up_to).min(buf.len());
    if let Some(rel) = buf[start..].windows(delim.len()).position(|w| w == delim) {
        let pos = start + rel;
        *scanned_up_to = pos;
        return Some(pos);
    }
    *scanned_up_to = buf.len().saturating_sub(delim.len() - 1);
    None
}

/// Limits apply to the bytes before the terminator. A partial delimiter may
/// straddle the limit, and the next frame may already be in the same read.
fn bounded_delimiter(
    buf: &[u8],
    delimiter: &[u8],
    scanned: &mut usize,
    limit: usize,
) -> Result<Option<usize>, ()> {
    let frame = &buf[..buf.len().min(limit + delimiter.len())];
    match find_delim_incremental(frame, delimiter, scanned) {
        Some(end) => Ok(Some(end)),
        None if frame.len() == limit + delimiter.len() => Err(()),
        None => Ok(None),
    }
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

fn parse_status_code(status_line: &str) -> Option<u16> {
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next()?;
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return None;
    }
    let code_str = parts.next()?;
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    code_str.parse::<u16>().ok()
}

fn parse_response_head(head_bytes: &[u8]) -> Result<(u16, bool, HeaderMap), Http1Error> {
    let first_crlf = find_crlf(head_bytes).unwrap_or(head_bytes.len());
    let status_line = std::str::from_utf8(&head_bytes[..first_crlf])
        .map_err(|_| Http1Error::Protocol("non-UTF-8 HTTP status line".to_string()))?;
    if status_line.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err(Http1Error::Protocol(
            "bare CR or LF in HTTP status line".to_string(),
        ));
    }
    let status = parse_status_code(status_line)
        .ok_or_else(|| Http1Error::Protocol("malformed HTTP status line".to_string()))?;
    let http11 = status_line.starts_with("HTTP/1.1 ");

    let mut headers = HeaderMap::new();
    let mut pos = first_crlf;
    let mut count = 0usize;
    while pos < head_bytes.len() {
        // Advance past \r\n
        pos += 2;
        if pos >= head_bytes.len() {
            break;
        }
        let line_end = find_crlf(&head_bytes[pos..])
            .map(|rel| pos + rel)
            .unwrap_or(head_bytes.len());
        let line = &head_bytes[pos..line_end];
        pos = line_end;
        if line.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_HEADER_COUNT {
            return Err(Http1Error::Protocol(
                "HTTP response exceeded maximum header count".to_string(),
            ));
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            return Err(Http1Error::Protocol(
                "malformed HTTP response header line".to_string(),
            ));
        };
        let name_bytes = &line[..colon];
        if !header::is_valid_header_name(name_bytes) {
            return Err(Http1Error::Protocol(
                "invalid HTTP response header name".to_string(),
            ));
        }
        let name = std::str::from_utf8(name_bytes)
            .expect("valid header name is ASCII")
            .to_ascii_lowercase();
        let raw_val = &line[colon + 1..];
        if raw_val.iter().any(|&b| b == b'\r' || b == b'\n') {
            return Err(Http1Error::Protocol(
                "bare CR or LF in HTTP response header value".to_string(),
            ));
        }
        let val_bytes = trim_http_ows(raw_val);
        headers.append_raw(name, val_bytes.to_vec());
    }

    Ok((status, http11, headers))
}

fn trim_http_ows(mut bytes: &[u8]) -> &[u8] {
    while let Some(&b) = bytes.first() {
        if b == b' ' || b == b'\t' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = bytes.last() {
        if b == b' ' || b == b'\t' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn determine_framing(
    method: Method,
    status: u16,
    headers: &HeaderMap,
) -> Result<(BodyFraming, bool), Http1Error> {
    if method == Method::Head || (100..200).contains(&status) || matches!(status, 204 | 304) {
        return Ok((BodyFraming::Empty, true));
    }

    let mut has_te = false;
    let mut last_te_chunked = false;
    for val in headers.get_all("transfer-encoding") {
        has_te = true;
        if let Ok(s) = val.to_str() {
            for token in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                last_te_chunked = token.eq_ignore_ascii_case("chunked");
            }
        }
    }

    let has_cl = headers.contains_key(header::CONTENT_LENGTH);
    if has_te {
        if last_te_chunked {
            // If both Transfer-Encoding and Content-Length appear, disable keep-alive per RFC 9112 §6.3.
            return Ok((BodyFraming::Chunked, !has_cl));
        }
        return Ok((BodyFraming::UntilEof, false));
    }

    if has_cl {
        let mut parsed_len: Option<u64> = None;
        for val in headers.get_all(header::CONTENT_LENGTH) {
            let s = val
                .to_str()
                .map_err(|_| Http1Error::Protocol("non-UTF-8 Content-Length header".to_string()))?;
            for part in s.split(',').map(str::trim) {
                if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Http1Error::Protocol(
                        "invalid Content-Length header".to_string(),
                    ));
                }
                let n = part.parse::<u64>().map_err(|_| {
                    Http1Error::Protocol("overflow in Content-Length header".to_string())
                })?;
                if let Some(prev) = parsed_len {
                    if prev != n {
                        return Err(Http1Error::Protocol(
                            "conflicting Content-Length headers".to_string(),
                        ));
                    }
                } else {
                    parsed_len = Some(n);
                }
            }
        }
        if let Some(len) = parsed_len {
            return Ok((BodyFraming::ContentLength(len), true));
        }
    }

    Ok((BodyFraming::UntilEof, false))
}

fn connection_allows_keepalive(http11: bool, headers: &HeaderMap) -> bool {
    let mut saw_close = false;
    let mut saw_keep_alive = false;
    for val in headers.get_all("connection") {
        if let Ok(s) = val.to_str() {
            for token in s.split(',').map(str::trim) {
                if token.eq_ignore_ascii_case("close") {
                    saw_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    saw_keep_alive = true;
                }
            }
        }
    }
    if saw_close {
        false
    } else if http11 {
        true
    } else {
        saw_keep_alive
    }
}

fn build_response(
    url: Url,
    parsed: ParsedHead,
    stream: MaybeTlsStream,
    deadline: tokio::time::Instant,
    allow_keep_alive: bool,
    pool_return: Option<(Arc<ConnectionPool>, PoolKey)>,
) -> Http1Response {
    let can_reuse = allow_keep_alive && parsed.keep_alive && parsed.http11;
    let reader = match parsed.framing {
        BodyFraming::Empty => {
            if can_reuse && parsed.leftover.is_empty() {
                if let Some((pool, key)) = pool_return {
                    pool.checkin(key, stream);
                }
            }
            BodyReaderState::Done
        }
        BodyFraming::ContentLength(0) => {
            if can_reuse && parsed.leftover.is_empty() {
                if let Some((pool, key)) = pool_return {
                    pool.checkin(key, stream);
                }
            }
            BodyReaderState::Done
        }
        BodyFraming::ContentLength(len) => BodyReaderState::ContentLength {
            stream: Some(stream),
            buf: parsed.leftover,
            pos: 0,
            remaining: len,
            pool_return: can_reuse.then_some(pool_return).flatten(),
        },
        BodyFraming::Chunked => BodyReaderState::Chunked {
            stream: Some(stream),
            buf: parsed.leftover,
            pos: 0,
            stage: ChunkStage::Size { scanned: 0 },
            pool_return: can_reuse.then_some(pool_return).flatten(),
        },
        BodyFraming::UntilEof => BodyReaderState::UntilEof {
            stream: Some(stream),
            buf: parsed.leftover,
            pos: 0,
        },
    };

    Http1Response {
        url,
        status: StatusCode(parsed.status),
        headers: parsed.headers,
        deadline,
        reader,
    }
}

enum ChunkStage {
    Size { scanned: usize },
    Data(u64),
    DataCrlf,
    Trailers { seen_bytes: usize, scanned: usize },
}

enum BodyReaderState {
    Done,
    ContentLength {
        stream: Option<MaybeTlsStream>,
        buf: Vec<u8>,
        pos: usize,
        remaining: u64,
        pool_return: Option<(Arc<ConnectionPool>, PoolKey)>,
    },
    Chunked {
        stream: Option<MaybeTlsStream>,
        buf: Vec<u8>,
        pos: usize,
        stage: ChunkStage,
        pool_return: Option<(Arc<ConnectionPool>, PoolKey)>,
    },
    UntilEof {
        stream: Option<MaybeTlsStream>,
        buf: Vec<u8>,
        pos: usize,
    },
}

pub struct Http1Response {
    url: Url,
    status: StatusCode,
    headers: HeaderMap,
    deadline: tokio::time::Instant,
    reader: BodyReaderState,
}

impl Http1Response {
    pub(super) fn body_deadline(&self) -> tokio::time::Instant {
        self.deadline
    }

    /// A final Content-Length read can finish decoding in the same worker.
    /// Chunked responses must still consume the terminating chunk and trailers.
    pub(super) fn body_complete(&self) -> bool {
        matches!(self.reader, BodyReaderState::Done)
    }

    /// A sender controls chunk boundaries. Bound the framing work in each
    /// decoder handoff as well as the read buffer and remaining wire budget.
    /// All framing and delimiter checks stay in the normal body reader.
    pub(super) async fn append_ready_fragments(
        &mut self,
        out: &mut Vec<u8>,
        wire_left: usize,
    ) -> Result<(), Http1Error> {
        let cap = READ_CHUNK_SIZE.min(wire_left);
        for _ in 1..MAX_READY_FRAGMENTS {
            if out.len() >= cap
                || !matches!(&self.reader, BodyReaderState::Chunked { buf, pos, .. } if *pos < buf.len())
            {
                break;
            }
            // Poll once. A pending read leaves framing state in self.reader
            // and must never delay decoding the bytes already received.
            let status = tokio::select! {
                biased;
                next = self.append_chunk_into(out, cap) => next?,
                _ = std::future::ready(()) => break,
            };
            // TooLarge here just means the next fragment needs a fresh block.
            if !matches!(status, AppendChunkStatus::Appended) {
                break;
            }
        }
        Ok(())
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    #[cfg(test)]
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Http1Error> {
        let mut out = Vec::new();
        if self.read_chunk_into(&mut out).await? {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// Reads the next body chunk into `out` (clearing `out` first), returning
    /// `Ok(true)` if bytes were written or `Ok(false)` at EOF.
    pub(crate) async fn read_chunk_into(&mut self, out: &mut Vec<u8>) -> Result<bool, Http1Error> {
        out.clear();
        match self.append_chunk_into(out, usize::MAX).await? {
            AppendChunkStatus::Appended => Ok(true),
            AppendChunkStatus::Eof => Ok(false),
            AppendChunkStatus::TooLarge => unreachable!("usize::MAX cannot be exceeded"),
        }
    }

    /// Appends the next body chunk directly into `out`'s spare capacity without
    /// exceeding `limit` total bytes in `out` or pre-allocating untrusted `Content-Length`.
    pub(crate) async fn append_chunk_into(
        &mut self,
        out: &mut Vec<u8>,
        limit: usize,
    ) -> Result<AppendChunkStatus, Http1Error> {
        let remaining_cap = limit.saturating_sub(out.len());
        let deadline = self.deadline;
        match &mut self.reader {
            BodyReaderState::Done => Ok(AppendChunkStatus::Eof),
            BodyReaderState::ContentLength {
                stream,
                buf,
                pos,
                remaining,
                pool_return,
            } => {
                debug_assert!(*remaining > 0);
                if *pos < buf.len() {
                    let avail = buf.len() - *pos;
                    let take = (avail as u64).min(*remaining) as usize;
                    if take > remaining_cap {
                        return Ok(AppendChunkStatus::TooLarge);
                    }
                    out.extend_from_slice(&buf[*pos..*pos + take]);
                    *pos += take;
                    *remaining -= take as u64;
                    if *remaining == 0 {
                        if *pos == buf.len() {
                            if let (Some(s), Some((pool, key))) =
                                (stream.take(), pool_return.take())
                            {
                                pool.checkin(key, s);
                            }
                        }
                        self.reader = BodyReaderState::Done;
                    }
                    return Ok(AppendChunkStatus::Appended);
                }

                if remaining_cap == 0 {
                    let has_more = probe_stream_has_more(stream, deadline).await?;
                    if !has_more {
                        return Err(Http1Error::Io(
                            "unexpected EOF before Content-Length completed".into(),
                        ));
                    }
                    return Ok(AppendChunkStatus::TooLarge);
                }

                let to_read = (*remaining)
                    .min(READ_CHUNK_SIZE as u64)
                    .min(remaining_cap as u64) as usize;
                let n = read_into_spare_append(stream, out, to_read, deadline).await?;
                if n == 0 {
                    return Err(Http1Error::Io(
                        "unexpected EOF before Content-Length completed".into(),
                    ));
                }
                *remaining -= n as u64;
                if *remaining == 0 {
                    if let (Some(s), Some((pool, key))) = (stream.take(), pool_return.take()) {
                        pool.checkin(key, s);
                    }
                    self.reader = BodyReaderState::Done;
                }
                Ok(AppendChunkStatus::Appended)
            }
            BodyReaderState::UntilEof { stream, buf, pos } => {
                if *pos < buf.len() {
                    let avail = buf.len() - *pos;
                    if avail > remaining_cap {
                        return Ok(AppendChunkStatus::TooLarge);
                    }
                    out.extend_from_slice(&buf[*pos..]);
                    *pos = buf.len();
                    return Ok(AppendChunkStatus::Appended);
                }
                if remaining_cap == 0 {
                    let has_more = probe_stream_has_more(stream, deadline).await?;
                    if !has_more {
                        self.reader = BodyReaderState::Done;
                        return Ok(AppendChunkStatus::Eof);
                    }
                    return Ok(AppendChunkStatus::TooLarge);
                }
                let to_read = READ_CHUNK_SIZE.min(remaining_cap);
                let n = read_into_spare_append(stream, out, to_read, deadline).await?;
                if n == 0 {
                    self.reader = BodyReaderState::Done;
                    return Ok(AppendChunkStatus::Eof);
                }
                Ok(AppendChunkStatus::Appended)
            }
            BodyReaderState::Chunked {
                stream,
                buf,
                pos,
                stage,
                pool_return,
            } => loop {
                compact_if_needed(buf, pos);
                match stage {
                    ChunkStage::Size { scanned } => {
                        if let Some(rel) =
                            bounded_delimiter(&buf[*pos..], b"\r\n", scanned, MAX_CHUNK_LINE_BYTES)
                                .map_err(|_| {
                                    Http1Error::Protocol(
                                        "chunked transfer-encoding size line exceeded limit".into(),
                                    )
                                })?
                        {
                            let line_bytes = &buf[*pos..*pos + rel];
                            *pos += rel + 2;
                            let size = parse_chunk_size(line_bytes)?;
                            if size == 0 {
                                *stage = ChunkStage::Trailers {
                                    seen_bytes: 0,
                                    scanned: 0,
                                };
                            } else {
                                *stage = ChunkStage::Data(size);
                            }
                            continue;
                        }
                        let allowance = MAX_CHUNK_LINE_BYTES + 2 - (buf.len() - *pos);
                        fill_buf(stream, buf, deadline, allowance).await?;
                    }
                    ChunkStage::Data(rem_chunk) => {
                        debug_assert!(*rem_chunk > 0);
                        if *pos < buf.len() {
                            let avail = buf.len() - *pos;
                            let take = (avail as u64).min(*rem_chunk) as usize;
                            if take > remaining_cap {
                                return Ok(AppendChunkStatus::TooLarge);
                            }
                            out.extend_from_slice(&buf[*pos..*pos + take]);
                            *pos += take;
                            *rem_chunk -= take as u64;
                            if *rem_chunk == 0 {
                                *stage = ChunkStage::DataCrlf;
                            }
                            return Ok(AppendChunkStatus::Appended);
                        }
                        fill_buf(stream, buf, deadline, READ_CHUNK_SIZE).await?;
                    }
                    ChunkStage::DataCrlf => {
                        if buf.len() - *pos >= 2 {
                            if &buf[*pos..*pos + 2] != b"\r\n" {
                                return Err(Http1Error::Protocol(
                                    "missing CRLF after chunk payload".into(),
                                ));
                            }
                            *pos += 2;
                            *stage = ChunkStage::Size { scanned: 0 };
                            continue;
                        }
                        fill_buf(stream, buf, deadline, READ_CHUNK_SIZE).await?;
                    }
                    ChunkStage::Trailers {
                        seen_bytes,
                        scanned,
                    } => {
                        if let Some(rel) = find_delim_incremental(&buf[*pos..], b"\r\n", scanned) {
                            *seen_bytes = seen_bytes.saturating_add(rel + 2);
                            if *seen_bytes > MAX_TRAILER_BYTES {
                                return Err(Http1Error::Protocol(
                                    "chunked trailers exceeded limit".into(),
                                ));
                            }
                            *pos += rel + 2;
                            *scanned = 0;
                            if rel == 0 {
                                if *pos == buf.len() {
                                    if let (Some(s), Some((pool, key))) =
                                        (stream.take(), pool_return.take())
                                    {
                                        pool.checkin(key, s);
                                    }
                                }
                                self.reader = BodyReaderState::Done;
                                return Ok(AppendChunkStatus::Eof);
                            }
                            continue;
                        }
                        if *seen_bytes + (buf.len() - *pos) > MAX_TRAILER_BYTES {
                            return Err(Http1Error::Protocol(
                                "chunked trailers exceeded limit".into(),
                            ));
                        }
                        fill_buf(stream, buf, deadline, READ_CHUNK_SIZE).await?;
                    }
                }
            },
        }
    }

    async fn drain_small_body(&mut self) {
        let mut drained = 0usize;
        let mut scratch = Vec::with_capacity(READ_CHUNK_SIZE);
        while drained < 16 * 1024 {
            match self.read_chunk_into(&mut scratch).await {
                Ok(true) => drained = drained.saturating_add(scratch.len()),
                _ => break,
            }
        }
    }
}

fn compact_if_needed(buf: &mut Vec<u8>, pos: &mut usize) {
    if *pos == 0 {
        return;
    }
    if *pos >= buf.len() {
        buf.clear();
        *pos = 0;
    } else if *pos >= 4096 {
        let drained = *pos;
        buf.drain(..drained);
        *pos = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppendChunkStatus {
    Appended,
    Eof,
    TooLarge,
}

async fn read_into_spare_append(
    stream: &mut Option<MaybeTlsStream>,
    out: &mut Vec<u8>,
    to_read: usize,
    deadline: tokio::time::Instant,
) -> Result<usize, Http1Error> {
    debug_assert!(to_read > 0);
    let s = stream
        .as_mut()
        .ok_or_else(|| Http1Error::Io("HTTP body stream already closed".into()))?;
    out.reserve(to_read);
    let base_len = out.len();
    let rem = remaining_timeout(deadline)?;
    let mut read_buf = ReadBuf::uninit(&mut out.spare_capacity_mut()[..to_read]);
    let n = tokio::time::timeout(rem, async {
        std::future::poll_fn(|cx| Pin::new(&mut *s).poll_read(cx, &mut read_buf)).await?;
        Ok::<usize, io::Error>(read_buf.filled().len())
    })
    .await
    .map_err(|_| Http1Error::Timeout("HTTP body read timed out".into()))?
    .map_err(|e| Http1Error::Io(format!("HTTP body read failed: {e}")))?;
    if n > 0 {
        // SAFETY:
        // - `out.reserve(to_read)` guarantees `spare_capacity_mut().len() >= to_read`,
        //   so `base_len + to_read <= out.capacity()`.
        // - `read_buf` wraps `&mut out.spare_capacity_mut()[..to_read]`, so `n <= to_read`.
        // - `poll_read` returned `Ok(())`, guaranteeing the first `n` bytes of spare
        //   capacity immediately following `base_len` were initialized.
        // - On timeout, I/O error, or cancellation before this line, `out.len()` stays `base_len`.
        unsafe {
            out.set_len(base_len + n);
        }
    }
    Ok(n)
}

async fn probe_stream_has_more(
    stream: &mut Option<MaybeTlsStream>,
    deadline: tokio::time::Instant,
) -> Result<bool, Http1Error> {
    let s = stream
        .as_mut()
        .ok_or_else(|| Http1Error::Io("HTTP body stream already closed".into()))?;
    let rem = remaining_timeout(deadline)?;
    let mut probe = [0u8; 1];
    let n = tokio::time::timeout(rem, s.read(&mut probe))
        .await
        .map_err(|_| Http1Error::Timeout("HTTP body read timed out".into()))?
        .map_err(|e| Http1Error::Io(format!("HTTP body read failed: {e}")))?;
    Ok(n > 0)
}

async fn fill_buf(
    stream: &mut Option<MaybeTlsStream>,
    buf: &mut Vec<u8>,
    deadline: tokio::time::Instant,
    allowance: usize,
) -> Result<(), Http1Error> {
    let s = stream
        .as_mut()
        .ok_or_else(|| Http1Error::Io("HTTP chunked stream closed".into()))?;
    buf.reserve(allowance);
    let rem = remaining_timeout(deadline)?;
    let n = tokio::time::timeout(rem, s.take(allowance as u64).read_buf(buf))
        .await
        .map_err(|_| Http1Error::Timeout("HTTP chunked body read timed out".into()))?
        .map_err(|e| Http1Error::Io(format!("HTTP chunked body read failed: {e}")))?;
    if n == 0 {
        return Err(Http1Error::Io(
            "unexpected EOF inside chunked HTTP response".into(),
        ));
    }
    Ok(())
}

fn parse_chunk_size(line: &[u8]) -> Result<u64, Http1Error> {
    let s = std::str::from_utf8(line)
        .map_err(|_| Http1Error::Protocol("non-UTF-8 chunk size line".into()))?;
    let hex = s.split(';').next().unwrap_or("").trim();
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Http1Error::Protocol("invalid HTTP chunk size".into()));
    }
    u64::from_str_radix(hex, 16)
        .map_err(|_| Http1Error::Protocol("overflow in HTTP chunk size".into()))
}

/// Fuzz/regression helper exercising HTTP/1.1 head parsing, RFC 9112 framing selection
/// invariants, bare CR/LF rejection, `Content-Encoding` parsing/decompression, and chunk sizing.
#[doc(hidden)]
pub fn fuzz_parse_http1_head_and_framing(data: &[u8]) {
    let mut scanned = 0usize;
    let (head_bytes, body_bytes) = match find_delim_incremental(data, b"\r\n\r\n", &mut scanned) {
        Some(end) => (&data[..end], &data[end + 4..]),
        None => (data, &[][..]),
    };

    if let Ok((status, http11, headers)) = parse_response_head(head_bytes) {
        // Semantic oracle 1: accepted response header values must never retain bare CR or LF.
        for (_, val) in headers.iter() {
            assert!(
                !val.as_bytes().iter().any(|&b| b == b'\r' || b == b'\n'),
                "accepted HTTP/1.1 header value retained bare CR/LF"
            );
        }

        // Semantic oracle 2: HEAD responses always select BodyFraming::Empty.
        let head_framing = determine_framing(Method::Head, status, &headers)
            .expect("HEAD framing must always succeed");
        assert!(matches!(head_framing, (BodyFraming::Empty, true)));

        // Semantic oracle 3: GET framing invariants (1xx/204/304 empty, TE precedence over CL,
        // CL conflict rejection, keep-alive disabled when TE+CL coexist).
        let has_te = headers.contains_key("transfer-encoding");
        let has_cl = headers.contains_key(header::CONTENT_LENGTH);
        let is_bodyless = (100..200).contains(&status) || matches!(status, 204 | 304);
        let get_framing = determine_framing(Method::Get, status, &headers);
        let _ = connection_allows_keepalive(http11, &headers);

        if is_bodyless {
            assert!(matches!(get_framing, Ok((BodyFraming::Empty, true))));
        } else if has_te {
            let (framing, keep_alive) =
                get_framing.expect("Transfer-Encoding framing must not fail");
            assert!(
                !matches!(framing, BodyFraming::ContentLength(_)),
                "Transfer-Encoding must take precedence over Content-Length"
            );
            if has_cl {
                assert!(
                    !keep_alive,
                    "keep-alive must be disabled when Transfer-Encoding and Content-Length coexist"
                );
            }
        } else if let Ok((BodyFraming::ContentLength(n), keep_alive)) = &get_framing {
            assert!(*keep_alive);
            for val in headers.get_all(header::CONTENT_LENGTH) {
                let s = val.to_str().expect("accepted Content-Length must be UTF-8");
                for part in s.split(',').map(str::trim) {
                    assert_eq!(
                        part.parse::<u64>().ok(),
                        Some(*n),
                        "accepted conflicting Content-Length value"
                    );
                }
            }
        }

        // Semantic oracle 4: explicit conflicting Content-Length injection is rejected;
        // explicit Transfer-Encoding: chunked overrides Content-Length and disables keep-alive.
        let mut conflicting = headers.clone();
        conflicting.remove("transfer-encoding");
        conflicting.remove(header::CONTENT_LENGTH);
        conflicting.append_raw(header::CONTENT_LENGTH.to_string(), b"7".to_vec());
        conflicting.append_raw(header::CONTENT_LENGTH.to_string(), b"9".to_vec());
        assert!(
            determine_framing(Method::Get, 200, &conflicting).is_err(),
            "conflicting Content-Length headers must be rejected"
        );

        let mut te_cl = headers.clone();
        te_cl.remove("transfer-encoding");
        te_cl.remove(header::CONTENT_LENGTH);
        te_cl.append_raw("transfer-encoding".to_string(), b"chunked".to_vec());
        te_cl.append_raw(header::CONTENT_LENGTH.to_string(), b"42".to_vec());
        assert!(
            matches!(
                determine_framing(Method::Get, 200, &te_cl),
                Ok((BodyFraming::Chunked, false))
            ),
            "Transfer-Encoding: chunked must override Content-Length and disable keep-alive"
        );

        // Semantic oracle 5: Content-Encoding parsing + bounded streaming decode when body present.
        if let Ok(Some(layers)) = crate::transport::encoding::parse_content_encodings(&headers) {
            if !body_bytes.is_empty() {
                crate::transport::encoding::fuzz_decode_layers(&layers, body_bytes);
            }
        }
    }

    for line in data.split(|&b| b == b'\n').take(32) {
        let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
        let _ = parse_chunk_size(trimmed);
    }
}

/// Fuzz/regression entry point exercising HTTP/1.1 head, framing, chunk-size, and Content-Encoding parsing.
#[doc(hidden)]
pub fn fuzz_parse_http1_bytes(data: &[u8]) {
    fuzz_parse_http1_head_and_framing(data);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use tokio::net::TcpListener;

    #[test]
    fn duplicate_rate_fields_cannot_create_a_spendable_search_report() {
        let fields = |extra: &[u8]| {
            let mut raw = b"HTTP/1.1 200 OK\r\nRetry-After: 9\r\nX-RateLimit-Limit: 1, 50\r\nx-ratelimit-remaining: 1, 10\r\nX-RateLimit-Reset: 1, 3600\r\n".to_vec();
            raw.extend_from_slice(extra);
            let (_, _, headers) = parse_response_head(&raw).unwrap();
            search_response_headers(&headers)
        };
        let clean = fields(b"");
        assert_eq!(clean.len(), 4);
        assert_eq!(clean[0], ("retry-after".to_owned(), "9".to_owned()));
        for extra in [
            &b"X-RATELIMIT-Limit: 1, 50\r\n"[..],
            b"X-RateLimit-Remaining: 0, 0\r\n",
            b"x-ratelimit-reset: 0, 1\r\n",
            b"x-ratelimit-reset: \xff\r\n",
        ] {
            assert_eq!(fields(extra), clean[..1]);
        }
        assert_eq!(fields(b"Retry-After: 10\r\n"), clean[1..]);
        let (_, _, invalid) = parse_response_head(
            b"HTTP/1.1 200 OK\r\nX-RateLimit-Limit: 1, 50\r\nX-RateLimit-Remaining: 1, 10\r\nX-RateLimit-Reset: \xff\r\n",
        )
        .unwrap();
        assert!(search_response_headers(&invalid).is_empty());
    }

    fn test_tls_config() -> Arc<rustls::ClientConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        Arc::new(cfg)
    }

    async fn read_all(resp: &mut Http1Response) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(c) = resp.chunk().await.unwrap() {
            out.extend_from_slice(&c);
        }
        out
    }

    #[test]
    fn response_delimiters_observe_identical_bounds_for_every_boundary_split() {
        for (limit, delimiter) in [
            (MAX_HEADER_BLOCK_BYTES, &b"\r\n\r\n"[..]),
            (MAX_PROXY_HEADER_BYTES, &b"\r\n\r\n"[..]),
            (MAX_CHUNK_LINE_BYTES, &b"\r\n"[..]),
        ] {
            for len in [limit - 1, limit, limit + 1] {
                let mut wire = vec![b'a'; len];
                wire.extend_from_slice(delimiter);
                wire.extend_from_slice(b"other bytes in the same TCP packet");
                for split in (limit - 5..limit + 6).chain([0, wire.len()]) {
                    let mut scanned = 0;
                    let mut result =
                        bounded_delimiter(&wire[..split], delimiter, &mut scanned, limit);
                    if result == Ok(None) {
                        result = bounded_delimiter(&wire, delimiter, &mut scanned, limit);
                    }
                    assert_eq!(
                        result,
                        if len <= limit { Ok(Some(len)) } else { Err(()) },
                        "limit={limit}, len={len}, split={split}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn handles_1xx_interim_chunked_trailers_and_keepalive_reuse() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_bg = Arc::clone(&accepts);

        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                accepts_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if path == "/chunked" {
                            let resp = concat!(
                                "HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n",
                                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
                                "5;ext=1\r\nhello\r\n",
                                "6\r\n world\r\n",
                                "0\r\nX-Trailer: ok\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    }
                });
            }
        });

        let client = Http1Client::builder(test_tls_config())
            .user_agent("pleb-test/1.0")
            .build()
            .unwrap();

        let mut r1 = client
            .get(&format!("http://{addr}/chunked"))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status().as_u16(), 200);
        assert_eq!(read_all(&mut r1).await, b"hello world");

        let mut r2 = client
            .get(&format!("http://{addr}/second"))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status().as_u16(), 200);
        assert_eq!(read_all(&mut r2).await, b"ok");

        // Both requests must have reused the same keep-alive TCP connection.
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn socks5_and_http_proxy_route_requests_with_optional_auth() {
        // 1. Mock SOCKS5 server requiring username/password auth (RFC 1929)
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let target_srv = tokio::spawn(async move {
            let (mut s, _) = target.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsocks5")
                .await
                .unwrap();
        });

        let socks = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks.local_addr().unwrap();
        let socks_srv = tokio::spawn(async move {
            let (mut s, _) = socks.accept().await.unwrap();
            let mut greet = [0u8; 4];
            s.read_exact(&mut greet).await.unwrap();
            assert_eq!(&greet, &[0x05, 0x02, 0x00, 0x02]);
            s.write_all(&[0x05, 0x02]).await.unwrap();

            let mut auth = [0u8; 2];
            s.read_exact(&mut auth).await.unwrap();
            let mut user = vec![0u8; usize::from(auth[1])];
            s.read_exact(&mut user).await.unwrap();
            let mut plen = [0u8; 1];
            s.read_exact(&mut plen).await.unwrap();
            let mut pass = vec![0u8; usize::from(plen[0])];
            s.read_exact(&mut pass).await.unwrap();
            assert_eq!(user, b"alice");
            assert_eq!(pass, b"secret");
            s.write_all(&[0x01, 0x00]).await.unwrap();

            let mut req_hdr = [0u8; 4];
            s.read_exact(&mut req_hdr).await.unwrap();
            assert_eq!(req_hdr[3], 0x01); // IPv4
            let mut ip_port = [0u8; 6];
            s.read_exact(&mut ip_port).await.unwrap();
            let dst = SocketAddr::from((
                [ip_port[0], ip_port[1], ip_port[2], ip_port[3]],
                u16::from_be_bytes([ip_port[4], ip_port[5]]),
            ));
            let mut upstream = TcpStream::connect(dst).await.unwrap();
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(&mut s, &mut upstream).await;
        });

        let client = Http1Client::builder(test_tls_config())
            .proxy(format!("socks5://alice:secret@{socks_addr}"))
            .build()
            .unwrap();
        let mut resp = client
            .get(&format!("http://{target_addr}/via-socks"))
            .send()
            .await
            .unwrap();
        assert_eq!(read_all(&mut resp).await, b"socks5");

        target_srv.abort();
        socks_srv.abort();
    }

    #[test]
    fn rejects_conflicting_content_length_and_invalid_headers() {
        let mut headers = HeaderMap::new();
        headers.append_raw("content-length".into(), b"10".to_vec());
        headers.append_raw("content-length".into(), b"20".to_vec());
        assert!(determine_framing(Method::Get, 200, &headers).is_err());

        assert!(HeaderValue::from_str("ok\r\nInjected: 1").is_err());
        assert!(HeaderName::from_bytes(b"Bad Name").is_err());
        let mut secret = HeaderValue::from_str("session=abc").unwrap();
        secret.set_sensitive(true);
        assert_eq!(format!("{secret:?}"), "Sensitive([REDACTED])");

        // Reject bare CR or LF inside response status lines and header values (RFC 9112 §2.2).
        assert!(parse_response_head(b"HTTP/1.1 200 OK\r\nX-Test: a\rb\r\n").is_err());
        assert!(parse_response_head(b"HTTP/1.1 200 OK\r\nX-Test: a\nb\r\n").is_err());
        assert!(parse_response_head(b"HTTP/1.1 200 OK\nX-Injected: 1\r\n").is_err());
        assert!(parse_response_head(b"HTTP/1.1 200 OK\rX-Injected: 1\r\n").is_err());

        // Transfer-Encoding: chunked overrides Content-Length and disables keep-alive.
        let (status, _, te_headers) = parse_response_head(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n",
        )
        .unwrap();
        assert_eq!(status, 200);
        assert!(matches!(
            determine_framing(Method::Get, status, &te_headers),
            Ok((BodyFraming::Chunked, false))
        ));
    }

    #[test]
    fn proxy_config_debug_redacts_credentials() {
        let cfg =
            ProxyConfig::parse("socks5://alice_sentinel:pass_sentinel@127.0.0.1:1080").unwrap();
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("alice_sentinel"),
            "Debug leaked username: {dbg}"
        );
        assert!(
            !dbg.contains("pass_sentinel"),
            "Debug leaked password: {dbg}"
        );
        assert!(
            dbg.contains("has_auth: true"),
            "Debug missing has_auth: {dbg}"
        );
        assert!(
            dbg.contains("socks5://127.0.0.1:1080"),
            "Debug missing sanitized key: {dbg}"
        );
    }

    #[test]
    fn proxy_config_parse_never_leaks_schemeless_credentials_or_bad_scheme() {
        let err_schemeless = ProxyConfig::parse("AKIAxyzTOKEN:@proxy.vendor.com:8001")
            .unwrap_err()
            .to_string();
        assert!(
            !err_schemeless.contains("AKIAxyzTOKEN"),
            "schemeless proxy error leaked token: {err_schemeless}"
        );
        assert!(
            err_schemeless.contains("missing scheme"),
            "unexpected error: {err_schemeless}"
        );

        let err_scheme = ProxyConfig::parse("AKIAxyzTOKEN://proxy.vendor.com:8001")
            .unwrap_err()
            .to_string();
        assert!(
            !err_scheme.contains("AKIAxyzTOKEN"),
            "unsupported proxy scheme error leaked token: {err_scheme}"
        );
        assert!(
            err_scheme.contains("unsupported proxy scheme"),
            "unexpected error: {err_scheme}"
        );
    }

    #[tokio::test]
    async fn env_proxy_policy_fails_closed_on_malformed_url_and_routes_per_hop_without_auth_leak() {
        // Malformed HTTP_PROXY or HTTPS_PROXY fails closed at build time.
        assert!(Http1Client::builder(test_tls_config())
            .proxy_policy(crate::transport::ProxyPolicy::from_env_vars(
                Some("ftp://unsupported.local:21"),
                None,
                None,
            ))
            .build()
            .is_err());
        assert!(Http1Client::builder(test_tls_config())
            .proxy_policy(crate::transport::ProxyPolicy::from_env_vars(
                None,
                Some("not a url"),
                None,
            ))
            .build()
            .is_err());

        // Mock HTTP proxy that verifies absolute-form request and Proxy-Authorization header.
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let proxy_hits_srv = Arc::clone(&proxy_hits);
        let proxy_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let hits = Arc::clone(&proxy_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    assert!(
                        first.starts_with("GET http://"),
                        "HTTP proxy expected absolute-form target, got: {first}"
                    );
                    let has_auth = req.lines().any(|l| {
                        l.to_ascii_lowercase()
                            .starts_with("proxy-authorization: basic ")
                    });
                    assert!(has_auth, "HTTP proxy expected Proxy-Authorization: {req}");
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvia-proxy",
                        )
                        .await;
                });
            }
        });

        // Mock direct origin that asserts origin-form target and ZERO Proxy-Authorization header.
        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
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
                    assert!(
                        first.starts_with("GET /direct "),
                        "direct origin expected origin-form target, got: {first}"
                    );
                    let leaked = req
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("proxy-authorization:"));
                    assert!(!leaked, "direct hop leaked Proxy-Authorization: {req}");
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\ndirect-clean",
                        )
                        .await;
                });
            }
        });

        let policy = crate::transport::ProxyPolicy::from_env_vars(
            Some(&format!("http://alice:secret@{proxy_addr}")),
            None,
            Some(&format!("127.0.0.1:{}", direct_addr.port())),
        );
        let client = Http1Client::builder(test_tls_config())
            .proxy_policy(policy)
            .build()
            .unwrap();

        let mut proxied = client
            .get("http://proxied.example.test/item")
            .send()
            .await
            .unwrap();
        assert_eq!(read_all(&mut proxied).await, b"via-proxy");

        // Even with a stale Proxy-Authorization header attached, a direct NO_PROXY hop strips it.
        let mut direct = client
            .get(&format!("http://{direct_addr}/direct"))
            .header(header::PROXY_AUTHORIZATION, "Basic c3RhbGU6bGVhaw==")
            .send()
            .await
            .unwrap();
        assert_eq!(read_all(&mut direct).await, b"direct-clean");

        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(direct_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        proxy_srv.abort();
        direct_srv.abort();
    }

    #[tokio::test]
    async fn https_proxy_rejects_https_target_before_dialing_proxy() {
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&proxy_accepts);
        let proxy_srv = tokio::spawn(async move {
            while let Ok((_sock, _)) = proxy_listener.accept().await {
                accepts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let client = Http1Client::builder(test_tls_config())
            .proxy_policy(crate::transport::ProxyPolicy::Explicit(format!(
                "https://{proxy_addr}"
            )))
            .build()
            .unwrap();

        let err = match client.get("https://example.com/secret").send().await {
            Ok(_) => panic!("expected HTTPS target through HTTPS proxy to fail fast"),
            Err(err) => err,
        };
        assert!(err.is_connect(), "expected Http1Error::Connect, got: {err}");
        assert!(
            err.to_string().contains("TLS-in-TLS"),
            "unexpected error message: {err}"
        );

        tokio::task::yield_now().await;
        assert_eq!(
            proxy_accepts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "HTTPS proxy must not be dialed before rejecting unsupported TLS-in-TLS CONNECT"
        );
        proxy_srv.abort();
    }

    const HELLO: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    /// Serves one response per connection, then runs `idle` on it. Returns every request seen.
    async fn serve_then<S, F, Fut>(
        accept: impl Fn(TcpStream) -> S + Send + 'static,
        idle: F,
    ) -> (SocketAddr, Arc<Mutex<Vec<String>>>)
    where
        S: Future + Send,
        S::Output: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: Fn(S::Output) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let mut sock = accept(tcp).await;
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = sock.write_all(HELLO.as_bytes()).await;
                let _ = sock.flush().await;
                idle(sock).await;
            }
        });
        (addr, seen)
    }

    async fn post_twice(client: &Http1Client, url: &str) {
        for body in ["one", "two"] {
            let mut resp = client.post(url).body(body.into()).send().await.unwrap();
            assert_eq!(read_all(&mut resp).await, b"ok");
            drop(resp);
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }

    #[tokio::test]
    async fn post_redials_when_the_server_closed_the_idle_connection() {
        // Closed cleanly, and closed after stray bytes.
        for stray in ["", "HTTP/1.1 408 Request Timeout\r\n\r\n"] {
            let (addr, seen) = serve_then(
                |tcp| async move { tcp },
                move |mut sock| async move {
                    let _ = sock.write_all(stray.as_bytes()).await;
                    let _ = sock.shutdown().await;
                },
            )
            .await;
            let client = Http1Client::builder(test_tls_config()).build().unwrap();
            post_twice(&client, &format!("http://{addr}/")).await;
            let seen = seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                2,
                "each POST must arrive exactly once: {seen:?}"
            );
            assert!(seen[0].ends_with("one") && seen[1].ends_with("two"));
        }
    }

    #[tokio::test]
    async fn tls_pool_drops_closed_connections_and_keeps_ones_with_late_tickets() {
        let (acceptor, client_cfg) = crate::transport::cdp::ws::tests::loopback_tls();
        let client = Http1Client::builder(client_cfg).build().unwrap();

        let tls = acceptor.clone();
        let (addr, seen) = serve_then(
            move |tcp| {
                let tls = tls.clone();
                async move { tls.accept(tcp).await.unwrap() }
            },
            |mut sock| async move {
                let _ = sock.shutdown().await;
            },
        )
        .await;
        post_twice(&client, &format!("https://127.0.0.1:{}/", addr.port())).await;
        assert_eq!(seen.lock().unwrap().len(), 2);

        // The close arrives with the response, and the TCP side stays open.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tls = acceptor.clone();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut sock = tls.accept(tcp).await.unwrap();
                let mut buf = [0u8; 4096];
                assert!(sock.read(&mut buf).await.unwrap() > 0);
                let (tcp, session) = sock.get_mut();
                session.writer().write_all(HELLO.as_bytes()).unwrap();
                session.send_close_notify();
                let mut flight = Vec::new();
                while session.wants_write() {
                    session.write_tls(&mut flight).unwrap();
                }
                tcp.write_all(&flight).await.unwrap();
                held.push(sock);
            }
        });
        post_twice(&client, &format!("https://127.0.0.1:{port}/")).await;
        server.await.unwrap();

        // A key update sent while idle leaves bytes on the socket, but no application data.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut sock = acceptor.accept(tcp).await.unwrap();
            let mut buf = [0u8; 4096];
            let mut served = 0;
            while sock.read(&mut buf).await.unwrap_or(0) > 0 {
                served += 1;
                sock.write_all(HELLO.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
                sock.get_mut().1.refresh_traffic_keys().unwrap();
                let _ = sock.flush().await;
                if served == 2 {
                    break;
                }
            }
            served
        });
        post_twice(&client, &format!("https://127.0.0.1:{port}/")).await;
        assert_eq!(server.await.unwrap(), 2, "both POSTs share one connection");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unresponsive_address_does_not_use_up_the_deadline() {
        let addr = |last| SocketAddr::from(([192, 0, 2, last], 80));
        // 1 never answers, 2 connects after 100 ms, 3 refuses.
        let connect = |a: SocketAddr| async move {
            match a.ip().to_string().as_str() {
                "192.0.2.1" => std::future::pending().await,
                "192.0.2.2" => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok(a)
                }
                _ => Err(io::Error::from(io::ErrorKind::ConnectionRefused)),
            }
        };
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_secs(5);

        let won = race_connects(&[addr(1), addr(2)], deadline, connect).await;
        assert_eq!(won.unwrap(), addr(2));
        assert_eq!(
            start.elapsed(),
            CONNECT_STAGGER + Duration::from_millis(100)
        );

        // A refusal starts the next address at once.
        let start = tokio::time::Instant::now();
        let won = race_connects(&[addr(3), addr(2)], deadline, connect).await;
        assert_eq!(won.unwrap(), addr(2));
        assert_eq!(start.elapsed(), Duration::from_millis(100));

        let err = race_connects(&[addr(3), addr(3)], deadline, connect).await;
        assert!(err.unwrap_err().to_string().contains("TCP connect failed"));
        let err = race_connects(&[addr(1), addr(3)], deadline, connect).await;
        assert!(err
            .unwrap_err()
            .to_string()
            .contains("TCP connect timed out"));
        assert_eq!(tokio::time::Instant::now(), deadline);
    }

    #[tokio::test]
    async fn read_http1_body_bounded_direct_append_enforces_exact_limits() {
        use super::super::encoding::{read_http1_body_bounded, BodyReadError};

        async fn mk_pair(payload: Vec<u8>) -> MaybeTlsStream {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = sock.write_all(&payload).await;
                let _ = sock.shutdown().await;
            });
            let tcp = TcpStream::connect(addr).await.unwrap();
            drop(server);
            MaybeTlsStream::Plain(tcp)
        }

        let mk_resp = |reader| Http1Response {
            url: Url::parse("http://127.0.0.1/").unwrap(),
            status: StatusCode(200),
            headers: HeaderMap::new(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            reader,
        };

        // 1. Multi-chunk Content-Length (> READ_CHUNK_SIZE) exact fit and limit-1 overflow.
        let big: Vec<u8> = (0..(READ_CHUNK_SIZE * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let mut resp_ok = mk_resp(BodyReaderState::ContentLength {
            stream: Some(mk_pair(big[10..].to_vec()).await),
            buf: big[..10].to_vec(),
            pos: 0,
            remaining: big.len() as u64,
            pool_return: None,
        });
        assert_eq!(
            read_http1_body_bounded(&mut resp_ok, big.len())
                .await
                .unwrap(),
            big
        );

        let mut resp_over = mk_resp(BodyReaderState::ContentLength {
            stream: Some(mk_pair(big.clone()).await),
            buf: Vec::new(),
            pos: 0,
            remaining: big.len() as u64,
            pool_return: None,
        });
        assert!(matches!(
            read_http1_body_bounded(&mut resp_over, big.len() - 1).await,
            Err(BodyReadError::TooLarge { limit_bytes }) if limit_bytes == big.len() - 1
        ));

        // 2. Truncated Content-Length at limit reports transport EOF error, not TooLarge.
        let mut resp_trunc = mk_resp(BodyReaderState::ContentLength {
            stream: Some(mk_pair(Vec::new()).await),
            buf: b"abcd".to_vec(),
            pos: 0,
            remaining: 8,
            pool_return: None,
        });
        assert!(matches!(
            read_http1_body_bounded(&mut resp_trunc, 4).await,
            Err(BodyReadError::Transport(Http1Error::Io(_)))
        ));

        // 3. UntilEof exact fit, limit-1 overflow, and empty with limit == 0.
        let eof_data = b"until-eof-payload".to_vec();
        let mut resp_eof_ok = mk_resp(BodyReaderState::UntilEof {
            stream: Some(mk_pair(eof_data.clone()).await),
            buf: Vec::new(),
            pos: 0,
        });
        assert_eq!(
            read_http1_body_bounded(&mut resp_eof_ok, eof_data.len())
                .await
                .unwrap(),
            eof_data
        );
        let mut resp_eof_over = mk_resp(BodyReaderState::UntilEof {
            stream: Some(mk_pair(eof_data.clone()).await),
            buf: Vec::new(),
            pos: 0,
        });
        assert!(matches!(
            read_http1_body_bounded(&mut resp_eof_over, eof_data.len() - 1).await,
            Err(BodyReadError::TooLarge { limit_bytes }) if limit_bytes == eof_data.len() - 1
        ));
        let mut resp_eof_empty = mk_resp(BodyReaderState::UntilEof {
            stream: Some(mk_pair(Vec::new()).await),
            buf: Vec::new(),
            pos: 0,
        });
        assert!(read_http1_body_bounded(&mut resp_eof_empty, 0)
            .await
            .unwrap()
            .is_empty());

        // 4. Chunked exact fit and limit-1 overflow.
        let chunked_wire = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_vec();
        let mut resp_chunk_ok = mk_resp(BodyReaderState::Chunked {
            stream: Some(mk_pair(chunked_wire.clone()).await),
            buf: Vec::new(),
            pos: 0,
            stage: ChunkStage::Size { scanned: 0 },
            pool_return: None,
        });
        assert_eq!(
            read_http1_body_bounded(&mut resp_chunk_ok, 11)
                .await
                .unwrap(),
            b"hello world"
        );
        let mut resp_chunk_over = mk_resp(BodyReaderState::Chunked {
            stream: Some(mk_pair(chunked_wire).await),
            buf: Vec::new(),
            pos: 0,
            stage: ChunkStage::Size { scanned: 0 },
            pool_return: None,
        });
        assert!(matches!(
            read_http1_body_bounded(&mut resp_chunk_over, 10).await,
            Err(BodyReadError::TooLarge { limit_bytes: 10 })
        ));
    }

    fn gzip_body(bytes: &[u8]) -> Vec<u8> {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(bytes).unwrap();
        gzip.finish().unwrap()
    }

    fn single_byte_chunks(bytes: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(bytes.len() * 6 + 5);
        for &byte in bytes {
            frame.extend_from_slice(&[b'1', b'\r', b'\n', byte, b'\r', b'\n']);
        }
        frame.extend_from_slice(b"0\r\n\r\n");
        frame
    }

    /// The paired control changes only where the decoder runs. Observe the
    /// longest caller poll separately from end-to-end loopback latency.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "paired HTTP/1.1 decompression timing study"]
    async fn paired_compressed_transfers() {
        use super::super::encoding::{read_http1_body_bounded, INLINE_DECODE};
        let client = Http1Client::builder(test_tls_config()).build().unwrap();
        let mut seed = 0x51bb_7c2d_u32;
        let mixed: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                if i % 8 < 4 {
                    b'X'
                } else {
                    seed as u8
                }
            })
            .collect();
        for (label, plain, stacked) in [
            ("small", vec![b'X'; 2048], false),
            ("fragmented", mixed[..64 * 1024].to_vec(), false),
            ("mixed", mixed, false),
            ("stacked", vec![b'X'; 4 * 1024 * 1024], true),
        ] {
            let mut payload = gzip_body(&plain);
            let coding = if stacked {
                let mut zlib =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
                zlib.write_all(&payload).unwrap();
                payload = zlib.finish().unwrap();
                "gzip, deflate"
            } else {
                "gzip"
            };
            let mut wire =
                format!("HTTP/1.1 200 OK\r\nContent-Encoding: {coding}\r\nConnection: close\r\n")
                    .into_bytes();
            if label == "fragmented" {
                wire.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
                wire.extend_from_slice(&single_byte_chunks(&payload));
            } else {
                write!(&mut wire, "Content-Length: {}\r\n\r\n", payload.len()).unwrap();
                wire.extend_from_slice(&payload);
            }
            let wire = Arc::new(wire);
            let mut observations = Vec::new();
            for pair in 0..12 {
                let mut samples = [(0, 0); 2];
                for index in [pair % 2, 1 - pair % 2] {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let url = format!("http://{}/", listener.local_addr().unwrap());
                    let response = wire.clone();
                    let server = tokio::spawn(async move {
                        let (mut sock, _) = listener.accept().await.unwrap();
                        let mut request = [0_u8; 4096];
                        let mut used = 0;
                        while !request[..used].ends_with(b"\r\n\r\n") {
                            let n = sock.read(&mut request[used..]).await.unwrap();
                            assert_ne!(n, 0);
                            used += n;
                        }
                        sock.write_all(&response).await.unwrap();
                    });
                    let transfer = async {
                        let mut resp = client
                            .get(&url)
                            .timeout(Duration::from_secs(10))
                            .send()
                            .await
                            .unwrap();
                        let read = read_http1_body_bounded(&mut resp, plain.len());
                        if index == 0 {
                            INLINE_DECODE.scope((), read).await.unwrap()
                        } else {
                            read.await.unwrap()
                        }
                    };
                    tokio::pin!(transfer);
                    let start = Instant::now();
                    let mut longest = Duration::ZERO;
                    let received = std::future::poll_fn(|cx| {
                        let before = Instant::now();
                        let poll = transfer.as_mut().poll(cx);
                        longest = longest.max(before.elapsed());
                        poll
                    })
                    .await;
                    samples[index] = (start.elapsed().as_micros(), longest.as_micros());
                    assert_eq!(received, plain);
                    server.await.unwrap();
                }
                if pair >= 2 {
                    observations.push(samples);
                }
            }
            eprintln!(
                "{label} plain={} encoded={} [(inline_us, longest_poll_us), (scheduled_us, longest_poll_us)] {observations:?}",
                plain.len(), payload.len()
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scheduled_decoding_preserves_limits_layers_framing_and_deadlines() {
        use super::super::encoding::{read_http1_body_bounded, BodyReadError};
        let response = |coding, bytes: Vec<u8>| {
            let mut headers = HeaderMap::new();
            headers.append(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
            Http1Response {
                url: Url::parse("http://127.0.0.1/").unwrap(),
                status: StatusCode(200),
                headers,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                reader: if bytes.is_empty() {
                    BodyReaderState::Done
                } else {
                    BodyReaderState::ContentLength {
                        stream: None,
                        remaining: bytes.len() as u64,
                        buf: bytes,
                        pos: 0,
                        pool_return: None,
                    }
                },
            }
        };
        let plain = vec![b'X'; 128 * 1024];
        let gzip = gzip_body(&plain);
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zlib.write_all(&gzip).unwrap();
        let wire = zlib.finish().unwrap();
        for (coding, bytes) in [("gzip", gzip.clone()), ("gzip, deflate", wire)] {
            let mut exact = response(coding, bytes.clone());
            assert_eq!(
                read_http1_body_bounded(&mut exact, plain.len())
                    .await
                    .unwrap(),
                plain
            );
            let mut short = response(coding, bytes);
            assert!(matches!(
                read_http1_body_bounded(&mut short, plain.len() - 1).await,
                Err(BodyReadError::TooLarge { limit_bytes }) if limit_bytes == plain.len() - 1
            ));
        }
        let mut empty = response("gzip", Vec::new());
        assert!(read_http1_body_bounded(&mut empty, 0)
            .await
            .unwrap()
            .is_empty());
        let mut truncated = response("gzip", gzip[..gzip.len() - 1].to_vec());
        assert!(matches!(
            read_http1_body_bounded(&mut truncated, plain.len()).await,
            Err(BodyReadError::Decode(_))
        ));
        let mut expired = response("gzip", gzip.clone());
        expired.deadline = tokio::time::Instant::now();
        assert!(matches!(
            read_http1_body_bounded(&mut expired, plain.len()).await,
            Err(BodyReadError::Transport(Http1Error::Timeout(_)))
        ));
        let fragmented = || {
            let mut resp = response("gzip", Vec::new());
            resp.reader = BodyReaderState::Chunked {
                stream: None,
                buf: single_byte_chunks(&gzip),
                pos: 0,
                stage: ChunkStage::Size { scanned: 0 },
                pool_return: None,
            };
            resp
        };
        for (budget, expected) in [(usize::MAX, 256), (7, 7)] {
            let mut resp = fragmented();
            let mut first = Vec::new();
            assert!(resp.read_chunk_into(&mut first).await.unwrap());
            assert_eq!(first.len(), 1);
            resp.append_ready_fragments(&mut first, budget)
                .await
                .unwrap();
            assert_eq!(first, &gzip[..expected]);
        }
        assert_eq!(
            read_http1_body_bounded(&mut fragmented(), plain.len())
                .await
                .unwrap(),
            plain
        );
        // An expansion failure in already received bytes must surface even
        // when the sender withholds the next framing line indefinitely.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (_held_open, _) = listener.accept().await.unwrap();
        let mut stalled = response("gzip", Vec::new());
        let mut frame = format!("{:x}\r\n", gzip.len()).into_bytes();
        frame.extend_from_slice(&gzip);
        frame.extend_from_slice(b"\r\n");
        stalled.reader = BodyReaderState::Chunked {
            stream: Some(MaybeTlsStream::Plain(client)),
            buf: frame,
            pos: 0,
            stage: ChunkStage::Size { scanned: 0 },
            pool_return: None,
        };
        assert!(matches!(
            tokio::time::timeout(
                Duration::from_secs(2),
                read_http1_body_bounded(&mut stalled, 64)
            )
            .await
            .unwrap(),
            Err(BodyReadError::TooLarge { limit_bytes: 64 })
        ));
        // Producing the entire decoded body cannot excuse malformed HTTP framing.
        let mut bad = response("gzip", Vec::new());
        let mut frame = format!("{:x}\r\n", gzip.len()).into_bytes();
        frame.extend_from_slice(&gzip);
        frame.extend_from_slice(b"xx0\r\n\r\n");
        bad.reader = BodyReaderState::Chunked {
            stream: None,
            buf: frame,
            pos: 0,
            stage: ChunkStage::Size { scanned: 0 },
            pool_return: None,
        };
        assert!(matches!(
            read_http1_body_bounded(&mut bad, plain.len()).await,
            Err(BodyReadError::Transport(Http1Error::Protocol(_)))
        ));
    }
}
