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
    resolve_and_clean_url_inner(raw, base, false)
}

/// Resolve a rendered anchor `href` against `base`, unwrapping at most one hop of
/// well-known tracking redirects before stripping tracking query parameters.
pub(super) fn resolve_and_clean_anchor_url(raw: &str, base: &Url) -> ResolvedUrl {
    resolve_and_clean_url_inner(raw, base, true)
}

fn resolve_and_clean_url_inner(raw: &str, base: &Url, unwrap_redirect: bool) -> ResolvedUrl {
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

    let mut resolved = if base.scheme() == "pleb-offline" {
        match Url::parse(trimmed) {
            Ok(abs) => abs,
            Err(_) => return ResolvedUrl::Resolved(trimmed.to_string()),
        }
    } else {
        match base.join(trimmed) {
            Ok(joined) => joined,
            Err(_) => return ResolvedUrl::UnwrapText,
        }
    };

    if matches!(resolved.scheme(), "javascript" | "vbscript" | "data") {
        return ResolvedUrl::UnwrapText;
    }

    clean_query_inner(&mut resolved, unwrap_redirect, true);
    ResolvedUrl::Resolved(resolved.to_string())
}

pub fn clean_url(url: &Url) -> Url {
    let mut cleaned = url.clone();
    strip_tracking_parameters(&mut cleaned);
    cleaned
}

const REDIRECT_PATHS: &[&str] = &[
    "/l",
    "/l.php",
    "/url",
    "/out",
    "/redirect",
    "/away",
    "/link",
];

const REDIRECT_TARGET_PARAMS: &[&str] = &["uddg", "url", "u", "q", "target", "to", "dest"];

/// Incremental single-pass detector for credential-bearing and cloud presigned URL parameters.
#[derive(Default)]
struct SignedParamState {
    signed: bool,
    has_sig: bool,
    has_sas: bool,
    has_signature: bool,
    has_exp_or_policy: bool,
}

impl SignedParamState {
    const MAX_KEY_LEN: usize = 20;

    fn observe_key(&mut self, key: &str) -> bool {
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

fn is_redirect_candidate(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let trimmed_path = url.path().strip_suffix('/').unwrap_or(url.path());
    REDIRECT_PATHS
        .iter()
        .any(|p| trimmed_path.eq_ignore_ascii_case(p))
}

enum RedirectTargetCheck {
    Ignore,
    Reject,
    Accept(Url),
}

fn check_redirect_target(segment: &str, src_is_private: bool) -> RedirectTargetCheck {
    let Some((_, value)) = ::url::form_urlencoded::parse(segment.as_bytes()).next() else {
        return RedirectTargetCheck::Ignore;
    };
    let Ok(target) = Url::parse(value.trim()) else {
        return RedirectTargetCheck::Ignore;
    };
    if !matches!(target.scheme(), "http" | "https")
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return RedirectTargetCheck::Reject;
    }
    let Some(dst_host) = target.host_str() else {
        return RedirectTargetCheck::Reject;
    };
    if !src_is_private && crate::policy::is_local_or_private_host(dst_host) {
        return RedirectTargetCheck::Reject;
    }
    RedirectTargetCheck::Accept(target)
}

/// Strips tracking parameters and, when `allow_unwrap` is set, unwraps at most
/// one hop of an unsigned tracking redirect in one decode pass (allocating `kept`
/// lazily only once a tracking parameter is seen). Returns `true` if a redirect
/// was unwrapped.
fn clean_query_inner(url: &mut Url, allow_unwrap: bool, strip_dest: bool) -> bool {
    let Some(query) = url.query() else {
        return false;
    };
    if query.is_empty() {
        return false;
    }

    let unwrap_src_private = if allow_unwrap && is_redirect_candidate(url) {
        url.host_str().map(crate::policy::is_local_or_private_host)
    } else {
        None
    };

    let mut signed = SignedParamState::default();
    let mut unwrap_done = unwrap_src_private.is_none();
    let mut unwrapped_target: Option<Url> = None;
    let mut first_tracking_idx: Option<usize> = None;
    let mut kept: Vec<&str> = Vec::new();

    for (idx, segment) in query.split('&').enumerate() {
        let raw_key = segment.split('=').next().unwrap_or(segment);
        if !raw_key.is_empty() {
            let decoded = percent_decode(raw_key).unwrap_or(Cow::Borrowed(raw_key));
            if signed.observe_key(&decoded) {
                return false;
            }
            if !unwrap_done
                && REDIRECT_TARGET_PARAMS
                    .iter()
                    .any(|p| decoded.eq_ignore_ascii_case(p))
            {
                match check_redirect_target(segment, unwrap_src_private.unwrap_or(false)) {
                    RedirectTargetCheck::Accept(target) => {
                        unwrapped_target = Some(target);
                        unwrap_done = true;
                    }
                    RedirectTargetCheck::Reject => {
                        unwrap_done = true;
                    }
                    RedirectTargetCheck::Ignore => {}
                }
            }
            if is_tracking_parameter_key(&decoded) {
                if first_tracking_idx.is_none() {
                    first_tracking_idx = Some(idx);
                    kept.extend(query.split('&').take(idx).filter(|s| !s.is_empty()));
                }
                continue;
            }
        }
        if first_tracking_idx.is_some() && !segment.is_empty() {
            kept.push(segment);
        }
    }

    if let Some(mut target) = unwrapped_target {
        if strip_dest {
            clean_query_inner(&mut target, false, false);
        }
        *url = target;
        return true;
    }

    if first_tracking_idx.is_none() {
        return false;
    }

    if kept.is_empty() {
        url.set_query(None);
    } else {
        let joined = kept.join("&");
        url.set_query(Some(&joined));
    }
    false
}

/// Strip known tracking parameters without re-encoding queries that contain none
/// or disturbing presigned/signed URLs.
pub fn strip_tracking_parameters(url: &mut Url) {
    clean_query_inner(url, false, false);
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
    let mut buf = [0u8; 11];
    let mut len = 0usize;
    for ch in raw.chars() {
        if ch.is_ascii_control() || ch.is_ascii_whitespace() {
            continue;
        }
        if !ch.is_ascii() {
            break;
        }
        buf[len] = (ch as u8).to_ascii_lowercase();
        len += 1;
        if len == buf.len() {
            break;
        }
    }
    let prefix = &buf[..len];
    prefix.starts_with(b"javascript:")
        || prefix.starts_with(b"vbscript:")
        || prefix.starts_with(b"data:")
}

fn is_tracking_parameter_key(decoded_key: &str) -> bool {
    (decoded_key.len() >= 4 && decoded_key.as_bytes()[..4].eq_ignore_ascii_case(b"utm_"))
        || TRACKING_PARAMETERS
            .iter()
            .any(|p| decoded_key.eq_ignore_ascii_case(p))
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

pub(super) fn hex_byte(hi: u8, lo: u8) -> Option<u8> {
    Some((hex_nibble(hi)? << 4) | hex_nibble(lo)?)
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

    fn unwrap_tracking_redirect(url: &Url) -> Option<Url> {
        let mut candidate = url.clone();
        clean_query_inner(&mut candidate, true, false).then_some(candidate)
    }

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

    #[test]
    fn anchor_url_helper_unwraps_strips_and_preserves_signed_in_single_pass() {
        let base = Url::parse("https://duckduckgo.com/").unwrap();
        let raw_redir = "https://duckduckgo.com/l/?utm_source=serp&uddg=https%3A%2F%2Fexample.org%2Fdoc%3Futm_medium%3Demail%26id%3D7";
        // Anchor helper unwraps redirect and strips tracking params from destination.
        assert_eq!(
            resolve_and_clean_anchor_url(raw_redir, &base),
            ResolvedUrl::Resolved("https://example.org/doc?id=7".to_string())
        );
        // Shared helper strips tracking params from outer URL without unwrapping.
        assert_eq!(
            resolve_and_clean_url(raw_redir, &base),
            ResolvedUrl::Resolved(
                "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fdoc%3Futm_medium%3Demail%26id%3D7"
                    .to_string()
            )
        );
        // Tracking param before credential/signed param leaves query verbatim.
        let mut with_token =
            Url::parse("https://api.example.com/v1?utm_source=cli&access_token=secret&fbclid=1")
                .unwrap();
        let before = with_token.as_str().to_string();
        assert!(crate::policy::page_cache::credential_query(&with_token));
        assert!(has_signed_url_params(&with_token));
        strip_tracking_parameters(&mut with_token);
        assert_eq!(with_token.as_str(), before);

        // Unified classifier matches page_cache::credential_query on every edge case.
        for (raw, expected) in [
            (
                "https://example.org/?AWSAccessKeyId=AKIA&Signature=abc&Expires=1",
                true,
            ),
            ("https://example.org/?Key-Pair-Id=K1&Policy=eyJ9", true),
            ("https://example.org/?x-oss-signature=abc", true),
            ("https://example.org/?sig=abc&sr=b", true),
            ("https://example.org/?signature=abc&policy=eyJ9", true),
            ("https://example.org/?%74oken=secret", true),
            ("https://example.org/?expires=y&sig=x", false),
            ("https://example.org/?signature=x&sr=y", false),
            ("https://example.org/?token+x=1", false),
        ] {
            let parsed = Url::parse(raw).unwrap();
            assert_eq!(has_signed_url_params(&parsed), expected, "raw={raw}");
            assert_eq!(
                crate::policy::page_cache::credential_query(&parsed),
                expected,
                "page_cache mismatch for {raw}"
            );
        }

        // Retained unsigned redirect candidate strips tracking params in a single pass.
        assert_eq!(
            resolve_and_clean_anchor_url(
                "https://duckduckgo.com/out?id=7&utm_source=serp&url=http%3A%2F%2F127.0.0.1%2Fadmin",
                &base,
            ),
            ResolvedUrl::Resolved(
                "https://duckduckgo.com/out?id=7&url=http%3A%2F%2F127.0.0.1%2Fadmin".to_string()
            )
        );
    }
}
