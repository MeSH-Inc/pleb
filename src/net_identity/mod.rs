//! Stateless network identity, host/IP privacy classification, attached host interface checks,
//! offline Public Suffix List lookup, and signed/credential URL parameter detection (Layer 0).

mod attached;
pub mod public_suffix;

use std::borrow::Cow;
use std::net::IpAddr;
use std::string::FromUtf8Error;
use url::Url;

fn is_private_v4(v4: std::net::Ipv4Addr) -> bool {
    matches!(
        v4.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

pub fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return v4.is_loopback();
                }
                v6.is_loopback()
            }
        };
    }
    false
}

/// Whether `ip` is not a public address, or is one that leads back to this computer or its
/// network.
pub fn is_local_or_private_ip(ip: IpAddr) -> bool {
    is_local_or_private_ip_with(ip, &mut attached::InterfaceSnapshot::new())
}

fn is_local_or_private_ip_with(ip: IpAddr, ifaces: &mut attached::InterfaceSnapshot) -> bool {
    is_reserved_ip(ip) || ifaces.is_attached(ip)
}

fn is_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            if segments[0] & 0xe000 != 0x2000 {
                return true;
            }
            match segments {
                [0x2001, 1, 0, 0, 0, 0, 0, 1..=3]
                | [0x2001, 3, ..]
                | [0x2001, 4, 0x112, ..]
                | [0x2001, 0x30..=0x3f, ..] => false,
                [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0x0fff, ..] => true,
                _ => false,
            }
        }
    }
}

/// Public egress requires a nonempty DNS answer set containing only public addresses.
pub fn resolved_addresses_are_public(addresses: &[std::net::SocketAddr]) -> bool {
    let mut ifaces = attached::InterfaceSnapshot::new();
    !addresses.is_empty()
        && addresses
            .iter()
            .all(|addr| !is_local_or_private_ip_with(addr.ip(), &mut ifaces))
}

/// What a non-public address leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalKind {
    /// This computer.
    Loopback,
    /// The link, where cloud hosts serve their metadata.
    LinkLocal,
    /// Another address of this computer, or a private network.
    Private,
}

/// `None` for an address a page may name.
///
/// Two kinds of answer look reserved but stand for a public site: a VPN or proxy tool may answer
/// every name from 198.18.0.0/15 and route it itself, and an IPv6-only network answers with the
/// IPv4 address inside 64:ff9b::/96.
#[cfg(test)]
fn local_kind(ip: IpAddr) -> Option<LocalKind> {
    local_kind_with(ip, &mut attached::InterfaceSnapshot::new())
}

fn local_kind_with(ip: IpAddr, ifaces: &mut attached::InterfaceSnapshot) -> Option<LocalKind> {
    let ip = match ip {
        IpAddr::V6(v6) => match v6.segments() {
            [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
                IpAddr::V4(((u32::from(high) << 16) | u32::from(low)).into())
            }
            _ => ip,
        },
        IpAddr::V4(_) => ip,
    };
    match ip {
        IpAddr::V4(v4) => match v4.octets() {
            [198, 18 | 19, ..] => return None,
            [0 | 127, ..] => return Some(LocalKind::Loopback),
            [169, 254, ..] => return Some(LocalKind::LinkLocal),
            _ => {}
        },
        IpAddr::V6(v6) if v6.is_loopback() || v6.is_unspecified() => {
            return Some(LocalKind::Loopback)
        }
        IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80 => return Some(LocalKind::LinkLocal),
        IpAddr::V6(_) => {}
    }
    is_local_or_private_ip_with(ip, ifaces).then_some(LocalKind::Private)
}

/// Whether any of `addresses` is one that a page on a public site must not send pleb to.
pub fn leads_to_local(addresses: &[std::net::SocketAddr]) -> bool {
    let mut ifaces = attached::InterfaceSnapshot::new();
    addresses
        .iter()
        .any(|addr| local_kind_with(addr.ip(), &mut ifaces).is_some())
}

/// Whether the host with addresses `from` is itself on the kind of network that `to` leads to.
pub fn reaches_same_kind(from: &[std::net::SocketAddr], to: &[std::net::SocketAddr]) -> bool {
    let mut ifaces = attached::InterfaceSnapshot::new();
    let from: Vec<_> = from
        .iter()
        .map(|addr| local_kind_with(addr.ip(), &mut ifaces))
        .collect();
    !from.is_empty()
        && !from.contains(&None)
        && to.iter().all(|addr| {
            local_kind_with(addr.ip(), &mut ifaces).is_none_or(|kind| from.contains(&Some(kind)))
        })
}

fn is_ambiguous_numeric_ipv4(norm: &str) -> bool {
    if norm.is_empty() {
        return false;
    }
    let all_num_or_dot = norm
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f' | b'x' | b'.'));
    if !all_num_or_dot {
        return false;
    }
    let tld = norm.rsplit_once('.').map_or(norm, |(_, tail)| tail);
    tld.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

pub fn is_local_or_private_host(host: &str) -> bool {
    if host.is_empty() {
        return true;
    }
    let (inner, bracketed) = if host.len() >= 2 && host.starts_with('[') && host.ends_with(']') {
        (&host[1..host.len() - 1], true)
    } else {
        (host, false)
    };
    // Fail closed on repeated, nested, or unmatched brackets (e.g. "[[::1]]", "[::1").
    if inner.as_bytes().iter().any(|&b| b == b'[' || b == b']') {
        return true;
    }
    let trimmed = if bracketed {
        inner
    } else {
        inner.trim_end_matches('.')
    };
    if trimmed.is_empty() || trimmed.len() >= 256 {
        return true;
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return true;
    }
    let normalized = trimmed.to_ascii_lowercase();
    if bracketed {
        return match normalized.parse::<std::net::Ipv6Addr>() {
            Ok(v6) => is_local_or_private_ip(IpAddr::V6(v6)),
            Err(_) => true,
        };
    }
    if normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return is_local_or_private_ip(ip);
    }
    if normalized.contains(':') {
        // Unparsed colon (e.g. IPv6 zone ID or unstripped host:port) fails closed.
        return true;
    }
    is_ambiguous_numeric_ipv4(&normalized)
}

pub(crate) fn is_shared_public_suffix(domain: &str) -> bool {
    public_suffix::registrable_domain(domain).is_none()
}

/// Derives the stable storage directory key for a proxy configuration (`"direct"` or `"proxy-<fnv1a64>"`).
pub fn storage_key(proxy: Option<&str>) -> String {
    let trimmed = proxy.map(str::trim).filter(|s| !s.is_empty());
    let Some(proxy_url) = trimmed else {
        return "direct".to_string();
    };
    let hash = crate::fnv1a_64_extend(crate::FNV1A_64_OFFSET_BASIS, proxy_url.as_bytes());
    format!("proxy-{hash:016x}")
}

/// Incremental single-pass detector for credential-bearing and cloud presigned URL parameters.
#[derive(Default)]
pub(crate) struct SignedParamState {
    signed: bool,
    has_sig: bool,
    has_sas: bool,
    has_signature: bool,
    has_exp_or_policy: bool,
}

impl SignedParamState {
    const MAX_KEY_LEN: usize = 20;

    pub(crate) fn observe_key(&mut self, key: &str) -> bool {
        if self.signed {
            return true;
        }
        let len = key.len();
        if !(2..=Self::MAX_KEY_LEN).contains(&len) {
            return false;
        }
        let mut buf = [0u8; Self::MAX_KEY_LEN];
        for (dst, &src) in buf.iter_mut().zip(key.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        match &buf[..len] {
            b"x-amz-signature"
            | b"x-amz-credential"
            | b"x-amz-security-token"
            | b"x-amz-algorithm"
            | b"x-goog-signature"
            | b"x-goog-credential"
            | b"x-goog-algorithm"
            | b"awsaccesskeyid"
            | b"googleaccessid"
            | b"key-pair-id"
            | b"x-oss-signature"
            | b"x-cos-signature"
            | b"x-obs-signature"
            | b"access_token"
            | b"auth_token"
            | b"id_token"
            | b"api_key"
            | b"apikey"
            | b"token" => {
                self.signed = true;
            }
            b"sig" => self.has_sig = true,
            b"se" | b"sp" | b"sv" | b"sr" | b"st" => self.has_sas = true,
            b"signature" => self.has_signature = true,
            b"expires" | b"expire" | b"exp" | b"policy" => self.has_exp_or_policy = true,
            _ => {}
        }
        self.is_signed()
    }

    fn is_signed(&self) -> bool {
        self.signed
            || (self.has_sig && self.has_sas)
            || (self.has_signature && self.has_exp_or_policy)
    }
}

pub(crate) fn percent_decode(input: &str) -> Result<Cow<'_, str>, FromUtf8Error> {
    let bytes = input.as_bytes();
    let Some(first_pct) = bytes.iter().position(|&b| b == b'%') else {
        return Ok(Cow::Borrowed(input));
    };

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..first_pct]);
    let mut i = first_pct;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(crate::hex_nibble),
                bytes.get(i + 2).copied().and_then(crate::hex_nibble),
            ) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map(Cow::Owned)
}

/// Returns `true` when `url` carries presigned/cryptographically signed or
/// credential-bearing query parameters that must never be cached publicly,
/// unwrapped as a redirect, or stripped.
pub(crate) fn has_signed_url_params(url: &Url) -> bool {
    let Some(query) = url.query() else {
        return false;
    };
    let mut state = SignedParamState::default();
    for segment in query.split('&') {
        let raw_key = segment.split('=').next().unwrap_or(segment);
        if !raw_key.is_empty() && raw_key.len() <= SignedParamState::MAX_KEY_LEN * 3 {
            let decoded = percent_decode(raw_key).unwrap_or(Cow::Borrowed(raw_key));
            if state.observe_key(&decoded) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_sorted_by_what_they_lead_to() {
        use LocalKind::{LinkLocal, Loopback, Private};
        for (ip, kind) in [
            ("93.184.216.34", None),
            ("2606:4700:4700::1111", None),
            ("127.0.0.1", Some(Loopback)),
            ("0.0.0.0", Some(Loopback)),
            ("::1", Some(Loopback)),
            ("::", Some(Loopback)),
            ("::ffff:127.0.0.1", Some(Loopback)),
            ("169.254.169.254", Some(LinkLocal)),
            ("fe80::1", Some(LinkLocal)),
            ("10.0.0.1", Some(Private)),
            ("192.168.1.1", Some(Private)),
            ("100.64.0.1", Some(Private)),
            ("fd00:ec2::254", Some(Private)),
            // Stand-ins for a public site: a VPN tool's answer, and IPv4 over an IPv6-only network.
            ("198.18.0.7", None),
            ("64:ff9b::5db8:d822", None),
            ("64:ff9b::7f00:1", Some(Loopback)),
            ("64:ff9b::a00:1", Some(Private)),
        ] {
            assert_eq!(local_kind(ip.parse().unwrap()), kind, "{ip}");
        }
        let at = |ip: &str| std::net::SocketAddr::new(ip.parse().unwrap(), 80);
        // One local answer among public ones is enough to refuse the name.
        assert!(leads_to_local(&[at("93.184.216.34"), at("127.0.0.1")]));
        // A host that is only partly private is not a private host.
        let private = [at("10.0.0.1")];
        assert!(reaches_same_kind(&private, &[at("10.9.9.9")]));
        assert!(!reaches_same_kind(
            &private,
            &[at("10.9.9.9"), at("127.0.0.1")]
        ));
        assert!(!reaches_same_kind(
            &[at("10.0.0.1"), at("93.184.216.34")],
            &private
        ));
        assert!(!reaches_same_kind(&[], &private));
    }
}
