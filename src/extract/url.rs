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

/// Returns `true` when `url` carries presigned/cryptographically signed or
/// credential-bearing query parameters whose query string must be preserved verbatim.
pub fn has_signed_url_params(url: &Url) -> bool {
    if crate::policy::page_cache::credential_query(url) {
        return true;
    }
    let (mut has_sig, mut has_sas_or_exp, mut has_signature, mut has_policy_or_key) =
        (false, false, false, false);
    for (key, _) in url.query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "x-amz-algorithm" | "x-goog-algorithm" | "awsaccesskeyid" | "googleaccessid"
            | "key-pair-id" | "x-oss-signature" | "x-cos-signature" | "x-obs-signature" => {
                return true
            }
            "sig" => has_sig = true,
            "sr" | "st" | "expires" | "expire" => has_sas_or_exp = true,
            "signature" => has_signature = true,
            "policy" | "exp" => has_policy_or_key = true,
            _ => {}
        }
    }
    (has_sig && has_sas_or_exp) || (has_signature && (has_sas_or_exp || has_policy_or_key))
}

/// Unwrap a single hop of a well-known tracking/outbound redirect URL (`/l`, `/l.php`,
/// `/url`, `/out`, `/redirect`, `/away`, `/link`) carrying a target in `uddg`, `url`,
/// `u`, `q`, `target`, `to`, or `dest`.
///
/// Never recurses, preserves presigned/signed outer URLs verbatim, rejects non-HTTP(S)
/// targets or targets carrying credentials, and blocks public→local/private host pivots.
/// Callers should preserve the outer URL whenever this returns `None`.
pub fn unwrap_tracking_redirect(url: &Url) -> Option<Url> {
    if !matches!(url.scheme(), "http" | "https") || has_signed_url_params(url) {
        return None;
    }
    let trimmed_path = url.path().strip_suffix('/').unwrap_or(url.path());
    let is_redirect_path = [
        "/l",
        "/l.php",
        "/url",
        "/out",
        "/redirect",
        "/away",
        "/link",
    ]
    .iter()
    .any(|p| trimmed_path.eq_ignore_ascii_case(p));
    if !is_redirect_path {
        return None;
    }
    let src_host = url.host_str()?;
    let src_is_private = crate::policy::is_local_or_private_host(src_host);

    for (key, value) in url.query_pairs() {
        let is_target_param = ["uddg", "url", "u", "q", "target", "to", "dest"]
            .iter()
            .any(|p| key.eq_ignore_ascii_case(p));
        if !is_target_param {
            continue;
        }
        let raw_target = value.trim();
        let Ok(target) = Url::parse(raw_target) else {
            continue;
        };
        if !matches!(target.scheme(), "http" | "https") {
            return None;
        }
        if !target.username().is_empty() || target.password().is_some() {
            return None;
        }
        let dst_host = target.host_str()?;
        if !src_is_private && crate::policy::is_local_or_private_host(dst_host) {
            return None;
        }
        return Some(target);
    }
    None
}

/// Strip known tracking parameters without re-encoding queries that contain none
/// or disturbing presigned/signed URLs.
pub fn strip_tracking_parameters(url: &mut Url) {
    let Some(query) = url.query() else {
        return;
    };
    if query.is_empty() || has_signed_url_params(url) {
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

    #[test]
    fn unwrap_tracking_redirect_handles_single_hop_plus_decoding_and_ssrf_guards() {
        for (raw, expected) in [
            (
                "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.example.com%2Fguide%3Fq%3Drust%2Basync&rut=abc",
                "https://docs.example.com/guide?q=rust+async",
            ),
            (
                "https://l.facebook.com/l.php?u=https%3A%2F%2Fexample.org%2Fpost%3Futm_source%3Dfb&h=xyz",
                "https://example.org/post?utm_source=fb",
            ),
            (
                "https://www.google.com/URL/?q=https://example.com/a+b&sa=U",
                "https://example.com/a%20b",
            ),
            (
                "https://redir.example.net/out?url=https%3A%2F%2Ftarget.example.net%2F",
                "https://target.example.net/",
            ),
            (
                "https://redir.example.net/Redirect/?target=http%3A%2F%2Ftarget.example.net%2Fp",
                "http://target.example.net/p",
            ),
            (
                "https://redir.example.net/away?to=https%3A%2F%2Ftarget.example.net%2Fx",
                "https://target.example.net/x",
            ),
            (
                "https://redir.example.net/link/?dest=https%3A%2F%2Ftarget.example.net%2Fy",
                "https://target.example.net/y",
            ),
            // Single hop only (nested redirect stays at first hop).
            (
                "https://a.example.com/l?uddg=https%3A%2F%2Fb.example.com%2Fout%3Furl%3Dhttps%253A%252F%252Fc.example.com%252F",
                "https://b.example.com/out?url=https%3A%2F%2Fc.example.com%2F",
            ),
            // Loopback source -> loopback target is allowed.
            (
                "http://127.0.0.1:8080/out?url=http%3A%2F%2F127.0.0.1%3A8080%2Fok",
                "http://127.0.0.1:8080/ok",
            ),
        ] {
            let parsed = Url::parse(raw).unwrap();
            assert_eq!(
                unwrap_tracking_redirect(&parsed).as_ref().map(Url::as_str),
                Some(expected),
                "raw={raw}"
            );
        }

        // Rejected targets: non-redirect path, non-HTTP(S), credentials, public->private SSRF, invalid URL.
        for rejected in [
            "https://example.com/articles/url?url=https://other.example.com/",
            "https://duckduckgo.com/l/?uddg=javascript%3Aalert(1)",
            "https://duckduckgo.com/l/?uddg=data%3Atext%2Fhtml%2Chi",
            "https://duckduckgo.com/l/?uddg=file%3A%2F%2F%2Fetc%2Fpasswd",
            "https://duckduckgo.com/l/?uddg=ftp%3A%2F%2Fexample.com%2Ffile",
            "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fuser%3Apass%40example.com%2F",
            "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fuser%40example.com%2F",
            "https://duckduckgo.com/l/?uddg=http%3A%2F%2F127.0.0.1%2Fadmin",
            "https://duckduckgo.com/l/?uddg=http%3A%2F%2Flocalhost%3A8080%2F",
            "https://duckduckgo.com/l/?uddg=http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data%2F",
            "https://duckduckgo.com/l/?uddg=http%3A%2F%2F%5B%3A%3A1%5D%2F",
            "https://duckduckgo.com/l/?uddg=http%3A%2F%2F10.0.0.1%2F",
            "https://duckduckgo.com/l/?uddg=http%3A%2F%2Fmetadata.google.internal%2F",
            "https://duckduckgo.com/l/?uddg=not-a-valid-url",
        ] {
            let parsed = Url::parse(rejected).unwrap();
            assert!(
                unwrap_tracking_redirect(&parsed).is_none(),
                "must reject {rejected}"
            );
        }

        // Shared `resolve_and_clean_url` must NEVER unwrap tracking redirects.
        let base = Url::parse("https://duckduckgo.com/").unwrap();
        let raw = "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fdoc";
        assert_eq!(
            resolve_and_clean_url(raw, &base),
            ResolvedUrl::Resolved(raw.to_string())
        );
    }

    #[test]
    fn signed_urls_are_never_unwrapped_or_stripped_even_with_redirect_paths_or_tracking_params() {
        // Signed outer URLs with redirect-shaped paths must NEVER be unwrapped or stripped.
        for signed_outer in [
            "https://files.example/link?url=https%3A%2F%2Fdest.example%2Fa&X-Amz-Signature=demo",
            "https://files.example/link?url=https%3A%2F%2Fdest.example%2Fa&utm_source=mail&X-Amz-Signature=demo",
            "https://storage.example/out?url=https%3A%2F%2Fdest.example%2Fb&X-Goog-Signature=abc123",
            "https://blob.example/redirect?target=https%3A%2F%2Fdest.example%2Fc&sig=abc&sv=2024-01-01",
            "https://cdn.example/away?to=https%3A%2F%2Fdest.example%2Fd&Signature=abc&Expires=1800000000",
            "https://cdn.example/l?u=https%3A%2F%2Fdest.example%2Fe&Key-Pair-Id=APKAI&Policy=eyJ9",
        ] {
            let mut parsed = Url::parse(signed_outer).unwrap();
            assert!(
                has_signed_url_params(&parsed),
                "expected signed URL detection for {signed_outer}"
            );
            assert!(
                unwrap_tracking_redirect(&parsed).is_none(),
                "must NOT unwrap signed outer URL {signed_outer}"
            );
            strip_tracking_parameters(&mut parsed);
            assert_eq!(
                parsed.as_str(),
                signed_outer,
                "must NOT alter signed outer URL query"
            );
        }

        // Unsigned outer redirect pointing to a signed destination unwraps cleanly, and
        // `strip_tracking_parameters` leaves the signed destination query verbatim (even with `utm_*`).
        let wrapped_signed = Url::parse(
            "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fs3.example.com%2Fobj%3Futm_source%3Demail%26X-Amz-Algorithm%3DAWS4-HMAC-SHA256%26X-Amz-Signature%3Da%252Bb%253Dc&rut=1",
        )
        .unwrap();
        assert!(!has_signed_url_params(&wrapped_signed));
        let mut unwrapped = unwrap_tracking_redirect(&wrapped_signed)
            .expect("unsigned outer redirect to signed destination should unwrap");
        let expected_signed_dest =
            "https://s3.example.com/obj?utm_source=email&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=a%2Bb%3Dc";
        assert_eq!(unwrapped.as_str(), expected_signed_dest);
        strip_tracking_parameters(&mut unwrapped);
        assert_eq!(
            unwrapped.as_str(),
            expected_signed_dest,
            "signed unwrapped destination query must remain verbatim"
        );
    }
}
