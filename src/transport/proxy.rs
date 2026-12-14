//! Unified proxy routing policy (`Direct`, `Explicit`, or opt-in `Env`).

use std::fmt;
use std::net::IpAddr;

use url::Url;

use crate::context::sanitize_proxy_url_for_display;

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
                .field(&sanitize_proxy_url_for_display(raw))
                .finish(),
            Self::Env {
                http_proxy,
                https_proxy,
                no_proxy,
            } => f
                .debug_struct("Env")
                .field(
                    "http_proxy",
                    &http_proxy.as_deref().map(sanitize_proxy_url_for_display),
                )
                .field(
                    "https_proxy",
                    &https_proxy.as_deref().map(sanitize_proxy_url_for_display),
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
            } => {
                if matches_no_proxy(url, no_proxy) {
                    return None;
                }
                match url.scheme() {
                    "https" => https_proxy.as_deref(),
                    "http" => http_proxy.as_deref(),
                    _ => None,
                }
            }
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
                if http_proxy != https_proxy {
                    return Err(
                        "CEF rendering cannot be used with --proxy env when HTTP_PROXY and HTTPS_PROXY differ because CEF only supports a single --proxy-server"
                            .to_string(),
                    );
                }
                Ok(https_proxy.as_deref())
            }
        }
    }
}

/// Parse a comma-separated `NO_PROXY` list into structured rules.
pub fn parse_no_proxy_list(raw: &str) -> Vec<NoProxyRule> {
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
    // Preliminary parser; Slice 2B expands full CIDR / wildcard / [IPv6]:port coverage.
    if let Some((ip_part, prefix_part)) = token.split_once('/') {
        let ip: IpAddr = ip_part.trim().parse().ok()?;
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
        if suffix.is_empty() {
            return None;
        }
        return Some(NoProxyRule::DomainSuffix { suffix, port });
    }
    let host = host_part.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(NoProxyRule::Host { host, port })
}

fn split_host_and_optional_port(token: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = token.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        if tail.is_empty() {
            return Some((addr, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((addr, Some(port)));
    }
    if token.parse::<IpAddr>().is_ok() {
        return Some((token, None));
    }
    if let Some((host, port_str)) = token.rsplit_once(':') {
        if !host.contains(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                return Some((host, Some(port)));
            }
        }
    }
    Some((token, None))
}

/// Evaluate whether `url` matches any rule in `no_proxy`.
pub fn matches_no_proxy(url: &Url, no_proxy: &[NoProxyRule]) -> bool {
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let url_port = url.port_or_known_default();
    let host_ip = host.parse::<IpAddr>().ok();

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
        _ => false,
    }
}
