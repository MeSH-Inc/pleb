//! Unified proxy routing policy (`Direct`, `Explicit`, or opt-in `Env`).

use std::borrow::Cow;
use std::fmt;
use std::net::IpAddr;

use url::Url;

/// Supported proxy URL schemes shared across HTTP/1.1, CEF, and display sanitization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProxyScheme {
    Http,
    Https,
    Socks5,
    Socks5h,
}

impl ProxyScheme {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }

    pub(crate) const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
            Self::Socks5 | Self::Socks5h => 1080,
        }
    }
}

/// Normalized, validated proxy URL shared by HTTP/1.1 dialing, CEF argv validation,
/// credential-redacted display, and `HTTP_PROXY`/`HTTPS_PROXY` equivalence checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedProxyUrl {
    pub(crate) scheme: ProxyScheme,
    pub(crate) host: String,
    pub(crate) explicit_port: Option<u16>,
    pub(crate) port: u16,
    pub(crate) raw_username: Option<String>,
    pub(crate) raw_password: Option<String>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

impl ParsedProxyUrl {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if !trimmed.contains("://") {
            return Err(
                "invalid proxy URL: missing scheme (expected http://, https://, or socks5://)"
                    .to_string(),
            );
        }
        let url = Url::parse(trimmed).map_err(|e| format!("invalid proxy URL: {e}"))?;
        let scheme = match url.scheme() {
            "http" => ProxyScheme::Http,
            "https" => ProxyScheme::Https,
            "socks5" => ProxyScheme::Socks5,
            "socks5h" => ProxyScheme::Socks5h,
            _ => {
                return Err(
                    "unsupported proxy scheme (expected http://, https://, or socks5://)"
                        .to_string(),
                );
            }
        };
        let host = url
            .host_str()
            .map(unbracket_host)
            .filter(|h| !h.is_empty())
            .ok_or_else(|| "proxy URL is missing host".to_string())?
            .to_ascii_lowercase();
        let explicit_port = url.port();
        let port = url
            .port_or_known_default()
            .unwrap_or_else(|| scheme.default_port());
        let raw_username = (!url.username().is_empty()).then(|| url.username().to_owned());
        let raw_password = url.password().map(str::to_owned);
        Ok(Self {
            scheme,
            host,
            explicit_port,
            port,
            raw_username,
            raw_password,
            path: url.path().to_owned(),
            query: url.query().map(str::to_owned),
            fragment: url.fragment().map(str::to_owned),
        })
    }

    fn bracketed_host(&self) -> Cow<'_, str> {
        if self.host.contains(':') {
            Cow::Owned(format!("[{}]", self.host))
        } else {
            Cow::Borrowed(&self.host)
        }
    }

    pub(crate) fn has_credentials(&self) -> bool {
        self.raw_username.is_some() || self.raw_password.is_some()
    }

    pub(crate) fn has_query_or_fragment(&self) -> bool {
        self.query.is_some() || self.fragment.is_some()
    }

    /// Credential-free, query-free `scheme://host[:explicit_port]` display form.
    pub(crate) fn display_url(&self) -> String {
        let host = self.bracketed_host();
        match self.explicit_port {
            Some(port) => format!("{}://{host}:{port}", self.scheme.as_str()),
            None => format!("{}://{host}", self.scheme.as_str()),
        }
    }

    /// Canonical `scheme://host:effective_port` key (e.g. for connection pool keys).
    pub(crate) fn endpoint_key(&self) -> String {
        format!(
            "{}://{}:{}",
            self.scheme.as_str(),
            self.bracketed_host(),
            self.port
        )
    }

    pub(crate) fn is_equivalent_to(&self, other: &Self) -> bool {
        let root = |p: &str| p.is_empty() || p == "/";
        let paths_match = (root(&self.path) && root(&other.path)) || self.path == other.path;
        self.scheme == other.scheme
            && self.raw_username == other.raw_username
            && self.raw_password == other.raw_password
            && self.host == other.host
            && self.port == other.port
            && paths_match
            && self.query == other.query
            && self.fragment == other.fragment
    }

    /// Redact credentials, path, query, and fragment from a proxy URL for logs/Debug.
    pub(crate) fn sanitize_for_display(raw: &str) -> String {
        Self::parse(raw)
            .map(|parsed| parsed.display_url())
            .unwrap_or_else(|_| "[invalid-proxy-url]".to_string())
    }
}

pub(crate) fn unbracket_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Shared per-URL scheme + `NO_PROXY` selection for both `ProxyPolicy::Env` and `ResolvedProxyPolicy::Env`.
pub(crate) fn select_env_proxy<'a, T>(
    url: &Url,
    http_proxy: Option<&'a T>,
    https_proxy: Option<&'a T>,
    no_proxy: &[NoProxyRule],
) -> Option<&'a T> {
    if matches_no_proxy(url, no_proxy) {
        return None;
    }
    match url.scheme() {
        "https" => https_proxy,
        "http" => http_proxy,
        _ => None,
    }
}

/// One parsed `NO_PROXY` / `no_proxy` bypass rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoProxyRule {
    /// Wildcard `*` bypassing every host.
    Any,
    /// Exact hostname match with optional port (`example.com`, `example.com:8080`, `[::1]:8080`).
    Host { host: String, port: Option<u16> },
    /// Domain suffix match (`.example.com`, `*.example.com`) with optional port.
    DomainSuffix { suffix: String, port: Option<u16> },
    /// IPv4 or IPv6 CIDR block (`10.0.0.0/8`, `fd00::/8`).
    IpCidr { network: IpAddr, prefix_len: u8 },
}

/// Runtime proxy configuration shared across transport, CEF, CDP, cache, and custody guards.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum ProxyPolicy {
    /// No proxy configured; connect directly.
    #[default]
    Direct,
    /// Single explicit proxy URL (`--proxy <URL>` or `PLEB_PROXY=<URL>`).
    Explicit(String),
    /// Opt-in environment proxy policy (`--proxy env` or `PLEB_PROXY=env`),
    /// reading `HTTP_PROXY`/`http_proxy`, `HTTPS_PROXY`/`https_proxy`, and
    /// `NO_PROXY`/`no_proxy` (explicitly ignoring `ALL_PROXY`).
    Env {
        http_proxy: Option<String>,
        https_proxy: Option<String>,
        no_proxy: Vec<NoProxyRule>,
    },
}

impl fmt::Debug for ProxyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct => f.write_str("Direct"),
            Self::Explicit(raw) => f
                .debug_tuple("Explicit")
                .field(&ParsedProxyUrl::sanitize_for_display(raw))
                .finish(),
            Self::Env {
                http_proxy,
                https_proxy,
                no_proxy,
            } => f
                .debug_struct("Env")
                .field(
                    "http_proxy",
                    &http_proxy
                        .as_deref()
                        .map(ParsedProxyUrl::sanitize_for_display),
                )
                .field(
                    "https_proxy",
                    &https_proxy
                        .as_deref()
                        .map(ParsedProxyUrl::sanitize_for_display),
                )
                .field("no_proxy_rules", &no_proxy.len())
                .finish(),
        }
    }
}

impl ProxyPolicy {
    /// Parse a CLI `--proxy` or `PLEB_PROXY` value.
    ///
    /// Blank or absent values become `Direct`. The ASCII case-insensitive
    /// sentinel `"env"` opts in to `ProxyPolicy::from_env()`. Any other
    /// non-empty value becomes `ProxyPolicy::Explicit`.
    pub fn from_arg(raw: Option<&str>) -> Self {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Direct;
        };
        if trimmed.eq_ignore_ascii_case("env") {
            Self::from_env()
        } else {
            Self::Explicit(trimmed.to_string())
        }
    }

    /// Construct an explicit proxy policy without interpreting `"env"`.
    pub fn from_explicit_opt(raw: Option<&str>) -> Self {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => Self::Explicit(url.to_string()),
            None => Self::Direct,
        }
    }

    /// Read `HTTP_PROXY`/`http_proxy`, `HTTPS_PROXY`/`https_proxy`, and
    /// `NO_PROXY`/`no_proxy` from the current process environment (ignoring `ALL_PROXY`).
    pub fn from_env() -> Self {
        let read = |lower: &str, upper: &str| {
            std::env::var(lower)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| std::env::var(upper).ok().filter(|v| !v.trim().is_empty()))
        };
        Self::from_env_vars(
            read("http_proxy", "HTTP_PROXY").as_deref(),
            read("https_proxy", "HTTPS_PROXY").as_deref(),
            read("no_proxy", "NO_PROXY").as_deref(),
        )
    }

    /// Construct an `Env` policy from explicit environment strings (pure helper for tests).
    pub fn from_env_vars(
        http_proxy: Option<&str>,
        https_proxy: Option<&str>,
        no_proxy: Option<&str>,
    ) -> Self {
        let clean = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self::Env {
            http_proxy: clean(http_proxy),
            https_proxy: clean(https_proxy),
            no_proxy: no_proxy.map(parse_no_proxy_list).unwrap_or_default(),
        }
    }

    /// Returns true whenever any proxy mode (`Explicit` or `Env`) is active.
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Direct)
    }

    /// Returns true when `--proxy env` / `PLEB_PROXY=env` is active.
    pub fn is_env(&self) -> bool {
        matches!(self, Self::Env { .. })
    }

    /// Returns the explicit proxy URL if this policy is `Explicit`.
    pub fn explicit_url(&self) -> Option<&str> {
        match self {
            Self::Explicit(url) => Some(url.as_str()),
            Self::Direct | Self::Env { .. } => None,
        }
    }

    /// Select the proxy URL (if any) for a single target `url`.
    pub fn for_url(&self, url: &Url) -> Option<&str> {
        match self {
            Self::Direct => None,
            Self::Explicit(raw) => Some(raw.as_str()),
            Self::Env {
                http_proxy,
                https_proxy,
                no_proxy,
            } => select_env_proxy(url, http_proxy.as_ref(), https_proxy.as_ref(), no_proxy)
                .map(String::as_str),
        }
    }

    /// Validate and resolve a single proxy URL for CEF (`--proxy-server`).
    ///
    /// Refuses `ProxyPolicy::Env` when `NO_PROXY` is non-empty or when
    /// `HTTP_PROXY` and `HTTPS_PROXY` differ because CEF only accepts a single
    /// `--proxy-server` without per-host `NO_PROXY` enforcement.
    pub fn cef_proxy_url(&self) -> Result<Option<&str>, String> {
        match self {
            Self::Direct => Ok(None),
            Self::Explicit(raw) => Ok(Some(raw.as_str())),
            Self::Env {
                http_proxy,
                https_proxy,
                no_proxy,
            } => {
                if !no_proxy.is_empty() {
                    return Err(
                        "CEF rendering cannot be used with --proxy env when NO_PROXY is set because CEF does not enforce per-host NO_PROXY bypass rules"
                            .to_string(),
                    );
                }
                match (http_proxy.as_deref(), https_proxy.as_deref()) {
                    (None, None) => Ok(None),
                    (Some(http), Some(https)) if proxy_urls_equivalent(http, https) => {
                        Ok(Some(https))
                    }
                    _ => Err(
                        "CEF rendering cannot be used with --proxy env when HTTP_PROXY and HTTPS_PROXY differ because CEF only supports a single --proxy-server"
                            .to_string(),
                    ),
                }
            }
        }
    }

    /// Validate and normalize the single `--proxy-server` argument for CEF.
    ///
    /// Enforces both `cef_proxy_url()` (`NO_PROXY` / split env refusal) and CEF
    /// argv safety (supported scheme, no credentials, no query or fragment).
    pub fn cef_proxy_arg(&self) -> Result<Option<String>, String> {
        self.cef_proxy_url()?
            .map(validate_cef_proxy_url)
            .transpose()
    }
}

/// Validate and normalize a proxy URL before passing `--proxy-server=` to `pleb-renderer`.
///
/// Refuses credential-bearing, query/fragment-bearing, or unsupported proxy URLs so
/// secrets are never exposed on process argv (`ps` / `/proc/<pid>/cmdline`).
pub(crate) fn validate_cef_proxy_url(raw: &str) -> Result<String, String> {
    let parsed = ParsedProxyUrl::parse(raw)?;
    if parsed.has_credentials() {
        return Err(
            "CEF renderer refuses credential-bearing proxy URLs to avoid exposing secrets in process argv; use an unauthenticated local proxy forwarder or --render cronet"
                .to_string(),
        );
    }
    if parsed.has_query_or_fragment() {
        return Err(
            "CEF renderer refuses proxy URLs containing query or fragment components".to_string(),
        );
    }
    Ok(parsed.display_url())
}

fn proxy_urls_equivalent(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (Ok(pa), Ok(pb)) = (ParsedProxyUrl::parse(a), ParsedProxyUrl::parse(b)) else {
        return false;
    };
    pa.is_equivalent_to(&pb)
}

/// Parse a comma-separated `NO_PROXY` list into structured rules.
pub(crate) fn parse_no_proxy_list(raw: &str) -> Vec<NoProxyRule> {
    let mut rules = Vec::new();
    for entry in raw.split(',') {
        let token = entry.trim();
        if token.is_empty() {
            continue;
        }
        if token == "*" {
            rules.push(NoProxyRule::Any);
            continue;
        }
        if let Some(rule) = parse_no_proxy_rule(token) {
            rules.push(rule);
        }
    }
    rules
}

fn parse_no_proxy_rule(token: &str) -> Option<NoProxyRule> {
    if let Some((ip_part, prefix_part)) = token.split_once('/') {
        let cleaned_ip = ip_part.trim().trim_start_matches('[').trim_end_matches(']');
        let ip: IpAddr = cleaned_ip.parse().ok()?;
        let prefix_len: u8 = prefix_part.trim().parse().ok()?;
        let max_bits = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix_len <= max_bits {
            return Some(NoProxyRule::IpCidr {
                network: ip,
                prefix_len,
            });
        }
        return None;
    }
    let (host_part, port) = split_host_and_optional_port(token)?;
    if let Some(suffix) = host_part
        .strip_prefix("*.")
        .or_else(|| host_part.strip_prefix('.'))
    {
        let suffix = suffix.trim_end_matches('.').to_ascii_lowercase();
        if suffix.is_empty() || suffix.contains('*') {
            return None;
        }
        return Some(NoProxyRule::DomainSuffix { suffix, port });
    }
    let normalized = host_part.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized.contains('*') {
        return None;
    }
    let host = match normalized.parse::<IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => normalized,
    };
    Some(NoProxyRule::Host { host, port })
}

fn split_host_and_optional_port(token: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = token.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        if addr.is_empty() {
            return None;
        }
        if tail.is_empty() {
            return Some((addr, None));
        }
        let port = tail
            .strip_prefix(':')?
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)?;
        return Some((addr, Some(port)));
    }
    if token.parse::<IpAddr>().is_ok() {
        return Some((token, None));
    }
    if let Some((host, port_str)) = token.rsplit_once(':') {
        if host.contains(':') {
            // Multiple colons without brackets and failed IpAddr parse -> malformed IPv6.
            return None;
        }
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some((host, Some(port)));
    }
    Some((token, None))
}

/// Evaluate whether `url` matches any rule in `no_proxy`.
pub(crate) fn matches_no_proxy(url: &Url, no_proxy: &[NoProxyRule]) -> bool {
    if no_proxy.is_empty() {
        return false;
    }
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let unbracketed = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let host_ip = unbracketed.parse::<IpAddr>().ok();
    let host = match host_ip {
        Some(ip) => ip.to_string(),
        None => unbracketed,
    };
    let url_port = url.port_or_known_default();

    for rule in no_proxy {
        match rule {
            NoProxyRule::Any => return true,
            NoProxyRule::Host {
                host: rule_host,
                port,
            } => {
                if port.is_some() && *port != url_port {
                    continue;
                }
                if host == *rule_host {
                    return true;
                }
            }
            NoProxyRule::DomainSuffix { suffix, port } => {
                if port.is_some() && *port != url_port {
                    continue;
                }
                if host == *suffix
                    || (host.len() > suffix.len()
                        && host.ends_with(suffix.as_str())
                        && host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
                {
                    return true;
                }
            }
            NoProxyRule::IpCidr {
                network,
                prefix_len,
            } => {
                if let Some(ip) = host_ip {
                    if ip_in_cidr(ip, *network, *prefix_len) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn ip_in_cidr(ip: IpAddr, network: IpAddr, prefix_len: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            if prefix_len == 0 {
                return true;
            }
            let mask = u32::MAX
                .checked_shl(32 - u32::from(prefix_len))
                .unwrap_or(0);
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            if prefix_len == 0 {
                return true;
            }
            let mask = u128::MAX
                .checked_shl(128 - u32::from(prefix_len))
                .unwrap_or(0);
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        (IpAddr::V6(v6), IpAddr::V4(b)) => v6
            .to_ipv4_mapped()
            .is_some_and(|a| ip_in_cidr(IpAddr::V4(a), IpAddr::V4(b), prefix_len)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_proxy_matches_all_supported_forms_and_rejects_mismatches() {
        let rules = parse_no_proxy_list(
            "localhost, EXAMPLE.COM., .corp.internal., *.staging.org:8443, \
             api.local:8080, [2001:0db8::0001]:9000, ::1, 10.0.0.0/8, \
             192.168.1.0/24, fd00::/8, bad:99999, bad:port, 10.0.0.1/33",
        );

        let should_bypass = [
            "http://localhost/",
            "http://LOCALHOST:3000/test",
            "https://example.com/a",
            "https://EXAMPLE.COM./a",
            "https://corp.internal/",
            "https://sub.corp.internal/path",
            "https://APP.SUB.CORP.INTERNAL./path",
            "https://staging.org:8443/",
            "https://a.staging.org:8443/x",
            "http://api.local:8080/v1",
            "http://[2001:db8::1]:9000/metrics",
            "http://[::1]/health",
            "http://[::1]:8080/health",
            "http://10.42.0.7/internal",
            "http://[::ffff:10.42.0.7]/internal",
            "http://192.168.1.55:8080/",
            "http://[fd12:3456::1]/",
        ];
        for raw in should_bypass {
            let url = Url::parse(raw).unwrap();
            assert!(
                matches_no_proxy(&url, &rules),
                "expected NO_PROXY match for {raw}"
            );
        }

        let should_proxy = [
            "https://sub.example.com/",
            "https://notcorp.internal/",
            "https://a.staging.org/",
            "https://a.staging.org:443/",
            "http://api.local:9090/",
            "http://api.local/",
            "http://[2001:db8::1]:9001/",
            "http://[2001:db8::2]:9000/",
            "http://192.168.2.1/",
            "http://11.0.0.1/",
            "http://[fe80::1]/",
            "https://public.example.org/",
        ];
        for raw in should_proxy {
            let url = Url::parse(raw).unwrap();
            assert!(
                !matches_no_proxy(&url, &rules),
                "expected NO_PROXY miss for {raw}"
            );
        }

        let wildcard = parse_no_proxy_list(" * ");
        assert!(matches_no_proxy(
            &Url::parse("https://anything.example.org/").unwrap(),
            &wildcard
        ));
    }

    #[test]
    fn env_policy_routes_per_scheme_and_ignores_all_proxy() {
        let policy = ProxyPolicy::from_env_vars(
            Some("http://http-proxy.local:8080"),
            Some("http://https-proxy.local:8443"),
            Some("bypass.example.com, .internal.lan"),
        );
        assert!(policy.is_active());
        assert!(policy.is_env());
        assert_eq!(policy.explicit_url(), None);
        assert_eq!(
            policy.for_url(&Url::parse("http://public.example.org/a").unwrap()),
            Some("http://http-proxy.local:8080")
        );
        assert_eq!(
            policy.for_url(&Url::parse("https://public.example.org/a").unwrap()),
            Some("http://https-proxy.local:8443")
        );
        assert_eq!(
            policy.for_url(&Url::parse("https://bypass.example.com/a").unwrap()),
            None
        );
        assert_eq!(
            policy.for_url(&Url::parse("http://svc.internal.lan/a").unwrap()),
            None
        );

        // Verify ALL_PROXY / all_proxy are never read by ProxyPolicy::from_env().
        let saved_http = std::env::var_os("http_proxy");
        let saved_http_up = std::env::var_os("HTTP_PROXY");
        let saved_https = std::env::var_os("https_proxy");
        let saved_https_up = std::env::var_os("HTTPS_PROXY");
        let saved_no = std::env::var_os("no_proxy");
        let saved_no_up = std::env::var_os("NO_PROXY");
        let saved_all = std::env::var_os("all_proxy");
        let saved_all_up = std::env::var_os("ALL_PROXY");

        for var in [
            "http_proxy",
            "HTTP_PROXY",
            "https_proxy",
            "HTTPS_PROXY",
            "no_proxy",
            "NO_PROXY",
        ] {
            std::env::remove_var(var);
        }
        std::env::set_var("ALL_PROXY", "socks5://ignored-upper.local:1080");
        std::env::set_var("all_proxy", "socks5://ignored-lower.local:1080");

        let from_env = ProxyPolicy::from_env();

        let restore = |name: &str, val: Option<std::ffi::OsString>| match val {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        };
        restore("http_proxy", saved_http);
        restore("HTTP_PROXY", saved_http_up);
        restore("https_proxy", saved_https);
        restore("HTTPS_PROXY", saved_https_up);
        restore("no_proxy", saved_no);
        restore("NO_PROXY", saved_no_up);
        restore("all_proxy", saved_all);
        restore("ALL_PROXY", saved_all_up);

        assert_eq!(
            from_env,
            ProxyPolicy::Env {
                http_proxy: None,
                https_proxy: None,
                no_proxy: Vec::new(),
            }
        );
        assert_eq!(
            from_env.for_url(&Url::parse("https://example.org/").unwrap()),
            None
        );
    }

    #[test]
    fn debug_redacts_proxy_credentials() {
        let explicit =
            ProxyPolicy::Explicit("http://user_secret:pass_secret@proxy.lan:3128".into());
        let dbg_exp = format!("{explicit:?}");
        assert!(!dbg_exp.contains("user_secret"), "{dbg_exp}");
        assert!(!dbg_exp.contains("pass_secret"), "{dbg_exp}");
        assert!(dbg_exp.contains("http://proxy.lan:3128"), "{dbg_exp}");

        let env = ProxyPolicy::from_env_vars(
            Some("http://u1_secret:p1_secret@h1.lan:8080"),
            Some("socks5://u2_secret:p2_secret@h2.lan:1080"),
            Some("localhost"),
        );
        let dbg_env = format!("{env:?}");
        assert!(!dbg_env.contains("u1_secret"), "{dbg_env}");
        assert!(!dbg_env.contains("p1_secret"), "{dbg_env}");
        assert!(!dbg_env.contains("u2_secret"), "{dbg_env}");
        assert!(!dbg_env.contains("p2_secret"), "{dbg_env}");
        assert!(dbg_env.contains("http://h1.lan:8080"), "{dbg_env}");
        assert!(dbg_env.contains("socks5://h2.lan:1080"), "{dbg_env}");
    }

    #[test]
    fn cef_proxy_url_refuses_no_proxy_and_split_env_proxies() {
        assert_eq!(ProxyPolicy::Direct.cef_proxy_url(), Ok(None));
        assert_eq!(
            ProxyPolicy::Explicit("http://proxy.lan:8080".into()).cef_proxy_url(),
            Ok(Some("http://proxy.lan:8080"))
        );

        let unified = ProxyPolicy::from_env_vars(
            Some("http://proxy.lan:8080"),
            Some("http://proxy.lan:8080"),
            None,
        );
        assert_eq!(unified.cef_proxy_url(), Ok(Some("http://proxy.lan:8080")));

        let empty_env = ProxyPolicy::from_env_vars(None, None, None);
        assert_eq!(empty_env.cef_proxy_url(), Ok(None));

        let with_no_proxy = ProxyPolicy::from_env_vars(
            Some("http://proxy.lan:8080"),
            Some("http://proxy.lan:8080"),
            Some("localhost"),
        );
        assert!(with_no_proxy
            .cef_proxy_url()
            .unwrap_err()
            .contains("NO_PROXY"));

        let split = ProxyPolicy::from_env_vars(
            Some("http://proxy-a.lan:8080"),
            Some("http://proxy-b.lan:8080"),
            None,
        );
        assert!(split.cef_proxy_url().unwrap_err().contains("HTTP_PROXY"));

        let http_only = ProxyPolicy::from_env_vars(Some("http://proxy-a.lan:8080"), None, None);
        assert!(http_only.cef_proxy_url().is_err());

        let https_only = ProxyPolicy::from_env_vars(None, Some("http://proxy-b.lan:8080"), None);
        assert!(https_only.cef_proxy_url().is_err());
    }

    #[test]
    fn cef_proxy_url_normalizes_equivalent_urls_and_rejects_mismatches() {
        // Equivalent URLs differing only by trailing slash, case, or default port match cleanly.
        let slash_equiv = ProxyPolicy::from_env_vars(
            Some("http://proxy.example:8080"),
            Some("http://proxy.example:8080/"),
            None,
        );
        assert_eq!(
            slash_equiv.cef_proxy_url(),
            Ok(Some("http://proxy.example:8080/"))
        );

        let default_port_equiv = ProxyPolicy::from_env_vars(
            Some("HTTP://PROXY.EXAMPLE:80"),
            Some("http://proxy.example/"),
            None,
        );
        assert_eq!(
            default_port_equiv.cef_proxy_url(),
            Ok(Some("http://proxy.example/"))
        );

        let socks_equiv = ProxyPolicy::from_env_vars(
            Some("socks5://proxy.example"),
            Some("socks5://proxy.example:1080/"),
            None,
        );
        assert_eq!(
            socks_equiv.cef_proxy_url(),
            Ok(Some("socks5://proxy.example:1080/"))
        );

        // Distinct ports, schemes, or credentials still fail closed.
        for (http, https) in [
            ("http://proxy.example:8080", "http://proxy.example:8443"),
            ("http://proxy.example:8080", "https://proxy.example:8080"),
            (
                "http://u1:p1@proxy.example:8080",
                "http://u2:p1@proxy.example:8080",
            ),
            (
                "http://u1:p1@proxy.example:8080",
                "http://u1:p2@proxy.example:8080",
            ),
        ] {
            let mismatch = ProxyPolicy::from_env_vars(Some(http), Some(https), None);
            assert!(
                mismatch.cef_proxy_url().is_err(),
                "expected mismatch error for http={http:?} https={https:?}"
            );
        }
    }

    #[test]
    fn cef_proxy_arg_rejects_credentials_query_fragment_and_normalizes_valid() {
        assert_eq!(ProxyPolicy::Direct.cef_proxy_arg(), Ok(None));
        assert_eq!(
            ProxyPolicy::Explicit("http://127.0.0.1:8080/".into()).cef_proxy_arg(),
            Ok(Some("http://127.0.0.1:8080".to_string()))
        );
        for bad in [
            ProxyPolicy::Explicit("http://u:p@127.0.0.1:3128".into()),
            ProxyPolicy::Explicit("http://127.0.0.1:3128/?token=secret".into()),
            ProxyPolicy::Explicit("http://127.0.0.1:3128/#frag".into()),
            ProxyPolicy::Explicit("ftp://127.0.0.1:3128".into()),
            ProxyPolicy::from_env_vars(
                Some("http://u:p@127.0.0.1:3128"),
                Some("http://u:p@127.0.0.1:3128"),
                None,
            ),
        ] {
            assert!(
                bad.cef_proxy_arg().is_err(),
                "expected cef_proxy_arg error for {bad:?}"
            );
        }
    }
}
