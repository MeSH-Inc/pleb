use anyhow::{bail, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};
use std::path::Path;
use std::sync::atomic::{compiler_fence, Ordering};

pub mod bundle;
mod files;
pub mod storage_state;

/// Isolated, invocation-owned state for domain-pinned `--storage-state`
/// authenticated sessions.
pub struct AuthenticatedSession {
    pub jar: std::sync::Mutex<storage_state::PinnedCookieJar>,
    pub output_dir: Option<std::path::PathBuf>,
}

impl fmt::Debug for AuthenticatedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticatedSession")
            .field("output_dir", &self.output_dir)
            .finish_non_exhaustive()
    }
}

impl AuthenticatedSession {
    pub fn new(
        jar: storage_state::PinnedCookieJar,
        output_dir: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            jar: std::sync::Mutex::new(jar),
            output_dir,
        }
    }
}

/// Returns only the normalized `scheme://host[:port]` origin for allowlisted
/// authenticated diagnostics (stripping paths, queries, fragments, userinfo).
pub fn sanitize_diagnostic_origin(raw: &str) -> String {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| storage_state::CanonicalOrigin::from_url(&u).ok())
        .map(|o| o.serialized())
        .unwrap_or_else(|| "redacted-origin".to_string())
}

use files::{Access, CredentialDirectory, Record};

pub const MAX_SECRET_BYTES: usize = 4096;
const MAX_WEB_BOT_AUTH_AGENT_BYTES: usize = 512;

const KEYCHAIN_SERVICE: &str = "pleb";
const KEYCHAIN_VAULT_ACCOUNT: &str = "vault-key";
#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = 44;
#[cfg(target_os = "macos")]
const ERR_SEC_DUPLICATE_ITEM: i32 = 45;

const CREDENTIALS_FILE_NAME: &str = "credentials.json";
const VAULT_FILE_NAME: &str = "credentials.enc";
const CREDENTIALS_LOCK_NAME: &str = "credentials.lock";
const NO_KEYCHAIN_ENV: &str = "PLEB_NO_KEYCHAIN";
const VAULT_MAGIC: &[u8; 8] = b"PLEBVLT1";
const VAULT_NONCE_LEN: usize = 12;
const VAULT_KEY_LEN: usize = 32;
const VAULT_AAD: &[u8] = b"pleb-vault-v1";

/// Overwrites sensitive bytes in place with a compiler fence.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

fn zeroize_string(s: &mut str) {
    // SAFETY: Writing 0x00 bytes to a str's buffer keeps it valid UTF-8.
    let bytes = unsafe { s.as_bytes_mut() };
    zeroize_bytes(bytes);
}

pub(crate) struct ZeroizingBytes(pub(crate) Vec<u8>);

impl ZeroizingBytes {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for ZeroizingBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED_BYTES]")
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialProvider {
    Brave,
    Tavily,
    Serper,
    Exa,
    Firecrawl,
    Parallel,
    Searxng,
    WebBotAuthJwk,
    WebBotAuthAgent,
    CdpAccessClientId,
    CdpAccessClientSecret,
    CdpAccessHost,
}

impl CredentialProvider {
    pub const ALL: &'static [Self] = &[
        Self::Brave,
        Self::Tavily,
        Self::Serper,
        Self::Exa,
        Self::Firecrawl,
        Self::Parallel,
        Self::Searxng,
        Self::WebBotAuthJwk,
        Self::WebBotAuthAgent,
        Self::CdpAccessClientId,
        Self::CdpAccessClientSecret,
        Self::CdpAccessHost,
    ];

    pub const SEARCH_PROVIDERS: &'static [Self] = &[
        Self::Brave,
        Self::Tavily,
        Self::Serper,
        Self::Exa,
        Self::Firecrawl,
        Self::Parallel,
        Self::Searxng,
    ];

    pub const fn is_search_provider(self) -> bool {
        matches!(
            self,
            Self::Brave
                | Self::Tavily
                | Self::Serper
                | Self::Exa
                | Self::Firecrawl
                | Self::Parallel
                | Self::Searxng
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Brave => "brave",
            Self::Tavily => "tavily",
            Self::Serper => "serper",
            Self::Exa => "exa",
            Self::Firecrawl => "firecrawl",
            Self::Parallel => "parallel",
            Self::Searxng => "searxng",
            Self::WebBotAuthJwk => "web-bot-auth-jwk",
            Self::WebBotAuthAgent => "web-bot-auth-agent",
            Self::CdpAccessClientId => "cdp-access-client-id",
            Self::CdpAccessClientSecret => "cdp-access-client-secret",
            Self::CdpAccessHost => "cdp-access-host",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|p| p.as_str() == name)
    }

    pub const fn env_var(self) -> &'static str {
        match self {
            Self::Brave => "BRAVE_API_KEY",
            Self::Tavily => "TAVILY_API_KEY",
            Self::Serper => "SERPER_API_KEY",
            Self::Exa => "EXA_API_KEY",
            Self::Firecrawl => "FIRECRAWL_API_KEY",
            Self::Parallel => "PARALLEL_API_KEY",
            Self::Searxng => "SEARXNG_URL",
            Self::WebBotAuthJwk => "PLEB_WEB_BOT_AUTH_JWK",
            Self::WebBotAuthAgent => "PLEB_WEB_BOT_AUTH_AGENT",
            Self::CdpAccessClientId => "PLEB_CDP_ACCESS_CLIENT_ID",
            Self::CdpAccessClientSecret => "PLEB_CDP_ACCESS_CLIENT_SECRET",
            Self::CdpAccessHost => "PLEB_CDP_ACCESS_HOST",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AgentIdentityStatus {
    pub web_bot_auth_enabled: bool,
    pub jwk_configured: bool,
    pub jwk_source: Option<CredentialSource>,
    pub agent_configured: bool,
    pub agent_source: Option<CredentialSource>,
    pub keyid: Option<String>,
    pub status_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CdpAccessStatus {
    pub configured: bool,
    pub client_id_configured: bool,
    pub client_id_source: Option<CredentialSource>,
    pub client_secret_configured: bool,
    pub client_secret_source: Option<CredentialSource>,
    pub host_configured: bool,
    pub host_source: Option<CredentialSource>,
    pub access_host: Option<String>,
    pub status_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Environment,
    Bundle,
    Keychain,
    File,
}

impl CredentialSource {
    pub const ALL: [Self; 4] = [Self::Environment, Self::Bundle, Self::Keychain, Self::File];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum CredentialStorage {
    #[default]
    Auto,
    Keychain,
    File,
}

pub struct ResolvedCredential {
    pub provider: CredentialProvider,
    pub value: SecretString,
    pub source: CredentialSource,
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("provider", &self.provider)
            .field("value", &self.value)
            .field("source", &self.source)
            .finish()
    }
}

pub fn scrub_sensitive_env(cmd: &mut std::process::Command) {
    for provider in CredentialProvider::ALL {
        cmd.env_remove(provider.env_var());
    }
    cmd.env_remove(bundle::BUNDLE_ENV);
    cmd.env_remove("PLEB_CDP_URL");
    for proxy_var in [
        "PLEB_PROXY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env_remove(proxy_var);
    }
}

/// Names the environment variable that currently supplies `provider` and therefore shadows any
/// stored credential: the provider's own variable, or the `PLEB_CREDENTIALS` bundle.
pub fn environment_override(provider: CredentialProvider) -> Result<Option<&'static str>> {
    if std::env::var(provider.env_var()).is_ok_and(|v| !v.trim().is_empty()) {
        return Ok(Some(provider.env_var()));
    }
    let bundled =
        bundle::bundle_from_env()?.is_some_and(|map| map.0.contains_key(provider.as_str()));
    Ok(bundled.then_some(bundle::BUNDLE_ENV))
}

fn trim_secret_edges(raw: &str) -> &str {
    raw.trim_matches([' ', '\r', '\n'])
}

/// Compute the RFC 7638 JWK thumbprint for an Ed25519 public key (`x` coordinate bytes).
pub fn ed25519_jwk_thumbprint(x_bytes: &[u8; 32]) -> String {
    let x_b64 = URL_SAFE_NO_PAD.encode(x_bytes);
    let canonical = format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{x_b64}"}}"#);
    let digest = ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes());
    URL_SAFE_NO_PAD.encode(digest.as_ref())
}

pub(crate) struct ValidatedEd25519Jwk {
    pub(crate) canonical_json: SecretString,
    pub(crate) key_id: String,
    pub(crate) keypair: Ed25519KeyPair,
}

#[derive(serde::Deserialize)]
struct RawEd25519Jwk {
    kty: String,
    crv: String,
    x: String,
    d: String,
}

impl Drop for RawEd25519Jwk {
    fn drop(&mut self) {
        zeroize_string(&mut self.kty);
        zeroize_string(&mut self.crv);
        zeroize_string(&mut self.x);
        zeroize_string(&mut self.d);
    }
}

pub(crate) fn parse_ed25519_jwk(raw: &str) -> Result<ValidatedEd25519Jwk> {
    let trimmed = raw.trim_matches([' ', '\t', '\r', '\n']);
    if trimmed.is_empty() {
        bail!("credential for web-bot-auth-jwk must not be empty");
    }
    if trimmed.len() > MAX_SECRET_BYTES {
        bail!(
            "credential for web-bot-auth-jwk exceeds maximum length of {} bytes",
            MAX_SECRET_BYTES
        );
    }
    if trimmed
        .bytes()
        .any(|b| !b.is_ascii() || (b.is_ascii_control() && !matches!(b, b'\n' | b'\r' | b'\t')))
    {
        bail!("credential for web-bot-auth-jwk contains invalid control or non-ASCII characters");
    }

    let parsed: RawEd25519Jwk = serde_json::from_str(trimmed).map_err(|_| {
        anyhow::anyhow!("invalid web-bot-auth-jwk: malformed or incomplete Ed25519 JWK JSON")
    })?;
    if parsed.kty != "OKP" || parsed.crv != "Ed25519" {
        bail!("invalid web-bot-auth-jwk: expected kty=\"OKP\" and crv=\"Ed25519\"");
    }

    let mut d_bytes = ZeroizingBytes(vec![0u8; 32]);
    let d_len = URL_SAFE_NO_PAD
        .decode_slice(parsed.d.as_bytes(), &mut d_bytes.0)
        .map_err(|_| anyhow::anyhow!("invalid web-bot-auth-jwk: d must be valid base64url"))?;
    if d_len != 32 {
        bail!("invalid web-bot-auth-jwk: d must decode to 32 bytes");
    }

    let mut x_bytes = [0u8; 32];
    let x_len = URL_SAFE_NO_PAD
        .decode_slice(parsed.x.as_bytes(), &mut x_bytes)
        .map_err(|_| anyhow::anyhow!("invalid web-bot-auth-jwk: x must be valid base64url"))?;
    if x_len != 32 {
        bail!("invalid web-bot-auth-jwk: x must decode to 32 bytes");
    }

    let keypair = Ed25519KeyPair::from_seed_and_public_key(&d_bytes.0, &x_bytes).map_err(|_| {
        anyhow::anyhow!("invalid web-bot-auth-jwk: Ed25519 keypair verification failed")
    })?;

    let d_canon = SecretString::new(URL_SAFE_NO_PAD.encode(&d_bytes.0));
    let x_canon = URL_SAFE_NO_PAD.encode(x_bytes);
    let canonical_json = SecretString::new(format!(
        r#"{{"crv":"Ed25519","d":"{}","kty":"OKP","x":"{}"}}"#,
        d_canon.as_str(),
        x_canon
    ));
    let key_id = ed25519_jwk_thumbprint(&x_bytes);

    Ok(ValidatedEd25519Jwk {
        canonical_json,
        key_id,
        keypair,
    })
}

fn validate_web_bot_auth_agent(trimmed: &str) -> Result<SecretString> {
    if trimmed.len() > MAX_WEB_BOT_AUTH_AGENT_BYTES {
        bail!(
            "credential for web-bot-auth-agent exceeds maximum length of {} bytes",
            MAX_WEB_BOT_AUTH_AGENT_BYTES
        );
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\\'))
    {
        bail!("invalid web-bot-auth-agent: URL contains disallowed whitespace or quote characters");
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| anyhow::anyhow!("invalid web-bot-auth-agent: must be a valid https URL"))?;
    if parsed.scheme() != "https" {
        bail!("invalid web-bot-auth-agent: scheme must be https");
    }
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        bail!("invalid web-bot-auth-agent: URL must include a host");
    };
    if crate::net_identity::is_local_or_private_host(host) {
        bail!("invalid web-bot-auth-agent: local or private hosts are not allowed");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("invalid web-bot-auth-agent: embedded userinfo credentials are not allowed");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("invalid web-bot-auth-agent: query strings and fragments are not allowed");
    }
    Ok(SecretString::new(trimmed.to_string()))
}

fn parse_nonzero_port(raw: &str) -> Result<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid cdp-access-host: port must be a valid TCP port");
    }
    let port: u16 = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid cdp-access-host: port out of range"))?;
    if port == 0 {
        bail!("invalid cdp-access-host: port must be non-zero");
    }
    Ok(port)
}

fn validate_cdp_access_host(trimmed: &str) -> Result<SecretString> {
    if trimmed.bytes().any(|b| {
        b.is_ascii_whitespace() || matches!(b, b'"' | b'\\' | b'/' | b'?' | b'#' | b'@' | b'*')
    }) {
        bail!("invalid cdp-access-host: must be a hostname or host:port without scheme, path, userinfo, or wildcard");
    }

    let (canonical_host, port) = if let Ok(ip) = trimmed.parse::<IpAddr>() {
        let host = match ip {
            IpAddr::V6(v6) => format!("[{v6}]"),
            IpAddr::V4(v4) => v4.to_string(),
        };
        (host, None)
    } else if let Some(rest_after_open) = trimmed.strip_prefix('[') {
        let Some((inside, rest)) = rest_after_open.split_once(']') else {
            bail!("invalid cdp-access-host: malformed IPv6 literal");
        };
        let v6: Ipv6Addr = inside
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid cdp-access-host: invalid IPv6 address"))?;
        let port = if rest.is_empty() {
            None
        } else if let Some(p_str) = rest.strip_prefix(':') {
            Some(parse_nonzero_port(p_str)?)
        } else {
            bail!("invalid cdp-access-host: unexpected characters after IPv6 literal");
        };
        (format!("[{v6}]"), port)
    } else {
        let (host_raw, port) = if let Some((h, p)) = trimmed.split_once(':') {
            if h.is_empty() || p.contains(':') {
                bail!("invalid cdp-access-host: malformed host:port");
            }
            (h, Some(parse_nonzero_port(p)?))
        } else {
            (trimmed, None)
        };
        let parsed = url::Url::parse(&format!("https://{host_raw}"))
            .map_err(|_| anyhow::anyhow!("invalid cdp-access-host: invalid hostname"))?;
        if parsed.path() != "/"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || parsed.port().is_some()
        {
            bail!("invalid cdp-access-host: invalid hostname");
        }
        let host = match parsed.host() {
            Some(url::Host::Domain(d)) => {
                if d.is_empty() || d.starts_with('.') || d.ends_with('.') || d.contains("..") {
                    bail!("invalid cdp-access-host: invalid hostname");
                }
                d.to_ascii_lowercase()
            }
            Some(url::Host::Ipv4(ip)) => ip.to_string(),
            Some(url::Host::Ipv6(ip)) => format!("[{ip}]"),
            None => bail!("invalid cdp-access-host: missing hostname"),
        };
        (host, port)
    };

    if crate::net_identity::is_local_or_private_host(&canonical_host) {
        bail!("invalid cdp-access-host: local or private hosts are not allowed");
    }

    let canonical = match port {
        Some(p) => format!("{canonical_host}:{p}"),
        None => canonical_host,
    };
    Ok(SecretString::new(canonical))
}

pub fn validate_credential(provider: CredentialProvider, raw: &str) -> Result<SecretString> {
    if provider == CredentialProvider::WebBotAuthJwk {
        return parse_ed25519_jwk(raw).map(|parsed| parsed.canonical_json);
    }

    let trimmed = trim_secret_edges(raw);
    if trimmed.is_empty() {
        bail!("credential for {} must not be empty", provider.as_str());
    }
    if trimmed.len() > MAX_SECRET_BYTES {
        bail!(
            "credential for {} exceeds maximum length of {} bytes",
            provider.as_str(),
            MAX_SECRET_BYTES
        );
    }
    if trimmed
        .bytes()
        .any(|b| !b.is_ascii() || b.is_ascii_control())
    {
        bail!(
            "credential for {} must contain printable ASCII characters only",
            provider.as_str()
        );
    }

    match provider {
        CredentialProvider::Searxng => {
            let parsed = url::Url::parse(trimmed).map_err(|_| {
                anyhow::anyhow!("invalid SEARXNG_URL: must be a valid http or https URL")
            })?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                bail!("invalid SEARXNG_URL: scheme must be http or https");
            }
            if parsed.host_str().is_none() {
                bail!("invalid SEARXNG_URL: URL must include a host");
            }
            if !parsed.username().is_empty() || parsed.password().is_some() {
                bail!("invalid SEARXNG_URL: embedded userinfo credentials are not allowed");
            }
            if parsed.query().is_some() || parsed.fragment().is_some() {
                bail!("invalid SEARXNG_URL: query strings and fragments are not allowed");
            }
            Ok(SecretString::new(trimmed.to_string()))
        }
        CredentialProvider::WebBotAuthAgent => validate_web_bot_auth_agent(trimmed),
        CredentialProvider::CdpAccessHost => validate_cdp_access_host(trimmed),
        CredentialProvider::CdpAccessClientId | CredentialProvider::CdpAccessClientSecret => {
            if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
                bail!(
                    "credential for {} must not contain whitespace",
                    provider.as_str()
                );
            }
            Ok(SecretString::new(trimmed.to_string()))
        }
        CredentialProvider::WebBotAuthJwk => unreachable!("handled above"),
        CredentialProvider::Brave
        | CredentialProvider::Tavily
        | CredentialProvider::Serper
        | CredentialProvider::Exa
        | CredentialProvider::Firecrawl
        | CredentialProvider::Parallel => Ok(SecretString::new(trimmed.to_string())),
    }
}

fn keychain_disabled() -> bool {
    crate::surface::env_flag_enabled(NO_KEYCHAIN_ENV)
}

fn keychain_enabled() -> bool {
    cfg!(target_os = "macos") && !keychain_disabled()
}

fn require_keychain_available() -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("keychain credential storage is only supported on macOS");
    }
    if keychain_disabled() {
        bail!("keychain credential storage is disabled by {NO_KEYCHAIN_ENV}=1");
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn encode_lowercase_hex(bytes: &[u8]) -> ZeroizingBytes {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    ZeroizingBytes(out)
}

#[cfg(any(target_os = "macos", test))]
fn decode_hex_vault_key(raw: &str) -> Result<ZeroizingBytes> {
    let trimmed = trim_secret_edges(raw);
    if trimmed.len() != VAULT_KEY_LEN * 2 {
        bail!("invalid credentials vault key in macOS Keychain: unexpected length");
    }
    let mut out = ZeroizingBytes(Vec::with_capacity(VAULT_KEY_LEN));
    for &[hi_b, lo_b] in trimmed.as_bytes().as_chunks::<2>().0 {
        let (Some(hi), Some(lo)) = (crate::hex_nibble(hi_b), crate::hex_nibble(lo_b)) else {
            bail!("invalid credentials vault key in macOS Keychain: malformed key encoding");
        };
        out.0.push((hi << 4) | lo);
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
const KEYCHAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The helper protocol is a single short command and at most one encoded key.
/// Both pipes are nonblocking. A stuck helper or inherited pipe cannot strand
/// a lookup, and stderr (which can echo secret input) never reaches diagnostics.
#[cfg(any(target_os = "macos", test))]
fn run_keychain_helper(
    command: &mut std::process::Command,
    input: Option<&[u8]>,
    timeout: std::time::Duration,
) -> Result<(std::process::ExitStatus, ZeroizingBytes)> {
    let started = std::time::Instant::now();
    let child = spawn_keychain_helper(command, input.is_some())?;
    collect_keychain_helper(child, input, started, timeout)
}

#[cfg(any(target_os = "macos", test))]
fn spawn_keychain_helper(
    command: &mut std::process::Command,
    write_stdin: bool,
) -> Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    command.env_clear();
    for name in ["HOME", "USER", "TMPDIR", "LANG"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .process_group(0)
        .stdin(if write_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| anyhow::anyhow!("failed to spawn Keychain helper: {err}"))
}

#[cfg(any(target_os = "macos", test))]
fn collect_keychain_helper(
    mut child: std::process::Child,
    input: Option<&[u8]>,
    started: std::time::Instant,
    timeout: std::time::Duration,
) -> Result<(std::process::ExitStatus, ZeroizingBytes)> {
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    fn nonblocking(pipe: &impl AsRawFd) -> std::io::Result<()> {
        // SAFETY: both fcntl calls borrow the fd for the duration of the call.
        let fd = pipe.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    const OUTPUT_LIMIT: u64 = 256;
    let mut stdout = ZeroizingBytes(Vec::with_capacity(OUTPUT_LIMIT as usize + 1));
    let status = (|| -> Result<_> {
        if let Some(input) = input {
            let mut pipe = child
                .stdin
                .take()
                .ok_or_else(|| anyhow::anyhow!("missing Keychain helper stdin"))?;
            nonblocking(&pipe)?;
            pipe.write_all(input)?;
        }
        let pipe = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing Keychain helper stdout"))?;
        nonblocking(&pipe)?;
        let mut output = pipe.take(OUTPUT_LIMIT + 1);
        let mut exited = None;
        loop {
            let drained = match output.read_to_end(&mut stdout.0) {
                Ok(_) => true,
                Err(err) if err.kind() == ErrorKind::WouldBlock => false,
                Err(err) => return Err(err.into()),
            };
            if output.limit() == 0 {
                bail!("Keychain helper output exceeded its limit");
            }
            if let Some(status) = exited {
                if !drained {
                    bail!("Keychain helper left its output pipe open");
                }
                return Ok(status);
            }
            exited = child.try_wait()?;
            if exited.is_none() {
                if started.elapsed() >= timeout {
                    bail!("Keychain helper timed out");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    })();
    if status.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
        // The unreaped child heads its own process group. Never signal a
        // recycled pid after try_wait has observed exit.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = child.kill();
        child.wait()?;
    }
    Ok((status?, stdout))
}

#[cfg(target_os = "macos")]
fn keychain_set_vault_key(key: &[u8]) -> Result<ZeroizingBytes> {
    if key.len() != VAULT_KEY_LEN {
        bail!("invalid credentials vault key length");
    }
    // Store the 32-byte key as 64 printable ASCII hex characters encoded into
    // `security -X` so `find-generic-password -w` always emits valid UTF-8.
    let key_ascii_hex = encode_lowercase_hex(key);
    let cmd_hex = encode_lowercase_hex(&key_ascii_hex.0);
    drop(key_ascii_hex);

    let mut cmd_buf = Vec::with_capacity(64 + cmd_hex.0.len());
    cmd_buf.extend_from_slice(b"add-generic-password -a ");
    cmd_buf.extend_from_slice(KEYCHAIN_VAULT_ACCOUNT.as_bytes());
    cmd_buf.extend_from_slice(b" -s ");
    cmd_buf.extend_from_slice(KEYCHAIN_SERVICE.as_bytes());
    cmd_buf.extend_from_slice(b" -X ");
    cmd_buf.extend_from_slice(&cmd_hex.0);
    cmd_buf.push(b'\n');
    let cmd_buf = ZeroizingBytes(cmd_buf);
    drop(cmd_hex);

    let (status, _) = run_keychain_helper(
        std::process::Command::new("/usr/bin/security").args(["-q", "-i"]),
        Some(&cmd_buf.0),
        KEYCHAIN_TIMEOUT,
    )?;
    drop(cmd_buf);
    if status.success() {
        return Ok(ZeroizingBytes(key.to_vec()));
    }
    if status.code() == Some(ERR_SEC_DUPLICATE_ITEM) {
        return keychain_get_vault_key()?.ok_or_else(|| {
            anyhow::anyhow!("macOS Keychain vault key disappeared after concurrent creation")
        });
    }
    bail!(
        "failed to store {KEYCHAIN_VAULT_ACCOUNT} in macOS Keychain (exit {:?})",
        status.code()
    )
}

#[cfg(target_os = "macos")]
fn keychain_get_vault_key() -> Result<Option<ZeroizingBytes>> {
    let (status, stdout_buf) = run_keychain_helper(
        std::process::Command::new("/usr/bin/security").args([
            "find-generic-password",
            "-a",
            KEYCHAIN_VAULT_ACCOUNT,
            "-s",
            KEYCHAIN_SERVICE,
            "-w",
        ]),
        None,
        KEYCHAIN_TIMEOUT,
    )?;

    if status.success() {
        let raw = std::str::from_utf8(&stdout_buf.0).map_err(|_| {
            anyhow::anyhow!("macOS Keychain entry for {KEYCHAIN_VAULT_ACCOUNT} is not valid UTF-8")
        })?;
        return decode_hex_vault_key(raw).map(Some);
    }

    if status.code() == Some(ERR_SEC_ITEM_NOT_FOUND) {
        return Ok(None);
    }

    bail!(
        "failed to read {KEYCHAIN_VAULT_ACCOUNT} in macOS Keychain (exit {:?})",
        status.code()
    )
}

#[cfg(not(target_os = "macos"))]
fn keychain_get_vault_key() -> Result<Option<ZeroizingBytes>> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
fn keychain_set_vault_key(_key: &[u8]) -> Result<ZeroizingBytes> {
    require_keychain_available()?;
    unreachable!("require_keychain_available always errors off macOS")
}

trait VaultKeyStore {
    fn get_key(&self) -> Result<Option<ZeroizingBytes>>;

    /// Atomically install the candidate if absent and return the stored key.
    fn create_key_if_absent(&self, candidate: &[u8]) -> Result<ZeroizingBytes>;

    fn get_or_create_key(&self) -> Result<ZeroizingBytes> {
        if let Some(existing) = self.get_key()? {
            return Ok(existing);
        }
        let mut candidate = ZeroizingBytes(vec![0u8; VAULT_KEY_LEN]);
        SystemRandom::new()
            .fill(&mut candidate.0)
            .map_err(|_| anyhow::anyhow!("failed to generate credentials vault master key"))?;
        self.create_key_if_absent(&candidate.0)
    }
}

struct SystemKeychainStore;

impl VaultKeyStore for SystemKeychainStore {
    fn get_key(&self) -> Result<Option<ZeroizingBytes>> {
        keychain_get_vault_key()
    }

    fn create_key_if_absent(&self, candidate: &[u8]) -> Result<ZeroizingBytes> {
        keychain_set_vault_key(candidate)
    }
}

struct ZeroizingCredentialMap(BTreeMap<String, String>);

impl ZeroizingCredentialMap {
    fn set_many(&mut self, credentials: &[(CredentialProvider, &SecretString)]) {
        for (provider, secret) in credentials {
            if let Some(previous) = self
                .0
                .insert(provider.as_str().to_string(), secret.as_str().to_string())
            {
                drop(SecretString::new(previous));
            }
        }
    }
}

impl fmt::Debug for ZeroizingCredentialMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl Drop for ZeroizingCredentialMap {
    fn drop(&mut self) {
        for value in self.0.values_mut() {
            zeroize_string(value);
        }
    }
}

fn read_credentials_map_locked(
    dir: &CredentialDirectory<'_>,
) -> Result<(ZeroizingCredentialMap, bool)> {
    let Some(raw_bytes) = dir.read(Record::File)? else {
        return Ok((ZeroizingCredentialMap(BTreeMap::new()), false));
    };
    let parsed: BTreeMap<String, String> = serde_json::from_slice(&raw_bytes.0).map_err(|err| {
        anyhow::anyhow!(
            "corrupt credentials file {}: invalid JSON ({err})",
            dir.diagnostic_path(Record::File).display()
        )
    })?;
    Ok((ZeroizingCredentialMap(parsed), true))
}

fn write_credentials_map_locked(
    dir: &CredentialDirectory<'_>,
    map: &BTreeMap<String, String>,
) -> Result<()> {
    let mut json_bytes = ZeroizingBytes(serde_json::to_vec_pretty(map)?);
    json_bytes.0.push(b'\n');
    dir.write(Record::File, &json_bytes.0)
}

fn seal_vault_map(map: &BTreeMap<String, String>, key: &[u8]) -> Result<ZeroizingBytes> {
    if key.len() != VAULT_KEY_LEN {
        bail!("invalid credentials vault key length");
    }
    let unbound = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| anyhow::anyhow!("failed to initialize credentials vault cipher"))?;
    let aead_key = LessSafeKey::new(unbound);

    let mut nonce_bytes = [0u8; VAULT_NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| anyhow::anyhow!("failed to generate credentials vault nonce"))?;

    let body_start = VAULT_MAGIC.len() + VAULT_NONCE_LEN;
    let mut out = ZeroizingBytes(Vec::with_capacity(body_start + 256 + AES_256_GCM.tag_len()));
    out.0.extend_from_slice(VAULT_MAGIC);
    out.0.extend_from_slice(&nonce_bytes);
    serde_json::to_writer(&mut out.0, map)
        .map_err(|_| anyhow::anyhow!("failed to serialize credentials vault"))?;

    let tag = aead_key
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(VAULT_AAD),
            &mut out.0[body_start..],
        )
        .map_err(|_| anyhow::anyhow!("failed to encrypt credentials vault"))?;
    out.0.extend_from_slice(tag.as_ref());
    Ok(out)
}

fn open_vault_map(
    vault_path: &Path,
    raw: &mut ZeroizingBytes,
    key: &[u8],
) -> Result<ZeroizingCredentialMap> {
    if key.len() != VAULT_KEY_LEN {
        bail!("invalid credentials vault key length");
    }
    let min_len = VAULT_MAGIC.len() + VAULT_NONCE_LEN + AES_256_GCM.tag_len();
    if raw.0.len() < min_len || &raw.0[..VAULT_MAGIC.len()] != VAULT_MAGIC {
        bail!(
            "corrupt credentials vault {}: unrecognized format",
            vault_path.display()
        );
    }
    let mut nonce_bytes = [0u8; VAULT_NONCE_LEN];
    nonce_bytes.copy_from_slice(&raw.0[VAULT_MAGIC.len()..VAULT_MAGIC.len() + VAULT_NONCE_LEN]);
    let body_start = VAULT_MAGIC.len() + VAULT_NONCE_LEN;

    let unbound = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| anyhow::anyhow!("failed to initialize credentials vault cipher"))?;
    let aead_key = LessSafeKey::new(unbound);
    let plaintext = aead_key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(VAULT_AAD),
            &mut raw.0[body_start..],
        )
        .map_err(|_| {
            anyhow::anyhow!(
                "failed to decrypt credentials vault {}: authentication error or mismatched vault key",
                vault_path.display()
            )
        })?;

    let parsed: BTreeMap<String, String> = serde_json::from_slice(plaintext).map_err(|_| {
        anyhow::anyhow!(
            "corrupt credentials vault {}: invalid JSON payload",
            vault_path.display()
        )
    })?;
    Ok(ZeroizingCredentialMap(parsed))
}

fn require_vault_key(vault_path: &Path, store: &dyn VaultKeyStore) -> Result<ZeroizingBytes> {
    store.get_key()?.ok_or_else(|| {
        anyhow::anyhow!(
            "credentials vault {} exists but macOS Keychain master key \"{KEYCHAIN_VAULT_ACCOUNT}\" (service \"{KEYCHAIN_SERVICE}\") is missing",
            vault_path.display()
        )
    })
}

fn read_vault_map_locked(
    dir: &CredentialDirectory<'_>,
    store: &dyn VaultKeyStore,
) -> Result<Option<ZeroizingCredentialMap>> {
    let Some(mut raw_bytes) = dir.read(Record::Vault)? else {
        return Ok(None);
    };
    let vault_path = dir.diagnostic_path(Record::Vault);
    let key = require_vault_key(&vault_path, store)?;
    open_vault_map(&vault_path, &mut raw_bytes, &key.0).map(Some)
}

fn vault_delete_with_store(
    state_dir: &Path,
    provider: CredentialProvider,
    store: &dyn VaultKeyStore,
) -> Result<bool> {
    let Some(dir) = CredentialDirectory::existing(state_dir, Access::Write)? else {
        return Ok(false);
    };
    let Some(mut raw_bytes) = dir.read(Record::Vault)? else {
        return Ok(false);
    };
    let vault_path = dir.diagnostic_path(Record::Vault);
    let key = require_vault_key(&vault_path, store)?;
    let mut map = open_vault_map(&vault_path, &mut raw_bytes, &key.0)?;
    let Some(removed_val) = map.0.remove(provider.as_str()) else {
        return Ok(false);
    };
    drop(SecretString::new(removed_val));
    if map.0.is_empty() {
        dir.remove_vault()?;
    } else {
        let sealed = seal_vault_map(&map.0, &key.0)?;
        dir.write(Record::Vault, &sealed.0)?;
    }
    Ok(true)
}

fn file_delete(state_dir: &Path, provider: CredentialProvider) -> Result<bool> {
    let Some(dir) = CredentialDirectory::existing(state_dir, Access::Write)? else {
        return Ok(false);
    };
    let (mut map, existed) = read_credentials_map_locked(&dir)?;
    if !existed {
        return Ok(false);
    }
    let Some(removed_val) = map.0.remove(provider.as_str()) else {
        return Ok(false);
    };
    drop(SecretString::new(removed_val));
    write_credentials_map_locked(&dir, &map.0)?;
    Ok(true)
}

fn resolve_env_provider(provider: CredentialProvider) -> Option<Result<ResolvedCredential>> {
    let raw = std::env::var(provider.env_var()).ok()?;
    let raw = SecretString::new(raw);
    let is_blank = if provider == CredentialProvider::WebBotAuthJwk {
        raw.as_str()
            .trim_matches([' ', '\t', '\r', '\n'])
            .is_empty()
    } else {
        trim_secret_edges(raw.as_str()).is_empty()
    };
    if is_blank {
        return None;
    }
    Some(
        validate_credential(provider, raw.as_str()).map(|value| ResolvedCredential {
            provider,
            value,
            source: CredentialSource::Environment,
        }),
    )
}

pub type ProviderResolution = (CredentialProvider, Result<Option<ResolvedCredential>>);

fn populate_from_map(
    slots: &mut [ProviderResolution],
    unresolved_indices: &mut Vec<usize>,
    map: &mut BTreeMap<String, String>,
    source: CredentialSource,
) {
    let mut still_unresolved = Vec::with_capacity(unresolved_indices.len());
    for &idx in unresolved_indices.iter() {
        let provider = slots[idx].0;
        if let Some(raw) = map.remove(provider.as_str()) {
            let raw = SecretString::new(raw);
            let res = validate_credential(provider, raw.as_str()).map(|value| {
                Some(ResolvedCredential {
                    provider,
                    value,
                    source,
                })
            });
            slots[idx] = (provider, res);
        } else {
            still_unresolved.push(idx);
        }
    }
    *unresolved_indices = still_unresolved;
}

fn resolve_provider_results_with_store(
    state_dir: &Path,
    providers: &[CredentialProvider],
    vault_store: Option<&dyn VaultKeyStore>,
) -> Result<Vec<ProviderResolution>> {
    let mut slots: Vec<ProviderResolution> = Vec::with_capacity(providers.len());
    let mut unresolved_indices = Vec::new();
    let mut seen = HashSet::with_capacity(providers.len());

    for &provider in providers {
        if !seen.insert(provider) {
            continue;
        }
        let idx = slots.len();
        if let Some(env_res) = resolve_env_provider(provider) {
            slots.push((provider, env_res.map(Some)));
        } else {
            slots.push((provider, Ok(None)));
            unresolved_indices.push(idx);
        }
    }

    if !unresolved_indices.is_empty() {
        if let Some(mut bundle_map) = bundle::bundle_from_env()? {
            populate_from_map(
                &mut slots,
                &mut unresolved_indices,
                &mut bundle_map.0,
                CredentialSource::Bundle,
            );
        }
    }

    if !unresolved_indices.is_empty() {
        let Some(dir) = CredentialDirectory::existing(state_dir, Access::Read)? else {
            return Ok(slots);
        };
        if let Some(store) = vault_store {
            if let Some(mut vault_map) = read_vault_map_locked(&dir, store)? {
                populate_from_map(
                    &mut slots,
                    &mut unresolved_indices,
                    &mut vault_map.0,
                    CredentialSource::Keychain,
                );
            }
        }
        if !unresolved_indices.is_empty() {
            let (mut file_map, existed) = read_credentials_map_locked(&dir)?;
            if existed {
                populate_from_map(
                    &mut slots,
                    &mut unresolved_indices,
                    &mut file_map.0,
                    CredentialSource::File,
                );
            }
        }
    }

    Ok(slots)
}

/// Public output returned by [`init_web_bot_auth`], omitting private key material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebBotAuthInitResult {
    pub keyid: String,
    pub agent_url: String,
    pub directory_url: String,
    pub jwk_source: CredentialSource,
    pub agent_source: CredentialSource,
    pub public_jwk: serde_json::Value,
    pub directory_json: serde_json::Value,
}

/// Generates an Ed25519 Web Bot Auth identity, stores the private JWK and agent URL, and returns the public directory payload.
pub fn init_web_bot_auth(
    state_dir: &Path,
    agent_url: &str,
    storage: CredentialStorage,
    force: bool,
) -> Result<WebBotAuthInitResult> {
    let validated_agent = validate_credential(CredentialProvider::WebBotAuthAgent, agent_url)?;

    let mut dir_parsed = url::Url::parse(validated_agent.as_str())?;
    dir_parsed.set_path("/.well-known/http-message-signatures-directory");
    dir_parsed.set_query(None);
    dir_parsed.set_fragment(None);
    let directory_url = dir_parsed.to_string();

    let mut seed = ZeroizingBytes(vec![0u8; 32]);
    let rng = SystemRandom::new();
    rng.fill(&mut seed.0)
        .map_err(|_| anyhow::anyhow!("system CSPRNG failed while generating Ed25519 seed"))?;
    let keypair = Ed25519KeyPair::from_seed_unchecked(&seed.0)
        .map_err(|_| anyhow::anyhow!("failed to build Ed25519 keypair from generated seed"))?;
    let x_bytes: [u8; 32] = keypair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| anyhow::anyhow!("unexpected Ed25519 public key length"))?;

    let d_b64 = SecretString::new(URL_SAFE_NO_PAD.encode(&seed.0));
    let x_b64 = URL_SAFE_NO_PAD.encode(x_bytes);
    let private_jwk = SecretString::new(format!(
        r#"{{"crv":"Ed25519","d":"{}","kty":"OKP","x":"{}"}}"#,
        d_b64.as_str(),
        x_b64
    ));
    let keyid = ed25519_jwk_thumbprint(&x_bytes);

    let source = set_credentials_atomic(
        state_dir,
        &[
            (CredentialProvider::WebBotAuthJwk, &private_jwk),
            (CredentialProvider::WebBotAuthAgent, &validated_agent),
        ],
        storage,
        CredentialWrite::Initialize { force },
    )?;

    let public_jwk = serde_json::json!({
        "kty": "OKP",
        "crv": "Ed25519",
        "x": x_b64,
        "kid": keyid,
        "use": "sig",
        "alg": "EdDSA",
    });
    let directory_json = serde_json::json!({
        "keys": [public_jwk.clone()]
    });

    Ok(WebBotAuthInitResult {
        keyid,
        agent_url: validated_agent.as_str().to_string(),
        directory_url,
        jwk_source: source,
        agent_source: source,
        public_jwk,
        directory_json,
    })
}

fn resolve_with_system_store(
    state_dir: &Path,
    providers: &[CredentialProvider],
) -> Result<Vec<ProviderResolution>> {
    let sys_store = SystemKeychainStore;
    let vault_store: Option<&dyn VaultKeyStore> = keychain_enabled().then_some(&sys_store);
    resolve_provider_results_with_store(state_dir, providers, vault_store)
}

pub fn resolve_credential(
    state_dir: &Path,
    provider: CredentialProvider,
) -> Result<Option<ResolvedCredential>> {
    let mut results = resolve_with_system_store(state_dir, &[provider])?;
    match results.pop() {
        Some((_, res)) => res,
        None => Ok(None),
    }
}

pub fn set_credential(
    state_dir: &Path,
    provider: CredentialProvider,
    secret: &str,
    storage: CredentialStorage,
) -> Result<CredentialSource> {
    let validated = validate_credential(provider, secret)?;
    set_credentials_atomic(
        state_dir,
        &[(provider, &validated)],
        storage,
        CredentialWrite::Replace,
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportedEnvEntry {
    pub provider: &'static str,
    pub env_var: &'static str,
    pub status: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportEnvReport {
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<CredentialSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported: Vec<ImportedEnvEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<ImportedEnvEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_set: Vec<&'static str>,
}

/// Sweeps currently exported search-provider environment variables directly into the local
/// Keychain vault or `0o600` credentials file in one atomic write, without echoing secret values.
pub fn import_search_env_credentials(
    state_dir: &Path,
    storage: CredentialStorage,
    force: bool,
    dry_run: bool,
) -> Result<ImportEnvReport> {
    let mut env_found: Vec<(CredentialProvider, SecretString)> = Vec::new();
    let mut not_set: Vec<&'static str> = Vec::new();

    for &provider in CredentialProvider::SEARCH_PROVIDERS {
        match resolve_env_provider(provider) {
            Some(Ok(resolved)) => env_found.push((provider, resolved.value)),
            Some(Err(err)) => {
                return Err(err.context(format!("invalid {} value", provider.env_var())));
            }
            None => not_set.push(provider.as_str()),
        }
    }

    if env_found.is_empty() {
        return Ok(ImportEnvReport {
            dry_run,
            source: None,
            imported: Vec::new(),
            skipped: Vec::new(),
            not_set,
        });
    }

    // Determine store without touching disk or initializing a vault.
    let store: Option<&dyn VaultKeyStore> = if storage == CredentialStorage::Keychain {
        require_keychain_available()?;
        Some(&SystemKeychainStore)
    } else {
        keychain_enabled().then_some(&SystemKeychainStore)
    };
    import_search_env_with_store(
        state_dir, env_found, not_set, storage, force, dry_run, store,
    )
}

fn import_search_env_with_store(
    state_dir: &Path,
    env_found: Vec<(CredentialProvider, SecretString)>,
    not_set: Vec<&'static str>,
    storage: CredentialStorage,
    force: bool,
    dry_run: bool,
    store: Option<&dyn VaultKeyStore>,
) -> Result<ImportEnvReport> {
    if dry_run {
        let mut already_stored = std::collections::BTreeSet::new();
        if !force {
            if let Some(dir) = CredentialDirectory::existing(state_dir, Access::Preview)? {
                let (file_map, _) = read_credentials_map_locked(&dir)?;
                already_stored.extend(file_map.0.keys().cloned());
                if let Some(store) = store {
                    if let Some(vault_map) = read_vault_map_locked(&dir, store)? {
                        already_stored.extend(vault_map.0.keys().cloned());
                    }
                }
            }
        }
        let mut imported = Vec::new();
        let mut skipped = Vec::new();
        for (provider, secret) in env_found {
            if !force && already_stored.contains(provider.as_str()) {
                skipped.push(ImportedEnvEntry {
                    provider: provider.as_str(),
                    env_var: provider.env_var(),
                    status: "already_stored",
                });
            } else {
                imported.push(ImportedEnvEntry {
                    provider: provider.as_str(),
                    env_var: provider.env_var(),
                    status: "planned",
                });
            }
            drop(secret);
        }
        return Ok(ImportEnvReport {
            dry_run: true,
            source: None,
            imported,
            skipped,
            not_set,
        });
    }

    let refs: Vec<(CredentialProvider, &SecretString)> =
        env_found.iter().map(|(p, s)| (*p, s)).collect();
    let outcome = apply_credentials_with_store(
        state_dir,
        &refs,
        storage,
        CredentialWrite::Import { force },
        store,
    )?;
    let mut imported = Vec::with_capacity(outcome.written.len());
    let mut skipped = Vec::with_capacity(outcome.skipped.len());
    for (provider, _) in &env_found {
        if outcome.skipped.contains(provider) {
            skipped.push(ImportedEnvEntry {
                provider: provider.as_str(),
                env_var: provider.env_var(),
                status: "already_stored",
            });
        } else if outcome.written.contains(provider) {
            imported.push(ImportedEnvEntry {
                provider: provider.as_str(),
                env_var: provider.env_var(),
                status: "imported",
            });
        }
    }
    let source = (!imported.is_empty()).then_some(outcome.source);
    drop(env_found);
    Ok(ImportEnvReport {
        dry_run: false,
        source,
        imported,
        skipped,
        not_set,
    })
}

#[derive(Clone, Copy)]
enum CredentialWrite {
    Replace,
    Initialize { force: bool },
    Import { force: bool },
}

struct CredentialWriteOutcome {
    source: CredentialSource,
    written: Vec<CredentialProvider>,
    skipped: Vec<CredentialProvider>,
}

fn set_credentials_atomic(
    state_dir: &Path,
    credentials: &[(CredentialProvider, &SecretString)],
    storage: CredentialStorage,
    write: CredentialWrite,
) -> Result<CredentialSource> {
    let store: Option<&dyn VaultKeyStore> = if storage == CredentialStorage::Keychain {
        require_keychain_available()?;
        Some(&SystemKeychainStore)
    } else {
        keychain_enabled().then_some(&SystemKeychainStore)
    };
    set_credentials_with_store(state_dir, credentials, storage, write, store)
}

fn set_credentials_with_store(
    state_dir: &Path,
    credentials: &[(CredentialProvider, &SecretString)],
    storage: CredentialStorage,
    write: CredentialWrite,
    store: Option<&dyn VaultKeyStore>,
) -> Result<CredentialSource> {
    apply_credentials_with_store(state_dir, credentials, storage, write, store)
        .map(|outcome| outcome.source)
}

fn apply_credentials_with_store(
    state_dir: &Path,
    credentials: &[(CredentialProvider, &SecretString)],
    storage: CredentialStorage,
    write: CredentialWrite,
    store: Option<&dyn VaultKeyStore>,
) -> Result<CredentialWriteOutcome> {
    let dir = CredentialDirectory::create(state_dir)?;
    let vault_path = dir.diagnostic_path(Record::Vault);
    let require_absent = matches!(write, CredentialWrite::Initialize { force: false });
    let skip_existing = matches!(write, CredentialWrite::Import { force: false });
    let contains_credentials = |map: &ZeroizingCredentialMap| {
        credentials
            .iter()
            .any(|(provider, _)| map.0.contains_key(provider.as_str()))
    };
    let already_configured =
        || anyhow::anyhow!("Web Bot Auth credentials already configured; pass --force to rotate");
    if require_absent {
        for (provider, _) in credentials {
            if let Some(existing) = resolve_env_provider(*provider) {
                existing?;
                return Err(already_configured());
            }
        }
        if let Some(bundle_map) = bundle::bundle_from_env()? {
            if contains_credentials(&bundle_map) {
                return Err(already_configured());
            }
        }
    }

    if let Some(store) = store.filter(|_| storage != CredentialStorage::File) {
        let existing = dir.read(Record::Vault)?;
        let (key, mut map) = if let Some(mut raw) = existing {
            let key = require_vault_key(&vault_path, store)?;
            let map = open_vault_map(&vault_path, &mut raw, &key.0)?;
            (Some(key), map)
        } else {
            (None, ZeroizingCredentialMap(BTreeMap::new()))
        };
        let other_file_map = if require_absent || skip_existing {
            Some(read_credentials_map_locked(&dir)?.0)
        } else {
            None
        };
        if require_absent
            && (contains_credentials(&map)
                || other_file_map.as_ref().is_some_and(contains_credentials))
        {
            return Err(already_configured());
        }
        let (to_write, skipped) = if skip_existing {
            let mut to_write = Vec::with_capacity(credentials.len());
            let mut skipped = Vec::new();
            for &(provider, secret) in credentials {
                let exists = map.0.contains_key(provider.as_str())
                    || other_file_map
                        .as_ref()
                        .is_some_and(|m| m.0.contains_key(provider.as_str()));
                if exists {
                    skipped.push(provider);
                } else {
                    to_write.push((provider, secret));
                }
            }
            (to_write, skipped)
        } else {
            (credentials.to_vec(), Vec::new())
        };
        if to_write.is_empty() {
            return Ok(CredentialWriteOutcome {
                source: CredentialSource::Keychain,
                written: Vec::new(),
                skipped,
            });
        }
        let key = match key {
            Some(key) => key,
            None => store.get_or_create_key()?,
        };
        map.set_many(&to_write);
        let sealed = seal_vault_map(&map.0, &key.0)?;
        dir.write(Record::Vault, &sealed.0)?;
        return Ok(CredentialWriteOutcome {
            source: CredentialSource::Keychain,
            written: to_write.into_iter().map(|(p, _)| p).collect(),
            skipped,
        });
    }

    let other_vault_map = if let Some(store) = store {
        let writes_web_bot_auth = credentials.iter().any(|(provider, _)| {
            matches!(
                provider,
                CredentialProvider::WebBotAuthJwk | CredentialProvider::WebBotAuthAgent
            )
        });
        if storage == CredentialStorage::File && writes_web_bot_auth {
            if read_vault_map_locked(&dir, store)?
                .as_ref()
                .is_some_and(contains_credentials)
            {
                bail!("Web Bot Auth credentials already exist in Keychain; remove the Keychain credential first or omit --storage file");
            }
            None
        } else if skip_existing {
            read_vault_map_locked(&dir, store)?
        } else {
            None
        }
    } else {
        None
    };
    let (mut map, _) = read_credentials_map_locked(&dir)?;
    if require_absent && contains_credentials(&map) {
        return Err(already_configured());
    }
    let (to_write, skipped) = if skip_existing {
        let mut to_write = Vec::with_capacity(credentials.len());
        let mut skipped = Vec::new();
        for &(provider, secret) in credentials {
            let exists = map.0.contains_key(provider.as_str())
                || other_vault_map
                    .as_ref()
                    .is_some_and(|m| m.0.contains_key(provider.as_str()));
            if exists {
                skipped.push(provider);
            } else {
                to_write.push((provider, secret));
            }
        }
        (to_write, skipped)
    } else {
        (credentials.to_vec(), Vec::new())
    };
    if to_write.is_empty() {
        return Ok(CredentialWriteOutcome {
            source: CredentialSource::File,
            written: Vec::new(),
            skipped,
        });
    }
    map.set_many(&to_write);
    write_credentials_map_locked(&dir, &map.0)?;
    Ok(CredentialWriteOutcome {
        source: CredentialSource::File,
        written: to_write.into_iter().map(|(p, _)| p).collect(),
        skipped,
    })
}

pub fn remove_credential(
    state_dir: &Path,
    provider: CredentialProvider,
    storage: CredentialStorage,
) -> Result<Vec<CredentialSource>> {
    match storage {
        CredentialStorage::Keychain => {
            require_keychain_available()?;
            if vault_delete_with_store(state_dir, provider, &SystemKeychainStore)? {
                Ok(vec![CredentialSource::Keychain])
            } else {
                Ok(vec![])
            }
        }
        CredentialStorage::File => {
            if file_delete(state_dir, provider)? {
                Ok(vec![CredentialSource::File])
            } else {
                Ok(vec![])
            }
        }
        CredentialStorage::Auto => {
            let mut removed = Vec::new();
            if keychain_enabled()
                && vault_delete_with_store(state_dir, provider, &SystemKeychainStore)?
            {
                removed.push(CredentialSource::Keychain);
            }
            if file_delete(state_dir, provider)? {
                removed.push(CredentialSource::File);
            }
            Ok(removed)
        }
    }
}

/// Credential bundle produced by [`export_credential_bundle`].
pub struct ExportedBundle {
    pub value: SecretString,
    pub providers: Vec<CredentialProvider>,
}

/// Packs every resolvable credential in `groups`, from any source, into one
/// `PLEB_CREDENTIALS` value.
pub fn export_credential_bundle(
    state_dir: &Path,
    groups: &[bundle::CredentialGroup],
) -> Result<ExportedBundle> {
    let providers: Vec<CredentialProvider> = groups
        .iter()
        .flat_map(|group| group.providers().iter().copied())
        .collect();
    let resolved = resolve_credentials(state_dir, &providers)?;
    if resolved.is_empty() {
        let names: Vec<&str> = groups.iter().map(|group| group.as_str()).collect();
        bail!(
            "no credentials configured for {}; store some with `pleb auth set <provider>` first",
            names.join(", ")
        );
    }
    let entries: Vec<(CredentialProvider, &SecretString)> = resolved
        .iter()
        .map(|(provider, credential)| (*provider, &credential.value))
        .collect();
    Ok(ExportedBundle {
        value: bundle::encode_bundle(&entries)?,
        providers: resolved.keys().copied().collect(),
    })
}

pub fn resolve_all_provider_results(
    state_dir: &Path,
) -> Result<Vec<(CredentialProvider, Result<Option<ResolvedCredential>>)>> {
    resolve_with_system_store(state_dir, CredentialProvider::ALL)
}

pub fn resolve_credentials(
    state_dir: &Path,
    providers: &[CredentialProvider],
) -> Result<BTreeMap<CredentialProvider, ResolvedCredential>> {
    let entries = resolve_with_system_store(state_dir, providers)?;
    let mut map = BTreeMap::new();
    for (provider, res) in entries {
        if let Some(cred) = res? {
            map.insert(provider, cred);
        }
    }
    Ok(map)
}

pub fn agent_identity_status_from_results(
    results: &[(CredentialProvider, Result<Option<ResolvedCredential>>)],
    no_web_bot_auth: bool,
) -> AgentIdentityStatus {
    let mut status = AgentIdentityStatus {
        web_bot_auth_enabled: !no_web_bot_auth,
        ..Default::default()
    };
    let mut errors = Vec::new();

    for (provider, res) in results {
        match (provider, res) {
            (CredentialProvider::WebBotAuthJwk, Ok(Some(cred))) => {
                status.jwk_configured = true;
                status.jwk_source = Some(cred.source);
                status.keyid = parse_ed25519_jwk(cred.value.as_str())
                    .ok()
                    .map(|jwk| jwk.key_id);
            }
            (CredentialProvider::WebBotAuthAgent, Ok(Some(cred))) => {
                status.agent_configured = true;
                status.agent_source = Some(cred.source);
            }
            (CredentialProvider::WebBotAuthJwk | CredentialProvider::WebBotAuthAgent, Ok(_)) => {}
            (CredentialProvider::WebBotAuthJwk | CredentialProvider::WebBotAuthAgent, Err(err)) => {
                errors.push(err.to_string())
            }
            _ => {}
        }
    }

    if !errors.is_empty() {
        status.status_error = Some(errors.join("; "));
    } else if status.jwk_configured && !status.agent_configured {
        status.status_error = Some(
            "incomplete Web Bot Auth configuration: run `pleb auth set web-bot-auth-agent`"
                .to_string(),
        );
    } else if !status.jwk_configured && status.agent_configured {
        status.status_error = Some(
            "incomplete Web Bot Auth configuration: run `pleb auth set web-bot-auth-jwk`"
                .to_string(),
        );
    }

    status
}

pub fn cdp_access_status_from_results(
    results: &[(CredentialProvider, Result<Option<ResolvedCredential>>)],
) -> CdpAccessStatus {
    let mut status = CdpAccessStatus::default();
    let mut errors = Vec::new();

    for (provider, res) in results {
        match (provider, res) {
            (CredentialProvider::CdpAccessClientId, Ok(Some(cred))) => {
                status.client_id_configured = true;
                status.client_id_source = Some(cred.source);
            }
            (CredentialProvider::CdpAccessClientSecret, Ok(Some(cred))) => {
                status.client_secret_configured = true;
                status.client_secret_source = Some(cred.source);
            }
            (CredentialProvider::CdpAccessHost, Ok(Some(cred))) => {
                status.host_configured = true;
                status.host_source = Some(cred.source);
                status.access_host = Some(cred.value.as_str().to_string());
            }
            (
                CredentialProvider::CdpAccessClientId
                | CredentialProvider::CdpAccessClientSecret
                | CredentialProvider::CdpAccessHost,
                Ok(_),
            ) => {}
            (
                CredentialProvider::CdpAccessClientId
                | CredentialProvider::CdpAccessClientSecret
                | CredentialProvider::CdpAccessHost,
                Err(err),
            ) => errors.push(err.to_string()),
            _ => {}
        }
    }

    if !errors.is_empty() {
        status.status_error = Some(errors.join("; "));
    } else if status.client_id_configured
        && status.client_secret_configured
        && status.host_configured
    {
        status.configured = true;
    } else if status.client_id_configured
        || status.client_secret_configured
        || status.host_configured
    {
        let mut missing = Vec::new();
        if !status.client_id_configured {
            missing.push(CredentialProvider::CdpAccessClientId.as_str());
        }
        if !status.client_secret_configured {
            missing.push(CredentialProvider::CdpAccessClientSecret.as_str());
        }
        if !status.host_configured {
            missing.push(CredentialProvider::CdpAccessHost.as_str());
        }
        status.status_error = Some(format!(
            "incomplete CDP Access configuration: missing {}",
            missing.join(", ")
        ));
    }

    status
}

#[cfg(test)]
mod vault_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, Mutex, MutexGuard};

    static VAULT_ENV_LOCK: Mutex<()> = Mutex::new(());
    static VAULT_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct ClearEnvGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl ClearEnvGuard {
        fn clear_all_providers(overrides: &[(&'static str, &str)]) -> Self {
            let lock = VAULT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut saved = Vec::new();
            for key in CredentialProvider::ALL
                .iter()
                .map(|provider| provider.env_var())
                .chain([bundle::BUNDLE_ENV])
            {
                saved.push((key, std::env::var(key).ok()));
                std::env::remove_var(key);
            }
            for &(key, val) in overrides {
                saved.push((key, std::env::var(key).ok()));
                std::env::set_var(key, val);
            }
            Self { _lock: lock, saved }
        }
    }

    impl Drop for ClearEnvGuard {
        fn drop(&mut self) {
            for (key, prev) in self.saved.iter().rev() {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    struct TempVaultDir(std::path::PathBuf);

    impl TempVaultDir {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;

            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            loop {
                let seq = VAULT_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                let dir =
                    std::path::PathBuf::from(format!("/tmp/pleb-t-{}-{seq}", std::process::id()));
                match builder.create(&dir) {
                    Ok(()) => return Self(dir),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("create test state {}: {err}", dir.display()),
                }
            }
        }
    }

    impl Drop for TempVaultDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn credential_transaction_stays_anchored_when_state_path_is_replaced() {
        let parent = TempVaultDir::new();
        let path = parent.0.join("state");
        let original = parent.0.join("original");
        let dir = CredentialDirectory::create(&path).unwrap();
        dir.write(Record::Vault, b"initial").unwrap();
        std::fs::rename(&path, &original).unwrap();
        let replacement = CredentialDirectory::create(&path).unwrap();
        replacement.write(Record::Vault, b"unrelated").unwrap();
        dir.write(Record::File, b"original-only").unwrap();
        assert_eq!(dir.read(Record::Vault).unwrap().unwrap().0, b"initial");
        dir.remove_vault().unwrap();
        assert!(replacement.read(Record::File).unwrap().is_none());
        assert_eq!(
            replacement.read(Record::Vault).unwrap().unwrap().0,
            b"unrelated"
        );
        assert!(!original.join(VAULT_FILE_NAME).exists());
        assert_eq!(
            std::fs::read(original.join(CREDENTIALS_FILE_NAME)).unwrap(),
            b"original-only"
        );
    }

    #[test]
    fn interrupted_publication_preserves_complete_records_on_two_reopens() {
        use std::os::unix::fs::OpenOptionsExt;
        let root = TempVaultDir::new();
        let dir = CredentialDirectory::create(&root.0).unwrap();
        dir.write(Record::File, br#"{"brave":"first"}"#).unwrap();
        drop(dir);
        let orphan = root.0.join(".credentials.json.tmp.100.1");
        let unknown = root.0.join(".credentials.json.tmp.keep");
        std::fs::OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(&orphan)
            .unwrap();
        std::fs::write(&unknown, b"not ours").unwrap();
        for _ in 0..2 {
            let dir = CredentialDirectory::existing(&root.0, Access::Write)
                .unwrap()
                .unwrap();
            assert_eq!(
                read_credentials_map_locked(&dir).unwrap().0 .0["brave"],
                "first"
            );
            assert!(!orphan.exists());
            assert!(unknown.exists());
        }
        let dir = CredentialDirectory::create(&root.0).unwrap();
        dir.fail_flush.set(true);
        let err = dir
            .write(Record::File, br#"{"brave":"second"}"#)
            .unwrap_err();
        assert!(err.to_string().contains("could not be flushed"));
        drop(dir);
        for _ in 0..2 {
            let dir = CredentialDirectory::existing(&root.0, Access::Read)
                .unwrap()
                .unwrap();
            assert_eq!(
                read_credentials_map_locked(&dir).unwrap().0 .0["brave"],
                "second"
            );
        }
    }

    #[test]
    fn credential_reads_reject_aliases_large_files_and_lock_replacement() {
        use std::os::unix::fs::symlink;
        let root = TempVaultDir::new();
        let dir = CredentialDirectory::create(&root.0).unwrap();
        dir.write(Record::File, b"{}").unwrap();
        let alias = root.0.join("alias");
        let file = root.0.join(CREDENTIALS_FILE_NAME);
        std::fs::hard_link(&file, &alias).unwrap();
        assert!(dir.read(Record::File).is_err());
        std::fs::remove_file(alias).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(2 * 1024 * 1024)
            .unwrap();
        assert!(dir.read(Record::File).is_err());
        drop(dir);
        let lock = root.0.join(CREDENTIALS_LOCK_NAME);
        std::fs::remove_file(&lock).unwrap();
        symlink(&file, &lock).unwrap();
        assert!(CredentialDirectory::create(&root.0).is_err());
    }

    #[test]
    fn stalled_keychain_helper_is_killed_and_reaped_before_retry() {
        use std::process::Command;
        use std::time::Duration;
        // A child may time out before a shell first runs. Observe the PID at
        // spawn rather than depending on the stalled process writing a file.
        let started = std::time::Instant::now();
        let child = spawn_keychain_helper(Command::new("/bin/sleep").arg("30"), false).unwrap();
        let pid = child.id() as libc::pid_t;
        let err = collect_keychain_helper(child, None, started, Duration::from_millis(250))
            .err()
            .unwrap();
        assert!(err.to_string().contains("timed out"));
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        let (exit, output) = run_keychain_helper(
            &mut Command::new("/bin/cat"),
            Some(b"retry"),
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(exit.success());
        assert_eq!(output.0, b"retry");
    }

    struct MockVaultKeyStore {
        key: Mutex<Option<[u8; VAULT_KEY_LEN]>>,
        calls: AtomicUsize,
        creation_barrier: Option<Barrier>,
    }

    impl MockVaultKeyStore {
        fn new() -> Self {
            Self {
                key: Mutex::new(None),
                calls: AtomicUsize::new(0),
                creation_barrier: None,
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn reset_calls(&self) {
            self.calls.store(0, Ordering::SeqCst);
        }

        fn clear_key(&self) {
            *self.key.lock().unwrap() = None;
        }
    }

    impl VaultKeyStore for MockVaultKeyStore {
        fn get_key(&self) -> Result<Option<ZeroizingBytes>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .key
                .lock()
                .unwrap()
                .map(|bytes| ZeroizingBytes(bytes.to_vec())))
        }

        fn create_key_if_absent(&self, candidate: &[u8]) -> Result<ZeroizingBytes> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(barrier) = &self.creation_barrier {
                barrier.wait();
            }
            let mut guard = self.key.lock().unwrap();
            let key = guard.get_or_insert_with(|| candidate.try_into().unwrap());
            Ok(ZeroizingBytes(key.to_vec()))
        }
    }

    fn vault_set_many_with_store(
        dir: &Path,
        credentials: &[(CredentialProvider, &SecretString)],
        store: &dyn VaultKeyStore,
    ) -> Result<()> {
        set_credentials_with_store(
            dir,
            credentials,
            CredentialStorage::Keychain,
            CredentialWrite::Replace,
            Some(store),
        )
        .map(|_| ())
    }

    fn file_set_many(
        dir: &Path,
        credentials: &[(CredentialProvider, &SecretString)],
    ) -> Result<()> {
        set_credentials_with_store(
            dir,
            credentials,
            CredentialStorage::File,
            CredentialWrite::Replace,
            None,
        )
        .map(|_| ())
    }

    #[test]
    fn vault_publication_and_removal_report_failed_flushes_across_two_reopens() {
        let root = TempVaultDir::new();
        let store = MockVaultKeyStore::new();
        vault_set_many_with_store(
            &root.0,
            &[(CredentialProvider::Brave, &SecretString::new("first"))],
            &store,
        )
        .unwrap();
        let key = store.get_key().unwrap().unwrap();
        let updated = BTreeMap::from([
            ("brave".to_owned(), "second".to_owned()),
            ("tavily".to_owned(), "third".to_owned()),
        ]);
        let sealed = seal_vault_map(&updated, &key.0).unwrap();
        for publish in [true, false] {
            let writer = CredentialDirectory::create(&root.0).unwrap();
            writer.fail_flush.set(true);
            let error = if publish {
                writer.write(Record::Vault, &sealed.0)
            } else {
                writer.remove_vault()
            }
            .unwrap_err();
            assert!(error.to_string().contains("could not be flushed"));
            drop(writer);

            for _ in 0..2 {
                let reader = CredentialDirectory::existing(&root.0, Access::Read)
                    .unwrap()
                    .unwrap();
                let vault = read_vault_map_locked(&reader, &store).unwrap();
                assert_eq!(
                    vault.as_ref().map(|map| &map.0),
                    publish.then_some(&updated)
                );
                assert!(reader.read(Record::File).unwrap().is_none());
            }
        }
    }

    #[test]
    fn concurrent_web_bot_auth_initialization_writes_a_single_identity() {
        let _env = ClearEnvGuard::clear_all_providers(&[]);
        let dir = TempVaultDir::new();
        let barrier = Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let init = |agent| {
                barrier.wait();
                init_web_bot_auth(&dir.0, agent, CredentialStorage::File, false)
            };
            let first = scope.spawn(move || init("https://first.example/"));
            let second = scope.spawn(move || init("https://second.example/"));
            (first.join().unwrap(), second.join().unwrap())
        });
        let (winner, loser) = match (first, second) {
            (Ok(winner), Err(loser)) | (Err(loser), Ok(winner)) => (winner, loser),
            results => panic!("expected exactly one successful initialization: {results:?}"),
        };
        assert!(
            loser.to_string().contains("already configured"),
            "{loser:#}"
        );
        let (file, _) = read_credentials_map_locked(
            &CredentialDirectory::existing(&dir.0, Access::Read)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            file.0.get(CredentialProvider::WebBotAuthAgent.as_str()),
            Some(&winner.agent_url)
        );
        let jwk: serde_json::Value =
            serde_json::from_str(&file.0[CredentialProvider::WebBotAuthJwk.as_str()]).unwrap();
        assert_eq!(jwk["x"], winner.public_jwk["x"]);
    }

    #[test]
    fn forced_file_identity_initialization_rejects_either_shadowing_vault_entry() {
        for provider in [
            CredentialProvider::WebBotAuthJwk,
            CredentialProvider::WebBotAuthAgent,
        ] {
            let dir = TempVaultDir::new();
            let store = MockVaultKeyStore::new();
            let existing = SecretString::new("existing");
            vault_set_many_with_store(&dir.0, &[(provider, &existing)], &store).unwrap();

            let jwk = SecretString::new("new-key");
            let agent = SecretString::new("https://agent.example/");
            let credentials = [
                (CredentialProvider::WebBotAuthJwk, &jwk),
                (CredentialProvider::WebBotAuthAgent, &agent),
            ];
            let error = set_credentials_with_store(
                &dir.0,
                &credentials,
                CredentialStorage::File,
                CredentialWrite::Initialize { force: true },
                Some(&store),
            )
            .unwrap_err();
            assert!(error
                .to_string()
                .contains("remove the Keychain credential first or omit --storage file"));
            assert!(!dir.0.join(CREDENTIALS_FILE_NAME).exists());
        }
    }

    #[test]
    fn non_force_vault_identity_initialization_checks_existing_file() {
        let _env = ClearEnvGuard::clear_all_providers(&[]);
        let dir = TempVaultDir::new();
        let store = MockVaultKeyStore::new();
        let agent = SecretString::new("https://agent.example/");
        let credentials = [(CredentialProvider::WebBotAuthAgent, &agent)];
        file_set_many(&dir.0, &credentials).unwrap();
        let error = set_credentials_with_store(
            &dir.0,
            &credentials,
            CredentialStorage::Keychain,
            CredentialWrite::Initialize { force: false },
            Some(&store),
        )
        .unwrap_err();
        assert!(error.to_string().contains("already configured"));
        assert_eq!(store.call_count(), 0);
    }

    #[test]
    fn raced_first_use_encrypts_both_vaults_with_the_winning_key() {
        let first = TempVaultDir::new();
        let second = TempVaultDir::new();
        let store = MockVaultKeyStore {
            creation_barrier: Some(Barrier::new(2)),
            ..MockVaultKeyStore::new()
        };
        let provider = CredentialProvider::Brave;
        let entries = [(&first.0, "first-secret"), (&second.0, "second-secret")];

        std::thread::scope(|scope| {
            let store = &store;
            for (dir, value) in entries {
                scope.spawn(move || {
                    vault_set_many_with_store(dir, &[(provider, &SecretString::new(value))], store)
                        .unwrap();
                });
            }
        });
        assert_eq!(
            store.call_count(),
            4,
            "both writers read and attempted creation"
        );

        for (dir, expected) in entries {
            let vault = read_vault_map_locked(
                &CredentialDirectory::existing(dir, Access::Read)
                    .unwrap()
                    .unwrap(),
                &store,
            )
            .unwrap()
            .unwrap();
            assert_eq!(vault.0.get(provider.as_str()).unwrap(), expected);
        }
    }

    #[test]
    fn missing_or_env_satisfied_vault_makes_zero_keychain_calls_and_multi_provider_makes_one() {
        let _env = ClearEnvGuard::clear_all_providers(&[]);
        let dir = TempVaultDir::new();
        let store = MockVaultKeyStore::new();

        // Missing credentials.enc: 0 Keychain lookups across all 10 providers.
        let initial =
            resolve_provider_results_with_store(&dir.0, CredentialProvider::ALL, Some(&store))
                .unwrap();
        assert_eq!(initial.len(), CredentialProvider::ALL.len());
        assert_eq!(store.call_count(), 0);
        assert!(!vault_delete_with_store(&dir.0, CredentialProvider::Brave, &store).unwrap());
        assert_eq!(store.call_count(), 0);

        // Non-existent state_dir also performs 0 Keychain lookups.
        let missing_dir = dir.0.join("nonexistent-state-dir");
        let missing_res = resolve_provider_results_with_store(
            &missing_dir,
            CredentialProvider::ALL,
            Some(&store),
        )
        .unwrap();
        assert_eq!(missing_res.len(), CredentialProvider::ALL.len());
        assert_eq!(store.call_count(), 0);

        // Store Brave and Tavily in the vault, verify ciphertext is non-plaintext & nonce-random.
        let brave_secret = SecretString::new("bsa-vault-secret-12345");
        let tavily_secret = SecretString::new("tvly-vault-secret-67890");
        vault_set_many_with_store(
            &dir.0,
            &[(CredentialProvider::Brave, &brave_secret)],
            &store,
        )
        .unwrap();
        let vault_path = dir.0.join(VAULT_FILE_NAME);
        let first_bytes = std::fs::read(&vault_path).unwrap();
        assert!(first_bytes.starts_with(VAULT_MAGIC));
        assert!(!first_bytes
            .windows(brave_secret.as_str().len())
            .any(|w| w == brave_secret.as_str().as_bytes()));

        vault_set_many_with_store(
            &dir.0,
            &[(CredentialProvider::Tavily, &tavily_secret)],
            &store,
        )
        .unwrap();
        let second_bytes = std::fs::read(&vault_path).unwrap();
        assert_ne!(
            &first_bytes[VAULT_MAGIC.len()..VAULT_MAGIC.len() + VAULT_NONCE_LEN],
            &second_bytes[VAULT_MAGIC.len()..VAULT_MAGIC.len() + VAULT_NONCE_LEN],
            "each vault write must allocate a fresh random nonce"
        );
        assert!(!second_bytes
            .windows(tavily_secret.as_str().len())
            .any(|w| w == tavily_secret.as_str().as_bytes()));

        // Resolving all 10 providers performs at most ONE vault key lookup.
        store.reset_calls();
        let all_res =
            resolve_provider_results_with_store(&dir.0, CredentialProvider::ALL, Some(&store))
                .unwrap();
        assert_eq!(store.call_count(), 1);
        let mut by_provider: BTreeMap<CredentialProvider, (CredentialSource, String)> =
            BTreeMap::new();
        for (provider, res) in all_res {
            if let Some(cred) = res.unwrap() {
                by_provider.insert(provider, (cred.source, cred.value.as_str().to_string()));
            }
        }
        assert_eq!(
            by_provider.get(&CredentialProvider::Brave),
            Some(&(CredentialSource::Keychain, "bsa-vault-secret-12345".into()))
        );
        assert_eq!(
            by_provider.get(&CredentialProvider::Tavily),
            Some(&(CredentialSource::Keychain, "tvly-vault-secret-67890".into()))
        );

        // When requested providers are satisfied by env, credentials.enc is untouched (0 Keychain calls).
        drop(_env);
        let _env_override = ClearEnvGuard::clear_all_providers(&[
            (
                "PLEB_WEB_BOT_AUTH_JWK",
                r#"{"crv":"Ed25519","d":"nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A","kty":"OKP","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}"#,
            ),
            ("PLEB_WEB_BOT_AUTH_AGENT", "https://agent.example.com"),
        ]);
        store.reset_calls();
        let env_only = resolve_provider_results_with_store(
            &dir.0,
            &[
                CredentialProvider::WebBotAuthJwk,
                CredentialProvider::WebBotAuthAgent,
            ],
            Some(&store),
        )
        .unwrap();
        assert_eq!(store.call_count(), 0);
        assert!(env_only
            .iter()
            .all(|(_, r)| r.as_ref().unwrap().as_ref().unwrap().source
                == CredentialSource::Environment));
    }

    #[test]
    fn vault_rejects_tamper_missing_key_bad_perms_symlink_and_prunes_empty_vault() {
        let _env = ClearEnvGuard::clear_all_providers(&[]);
        let dir = TempVaultDir::new();
        let store = MockVaultKeyStore::new();
        let vault_path = dir.0.join(VAULT_FILE_NAME);

        // Vault takes precedence over file storage when both exist.
        file_set_many(
            &dir.0,
            &[(CredentialProvider::Brave, &SecretString::new("file-secret"))],
        )
        .unwrap();
        vault_set_many_with_store(
            &dir.0,
            &[(
                CredentialProvider::Brave,
                &SecretString::new("vault-secret"),
            )],
            &store,
        )
        .unwrap();

        let res =
            resolve_provider_results_with_store(&dir.0, &[CredentialProvider::Brave], Some(&store))
                .unwrap();
        let cred = res[0].1.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(cred.source, CredentialSource::Keychain);
        assert_eq!(cred.value.as_str(), "vault-secret");

        // A reader does not wait for another reader, whose Keychain lookup can be slow.
        let other_reader =
            crate::fs_private::acquire_private_lock_shared(&dir.0.join(CREDENTIALS_LOCK_NAME))
                .unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let read = resolve_provider_results_with_store(
                    &dir.0,
                    &[CredentialProvider::Brave],
                    Some(&store),
                );
                done.send(read.is_ok()).unwrap();
            });
            let read = finished.recv_timeout(std::time::Duration::from_secs(5));
            drop(other_reader);
            assert_eq!(read, Ok(true));
        });

        // Concurrent vault writes preserve all providers cleanly.
        std::thread::scope(|scope| {
            for (provider, val) in [
                (CredentialProvider::Tavily, "tavily-conc"),
                (CredentialProvider::Serper, "serper-conc"),
                (CredentialProvider::Exa, "exa-conc"),
            ] {
                let d = &dir.0;
                let s = &store;
                scope.spawn(move || {
                    vault_set_many_with_store(d, &[(provider, &SecretString::new(val))], s)
                        .unwrap();
                });
            }
        });
        for (provider, expected) in [
            (CredentialProvider::Brave, "vault-secret"),
            (CredentialProvider::Tavily, "tavily-conc"),
            (CredentialProvider::Serper, "serper-conc"),
            (CredentialProvider::Exa, "exa-conc"),
        ] {
            let single =
                resolve_provider_results_with_store(&dir.0, &[provider], Some(&store)).unwrap();
            assert_eq!(
                single[0]
                    .1
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .value
                    .as_str(),
                expected
            );
        }

        // Tamper detection without overwriting.
        let valid_bytes = std::fs::read(&vault_path).unwrap();
        let mut tampered = valid_bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        std::fs::write(&vault_path, &tampered).unwrap();
        assert!(resolve_provider_results_with_store(
            &dir.0,
            &[CredentialProvider::Brave],
            Some(&store)
        )
        .is_err());
        assert!(vault_set_many_with_store(
            &dir.0,
            &[(CredentialProvider::Brave, &SecretString::new("new"))],
            &store
        )
        .is_err());
        assert_eq!(std::fs::read(&vault_path).unwrap(), tampered);

        // Bad magic rejected.
        let mut bad_magic = valid_bytes.clone();
        bad_magic[0] = b'X';
        std::fs::write(&vault_path, &bad_magic).unwrap();
        assert!(resolve_provider_results_with_store(
            &dir.0,
            &[CredentialProvider::Brave],
            Some(&store)
        )
        .is_err());

        // Restore valid ciphertext and remove master key -> loud failure without overwriting.
        std::fs::write(&vault_path, &valid_bytes).unwrap();
        let saved_key = *store.key.lock().unwrap();
        store.clear_key();
        let err =
            resolve_provider_results_with_store(&dir.0, &[CredentialProvider::Brave], Some(&store))
                .unwrap_err();
        assert!(err.to_string().contains("vault-key"), "err={err}");
        assert!(vault_set_many_with_store(
            &dir.0,
            &[(
                CredentialProvider::Brave,
                &SecretString::new("overwrite-attempt")
            )],
            &store
        )
        .is_err());
        assert_eq!(std::fs::read(&vault_path).unwrap(), valid_bytes);
        *store.key.lock().unwrap() = saved_key;

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            std::fs::set_permissions(&vault_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = resolve_provider_results_with_store(
                &dir.0,
                &[CredentialProvider::Brave],
                Some(&store),
            )
            .unwrap_err();
            assert!(err.to_string().contains("insecure permissions"));

            let target = dir.0.join("real-vault.enc");
            std::fs::write(&target, &valid_bytes).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(&vault_path).unwrap();
            symlink(&target, &vault_path).unwrap();
            assert!(resolve_provider_results_with_store(
                &dir.0,
                &[CredentialProvider::Brave],
                Some(&store)
            )
            .is_err());
            std::fs::remove_file(&vault_path).unwrap();
            std::fs::write(&vault_path, &valid_bytes).unwrap();
            std::fs::set_permissions(&vault_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        // Removing all stored vault providers removes credentials.enc -> subsequent resolves make 0 Keychain calls.
        for p in [
            CredentialProvider::Brave,
            CredentialProvider::Tavily,
            CredentialProvider::Serper,
            CredentialProvider::Exa,
        ] {
            assert!(vault_delete_with_store(&dir.0, p, &store).unwrap());
        }
        assert!(!vault_path.exists());
        store.reset_calls();
        let after_prune =
            resolve_provider_results_with_store(&dir.0, CredentialProvider::ALL, Some(&store))
                .unwrap();
        assert_eq!(store.call_count(), 0);
        // Brave still resolves cleanly from the remaining File tier.
        let brave_file = after_prune[0].1.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(brave_file.source, CredentialSource::File);
        assert_eq!(brave_file.value.as_str(), "file-secret");

        // Vault key hex encoding roundtrip & validation.
        let hex_buf = encode_lowercase_hex(&[0xab; VAULT_KEY_LEN]);
        let hex_good = std::str::from_utf8(&hex_buf.0).unwrap();
        assert_eq!(
            decode_hex_vault_key(&format!("{hex_good}\n")).unwrap().0,
            vec![0xab; VAULT_KEY_LEN]
        );
        assert!(decode_hex_vault_key("not-hex").is_err());

        use crate::surface::parse_flag_value;
        for truthy in ["1", "true", "TRUE", " True ", "yes", "On"] {
            assert_eq!(parse_flag_value(truthy), Some(true), "{truthy:?}");
        }
        for falsy in ["", "0", "false", "FALSE", "no", "off"] {
            assert_eq!(parse_flag_value(falsy), Some(false), "{falsy:?}");
        }
        assert_eq!(parse_flag_value("maybe"), None);
    }

    #[test]
    fn concurrent_non_force_env_import_imports_once_and_skips_in_loser() {
        let dir = TempVaultDir::new();
        let barrier = Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let run = |brave_val: &'static str, tavily_val: &'static str| {
                let env_found = vec![
                    (CredentialProvider::Brave, SecretString::new(brave_val)),
                    (CredentialProvider::Tavily, SecretString::new(tavily_val)),
                ];
                barrier.wait();
                import_search_env_with_store(
                    &dir.0,
                    env_found,
                    Vec::new(),
                    CredentialStorage::File,
                    false,
                    false,
                    None,
                )
                .unwrap()
            };
            let a = scope.spawn(move || run("brave-a", "tavily-a"));
            let b = scope.spawn(move || run("brave-b", "tavily-b"));
            (a.join().unwrap(), b.join().unwrap())
        });
        let (winner, loser) = if first.imported.len() == 2 {
            (first, second)
        } else {
            (second, first)
        };
        assert_eq!(winner.imported.len(), 2);
        assert!(winner.skipped.is_empty());
        assert_eq!(winner.source, Some(CredentialSource::File));
        assert!(loser.imported.is_empty());
        assert_eq!(loser.skipped.len(), 2);
        assert_eq!(loser.source, None);
        let (file, _) = read_credentials_map_locked(
            &CredentialDirectory::existing(&dir.0, Access::Read)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let stored_brave = &file.0[CredentialProvider::Brave.as_str()];
        let stored_tavily = &file.0[CredentialProvider::Tavily.as_str()];
        assert!(
            (stored_brave == "brave-a" && stored_tavily == "tavily-a")
                || (stored_brave == "brave-b" && stored_tavily == "tavily-b"),
            "atomic import must not mix entries across racing writers: {stored_brave} / {stored_tavily}"
        );
    }

    #[test]
    fn dry_run_env_import_does_not_create_state_dir_or_write_files() {
        let dir = TempVaultDir::new();
        let missing_state = dir.0.join("not-created");
        let report = import_search_env_with_store(
            &missing_state,
            vec![(CredentialProvider::Brave, SecretString::new("brave-dry"))],
            Vec::new(),
            CredentialStorage::File,
            false,
            true,
            None,
        )
        .unwrap();
        assert!(report.dry_run);
        assert_eq!(report.source, None);
        assert_eq!(report.imported.len(), 1);
        assert_eq!(report.imported[0].status, "planned");
        assert!(!missing_state.exists());
    }
}
