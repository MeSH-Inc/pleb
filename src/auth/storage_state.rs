//! Domain-pinned, ephemeral Playwright `storageState.json` parser, RFC 6265 /
//! `SameSite` cookie jar, and TOCTOU-safe reader for Milestone 9 authenticated
//! handoff.

use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use url::Url;

use super::{zeroize_bytes, SecretString, ZeroizingBytes};

/// Hard file / `stdin` input ceiling prior to JSON parse (`2 MiB`).
pub const MAX_STORAGE_STATE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum eligible cookies retained after domain filtering.
pub const MAX_PINNED_COOKIES: usize = 128;
/// Maximum serialized `Cookie` header length per HTTP hop (`16 KiB`).
pub const MAX_COOKIE_HEADER_BYTES: usize = 16 * 1024;
/// Maximum `localStorage` key/value pairs retained for CDP disposable contexts.
pub const MAX_ORIGIN_STORAGE_ENTRIES: usize = 64;
/// Total serialized byte cap for CDP `localStorage` seeding (`128 KiB`).
pub const MAX_ORIGIN_STORAGE_BYTES: usize = 128 * 1024;
/// Hard URL count ceiling for authenticated batch `stdin` input.
pub const MAX_AUTH_BATCH_URLS: usize = 1000;
/// Hard byte ceiling for authenticated batch `stdin` input (`1 MiB`).
pub const MAX_AUTH_BATCH_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum StorageStateError {
    #[error("invalid --cookie-domain: {0}")]
    InvalidCookieDomain(String),
    #[error("invalid target URL for authenticated fetch: {0}")]
    InvalidTargetUrl(String),
    #[error("target URL host '{host}' is outside --cookie-domain '{pin}'")]
    UrlOutsideCookieDomain { host: String, pin: String },
    #[error("failed to open storage state file: {0}")]
    FileOpen(String),
    #[error("storage state path is not a regular file")]
    NotRegularFile,
    #[error("storage state file owner uid {actual} does not match current uid {expected}")]
    OwnerMismatch { actual: u32, expected: u32 },
    #[error(
        "storage state file permissions {mode:04o} are too permissive (expected 0600 or stricter)"
    )]
    InsecurePermissions { mode: u32 },
    #[error("file-backed --storage-state is not supported on this platform yet; pass --storage-state - via stdin")]
    UnsupportedPlatformPath,
    #[error("storage state input exceeds {limit} byte limit")]
    InputTooLarge { limit: usize },
    #[error("failed to read storage state input: {0}")]
    ReadFailed(String),
    #[error("invalid storage state JSON: {0}")]
    InvalidJson(String),
    #[error("invalid cookie entry: {0}")]
    InvalidCookie(String),
    #[error("unsupported security-sensitive cookie field '{0}' in storage state")]
    UnsupportedCookieField(&'static str),
    #[error("duplicate cookie identity in storage state")]
    DuplicateCookieIdentity,
    #[error("retained pinned cookie count exceeds limit of {limit}")]
    TooManyPinnedCookies { limit: usize },
    #[error("invalid origin storage entry: {0}")]
    InvalidOriginStorage(String),
    #[error("origin localStorage exceeds {limit} entry limit")]
    TooManyOriginStorageEntries { limit: usize },
    #[error("origin localStorage exceeds {limit} byte limit")]
    OriginStorageTooLarge { limit: usize },
    #[error("serialized Cookie header ({actual} bytes) exceeds {limit} byte limit")]
    CookieHeaderTooLarge { actual: usize, limit: usize },
    #[error(
        "storage state contains no usable non-expired cookies matching --cookie-domain '{pin}'"
    )]
    NoUsableCookies { pin: String },
    #[error("storage state contains neither usable cookies nor matching origin localStorage for CDP target")]
    NoUsableCdpState,
}

/// Source for domain-pinned ephemeral authentication credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JarSource {
    /// File-backed Playwright `storageState.json` (`0600` regular file).
    Path(std::path::PathBuf),
    /// Playwright `storageState.json` piped on `stdin` (`--storage-state -`).
    Stdin,
    /// Raw `Cookie:` header (`name=value; ...`) piped on `stdin` (`--cookie-header -`).
    CookieHeaderStdin,
}

impl JarSource {
    /// Returns true if credentials are read from `stdin`.
    pub const fn reads_stdin(&self) -> bool {
        matches!(self, Self::Stdin | Self::CookieHeaderStdin)
    }
}

/// Canonical bare DNS host pin from `--cookie-domain`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CookieDomainPin {
    host: String,
    is_localhost: bool,
}

impl CookieDomainPin {
    /// Parses and validates a bare DNS hostname for `--cookie-domain`.
    pub fn parse(raw: &str) -> Result<Self, StorageStateError> {
        let canonical = canonicalize_strict_dns_host(raw, true)
            .map_err(StorageStateError::InvalidCookieDomain)?;
        let is_localhost = canonical == "localhost";
        Ok(Self {
            host: canonical,
            is_localhost,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn is_localhost(&self) -> bool {
        self.is_localhost
    }

    /// Returns true if `canonical_host` equals the pin or is a subdomain of it
    /// on a strict DNS label boundary. For `localhost`, only exact `"localhost"`
    /// matches.
    pub fn matches_host(&self, canonical_host: &str) -> bool {
        if self.is_localhost {
            return canonical_host == "localhost";
        }
        domain_matches(canonical_host, &self.host)
    }

    /// Validates a raw URL string against this pin (preserving explicit `:80`
    /// presence on `http://localhost:80` before `Url` normalization strips the
    /// default port) and returns its exact canonical `(scheme, host, port)` origin.
    pub fn validate_target_url_str(
        &self,
        raw_url: &str,
    ) -> Result<CanonicalOrigin, StorageStateError> {
        let parsed = Url::parse(raw_url)
            .map_err(|_| StorageStateError::InvalidTargetUrl("invalid target URL".to_string()))?;
        let has_explicit_port = parsed.port().is_some() || raw_url_has_explicit_port(raw_url);
        self.validate_target_url_with_port_flag(&parsed, has_explicit_port)
    }

    /// Validates an explicitly requested URL against this pin and returns its
    /// exact canonical `(scheme, host, port)` origin.
    pub fn validate_target_url(&self, url: &Url) -> Result<CanonicalOrigin, StorageStateError> {
        self.validate_target_url_with_port_flag(url, url.port().is_some())
    }

    fn validate_target_url_with_port_flag(
        &self,
        url: &Url,
        has_explicit_port: bool,
    ) -> Result<CanonicalOrigin, StorageStateError> {
        let origin = CanonicalOrigin::from_url(url)?;
        if self.is_localhost {
            if origin.host != "localhost" {
                return Err(StorageStateError::UrlOutsideCookieDomain {
                    host: origin.host,
                    pin: self.host.clone(),
                });
            }
            if origin.scheme == "http" && !has_explicit_port {
                return Err(StorageStateError::InvalidTargetUrl(
                    "http://localhost targets must specify an explicit port".to_string(),
                ));
            }
            return Ok(origin);
        }

        if origin.scheme != "https" {
            return Err(StorageStateError::InvalidTargetUrl(
                "non-localhost authenticated targets must use https://".to_string(),
            ));
        }
        if !self.matches_host(&origin.host) {
            return Err(StorageStateError::UrlOutsideCookieDomain {
                host: origin.host,
                pin: self.host.clone(),
            });
        }
        Ok(origin)
    }
}

/// Exact `(scheme, canonical_host, effective_port)` origin binding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanonicalOrigin {
    scheme: String,
    host: String,
    port: u16,
}

impl CanonicalOrigin {
    /// Extracts a validated `(scheme, canonical_host, effective_port)` origin
    /// from an HTTP/HTTPS URL, rejecting userinfo, IP literals, and malformed
    /// hostnames.
    pub fn from_url(url: &Url) -> Result<Self, StorageStateError> {
        if !url.username().is_empty() || url.password().is_some() {
            return Err(StorageStateError::InvalidTargetUrl(
                "URL userinfo (user:pass@) is forbidden in authenticated mode".to_string(),
            ));
        }
        let scheme = url.scheme();
        if scheme != "https" && scheme != "http" {
            return Err(StorageStateError::InvalidTargetUrl(format!(
                "unsupported scheme '{scheme}'"
            )));
        }
        let raw_host = url
            .host_str()
            .ok_or_else(|| StorageStateError::InvalidTargetUrl("URL has no host".to_string()))?;
        let host = canonicalize_strict_dns_host(raw_host, true)
            .map_err(StorageStateError::InvalidTargetUrl)?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| StorageStateError::InvalidTargetUrl("URL has no port".to_string()))?;
        Ok(Self {
            scheme: scheme.to_string(),
            host,
            port,
        })
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Formats the canonical origin string (`scheme://host` for default ports,
    /// `scheme://host:port` otherwise) for safe diagnostics and JS comparison.
    pub fn serialized(&self) -> String {
        let default_port = match self.scheme.as_str() {
            "https" => 443,
            "http" => 80,
            _ => 0,
        };
        if self.port == default_port {
            format!("{}://{}", self.scheme, self.host)
        } else {
            format!("{}://{}:{}", self.scheme, self.host, self.port)
        }
    }

    /// Computes the RFC 6265bis schemeful site `(scheme, registrable_domain)`
    /// for `SameSite` evaluation.
    pub fn site_key(&self) -> SiteKey {
        let registrable = if self.host == "localhost" {
            "localhost".to_string()
        } else {
            crate::net_identity::public_suffix::registrable_domain(&self.host)
                .unwrap_or(&self.host)
                .to_string()
        };
        SiteKey {
            scheme: self.scheme.clone(),
            registrable_domain: registrable,
        }
    }
}

impl fmt::Display for CanonicalOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.serialized())
    }
}

/// Schemeful site identifier `(scheme, eTLD+1)` for RFC 6265bis `SameSite`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SiteKey {
    scheme: String,
    registrable_domain: String,
}

/// Cookie `SameSite` policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

impl SameSite {
    pub fn as_cdp_str(self) -> &'static str {
        match self {
            Self::Strict => "Strict",
            Self::Lax => "Lax",
            Self::None => "None",
        }
    }

    fn parse_strict_json(raw: &str) -> Result<Self, StorageStateError> {
        match raw {
            "Strict" => Ok(Self::Strict),
            "Lax" => Ok(Self::Lax),
            "None" => Ok(Self::None),
            _ => Err(StorageStateError::InvalidCookie(
                "invalid sameSite value (expected Strict, Lax, or None)".to_string(),
            )),
        }
    }

    fn parse_set_cookie_attr(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("strict") {
            Some(Self::Strict)
        } else if raw.eq_ignore_ascii_case("lax") {
            Some(Self::Lax)
        } else if raw.eq_ignore_ascii_case("none") {
            Some(Self::None)
        } else {
            None
        }
    }
}

/// Request classification for `SameSite` evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestPurpose {
    TopLevelNavigation,
    Subresource,
}

/// Per-hop context passed to `PinnedCookieJar::cookie_header_for`.
#[derive(Debug, Clone, Copy)]
pub struct CookieRequestContext<'a> {
    pub purpose: RequestPurpose,
    pub initiating_site: Option<&'a SiteKey>,
    pub cross_site_redirect_occurred: bool,
}

impl<'a> CookieRequestContext<'a> {
    pub fn top_level(
        initiating_site: Option<&'a SiteKey>,
        cross_site_redirect_occurred: bool,
    ) -> Self {
        Self {
            purpose: RequestPurpose::TopLevelNavigation,
            initiating_site,
            cross_site_redirect_occurred,
        }
    }

    pub fn subresource(
        initiating_site: Option<&'a SiteKey>,
        cross_site_redirect_occurred: bool,
    ) -> Self {
        Self {
            purpose: RequestPurpose::Subresource,
            initiating_site,
            cross_site_redirect_occurred,
        }
    }
}

/// Unserializable, redacted wrapper for a single-hop `Cookie` header value.
/// Intentionally does not implement `Serialize`, `Deserialize`, or `Display`.
pub struct EphemeralAuthHeader(SecretString);

impl EphemeralAuthHeader {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for EphemeralAuthHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EphemeralAuthHeader([REDACTED])")
    }
}

/// Validated `localStorage` entry for a pinned origin (used only by CDP).
pub struct OriginStorageEntry {
    pub name: String,
    pub value: SecretString,
}

impl fmt::Debug for OriginStorageEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OriginStorageEntry")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

/// Validated cookie ready for CDP `Network.setCookies` seeding.
pub struct CdpCookieSeed {
    pub name: String,
    pub value: SecretString,
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub expires: Option<f64>,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: SameSite,
}

impl fmt::Debug for CdpCookieSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpCookieSeed")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .field("domain", &self.domain)
            .field("host_only", &self.host_only)
            .field("path", &self.path)
            .field("expires", &self.expires)
            .field("http_only", &self.http_only)
            .field("secure", &self.secure)
            .field("same_site", &self.same_site)
            .finish()
    }
}

struct PinnedCookie {
    name: String,
    value: SecretString,
    domain: String,
    host_only: bool,
    path: String,
    expires: Option<f64>,
    http_only: bool,
    secure: bool,
    same_site: SameSite,
}

impl PinnedCookie {
    fn to_cdp_seed(&self) -> CdpCookieSeed {
        CdpCookieSeed {
            name: self.name.clone(),
            value: SecretString::new(self.value.as_str()),
            domain: self.domain.clone(),
            host_only: self.host_only,
            path: self.path.clone(),
            expires: self.expires,
            http_only: self.http_only,
            secure: self.secure,
            same_site: self.same_site,
        }
    }
}

impl fmt::Debug for PinnedCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedCookie")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .field("domain", &self.domain)
            .field("host_only", &self.host_only)
            .field("path", &self.path)
            .field("expires", &self.expires)
            .field("http_only", &self.http_only)
            .field("secure", &self.secure)
            .field("same_site", &self.same_site)
            .finish()
    }
}

/// In-memory domain-pinned cookie jar and origin `localStorage` snapshot.
///
/// Creation order is maintained implicitly by `Vec` position via append,
/// in-place replacement, stable `retain`, and order-preserving `remove`
/// (never `swap_remove`).
pub struct PinnedCookieJar {
    pin: CookieDomainPin,
    cookies: Vec<PinnedCookie>,
    origins: BTreeMap<CanonicalOrigin, Vec<OriginStorageEntry>>,
    excluded_out_of_pin_count: usize,
    expired_dropped_count: usize,
}

impl fmt::Debug for PinnedCookieJar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedCookieJar")
            .field("pin", &self.pin)
            .field("cookie_count", &self.cookies.len())
            .field("origin_count", &self.origins.len())
            .field("excluded_out_of_pin_count", &self.excluded_out_of_pin_count)
            .field("expired_dropped_count", &self.expired_dropped_count)
            .finish()
    }
}

/// Zeroizing deserialization wrapper so even excluded/rejected raw secrets are
/// wiped on drop.
#[derive(Deserialize)]
#[serde(transparent)]
struct ZeroizingJsonString(String);

impl ZeroizingJsonString {
    fn into_secret(mut self) -> SecretString {
        let taken = std::mem::take(&mut self.0);
        SecretString::new(taken)
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for ZeroizingJsonString {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            // SAFETY: writing 0x00 keeps UTF-8 valid.
            let bytes = unsafe { self.0.as_bytes_mut() };
            zeroize_bytes(bytes);
        }
    }
}

#[derive(Deserialize)]
struct RawStorageState {
    #[serde(default)]
    cookies: Vec<RawCookie>,
    #[serde(default)]
    origins: Vec<RawOrigin>,
}

#[derive(Deserialize)]
struct RawCookie {
    name: String,
    value: ZeroizingJsonString,
    domain: String,
    path: String,
    #[serde(default)]
    expires: Option<serde_json::Value>,
    #[serde(default, rename = "httpOnly")]
    http_only: bool,
    #[serde(default)]
    secure: bool,
    #[serde(default, rename = "sameSite")]
    same_site: Option<String>,
    #[serde(default, rename = "partitionKey")]
    partition_key: Option<serde_json::Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RawOrigin {
    origin: String,
    #[serde(default, rename = "localStorage")]
    local_storage: Vec<RawLocalStorageEntry>,
}

#[derive(Deserialize)]
struct RawLocalStorageEntry {
    name: String,
    value: ZeroizingJsonString,
}

/// Returns the current Unix timestamp in seconds.
pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Opens and reads a `--storage-state <PATH>` file with TOCTOU-safe single-FD
/// checks (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `fstat` regular file, owner
/// UID, `0o600` or stricter, and bounded read into `ZeroizingBytes`).
pub(crate) fn read_storage_state_path(path: &Path) -> Result<ZeroizingBytes, StorageStateError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let file = opts
        .open(path)
        .map_err(|err| StorageStateError::FileOpen(err.kind().to_string()))?;

    let meta = file
        .metadata()
        .map_err(|err| StorageStateError::FileOpen(err.kind().to_string()))?;
    if !meta.is_file() {
        return Err(StorageStateError::NotRegularFile);
    }
    let expected_uid = unsafe { libc::geteuid() };
    if meta.uid() != expected_uid {
        return Err(StorageStateError::OwnerMismatch {
            actual: meta.uid(),
            expected: expected_uid,
        });
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(StorageStateError::InsecurePermissions { mode });
    }

    let cap_hint = (meta.len() as usize)
        .min(MAX_STORAGE_STATE_BYTES)
        .saturating_add(1);
    read_bounded_secret_reader(file, MAX_STORAGE_STATE_BYTES, cap_hint)
}

/// Reads at most `MAX_STORAGE_STATE_BYTES + 1` bytes from `reader` directly
/// into a `ZeroizingBytes` buffer so partial contents are wiped on error or
/// size overflow.
pub(crate) fn read_storage_state_reader<R: Read>(
    reader: R,
) -> Result<ZeroizingBytes, StorageStateError> {
    read_bounded_secret_reader(reader, MAX_STORAGE_STATE_BYTES, 64 * 1024)
}

fn read_bounded_secret_reader<R: Read>(
    mut reader: R,
    limit: usize,
    initial_capacity: usize,
) -> Result<ZeroizingBytes, StorageStateError> {
    let cap = initial_capacity.min(limit.saturating_add(1));
    let mut buf = ZeroizingBytes::new(Vec::with_capacity(cap));
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.0.len().saturating_add(n) > limit {
                    zeroize_bytes(&mut chunk);
                    return Err(StorageStateError::InputTooLarge { limit });
                }
                if buf.0.len() + n > buf.0.capacity() {
                    let new_cap = (buf.0.len() + n)
                        .max(buf.0.capacity().saturating_mul(2))
                        .min(limit);
                    let mut grown = ZeroizingBytes::new(Vec::with_capacity(new_cap));
                    grown.0.extend_from_slice(&buf.0);
                    buf = grown;
                }
                buf.0.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                zeroize_bytes(&mut chunk);
                return Err(StorageStateError::ReadFailed(err.kind().to_string()));
            }
        }
    }
    zeroize_bytes(&mut chunk);
    Ok(buf)
}

impl PinnedCookieJar {
    /// Loads and validates a Playwright `storageState.json` file from `path`.
    pub fn from_path(path: &Path, pin: CookieDomainPin) -> Result<Self, StorageStateError> {
        let raw = read_storage_state_path(path)?;
        Self::from_json_bytes_at(raw.as_slice(), pin, now_unix_secs())
    }

    /// Loads and validates a Playwright `storageState.json` stream (e.g. `stdin`).
    pub fn from_reader<R: Read>(
        reader: R,
        pin: CookieDomainPin,
    ) -> Result<Self, StorageStateError> {
        let raw = read_storage_state_reader(reader)?;
        Self::from_json_bytes_at(raw.as_slice(), pin, now_unix_secs())
    }

    /// Parses and validates a raw `Cookie:` header (`name=value; ...`) from a
    /// bounded reader (e.g. `stdin`) and pins every cookie to `pin`.
    pub fn from_cookie_header_reader<R: Read>(
        reader: R,
        pin: CookieDomainPin,
    ) -> Result<Self, StorageStateError> {
        const MAX_COOKIE_VALUE_BYTES: usize = 4096;

        let buf = read_bounded_secret_reader(reader, MAX_COOKIE_HEADER_BYTES, 4096)?;

        let text = std::str::from_utf8(buf.as_slice()).map_err(|_| {
            StorageStateError::InvalidCookie("cookie header input must be valid UTF-8".to_string())
        })?;
        let trimmed = text
            .trim_matches([' ', '\t'])
            .trim_end_matches(['\r', '\n'])
            .trim_matches([' ', '\t']);
        if trimmed
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || (b.is_ascii_control() && b != b'\t'))
        {
            return Err(StorageStateError::InvalidCookie(
                "cookie header must not contain embedded newlines or control characters"
                    .to_string(),
            ));
        }

        let mut body = if starts_with_ascii_ci(trimmed, "cookie:") {
            trimmed["cookie:".len()..].trim_start_matches([' ', '\t'])
        } else {
            trimmed
        };
        while let Some(rest) = body.trim_end_matches([' ', '\t']).strip_suffix(';') {
            body = rest;
        }
        body = body.trim_matches([' ', '\t']);
        if body.is_empty() {
            return Err(StorageStateError::NoUsableCookies {
                pin: pin.host().to_string(),
            });
        }

        let mut cookies = Vec::new();
        let mut seen_names: HashSet<&str> = HashSet::new();
        let mut serialized_len = 0usize;

        for segment in body.split(';') {
            let pair = segment.trim_matches([' ', '\t']);
            let Some((name, value)) = pair.split_once('=') else {
                return Err(StorageStateError::InvalidCookie(
                    "cookie header entry must be in name=value form".to_string(),
                ));
            };
            if !is_valid_cookie_name(name) {
                return Err(StorageStateError::InvalidCookie(
                    "cookie name is not a valid RFC 7230 token".to_string(),
                ));
            }
            if value.len() > MAX_COOKIE_VALUE_BYTES {
                return Err(StorageStateError::InvalidCookie(format!(
                    "cookie '{name}' value exceeds {MAX_COOKIE_VALUE_BYTES} byte limit"
                )));
            }
            if !is_valid_cookie_value(value) {
                return Err(StorageStateError::InvalidCookie(format!(
                    "cookie '{name}' has invalid RFC 6265 value octets"
                )));
            }
            let host_only = pin.is_localhost() || starts_with_ascii_ci(name, "__Host-");
            let secure = !pin.is_localhost();
            validate_cookie_prefixes(name, secure, host_only, "/")?;
            if !seen_names.insert(name) {
                return Err(StorageStateError::DuplicateCookieIdentity);
            }
            if cookies.len() >= MAX_PINNED_COOKIES {
                return Err(StorageStateError::TooManyPinnedCookies {
                    limit: MAX_PINNED_COOKIES,
                });
            }

            if !cookies.is_empty() {
                serialized_len += 2; // "; "
            }
            serialized_len += name.len() + 1 + value.len();
            if serialized_len > MAX_COOKIE_HEADER_BYTES {
                return Err(StorageStateError::CookieHeaderTooLarge {
                    actual: serialized_len,
                    limit: MAX_COOKIE_HEADER_BYTES,
                });
            }

            cookies.push(PinnedCookie {
                name: name.to_string(),
                value: SecretString::new(value),
                domain: pin.host().to_string(),
                host_only,
                path: "/".to_string(),
                expires: None,
                http_only: false,
                secure,
                same_site: SameSite::Lax,
            });
        }

        if cookies.is_empty() {
            return Err(StorageStateError::NoUsableCookies {
                pin: pin.host().to_string(),
            });
        }

        Ok(Self {
            pin,
            cookies,
            origins: BTreeMap::new(),
            excluded_out_of_pin_count: 0,
            expired_dropped_count: 0,
        })
    }

    /// Parses and validates `storageState.json` bytes against `pin` at the
    /// current wall-clock time.
    pub fn from_json_bytes(bytes: &[u8], pin: CookieDomainPin) -> Result<Self, StorageStateError> {
        Self::from_json_bytes_at(bytes, pin, now_unix_secs())
    }

    /// Parses and validates `storageState.json` bytes against `pin` using an
    /// explicit Unix timestamp (for deterministic unit testing).
    pub fn from_json_bytes_at(
        bytes: &[u8],
        pin: CookieDomainPin,
        now_unix: f64,
    ) -> Result<Self, StorageStateError> {
        if bytes.len() > MAX_STORAGE_STATE_BYTES {
            return Err(StorageStateError::InputTooLarge {
                limit: MAX_STORAGE_STATE_BYTES,
            });
        }
        let parsed: RawStorageState = serde_json::from_slice(bytes)
            .map_err(|err| StorageStateError::InvalidJson(err.classify().into_message()))?;

        let mut cookies = Vec::new();
        let mut seen_identities: HashSet<(String, String, String)> = HashSet::new();
        let mut excluded_out_of_pin_count = 0usize;
        let mut expired_dropped_count = 0usize;

        for raw_cookie in parsed.cookies {
            // Record host_only BEFORE stripping leading dot.
            let (host_only, domain_raw) =
                if let Some(stripped) = raw_cookie.domain.strip_prefix('.') {
                    (false, stripped)
                } else {
                    (true, raw_cookie.domain.as_str())
                };

            let canonical_domain =
                canonicalize_strict_dns_host(domain_raw, host_only).map_err(|reason| {
                    StorageStateError::InvalidCookie(format!("invalid cookie domain: {reason}"))
                })?;

            // Scope filter against --cookie-domain: exclude out-of-pin cookies
            // (including broader parent cookies like `.example.com` when pinned
            // to `docs.example.com`) without leaking their names/values.
            if !pin.matches_host(&canonical_domain) {
                excluded_out_of_pin_count += 1;
                continue;
            }

            // Reject CHIPS / partitioned cookie extensions loudly for in-pin cookies
            // rather than silently downgrading them into unpartitioned cookies.
            if raw_cookie
                .partition_key
                .as_ref()
                .is_some_and(|v| !v.is_null())
                || raw_cookie
                    .extra
                    .get("partition_key")
                    .is_some_and(|v| !v.is_null())
                || raw_cookie
                    .extra
                    .get("hasCrossSiteAncestor")
                    .is_some_and(|v| !v.is_null())
            {
                return Err(StorageStateError::UnsupportedCookieField("partitionKey"));
            }

            // Validate cookie name and value grammar (RFC 6265 / RFC 7230).
            if !is_valid_cookie_name(&raw_cookie.name) {
                return Err(StorageStateError::InvalidCookie(
                    "cookie name is not a valid RFC 7230 token".to_string(),
                ));
            }
            if !is_valid_cookie_value(raw_cookie.value.as_str()) {
                return Err(StorageStateError::InvalidCookie(format!(
                    "cookie '{}' has invalid RFC 6265 value octets",
                    raw_cookie.name
                )));
            }

            // Validate path grammar.
            if !is_valid_cookie_path(&raw_cookie.path) {
                return Err(StorageStateError::InvalidCookie(format!(
                    "cookie '{}' has invalid path",
                    raw_cookie.name
                )));
            }

            // Validate SameSite and Secure pairing.
            let same_site = match raw_cookie.same_site.as_deref() {
                Some(raw) => SameSite::parse_strict_json(raw)?,
                None => SameSite::Lax,
            };
            if same_site == SameSite::None && !raw_cookie.secure {
                return Err(StorageStateError::InvalidCookie(format!(
                    "cookie '{}' has SameSite=None without secure=true",
                    raw_cookie.name
                )));
            }

            // Enforce RFC 6265bis cookie prefixes.
            validate_cookie_prefixes(
                &raw_cookie.name,
                raw_cookie.secure,
                host_only,
                &raw_cookie.path,
            )?;

            // Validate expires (exact -1 or null/omitted = session; finite > 0 otherwise).
            let expires = parse_json_expires(raw_cookie.expires.as_ref())?;

            // Reject duplicate (name, domain, path) identities within the pin.
            let identity = (
                raw_cookie.name.clone(),
                canonical_domain.clone(),
                raw_cookie.path.clone(),
            );
            if !seen_identities.insert(identity) {
                return Err(StorageStateError::DuplicateCookieIdentity);
            }

            // Drop expired cookies after schema/identity validation.
            if let Some(exp) = expires {
                if exp <= now_unix {
                    expired_dropped_count += 1;
                    continue;
                }
            }

            if cookies.len() >= MAX_PINNED_COOKIES {
                return Err(StorageStateError::TooManyPinnedCookies {
                    limit: MAX_PINNED_COOKIES,
                });
            }

            cookies.push(PinnedCookie {
                name: raw_cookie.name,
                value: raw_cookie.value.into_secret(),
                domain: canonical_domain,
                host_only,
                path: raw_cookie.path,
                expires,
                http_only: raw_cookie.http_only,
                secure: raw_cookie.secure,
                same_site,
            });
        }

        // Filter and bound origins localStorage entries.
        let mut origins: BTreeMap<CanonicalOrigin, Vec<OriginStorageEntry>> = BTreeMap::new();
        let mut total_storage_entries = 0usize;
        let mut total_storage_bytes = 0usize;

        for raw_origin in parsed.origins {
            let canonical_origin = match pin.validate_target_url_str(&raw_origin.origin) {
                Ok(origin) => origin,
                Err(_) => continue,
            };

            let mut entries = Vec::new();
            for item in raw_origin.local_storage {
                if item.name.contains('\0') || item.value.as_str().contains('\0') {
                    return Err(StorageStateError::InvalidOriginStorage(
                        "localStorage key or value contains NUL byte".to_string(),
                    ));
                }
                total_storage_entries += 1;
                if total_storage_entries > MAX_ORIGIN_STORAGE_ENTRIES {
                    return Err(StorageStateError::TooManyOriginStorageEntries {
                        limit: MAX_ORIGIN_STORAGE_ENTRIES,
                    });
                }
                total_storage_bytes = total_storage_bytes
                    .saturating_add(item.name.len())
                    .saturating_add(item.value.as_str().len());
                if total_storage_bytes > MAX_ORIGIN_STORAGE_BYTES {
                    return Err(StorageStateError::OriginStorageTooLarge {
                        limit: MAX_ORIGIN_STORAGE_BYTES,
                    });
                }
                entries.push(OriginStorageEntry {
                    name: item.name,
                    value: item.value.into_secret(),
                });
            }
            if !entries.is_empty() {
                origins.entry(canonical_origin).or_default().extend(entries);
            }
        }

        Ok(Self {
            pin,
            cookies,
            origins,
            excluded_out_of_pin_count,
            expired_dropped_count,
        })
    }

    pub fn pin(&self) -> &CookieDomainPin {
        &self.pin
    }

    pub fn cookie_count(&self) -> usize {
        self.cookies.len()
    }

    pub fn excluded_out_of_pin_count(&self) -> usize {
        self.excluded_out_of_pin_count
    }

    pub fn expired_dropped_count(&self) -> usize {
        self.expired_dropped_count
    }

    /// Returns true if at least one non-expired pinned cookie exists at `now_unix`.
    pub fn has_usable_http_cookies(&self, now_unix: f64) -> bool {
        self.cookies
            .iter()
            .any(|c| c.expires.is_none_or(|exp| exp > now_unix))
    }

    /// Preflight check for HTTP mode: fail loud if zero non-expired cookies match.
    pub fn ensure_usable_for_http(&self, now_unix: f64) -> Result<(), StorageStateError> {
        if self.has_usable_http_cookies(now_unix) {
            Ok(())
        } else {
            Err(StorageStateError::NoUsableCookies {
                pin: self.pin.host.clone(),
            })
        }
    }

    /// Preflight check for CDP mode: require at least one non-expired cookie
    /// eligible for `target_origin` OR non-empty `localStorage` matching
    /// `target_origin`.
    pub fn ensure_usable_for_cdp(
        &self,
        target_origin: &CanonicalOrigin,
        now_unix: f64,
    ) -> Result<(), StorageStateError> {
        if self
            .eligible_cdp_cookies_for_origin(target_origin, now_unix)
            .next()
            .is_some()
            || self
                .origins
                .get(target_origin)
                .is_some_and(|entries| !entries.is_empty())
        {
            Ok(())
        } else {
            Err(StorageStateError::NoUsableCdpState)
        }
    }

    /// Returns retained `localStorage` entries for `origin`, if any.
    pub fn local_storage_for(&self, origin: &CanonicalOrigin) -> Option<&[OriginStorageEntry]> {
        self.origins.get(origin).map(Vec::as_slice)
    }

    fn eligible_cdp_cookies_for_origin<'a>(
        &'a self,
        target_origin: &'a CanonicalOrigin,
        now_unix: f64,
    ) -> impl Iterator<Item = &'a PinnedCookie> {
        self.cookies.iter().filter(move |c| {
            if c.expires.is_some_and(|exp| exp <= now_unix) {
                return false;
            }
            if c.secure && target_origin.scheme != "https" {
                return false;
            }
            if c.host_only {
                target_origin.host == c.domain
            } else {
                domain_matches(&target_origin.host, &c.domain)
            }
        })
    }

    /// Returns non-expired cookies eligible for `target_origin` only (never
    /// seeding unrelated sibling-host cookies into the disposable CDP context).
    pub fn cdp_cookies_for_origin(
        &self,
        target_origin: &CanonicalOrigin,
        now_unix: f64,
    ) -> Vec<CdpCookieSeed> {
        self.eligible_cdp_cookies_for_origin(target_origin, now_unix)
            .map(PinnedCookie::to_cdp_seed)
            .collect()
    }

    /// Returns all non-expired pinned cookies (primarily for unit inspection).
    #[cfg(test)]
    pub fn cdp_cookies(&self, now_unix: f64) -> Vec<CdpCookieSeed> {
        self.cookies
            .iter()
            .filter(|c| c.expires.is_none_or(|exp| exp > now_unix))
            .map(PinnedCookie::to_cdp_seed)
            .collect()
    }

    /// Computes the `Cookie` header for a single HTTP hop.
    ///
    /// - Returns `Ok(None)` if `target` is outside `--cookie-domain`, downgraded
    ///   off `https` for non-localhost, or has no matching non-expired cookies.
    /// - Enforces RFC 6265 host-only vs. domain matching, raw percent-encoded
    ///   path matching (§5.1.4), `Secure`, and RFC 6265bis `SameSite`.
    /// - Sorts matching cookies by descending `path.len()`, then stable import
    ///   order, and fails loud if the serialized header exceeds `16 KiB`.
    pub fn cookie_header_for(
        &self,
        target: &CanonicalOrigin,
        raw_request_path: &str,
        context: CookieRequestContext<'_>,
        now_unix: f64,
    ) -> Result<Option<EphemeralAuthHeader>, StorageStateError> {
        if !self.pin.matches_host(&target.host) {
            return Ok(None);
        }
        if !self.pin.is_localhost && target.scheme != "https" {
            return Ok(None);
        }

        let target_site = target.site_key();
        let is_same_site = !context.cross_site_redirect_occurred
            && context
                .initiating_site
                .is_none_or(|init| init == &target_site);

        let mut matching: Vec<&PinnedCookie> = self
            .cookies
            .iter()
            .filter(|c| {
                if let Some(exp) = c.expires {
                    if exp <= now_unix {
                        return false;
                    }
                }
                if c.secure && target.scheme != "https" {
                    return false;
                }
                let host_ok = if c.host_only {
                    target.host == c.domain
                } else {
                    domain_matches(&target.host, &c.domain)
                };
                if !host_ok {
                    return false;
                }
                if !rfc6265_path_matches(raw_request_path, &c.path) {
                    return false;
                }
                match c.same_site {
                    SameSite::Strict => is_same_site,
                    SameSite::Lax => {
                        is_same_site || context.purpose == RequestPurpose::TopLevelNavigation
                    }
                    SameSite::None => c.secure && target.scheme == "https",
                }
            })
            .collect();

        if matching.is_empty() {
            return Ok(None);
        }

        // `sort_by_key` is stable, preserving creation order within equal path lengths.
        matching.sort_by_key(|a| std::cmp::Reverse(a.path.len()));

        let mut total_len = 0usize;
        for (idx, cookie) in matching.iter().enumerate() {
            if idx > 0 {
                total_len += 2; // "; "
            }
            total_len += cookie.name.len() + 1 + cookie.value.as_str().len();
            if total_len > MAX_COOKIE_HEADER_BYTES {
                return Err(StorageStateError::CookieHeaderTooLarge {
                    actual: total_len,
                    limit: MAX_COOKIE_HEADER_BYTES,
                });
            }
        }

        let mut header = String::with_capacity(total_len);
        for (idx, cookie) in matching.iter().enumerate() {
            if idx > 0 {
                header.push_str("; ");
            }
            header.push_str(&cookie.name);
            header.push('=');
            header.push_str(cookie.value.as_str());
        }
        Ok(Some(EphemeralAuthHeader(SecretString::new(header))))
    }

    /// Applies individual (non-comma-folded) `Set-Cookie` response headers from
    /// `setting_origin` / `setting_raw_path` into this ephemeral in-memory jar.
    ///
    /// Invalid headers, off-pin domains, CHIPS `Partitioned` cookies, invalid
    /// prefixes, or non-HTTPS overwrites of `Secure` cookies are ignored per
    /// RFC 6265bis without panicking.
    pub fn apply_set_cookie_headers(
        &mut self,
        setting_origin: &CanonicalOrigin,
        setting_raw_path: &str,
        raw_headers: &[&str],
        now_unix: f64,
    ) {
        if !self.pin.matches_host(&setting_origin.host) {
            return;
        }
        if !self.pin.is_localhost && setting_origin.scheme != "https" {
            return;
        }
        for raw in raw_headers {
            self.apply_single_set_cookie(setting_origin, setting_raw_path, raw, now_unix);
        }
    }

    fn apply_single_set_cookie(
        &mut self,
        setting_origin: &CanonicalOrigin,
        setting_raw_path: &str,
        raw_header: &str,
        now_unix: f64,
    ) {
        let Some(parsed) = ParsedSetCookie::parse(raw_header) else {
            return;
        };

        // Never downgrade CHIPS Partitioned cookies into unpartitioned jar.
        if parsed.partitioned {
            return;
        }
        // RFC 6265bis: non-HTTPS origins cannot set Secure cookies.
        if parsed.secure && setting_origin.scheme != "https" {
            return;
        }
        // SameSite=None requires Secure.
        if parsed.same_site == SameSite::None && !parsed.secure {
            return;
        }

        // Domain attribute handling (RFC 6265 §5.3 step 6).
        let (domain, host_only) = if let Some(raw_dom) = parsed.domain {
            let stripped = raw_dom.strip_prefix('.').unwrap_or(raw_dom);
            // localhost cannot receive domain cookies.
            if self.pin.is_localhost {
                return;
            }
            let Ok(canonical) = canonicalize_strict_dns_host(stripped, false) else {
                return;
            };
            if !domain_matches(&setting_origin.host, &canonical)
                || !self.pin.matches_host(&canonical)
            {
                return;
            }
            (canonical, false)
        } else {
            (setting_origin.host.clone(), true)
        };

        let explicit_path_is_root = parsed.path == Some("/");
        let path = match parsed.path {
            Some(p) => p.to_string(),
            None => rfc6265_default_path(setting_raw_path),
        };

        // RFC 6265bis §4.1.3: __Host- requires an EXPLICIT Path=/ attribute.
        if starts_with_ascii_ci(parsed.name, "__Host-") && !explicit_path_is_root {
            return;
        }
        if validate_cookie_prefixes(parsed.name, parsed.secure, host_only, &path).is_err() {
            return;
        }

        let expires = parsed.resolve_expiry(now_unix);

        // Purge expired entries before secure-overlay and capacity checks.
        self.cookies
            .retain(|c| c.expires.is_none_or(|exp| exp > now_unix));

        // RFC 6265bis §5.7: non-HTTPS origin must not shadow or overwrite ANY
        // live same-name Secure cookie whose domain and path overlap.
        if setting_origin.scheme != "https"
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
            self.cookies[idx] = PinnedCookie {
                name: parsed.name.to_string(),
                value: SecretString::new(parsed.value),
                domain,
                host_only,
                path,
                expires,
                http_only: parsed.http_only,
                secure: parsed.secure,
                same_site: parsed.same_site,
            };
        } else {
            if self.cookies.len() >= MAX_PINNED_COOKIES {
                return;
            }
            self.cookies.push(PinnedCookie {
                name: parsed.name.to_string(),
                value: SecretString::new(parsed.value),
                domain,
                host_only,
                path,
                expires,
                http_only: parsed.http_only,
                secure: parsed.secure,
                same_site: parsed.same_site,
            });
        }
    }
}

/// Borrowed parsed representation of a single `Set-Cookie` response header,
/// shared by both the pinned authenticated jar and the bounded anonymous session jar.
pub(crate) struct ParsedSetCookie<'a> {
    pub(crate) name: &'a str,
    pub(crate) value: &'a str,
    pub(crate) domain: Option<&'a str>,
    pub(crate) path: Option<&'a str>,
    pub(crate) max_age: Option<i64>,
    pub(crate) expires: Option<f64>,
    pub(crate) secure: bool,
    pub(crate) http_only: bool,
    pub(crate) same_site: SameSite,
    pub(crate) partitioned: bool,
}

impl<'a> ParsedSetCookie<'a> {
    pub(crate) fn parse(raw_header: &'a str) -> Option<Self> {
        let mut parts = raw_header.split(';');
        let name_value = parts.next()?;
        let (raw_name, raw_value) = name_value.split_once('=')?;
        let name = raw_name.trim();
        let value = raw_value.trim();
        if !is_valid_cookie_name(name) || !is_valid_cookie_value(value) {
            return None;
        }

        let mut domain = None;
        let mut path = None;
        let mut max_age = None;
        let mut expires = None;
        let mut secure = false;
        let mut http_only = false;
        let mut same_site = SameSite::Lax;
        let mut partitioned = false;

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
            } else if raw_k.eq_ignore_ascii_case("httponly") {
                http_only = true;
            } else if raw_k.eq_ignore_ascii_case("partitioned") {
                partitioned = true;
            } else if let Some(v) = raw_v {
                if raw_k.eq_ignore_ascii_case("domain") {
                    if !v.is_empty() {
                        domain = Some(v);
                    }
                } else if raw_k.eq_ignore_ascii_case("path") {
                    if v.starts_with('/') && is_valid_cookie_path(v) {
                        path = Some(v);
                    }
                } else if raw_k.eq_ignore_ascii_case("max-age") {
                    if let Ok(secs) = v.parse::<i64>() {
                        max_age = Some(secs);
                    }
                } else if raw_k.eq_ignore_ascii_case("expires") {
                    if let Some(ts) = parse_rfc6265_http_date(v) {
                        expires = Some(ts);
                    }
                } else if raw_k.eq_ignore_ascii_case("samesite") {
                    if let Some(ss) = SameSite::parse_set_cookie_attr(v) {
                        same_site = ss;
                    }
                }
            }
        }

        Some(Self {
            name,
            value,
            domain,
            path,
            max_age,
            expires,
            secure,
            http_only,
            same_site,
            partitioned,
        })
    }

    /// Computes effective expiry (`Max-Age` takes precedence over `Expires` per RFC 6265 §5.3).
    pub(crate) fn resolve_expiry(&self, now_unix: f64) -> Option<f64> {
        if let Some(secs) = self.max_age {
            if secs <= 0 {
                Some(0.0)
            } else {
                Some(now_unix + secs as f64)
            }
        } else {
            self.expires
        }
    }
}

/// RFC 6265bis §5.7: returns true if a non-HTTPS cookie would shadow or overwrite a live Secure cookie.
pub(crate) fn cookie_shadows_secure(
    existing_secure: bool,
    existing_name: &str,
    existing_domain: &str,
    existing_path: &str,
    new_name: &str,
    new_domain: &str,
    new_path: &str,
) -> bool {
    existing_secure
        && existing_name == new_name
        && (domain_matches(new_domain, existing_domain)
            || domain_matches(existing_domain, new_domain))
        && (rfc6265_path_matches(new_path, existing_path)
            || rfc6265_path_matches(existing_path, new_path))
}

/// Strictly parses and canonicalizes a bare DNS hostname (no URL syntax, no
/// trailing dot, no wildcards, no IP literals including alternate numeric IPv4
/// forms, and not itself a public suffix).
pub(crate) fn canonicalize_strict_dns_host(
    raw: &str,
    allow_localhost: bool,
) -> Result<String, String> {
    if raw.is_empty() {
        return Err("hostname must not be empty".to_string());
    }
    if raw.starts_with('.') || raw.ends_with('.') {
        return Err("hostname must not have a leading or trailing dot".to_string());
    }
    if raw.contains("..") {
        return Err("hostname must not contain empty labels".to_string());
    }
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            return Err("hostname must not contain whitespace or control characters".to_string());
        }
        if matches!(
            ch,
            '/' | '\\' | '?' | '#' | '@' | ':' | '%' | '*' | '[' | ']'
        ) {
            return Err(format!("hostname contains forbidden character '{ch}'"));
        }
    }
    if raw.parse::<IpAddr>().is_ok() {
        return Err("IP literals are not allowed".to_string());
    }

    let ascii = idna::domain_to_ascii_strict(raw)
        .map_err(|_| "hostname failed strict IDNA/DNS validation".to_string())?;
    let canonical = ascii.to_ascii_lowercase();

    if canonical.is_empty() || canonical.len() > 253 {
        return Err("hostname length must be between 1 and 253 octets".to_string());
    }
    if canonical.starts_with('.') || canonical.ends_with('.') {
        return Err("canonical hostname must not have a leading or trailing dot".to_string());
    }

    let mut label_count = 0usize;
    let mut last_label = "";
    for label in canonical.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("DNS label length must be between 1 and 63 octets".to_string());
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("DNS label must not start or end with '-'".to_string());
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("DNS label contains invalid characters".to_string());
        }
        label_count += 1;
        last_label = label;
    }

    // Reject WHATWG IPv4/IPv6 literals (decimal, hex, octal, shorthand 127.1).
    if matches!(
        url::Host::parse(&canonical),
        Ok(url::Host::Ipv4(_) | url::Host::Ipv6(_))
    ) {
        return Err("numeric IP literals are not allowed".to_string());
    }
    if last_label.bytes().all(|b| b.is_ascii_digit()) {
        return Err("top-level DNS label must not be all-numeric".to_string());
    }

    if canonical == "localhost" {
        if allow_localhost {
            return Ok(canonical);
        }
        return Err("localhost is not permitted in this context".to_string());
    }
    if canonical.ends_with(".localhost") {
        return Err(".localhost subdomains are not permitted".to_string());
    }
    if label_count < 2 {
        return Err("hostname must have at least two labels".to_string());
    }

    // Offline Public Suffix List validation (ICANN + PRIVATE + wildcard + exceptions)
    // plus explicit shared cloud hosting suffix rejection (`amazonaws.com`).
    if canonical == "amazonaws.com"
        || crate::net_identity::public_suffix::registrable_domain(&canonical).is_none()
    {
        return Err(format!(
            "'{canonical}' is a public or shared suffix and cannot be used as a cookie domain"
        ));
    }

    Ok(canonical)
}

fn raw_url_has_explicit_port(raw_url: &str) -> bool {
    let Some((_, rest)) = raw_url.split_once("://") else {
        return false;
    };
    let authority = rest.split(&['/', '?', '#'][..]).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.starts_with('[') {
        return host_port
            .split_once("]:")
            .is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    host_port
        .rsplit_once(':')
        .is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn starts_with_ascii_ci(haystack: &str, prefix: &str) -> bool {
    haystack
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

pub(crate) fn domain_matches(host: &str, domain: &str) -> bool {
    if host == domain {
        return true;
    }
    host.len() > domain.len()
        && host.ends_with(domain)
        && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
}

pub(crate) fn is_valid_cookie_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(crate::http_evidence::is_http_token_byte)
}

pub(crate) fn is_valid_cookie_value(value: &str) -> bool {
    let inner = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        &value[1..value.len() - 1]
    } else {
        value
    };
    inner.bytes().all(is_rfc6265_cookie_octet)
}

fn is_rfc6265_cookie_octet(b: u8) -> bool {
    matches!(
        b,
        0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E
    )
}

pub(crate) fn is_valid_cookie_path(path: &str) -> bool {
    path.starts_with('/')
        && path
            .bytes()
            .all(|b| (0x20..=0x7E).contains(&b) && b != b';')
}

pub(crate) fn validate_cookie_prefixes(
    name: &str,
    secure: bool,
    host_only: bool,
    path: &str,
) -> Result<(), StorageStateError> {
    if starts_with_ascii_ci(name, "__Secure-") && !secure {
        return Err(StorageStateError::InvalidCookie(
            "cookie violates __Secure- prefix (requires HTTPS / secure=true)".to_string(),
        ));
    }
    if starts_with_ascii_ci(name, "__Host-") && (!secure || !host_only || path != "/") {
        return Err(StorageStateError::InvalidCookie(
            "cookie violates __Host- prefix (requires HTTPS / secure=true, host_only=true, path='/')"
                .to_string(),
        ));
    }
    Ok(())
}

fn parse_json_expires(raw: Option<&serde_json::Value>) -> Result<Option<f64>, StorageStateError> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(num) = val.as_f64() else {
        return Err(StorageStateError::InvalidCookie(
            "cookie expires must be a finite number or -1".to_string(),
        ));
    };
    if !num.is_finite() {
        return Err(StorageStateError::InvalidCookie(
            "cookie expires must be finite".to_string(),
        ));
    }
    if num == -1.0 {
        return Ok(None);
    }
    if num <= 0.0 {
        return Err(StorageStateError::InvalidCookie(
            "cookie expires must be positive or exact -1 session sentinel".to_string(),
        ));
    }
    Ok(Some(num))
}

/// RFC 6265 §5.1.4 path-match on the raw percent-encoded request path.
pub(crate) fn rfc6265_path_matches(raw_request_path: &str, cookie_path: &str) -> bool {
    let req_path = if raw_request_path.is_empty() {
        "/"
    } else {
        raw_request_path
    };
    if req_path == cookie_path {
        return true;
    }
    if !req_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || req_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

/// RFC 6265 §5.1.4 default-path algorithm.
pub(crate) fn rfc6265_default_path(raw_request_path: &str) -> String {
    if raw_request_path.is_empty() || !raw_request_path.starts_with('/') {
        return "/".to_string();
    }
    match raw_request_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => raw_request_path[..idx].to_string(),
    }
}

/// RFC 6265 §5.1.1 cookie-date parser returning UTC Unix seconds.
pub(crate) fn parse_rfc6265_http_date(input: &str) -> Option<f64> {
    let mut time: Option<(u32, u32, u32)> = None;
    let mut day_of_month: Option<u32> = None;
    let mut month: Option<u32> = None;
    let mut year: Option<i64> = None;

    for token in input.split(|c: char| {
        matches!(
            c,
            '\t' | ' ' | ',' | '-' | ';' | '/' | '(' | ')' | '[' | ']' | '"'
        )
    }) {
        if token.is_empty() {
            continue;
        }
        if time.is_none() {
            if let Some(hms) = parse_hms(token) {
                time = Some(hms);
                continue;
            }
        }
        if day_of_month.is_none()
            && (1..=2).contains(&token.len())
            && token.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(d) = token.parse::<u32>() {
                day_of_month = Some(d);
                continue;
            }
        }
        if month.is_none() {
            if let Some(m) = parse_month_name(token) {
                month = Some(m);
                continue;
            }
        }
        if year.is_none()
            && (2..=4).contains(&token.len())
            && token.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(mut y) = token.parse::<i64>() {
                if (70..=99).contains(&y) {
                    y += 1900;
                } else if (0..=69).contains(&y) {
                    y += 2000;
                }
                year = Some(y);
            }
        }
    }

    let (hour, minute, second) = time?;
    let day = day_of_month?;
    let month = month?;
    let year = year?;

    if year < 1601 || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
    Some(secs as f64)
}

fn parse_hms(token: &str) -> Option<(u32, u32, u32)> {
    let mut parts = token.split(':');
    let h = parts.next()?;
    let m = parts.next()?;
    let s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !(1..=2).contains(&h.len()) || !(1..=2).contains(&m.len()) || !(1..=2).contains(&s.len()) {
        return None;
    }
    Some((h.parse().ok()?, m.parse().ok()?, s.parse().ok()?))
}

fn parse_month_name(token: &str) -> Option<u32> {
    let prefix = token.as_bytes().get(..3)?;
    if prefix.eq_ignore_ascii_case(b"jan") {
        Some(1)
    } else if prefix.eq_ignore_ascii_case(b"feb") {
        Some(2)
    } else if prefix.eq_ignore_ascii_case(b"mar") {
        Some(3)
    } else if prefix.eq_ignore_ascii_case(b"apr") {
        Some(4)
    } else if prefix.eq_ignore_ascii_case(b"may") {
        Some(5)
    } else if prefix.eq_ignore_ascii_case(b"jun") {
        Some(6)
    } else if prefix.eq_ignore_ascii_case(b"jul") {
        Some(7)
    } else if prefix.eq_ignore_ascii_case(b"aug") {
        Some(8)
    } else if prefix.eq_ignore_ascii_case(b"sep") {
        Some(9)
    } else if prefix.eq_ignore_ascii_case(b"oct") {
        Some(10)
    } else if prefix.eq_ignore_ascii_case(b"nov") {
        Some(11)
    } else if prefix.eq_ignore_ascii_case(b"dec") {
        Some(12)
    } else {
        None
    }
}

/// Howard Hinnant's civil-from-date algorithm returning days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = crate::calendar::days_from_civil(year, month, day);
    (crate::calendar::civil_from_days(days) == (year, month, day)).then_some(days)
}

trait SerdeCategoryMessage {
    fn into_message(self) -> String;
}

impl SerdeCategoryMessage for serde_json::error::Category {
    fn into_message(self) -> String {
        match self {
            serde_json::error::Category::Io => "I/O error".to_string(),
            serde_json::error::Category::Syntax => "JSON syntax error".to_string(),
            serde_json::error::Category::Data => "JSON schema mismatch".to_string(),
            serde_json::error::Category::Eof => "unexpected end of JSON input".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const NOW: f64 = 1_750_000_000.0;
    const FUTURE: f64 = 1_900_000_000.0;

    fn origin(raw: &str) -> CanonicalOrigin {
        CanonicalOrigin::from_url(&Url::parse(raw).unwrap()).unwrap()
    }

    #[test]
    fn cookie_domain_pin_rejects_public_suffixes_ip_literals_and_syntax_abuse() {
        for bad in [
            "",
            "com",
            "co.uk",
            "github.io",
            "workers.dev",
            "amazonaws.com",
            "s3.amazonaws.com",
            "us-east-1.compute.amazonaws.com",
            "foo.ck", // wildcard PSL rule *.ck
            ".example.com",
            "example.com.",
            "*.example.com",
            "sub..example.com",
            "https://example.com",
            "example.com/path",
            "example.com:443",
            "user@example.com",
            "example%2ecom",
            "127.0.0.1",
            "::1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "127.1",
            "sub.localhost",
            "example.123",
            "-bad.example.com",
            "bad-.example.com",
            "bad host.com",
        ] {
            assert!(
                CookieDomainPin::parse(bad).is_err(),
                "expected CookieDomainPin::parse({bad:?}) to fail"
            );
        }

        // Valid pins including PSL exception `!www.ck`, registrable subdomain, IDNA, localhost.
        assert_eq!(
            CookieDomainPin::parse("Docs.Example.COM").unwrap().host(),
            "docs.example.com"
        );
        assert_eq!(CookieDomainPin::parse("www.ck").unwrap().host(), "www.ck");
        assert_eq!(
            CookieDomainPin::parse("app.github.io").unwrap().host(),
            "app.github.io"
        );
        assert_eq!(
            CookieDomainPin::parse("bücher.example.com").unwrap().host(),
            "xn--bcher-kva.example.com"
        );
        let lh = CookieDomainPin::parse("localhost").unwrap();
        assert!(lh.is_localhost());
        assert!(lh.matches_host("localhost"));
        assert!(!lh.matches_host("a.localhost"));
    }

    #[test]
    fn validate_target_url_enforces_scheme_userinfo_pin_and_localhost_port() {
        let pin = CookieDomainPin::parse("docs.example.com").unwrap();
        assert!(pin
            .validate_target_url(&Url::parse("https://docs.example.com/a").unwrap())
            .is_ok());
        assert!(pin
            .validate_target_url(&Url::parse("https://api.docs.example.com/a").unwrap())
            .is_ok());
        assert!(pin
            .validate_target_url(&Url::parse("http://docs.example.com/a").unwrap())
            .is_err());
        assert!(pin
            .validate_target_url(&Url::parse("https://user:pass@docs.example.com/a").unwrap())
            .is_err());
        assert!(pin
            .validate_target_url(&Url::parse("https://example.com/a").unwrap())
            .is_err());
        assert!(pin
            .validate_target_url(&Url::parse("https://notdocs.example.com/a").unwrap())
            .is_err());

        let lh = CookieDomainPin::parse("localhost").unwrap();
        assert!(lh
            .validate_target_url_str("http://localhost:8080/a")
            .is_ok());
        assert!(lh.validate_target_url_str("http://localhost:80/a").is_ok());
        assert!(lh.validate_target_url_str("http://localhost/a").is_err());
    }

    #[test]
    fn import_preserves_host_only_vs_domain_and_excludes_parent_domains() {
        let json = serde_json::json!({
            "cookies": [
                {
                    "name": "host_tok",
                    "value": "h1",
                    "domain": "docs.example.com",
                    "path": "/",
                    "expires": -1,
                    "httpOnly": true,
                    "secure": true,
                    "sameSite": "Lax"
                },
                {
                    "name": "dom_tok",
                    "value": "d1",
                    "domain": ".docs.example.com",
                    "path": "/",
                    "expires": FUTURE,
                    "httpOnly": false,
                    "secure": true,
                    "sameSite": "Lax"
                },
                {
                    "name": "parent_tok",
                    "value": "p1",
                    "domain": ".example.com",
                    "path": "/",
                    "expires": FUTURE,
                    "httpOnly": true,
                    "secure": true,
                    "sameSite": "Lax"
                },
                {
                    "name": "idp_tok",
                    "value": "other",
                    "domain": "sso.okta.com",
                    "path": "/",
                    "expires": FUTURE,
                    "httpOnly": true,
                    "secure": true,
                    "sameSite": "Lax"
                }
            ]
        });
        let pin = CookieDomainPin::parse("docs.example.com").unwrap();
        let jar = PinnedCookieJar::from_json_bytes_at(
            serde_json::to_vec(&json).unwrap().as_slice(),
            pin,
            NOW,
        )
        .unwrap();
        assert_eq!(jar.cookie_count(), 2);
        assert_eq!(jar.excluded_out_of_pin_count(), 2);

        // Exact host gets both host_only and domain cookies.
        let docs = origin("https://docs.example.com");
        let docs_site = docs.site_key();
        let hdr = jar
            .cookie_header_for(
                &docs,
                "/",
                CookieRequestContext::top_level(Some(&docs_site), false),
                NOW,
            )
            .unwrap()
            .unwrap();
        assert_eq!(hdr.as_str(), "host_tok=h1; dom_tok=d1");

        // Subdomain gets ONLY the domain cookie, never host_only.
        let sub = origin("https://sub.docs.example.com");
        let hdr_sub = jar
            .cookie_header_for(
                &sub,
                "/",
                CookieRequestContext::top_level(Some(&docs_site), false),
                NOW,
            )
            .unwrap()
            .unwrap();
        assert_eq!(hdr_sub.as_str(), "dom_tok=d1");
    }

    #[test]
    fn import_rejects_prefixes_partition_key_samesite_none_expiry_and_duplicates() {
        let pin = CookieDomainPin::parse("app.example.com").unwrap();

        // __Host- with domain cookie (leading dot) rejected.
        let bad_host_prefix = serde_json::json!({
            "cookies": [{
                "name": "__Host-sid", "value": "v", "domain": ".app.example.com",
                "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"
            }]
        });
        assert!(matches!(
            PinnedCookieJar::from_json_bytes_at(
                &serde_json::to_vec(&bad_host_prefix).unwrap(),
                pin.clone(),
                NOW
            ),
            Err(StorageStateError::InvalidCookie(_))
        ));

        // __Host- with non-root path rejected.
        let bad_host_path = serde_json::json!({
            "cookies": [{
                "name": "__Host-sid", "value": "v", "domain": "app.example.com",
                "path": "/app", "expires": -1, "secure": true, "sameSite": "Lax"
            }]
        });
        assert!(PinnedCookieJar::from_json_bytes_at(
            &serde_json::to_vec(&bad_host_path).unwrap(),
            pin.clone(),
            NOW
        )
        .is_err());

        // __Secure- without secure=true rejected.
        let bad_secure_prefix = serde_json::json!({
            "cookies": [{
                "name": "__Secure-sid", "value": "v", "domain": "app.example.com",
                "path": "/", "expires": -1, "secure": false, "sameSite": "Lax"
            }]
        });
        assert!(PinnedCookieJar::from_json_bytes_at(
            &serde_json::to_vec(&bad_secure_prefix).unwrap(),
            pin.clone(),
            NOW
        )
        .is_err());

        // partitionKey rejected.
        let partitioned = serde_json::json!({
            "cookies": [{
                "name": "sid", "value": "v", "domain": "app.example.com",
                "path": "/", "expires": -1, "secure": true, "sameSite": "Lax",
                "partitionKey": "https://top.example.org"
            }]
        });
        assert!(matches!(
            PinnedCookieJar::from_json_bytes_at(
                &serde_json::to_vec(&partitioned).unwrap(),
                pin.clone(),
                NOW
            ),
            Err(StorageStateError::UnsupportedCookieField("partitionKey"))
        ));

        // SameSite=None without secure=true rejected.
        let bad_samesite = serde_json::json!({
            "cookies": [{
                "name": "sid", "value": "v", "domain": "app.example.com",
                "path": "/", "expires": -1, "secure": false, "sameSite": "None"
            }]
        });
        assert!(PinnedCookieJar::from_json_bytes_at(
            &serde_json::to_vec(&bad_samesite).unwrap(),
            pin.clone(),
            NOW
        )
        .is_err());

        // expires: 0 and expires: -2 rejected (only exact -1 is session sentinel).
        for bad_exp in [0.0, -2.0, -0.5] {
            let bad = serde_json::json!({
                "cookies": [{
                    "name": "sid", "value": "v", "domain": "app.example.com",
                    "path": "/", "expires": bad_exp, "secure": true, "sameSite": "Lax"
                }]
            });
            assert!(
                PinnedCookieJar::from_json_bytes_at(
                    &serde_json::to_vec(&bad).unwrap(),
                    pin.clone(),
                    NOW
                )
                .is_err(),
                "expected expires={bad_exp} to fail"
            );
        }

        // Duplicate (name, domain, path) rejected.
        let dup = serde_json::json!({
            "cookies": [
                {
                    "name": "sid", "value": "a", "domain": "app.example.com",
                    "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"
                },
                {
                    "name": "sid", "value": "b", "domain": "app.example.com",
                    "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"
                }
            ]
        });
        assert!(matches!(
            PinnedCookieJar::from_json_bytes_at(
                &serde_json::to_vec(&dup).unwrap(),
                pin.clone(),
                NOW
            ),
            Err(StorageStateError::DuplicateCookieIdentity)
        ));

        // Same name with distinct paths is preserved and ordered longest-path first.
        let distinct_paths = serde_json::json!({
            "cookies": [
                {
                    "name": "sid", "value": "root", "domain": "app.example.com",
                    "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"
                },
                {
                    "name": "sid", "value": "deep", "domain": "app.example.com",
                    "path": "/docs/api", "expires": -1, "secure": true, "sameSite": "Lax"
                }
            ]
        });
        let jar = PinnedCookieJar::from_json_bytes_at(
            &serde_json::to_vec(&distinct_paths).unwrap(),
            pin,
            NOW,
        )
        .unwrap();
        let app = origin("https://app.example.com");
        let hdr = jar
            .cookie_header_for(
                &app,
                "/docs/api/v1",
                CookieRequestContext::top_level(None, false),
                NOW,
            )
            .unwrap()
            .unwrap();
        assert_eq!(hdr.as_str(), "sid=deep; sid=root");
    }

    #[test]
    fn path_matching_and_samesite_enforcement() {
        assert!(rfc6265_path_matches("/docs", "/docs"));
        assert!(rfc6265_path_matches("/docs/intro", "/docs"));
        assert!(rfc6265_path_matches("/docs/intro", "/docs/"));
        assert!(!rfc6265_path_matches("/docs-private", "/docs"));
        assert!(!rfc6265_path_matches("/docs%2Fintro", "/docs/"));

        let json = serde_json::json!({
            "cookies": [
                {
                    "name": "strict_c", "value": "1", "domain": "app.example.com",
                    "path": "/", "expires": -1, "secure": true, "sameSite": "Strict"
                },
                {
                    "name": "lax_c", "value": "2", "domain": "app.example.com",
                    "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"
                },
                {
                    "name": "none_c", "value": "3", "domain": "app.example.com",
                    "path": "/", "expires": -1, "secure": true, "sameSite": "None"
                }
            ]
        });
        let pin = CookieDomainPin::parse("app.example.com").unwrap();
        let jar =
            PinnedCookieJar::from_json_bytes_at(&serde_json::to_vec(&json).unwrap(), pin, NOW)
                .unwrap();

        let app = origin("https://app.example.com");
        let other_site = origin("https://other.org").site_key();

        // Cross-site top-level GET: excludes Strict, sends Lax + None.
        let cross_nav = jar
            .cookie_header_for(
                &app,
                "/",
                CookieRequestContext::top_level(Some(&other_site), true),
                NOW,
            )
            .unwrap()
            .unwrap();
        assert_eq!(cross_nav.as_str(), "lax_c=2; none_c=3");

        // Cross-site subresource: excludes Strict and Lax, sends only None.
        let cross_sub = jar
            .cookie_header_for(
                &app,
                "/",
                CookieRequestContext::subresource(Some(&other_site), false),
                NOW,
            )
            .unwrap()
            .unwrap();
        assert_eq!(cross_sub.as_str(), "none_c=3");
    }

    #[test]
    fn cookie_header_16kib_overflow_fails_loud() {
        let big_val = "a".repeat(5000);
        let json = serde_json::json!({
            "cookies": [
                {"name": "c1", "value": big_val, "domain": "app.example.com", "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"},
                {"name": "c2", "value": big_val, "domain": "app.example.com", "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"},
                {"name": "c3", "value": big_val, "domain": "app.example.com", "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"},
                {"name": "c4", "value": big_val, "domain": "app.example.com", "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"}
            ]
        });
        let pin = CookieDomainPin::parse("app.example.com").unwrap();
        let jar =
            PinnedCookieJar::from_json_bytes_at(&serde_json::to_vec(&json).unwrap(), pin, NOW)
                .unwrap();
        let app = origin("https://app.example.com");
        assert!(matches!(
            jar.cookie_header_for(&app, "/", CookieRequestContext::top_level(None, false), NOW),
            Err(StorageStateError::CookieHeaderTooLarge { .. })
        ));
    }

    #[test]
    fn set_cookie_rotation_and_deletion_follow_rfc6265() {
        let json = serde_json::json!({
            "cookies": [{
                "name": "sid", "value": "old", "domain": "app.example.com",
                "path": "/", "expires": FUTURE, "secure": true, "sameSite": "Lax"
            }]
        });
        let pin = CookieDomainPin::parse("app.example.com").unwrap();
        let mut jar =
            PinnedCookieJar::from_json_bytes_at(&serde_json::to_vec(&json).unwrap(), pin, NOW)
                .unwrap();
        let app = origin("https://app.example.com");

        // Rotate existing cookie + set new default-path cookie + ignore off-pin + ignore Partitioned.
        jar.apply_set_cookie_headers(
            &app,
            "/portal/dashboard",
            &[
                "sid=rotated; Path=/; Secure; HttpOnly; Max-Age=3600",
                "csrf=tok123; Secure",
                "evil=1; Domain=example.com; Secure",
                "chips=1; Path=/; Secure; Partitioned",
            ],
            NOW,
        );
        let hdr = jar
            .cookie_header_for(
                &app,
                "/portal/settings",
                CookieRequestContext::top_level(None, false),
                NOW + 10.0,
            )
            .unwrap()
            .unwrap();
        assert_eq!(hdr.as_str(), "csrf=tok123; sid=rotated");

        // Delete sid via Max-Age=0 (takes precedence over future Expires).
        jar.apply_set_cookie_headers(
            &app,
            "/",
            &["sid=gone; Path=/; Max-Age=0; Expires=Wed, 01 Jan 2099 00:00:00 GMT; Secure"],
            NOW + 20.0,
        );
        let hdr_after = jar
            .cookie_header_for(
                &app,
                "/portal/settings",
                CookieRequestContext::top_level(None, false),
                NOW + 20.0,
            )
            .unwrap()
            .unwrap();
        assert_eq!(hdr_after.as_str(), "csrf=tok123");
        // Valued Partitioned=1 rejected, case-insensitive __host- without
        // explicit Path=/ rejected, and malformed UTF-8 Expires never panics.
        jar.apply_set_cookie_headers(
            &app,
            "/",
            &[
                "p2=1; Path=/; Secure; Partitioned=1",
                "__host-bad=1; Secure",
                "utf8_date=1; Path=/; Secure; Expires=Thu, 01 \u{FFFD} 2099 00:00:00 GMT",
            ],
            NOW + 25.0,
        );
        let hdr_extra = jar
            .cookie_header_for(
                &app,
                "/",
                CookieRequestContext::top_level(None, false),
                NOW + 25.0,
            )
            .unwrap()
            .unwrap();
        assert!(!hdr_extra.as_str().contains("p2="));
        assert!(!hdr_extra.as_str().contains("__host-bad="));
        assert!(hdr_extra.as_str().contains("utf8_date=1"));
    }

    #[test]
    fn bounded_reader_rejects_oversized_input() {
        let huge = vec![b' '; MAX_STORAGE_STATE_BYTES + 1];
        assert!(matches!(
            read_storage_state_reader(Cursor::new(huge)),
            Err(StorageStateError::InputTooLarge { .. })
        ));
    }

    #[test]
    fn unix_file_reader_enforces_no_symlink_no_fifo_and_0600_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = Path::new("/tmp").join(format!("pleb-t-{}-ss-hygiene", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let good_file = dir.join("state.json");
        std::fs::write(&good_file, b"{}").unwrap();
        std::fs::set_permissions(&good_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_storage_state_path(&good_file).is_ok());

        // 0644 rejected.
        let loose_file = dir.join("loose.json");
        std::fs::write(&loose_file, b"{}").unwrap();
        std::fs::set_permissions(&loose_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            read_storage_state_path(&loose_file),
            Err(StorageStateError::InsecurePermissions { .. })
        ));

        // Symlink rejected (O_NOFOLLOW -> ELOOP).
        let link = dir.join("link.json");
        symlink(&good_file, &link).unwrap();
        assert!(matches!(
            read_storage_state_path(&link),
            Err(StorageStateError::FileOpen(_))
        ));

        // FIFO rejected without blocking (O_NONBLOCK + !is_file()).
        let fifo = dir.join("pipe.json");
        let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0);
        assert!(matches!(
            read_storage_state_path(&fifo),
            Err(StorageStateError::NotRegularFile)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_formatting_redacts_secrets() {
        let json = serde_json::json!({
            "cookies": [{
                "name": "sid", "value": "SUPER_SECRET_SENTINEL_999", "domain": "app.example.com",
                "path": "/", "expires": -1, "secure": true, "sameSite": "Lax"
            }],
            "origins": [{
                "origin": "https://app.example.com",
                "localStorage": [{"name": "tok", "value": "LOCAL_STORAGE_SECRET_888"}]
            }]
        });
        let pin = CookieDomainPin::parse("app.example.com").unwrap();
        let jar =
            PinnedCookieJar::from_json_bytes_at(&serde_json::to_vec(&json).unwrap(), pin, NOW)
                .unwrap();
        let app = origin("https://app.example.com");
        let hdr = jar
            .cookie_header_for(&app, "/", CookieRequestContext::top_level(None, false), NOW)
            .unwrap()
            .unwrap();
        let dbg_all = format!(
            "{:?} {:?} {:?} {:?}",
            jar,
            hdr,
            jar.cdp_cookies(NOW),
            jar.local_storage_for(&app)
        );
        assert!(!dbg_all.contains("SUPER_SECRET_SENTINEL_999"));
        assert!(!dbg_all.contains("LOCAL_STORAGE_SECRET_888"));
    }

    #[test]
    fn import_preserves_explicit_localhost_port_80_local_storage_origin() {
        let json = serde_json::json!({
            "cookies": [],
            "origins": [{
                "origin": "http://localhost:80",
                "localStorage": [{ "name": "theme", "value": "dark" }]
            }]
        });
        let pin = CookieDomainPin::parse("localhost").unwrap();
        let jar =
            PinnedCookieJar::from_json_bytes_at(&serde_json::to_vec(&json).unwrap(), pin, NOW)
                .unwrap();
        let origin =
            CanonicalOrigin::from_url(&Url::parse("http://localhost:80").unwrap()).unwrap();
        let entries = jar
            .local_storage_for(&origin)
            .expect("expected localhost:80 localStorage");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "theme");
        assert_eq!(entries[0].value.as_str(), "dark");
    }

    #[test]
    fn cookie_header_reader_parses_pins_and_validates_strictly() {
        // 1. Domain pin: optional Cookie: prefix, trailing semicolon, '=' in base64 value, Secure + Lax.
        let pin = CookieDomainPin::parse("example.com").unwrap();
        let jar = PinnedCookieJar::from_cookie_header_reader(
            "  Cookie: sid=tok==; __Host-csrf=hval; __Secure-pref=1;  \r\n".as_bytes(),
            pin,
        )
        .unwrap();
        assert_eq!(jar.cookie_count(), 3);
        let apex = origin("https://example.com");
        let sub = origin("https://app.example.com");
        let http_apex = origin("http://example.com");
        let off_pin = origin("https://evil.org");

        let apex_hdr = jar
            .cookie_header_for(
                &apex,
                "/dash",
                CookieRequestContext::top_level(None, false),
                NOW,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            apex_hdr.as_str(),
            "sid=tok==; __Host-csrf=hval; __Secure-pref=1"
        );
        assert!(!format!("{apex_hdr:?}").contains("tok=="));

        // __Host- cookie is host-only (withheld from subdomains), regular + __Secure- sent to subdomain.
        let sub_hdr = jar
            .cookie_header_for(
                &sub,
                "/dash",
                CookieRequestContext::top_level(None, false),
                NOW,
            )
            .unwrap()
            .unwrap();
        assert_eq!(sub_hdr.as_str(), "sid=tok==; __Secure-pref=1");

        // Never sent over HTTP on non-localhost or off-pin.
        assert!(jar
            .cookie_header_for(
                &http_apex,
                "/",
                CookieRequestContext::top_level(None, false),
                NOW
            )
            .unwrap()
            .is_none());
        assert!(jar
            .cookie_header_for(
                &off_pin,
                "/",
                CookieRequestContext::top_level(None, false),
                NOW
            )
            .unwrap()
            .is_none());

        // 2. Localhost pin: allows HTTP localhost:<port> with host_only=true, secure=false; rejects __Host-/__Secure-.
        let local_pin = CookieDomainPin::parse("localhost").unwrap();
        let local_jar = PinnedCookieJar::from_cookie_header_reader(
            "cookie: a=1; b=2\n".as_bytes(),
            local_pin.clone(),
        )
        .unwrap();
        let local_origin =
            CanonicalOrigin::from_url(&Url::parse("http://localhost:8080").unwrap()).unwrap();
        assert_eq!(
            local_jar
                .cookie_header_for(
                    &local_origin,
                    "/app",
                    CookieRequestContext::top_level(None, false),
                    NOW,
                )
                .unwrap()
                .unwrap()
                .as_str(),
            "a=1; b=2"
        );
        for prefix_hdr in [
            "__Host-sid=1",
            "__Secure-sid=1",
            "__host-sid=1",
            "__SECURE-sid=1",
        ] {
            let err = PinnedCookieJar::from_cookie_header_reader(
                prefix_hdr.as_bytes(),
                local_pin.clone(),
            )
            .unwrap_err();
            assert!(
                matches!(err, StorageStateError::InvalidCookie(ref msg) if msg.contains("HTTPS")),
                "expected HTTPS prefix refusal for {prefix_hdr}, got {err:?}"
            );
        }

        // 3. Rejects empty, malformed, embedded CR/LF/control chars, duplicates, oversized value, oversized input, >128 cookies.
        let pin = CookieDomainPin::parse("example.com").unwrap();
        for empty in ["", "   \r\n", "Cookie:   ", "Cookie: ; ; "] {
            assert!(
                matches!(
                    PinnedCookieJar::from_cookie_header_reader(empty.as_bytes(), pin.clone()),
                    Err(StorageStateError::NoUsableCookies { .. })
                ),
                "expected NoUsableCookies for {empty:?}"
            );
        }
        for invalid in [
            "a=1\nb=2",
            "a=1\r\nX-Inject: 1",
            "a=1\x00",
            "a=1\x1b[31m",
            "no_equals_sign",
            "=novalue",
            "bad name=1",
            "a=bad value",
            "a=1; ; b=2",
        ] {
            assert!(
                matches!(
                    PinnedCookieJar::from_cookie_header_reader(invalid.as_bytes(), pin.clone()),
                    Err(StorageStateError::InvalidCookie(_))
                ),
                "expected InvalidCookie for {invalid:?}"
            );
        }
        assert!(matches!(
            PinnedCookieJar::from_cookie_header_reader(b"a=1; a=2".as_slice(), pin.clone()),
            Err(StorageStateError::DuplicateCookieIdentity)
        ));
        let long_val = format!("a={}", "x".repeat(4097));
        assert!(matches!(
            PinnedCookieJar::from_cookie_header_reader(long_val.as_bytes(), pin.clone()),
            Err(StorageStateError::InvalidCookie(_))
        ));
        let too_large = "a=".to_string() + &"x".repeat(MAX_COOKIE_HEADER_BYTES);
        assert!(matches!(
            PinnedCookieJar::from_cookie_header_reader(too_large.as_bytes(), pin.clone()),
            Err(StorageStateError::InputTooLarge {
                limit: MAX_COOKIE_HEADER_BYTES
            })
        ));
        let too_many: String = (0..=MAX_PINNED_COOKIES)
            .map(|i| format!("c{i}=1"))
            .collect::<Vec<_>>()
            .join("; ");
        assert!(matches!(
            PinnedCookieJar::from_cookie_header_reader(too_many.as_bytes(), pin.clone()),
            Err(StorageStateError::TooManyPinnedCookies {
                limit: MAX_PINNED_COOKIES
            })
        ));
        // Tight `;`-packed input within raw byte limit that overflows MAX_COOKIE_HEADER_BYTES when normalized with `"; "`.
        let packed = format!(
            "c0={};c1={};c2={};c3={};c4={}",
            "a".repeat(4090),
            "b".repeat(4090),
            "c".repeat(4090),
            "d".repeat(4090),
            "e".repeat(5)
        );
        assert_eq!(packed.len(), MAX_COOKIE_HEADER_BYTES);
        assert!(matches!(
            PinnedCookieJar::from_cookie_header_reader(packed.as_bytes(), pin),
            Err(StorageStateError::CookieHeaderTooLarge {
                limit: MAX_COOKIE_HEADER_BYTES,
                ..
            })
        ));
    }
}
