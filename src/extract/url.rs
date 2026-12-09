use std::borrow::Cow;
use std::string::FromUtf8Error;
use url::Url;

const TRACKING_PARAMETERS: &[&str] = &[
    "fbclid", "gclid", "dclid", "msclkid", "mc_cid", "mc_eid", "igshid", "_hsenc", "_hsmi",
    "ref_src",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedUrl {
    Resolved(String),
    UnwrapText,
    Drop,
}

pub(crate) const OFFLINE_NO_BASE_URL: &str = "pleb-offline://none/";

/// Resolve a raw `href`/`src` attribute against `base` and strip tracking query parameters.
pub fn resolve_and_clean_url(raw: &str, base: &Url) -> ResolvedUrl {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ResolvedUrl::Drop;
    }

    if has_non_navigable_scheme(trimmed) {
        return ResolvedUrl::UnwrapText;
    }

    if trimmed.starts_with('#') {
        return ResolvedUrl::Resolved(trimmed.to_string());
    }

    if base.scheme() == "pleb-offline" {
        if let Ok(mut abs) = Url::parse(trimmed) {
            if matches!(abs.scheme(), "javascript" | "vbscript" | "data") {
                return ResolvedUrl::UnwrapText;
            }
            strip_tracking_parameters(&mut abs);
            return ResolvedUrl::Resolved(abs.to_string());
        }
        return ResolvedUrl::Resolved(trimmed.to_string());
    }

    let Ok(mut resolved) = base.join(trimmed) else {
        return ResolvedUrl::UnwrapText;
    };

    if matches!(resolved.scheme(), "javascript" | "vbscript" | "data") {
        return ResolvedUrl::UnwrapText;
    }

    strip_tracking_parameters(&mut resolved);
    ResolvedUrl::Resolved(resolved.to_string())
}

pub fn clean_url(url: &Url) -> Url {
    let mut cleaned = url.clone();
    strip_tracking_parameters(&mut cleaned);
    cleaned
}

/// Strip known tracking parameters without re-encoding queries that contain none.
pub fn strip_tracking_parameters(url: &mut Url) {
    let Some(query) = url.query() else {
        return;
    };
    if query.is_empty() {
        return;
    }

    let mut matched_any = false;
    let mut kept: Vec<&str> = Vec::new();

    for segment in query.split('&') {
        let raw_key = segment.split('=').next().unwrap_or(segment);
        if !raw_key.is_empty() && is_tracking_parameter_key(raw_key) {
            matched_any = true;
        } else {
            kept.push(segment);
        }
    }

    if !matched_any {
        return;
    }

    if kept.iter().all(|s| s.is_empty()) {
        url.set_query(None);
    } else {
        let updated: Vec<&str> = kept.into_iter().filter(|s| !s.is_empty()).collect();
        if updated.is_empty() {
            url.set_query(None);
        } else {
            let joined = updated.join("&");
            url.set_query(Some(&joined));
        }
    }
}

pub fn normalize_crawl_url(url: &Url) -> String {
    let mut cleaned = url.clone();
    cleaned.set_fragment(None);
    strip_tracking_parameters(&mut cleaned);
    if cleaned.path().len() > 1 && cleaned.path().ends_with('/') {
        let trimmed = cleaned.path().trim_end_matches('/').to_string();
        if trimmed.is_empty() {
            cleaned.set_path("/");
        } else {
            cleaned.set_path(&trimmed);
        }
    }
    cleaned.to_string()
}

fn has_non_navigable_scheme(raw: &str) -> bool {
    let prefix: String = raw
        .chars()
        .filter(|&c| !c.is_ascii_control() && !c.is_ascii_whitespace())
        .take(16)
        .collect::<String>()
        .to_ascii_lowercase();

    prefix.starts_with("javascript:")
        || prefix.starts_with("vbscript:")
        || prefix.starts_with("data:")
}

fn is_tracking_parameter_key(raw_key: &str) -> bool {
    let decoded = percent_decode(raw_key)
        .map(|cow| cow.to_ascii_lowercase())
        .unwrap_or_else(|_| raw_key.to_ascii_lowercase());
    decoded.starts_with("utm_") || TRACKING_PARAMETERS.contains(&decoded.as_str())
}

/// Percent-encode every byte except RFC 3986 unreserved characters (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`).
pub(crate) fn percent_encode(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let is_unreserved = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
    let Some(first_escaped) = bytes.iter().position(|&b| !is_unreserved(b)) else {
        return Cow::Borrowed(input);
    };

    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() + 16);
    out.push_str(&input[..first_escaped]);
    for &b in &bytes[first_escaped..] {
        if is_unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    Cow::Owned(out)
}

/// Percent-decode UTF-8 text. Preserves literal `+` and malformed `%` sequences unchanged.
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
                bytes.get(i + 1).copied().and_then(hex_nibble),
                bytes.get(i + 2).copied().and_then(hex_nibble),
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

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod percent_tests {
    use super::*;

    #[test]
    fn percent_encode_preserves_unreserved_and_encodes_utf8() {
        assert!(matches!(
            percent_encode("abc-123._~XYZ"),
            Cow::Borrowed("abc-123._~XYZ")
        ));
        assert_eq!(
            percent_encode("hello world+more/"),
            "hello%20world%2Bmore%2F"
        );
        assert_eq!(percent_encode("café"), "caf%C3%A9");
    }

    #[test]
    fn percent_decode_handles_valid_malformed_and_invalid_utf8() {
        assert!(matches!(
            percent_decode("plain+text"),
            Ok(Cow::Borrowed("plain+text"))
        ));
        assert_eq!(percent_decode("a%20b%2bc%C3%A9").unwrap(), "a b+cé");
        assert_eq!(percent_decode("100%ZZ%2").unwrap(), "100%ZZ%2");
        assert_eq!(percent_decode("%2G%20").unwrap(), "%2G ");
        assert!(percent_decode("%FF%FE").is_err());
    }
}
