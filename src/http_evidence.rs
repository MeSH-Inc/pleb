//! Bounded HTTP cache-policy header observations and pure monotonic multi-hop reduction.
//!
//! Leaf foundation module decoupled from `page_cache` disk storage, `evidence` capture policy,
//! and daemon digest-buffer eligibility. All three storage owners consume these shared
//! observations independently without collapsing into one `cacheable` boolean.

use crate::calendar::{now_unix_secs, parse_http_date_unix};

pub(crate) const MAX_CACHE_ETAG_BYTES: usize = 256;
pub(crate) const MAX_CACHE_HEADER_BYTES: usize = 128;
pub(crate) const MAX_CACHE_CONTROL_HEADER_BYTES: usize = 512;
pub(crate) const MAX_CACHE_HEADER_ENTRIES: usize = 16;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiagnosticHeaders {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cf_mitigated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cf_ray: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub www_authenticate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waf_action: Option<String>,
}

fn sanitize_header_value(raw: &str) -> Option<String> {
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= 128 {
        return Some(trimmed.to_string());
    }
    let mut end = 128;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    Some(trimmed[..end].to_string())
}

impl DiagnosticHeaders {
    pub fn is_empty(&self) -> bool {
        self.server.is_none()
            && self.cf_mitigated.is_none()
            && self.cf_ray.is_none()
            && self.retry_after.is_none()
            && self.www_authenticate.is_none()
            && self.waf_action.is_none()
    }

    pub fn capture_header(&mut self, name: &str, value: &str) {
        if name.eq_ignore_ascii_case("server") {
            if self.server.is_none() {
                self.server = sanitize_header_value(value);
            }
        } else if name.eq_ignore_ascii_case("cf-mitigated") {
            if self.cf_mitigated.is_none() {
                self.cf_mitigated = sanitize_header_value(value);
            }
        } else if name.eq_ignore_ascii_case("cf-ray") {
            if self.cf_ray.is_none() {
                self.cf_ray = sanitize_header_value(value);
            }
        } else if name.eq_ignore_ascii_case("retry-after") {
            if self.retry_after.is_none() {
                self.retry_after = sanitize_header_value(value);
            }
        } else if name.eq_ignore_ascii_case("www-authenticate") {
            if self.www_authenticate.is_none() {
                self.www_authenticate = sanitize_header_value(value);
            }
        } else if name.eq_ignore_ascii_case("x-amzn-waf-action") {
            if self
                .waf_action
                .as_deref()
                .is_none_or(|v| !v.starts_with("aws-waf:"))
            {
                if let Some(sanitized) = sanitize_header_value(value) {
                    self.waf_action = sanitize_header_value(&format!("aws-waf:{sanitized}"));
                }
            }
        } else if name.eq_ignore_ascii_case("x-datadome") {
            if self.waf_action.is_none() && sanitize_header_value(value).is_some() {
                self.waf_action = Some("datadome".to_string());
            }
        } else if name.eq_ignore_ascii_case("x-sucuri-id") {
            if self.waf_action.is_none() && sanitize_header_value(value).is_some() {
                self.waf_action = Some("sucuri".to_string());
            }
        } else if name.eq_ignore_ascii_case("x-iinfo")
            && self.waf_action.is_none()
            && sanitize_header_value(value).is_some()
        {
            self.waf_action = Some("imperva".to_string());
        }
    }

    pub fn is_edge_waf(&self) -> bool {
        if self.cf_ray.is_some() || self.cf_mitigated.is_some() || self.waf_action.is_some() {
            return true;
        }
        self.server.as_deref().is_some_and(|s| {
            let lower = s.to_ascii_lowercase();
            [
                "cloudflare",
                "akamai",
                "cloudfront",
                "fastly",
                "sucuri",
                "imperva",
                "incapsula",
                "ddos-guard",
                "datadome",
                "varnish",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
        })
    }

    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(ref v) = self.server {
            parts.push(format!("server={v}"));
        }
        if let Some(ref v) = self.cf_mitigated {
            parts.push(format!("cf-mitigated={v}"));
        }
        if let Some(ref v) = self.cf_ray {
            parts.push(format!("cf-ray={v}"));
        }
        if let Some(ref v) = self.waf_action {
            parts.push(format!("waf={v}"));
        }
        if let Some(ref v) = self.retry_after {
            parts.push(format!("retry-after={v}"));
        }
        if let Some(ref v) = self.www_authenticate {
            parts.push(format!("www-authenticate={v}"));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// Upper bound applied when a `Cache-Control: max-age=<delta-seconds>` value overflows `u64`.
/// Individual disk cache profiles (`PAGE_CACHE_PROFILE` at 3600s, `DOCS_INDEX_CACHE_PROFILE` at
/// 86400s) apply their own `max_ttl_secs` cap downstream.
pub(crate) const MAX_CACHE_CONTROL_AGE_CAP_SECS: u64 = u64::MAX;

pub(crate) fn sanitize_bounded_cache_header(raw: &str, max_bytes: usize) -> Option<String> {
    let trimmed = raw.trim_matches([' ', '\t']);
    if trimmed.is_empty()
        || trimmed.len() > max_bytes
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn min_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

pub(crate) const fn status_defers_public_capture_refusal(status: u16) -> bool {
    matches!(status, 403 | 429 | 503)
}

pub(crate) fn is_cache_policy_header_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("cache-control")
        || name.eq_ignore_ascii_case("vary")
        || name.eq_ignore_ascii_case("expires")
        || name.eq_ignore_ascii_case("date")
        || name.eq_ignore_ascii_case("age")
        || name.eq_ignore_ascii_case("etag")
        || name.eq_ignore_ascii_case("last-modified")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicCaptureRefusal {
    TransportUsedCookies,
    AuthenticatedRequest,
    IncompleteHeaders,
    SetCookie,
    UnsupportedVary,
    NoStore,
    Private,
    InvalidCacheControl,
}

impl PublicCaptureRefusal {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TransportUsedCookies => "transport_used_cookies",
            Self::AuthenticatedRequest => "authenticated_request",
            Self::IncompleteHeaders => "incomplete_headers",
            Self::SetCookie => "set_cookie",
            Self::UnsupportedVary => "unsupported_vary",
            Self::NoStore => "no_store",
            Self::Private => "private",
            Self::InvalidCacheControl => "invalid_cache_control",
        }
    }
}

impl std::fmt::Display for PublicCaptureRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = match self {
            Self::TransportUsedCookies => "transport used cookies",
            Self::AuthenticatedRequest => "request carried credentials or signature",
            Self::IncompleteHeaders => "response lacked complete anonymous public cache headers",
            Self::SetCookie => "response set a cookie",
            Self::UnsupportedVary => "response varies on unsupported request headers",
            Self::NoStore => "response forbids storage (no-store)",
            Self::Private => "response is marked private",
            Self::InvalidCacheControl => {
                "response had malformed or conflicting Cache-Control directives"
            }
        };
        write!(f, "public capture refused ({}): {detail}", self.as_str())?;
        if matches!(
            self,
            Self::SetCookie | Self::UnsupportedVary | Self::NoStore
        ) {
            f.write_str("; hint: if permitted, pin bytes offline with 'pleb fetch --raw <url> | pleb evidence import <collection> - --url <url> --content-type <mime>' (add --allow-mcp-exposure only if safe for MCP readers)")?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct CacheControlDirectives {
    pub(crate) saw_no_store: bool,
    pub(crate) saw_private: bool,
    pub(crate) saw_invalid: bool,
    pub(crate) saw_must_revalidate: bool,
    pub(crate) must_revalidate_immediately: bool,
    max_age_canonical: Option<String>,
    pub(crate) max_age_secs: Option<u64>,
}

fn canonical_decimal_digits(digits: &str) -> &str {
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        "0"
    } else {
        trimmed
    }
}

impl CacheControlDirectives {
    fn scan_element(&mut self, mut element: &str) {
        // Preserve the existing handling of whitespace between bare directives.
        while !element.is_empty() {
            let name_end = element
                .find(|ch: char| ch == '=' || ch.is_ascii_whitespace())
                .unwrap_or(element.len());
            let (name, remainder) = element.split_at(name_end);
            if name.is_empty() || !name.bytes().all(is_http_token_byte) {
                self.saw_invalid = true;
                return;
            }
            self.saw_no_store |= name.eq_ignore_ascii_case("no-store");
            self.saw_private |= name.eq_ignore_ascii_case("private");
            self.saw_must_revalidate |= name.eq_ignore_ascii_case("must-revalidate");

            element = remainder.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
            let mut value = None;
            if let Some(assigned) = element.strip_prefix('=') {
                element = "";
                value = cache_directive_value(
                    assigned.trim_matches(|ch: char| ch.is_ascii_whitespace()),
                );
                if value.is_none() {
                    self.saw_invalid = true;
                    return;
                }
            }

            if name.eq_ignore_ascii_case("no-cache") {
                self.must_revalidate_immediately = true;
            } else if name.eq_ignore_ascii_case("max-age") {
                let Some(value) = value.filter(|value| {
                    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
                }) else {
                    self.saw_invalid = true;
                    continue;
                };
                let canonical = canonical_decimal_digits(&value);
                if let Some(existing) = &self.max_age_canonical {
                    self.saw_invalid |= existing != canonical;
                } else {
                    self.max_age_canonical = Some(canonical.to_owned());
                    self.max_age_secs = Some(
                        canonical
                            .parse::<u64>()
                            .unwrap_or(MAX_CACHE_CONTROL_AGE_CAP_SECS),
                    );
                }
            }
        }
    }

    pub(crate) fn refusal(&self) -> Option<PublicCaptureRefusal> {
        if self.saw_no_store {
            Some(PublicCaptureRefusal::NoStore)
        } else if self.saw_private {
            Some(PublicCaptureRefusal::Private)
        } else if self.saw_invalid {
            Some(PublicCaptureRefusal::InvalidCacheControl)
        } else {
            None
        }
    }
}

fn cache_directive_value(value: &str) -> Option<std::borrow::Cow<'_, str>> {
    if let Some(quoted) = value.strip_prefix('"') {
        let mut unquoted = String::new();
        let mut characters = quoted.chars();
        while let Some(character) = characters.next() {
            match character {
                '"' if characters.as_str().is_empty() => return Some(unquoted.into()),
                '"' => return None,
                '\\' => unquoted.push(characters.next()?),
                character => unquoted.push(character),
            }
        }
        None
    } else if value.is_empty() || !value.bytes().all(is_http_token_byte) {
        None
    } else {
        Some(value.into())
    }
}

pub(crate) fn parse_cache_control_directives(headers: &[String]) -> CacheControlDirectives {
    let mut directives = CacheControlDirectives::default();
    for raw in headers {
        let mut quoted = false;
        let mut escaped = false;
        for element in raw.split(|character| {
            if escaped {
                escaped = false;
            } else {
                match character {
                    '\\' if quoted => escaped = true,
                    '"' => quoted = !quoted,
                    ',' if !quoted => return true,
                    _ => {}
                }
            }
            false
        }) {
            directives.scan_element(element.trim_matches(|ch: char| ch.is_ascii_whitespace()));
        }
        directives.saw_invalid |= quoted;
    }
    directives
}

/// Returns `true` when `Cache-Control` explicitly forbids storage (`no-store`)
/// or contains malformed syntax. Permits `private` and `no-cache` for bounded
/// in-memory, digest-pinned daemon replay.
pub(crate) fn cache_control_forbids_digest_buffer(headers: &[String]) -> bool {
    let directives = parse_cache_control_directives(headers);
    directives.saw_no_store || directives.saw_invalid
}

pub(crate) fn is_http_token_byte(b: u8) -> bool {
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
}

/// Anonymous requests share an absent Authorization value. Missing transport
/// evidence (including older daemon replies) must never count as proof.
fn is_vary_supported(vary_headers: &[String], anonymous: bool) -> bool {
    for raw in vary_headers {
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !trimmed.eq_ignore_ascii_case("accept")
                && !trimmed.eq_ignore_ascii_case("accept-encoding")
                && !(anonymous && trimmed.eq_ignore_ascii_case("authorization"))
            {
                return false;
            }
        }
    }
    true
}

/// Per-hop HTTP cache-policy evidence captured from transport headers without
/// persisting any cookie values.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HttpCacheEvidence {
    // Only the in-process DNS-pinned transport can attest to public egress.
    #[serde(skip)]
    pub verified_public_egress: bool,
    #[serde(skip)]
    pub markdown_discovery_checked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirect_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache_control: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vary: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chain_expires_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub had_set_cookie_any_hop: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub any_no_store: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disqualified_any_hop: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_refusal: Option<PublicCaptureRefusal>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transport_used_cookies: bool,
    /// An ordinary request with verified absent credentials. Evidence captures
    /// retain their stricter Vary policy even for anonymous requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub anonymous_cache_request: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_evidence_complete: bool,
}

impl HttpCacheEvidence {
    /// Initial neutral accumulator for a multi-hop chain before the first response.
    pub fn hop_accumulator(verified_public_egress: bool) -> Self {
        Self {
            verified_public_egress,
            cache_evidence_complete: true,
            ..Default::default()
        }
    }

    fn has_no_store_with(&self, directives: &CacheControlDirectives) -> bool {
        self.any_no_store
            || matches!(
                self.first_refusal,
                Some(PublicCaptureRefusal::NoStore | PublicCaptureRefusal::InvalidCacheControl)
            )
            || (!self.cache_control.is_empty()
                && (directives.saw_no_store || directives.saw_invalid))
    }

    pub fn has_no_store_any_hop(&self) -> bool {
        self.any_no_store
            || matches!(
                self.first_refusal,
                Some(PublicCaptureRefusal::NoStore | PublicCaptureRefusal::InvalidCacheControl)
            )
            || (!self.cache_control.is_empty()
                && cache_control_forbids_digest_buffer(&self.cache_control))
    }

    /// Pure monotonic multi-hop merge with an explicit receipt timestamp fallback
    /// (`fallback_now_unix`) used when `previous.received_at_unix` is absent.
    ///
    /// Freshness headers stay with `self` (the later/current response), while earlier
    /// hop explicit freshness deadlines fold monotonically into `max_chain_expires_at_unix`,
    /// alongside chain-wide disqualifiers, completeness, cookie usage, `no-store`,
    /// public-egress attestation, and redirect history with earlier refusals taking precedence.
    pub fn merge_hop_at(&mut self, previous: &Self, fallback_now_unix: u64) {
        let self_directives = parse_cache_control_directives(&self.cache_control);
        let prev_directives = parse_cache_control_directives(&previous.cache_control);
        self.first_refusal = classify_hop_evidence_refusal_with(previous, &prev_directives)
            .or_else(|| classify_hop_evidence_refusal_with(self, &self_directives));
        self.disqualified_any_hop = self.first_refusal.is_some();
        self.verified_public_egress &= previous.verified_public_egress;
        if !previous.redirect_urls.is_empty() {
            self.redirect_urls
                .splice(..0, previous.redirect_urls.iter().cloned());
        }
        let prev_now = previous.received_at_unix.unwrap_or(fallback_now_unix);
        let prev_deadline = min_opt(
            previous.max_chain_expires_at_unix,
            explicit_freshness_secs(&prev_directives, previous, prev_now, true)
                .map(|ttl| prev_now.saturating_add(ttl)),
        );
        self.max_chain_expires_at_unix = min_opt(self.max_chain_expires_at_unix, prev_deadline);
        self.cache_evidence_complete &= previous.cache_evidence_complete;
        self.had_set_cookie_any_hop |= previous.had_set_cookie_any_hop;
        self.any_no_store = self.has_no_store_with(&self_directives)
            || previous.has_no_store_with(&prev_directives);
        self.transport_used_cookies |= previous.transport_used_cookies;
    }

    /// Merge an earlier hop's policy evidence into `self` (the later/current response),
    /// defaulting missing `previous.received_at_unix` to the current UTC clock.
    #[doc(hidden)]
    pub fn merge_hop(&mut self, previous: &Self) {
        self.merge_hop_at(previous, now_unix_secs());
    }

    pub fn record_refusal(&mut self, refusal: PublicCaptureRefusal) {
        if matches!(
            refusal,
            PublicCaptureRefusal::NoStore | PublicCaptureRefusal::InvalidCacheControl
        ) {
            self.any_no_store = true;
        }
        self.first_refusal.get_or_insert(refusal);
        self.disqualified_any_hop = true;
    }

    /// Bounded header observation with an explicit receipt timestamp (`now_unix`).
    pub fn capture_header_at(&mut self, name: &str, value: &str, now_unix: u64) {
        fn push_header_list(target: &mut Vec<String>, value: &str, complete: &mut bool) {
            if target.len() < MAX_CACHE_HEADER_ENTRIES {
                if let Some(clean) =
                    sanitize_bounded_cache_header(value, MAX_CACHE_CONTROL_HEADER_BYTES)
                {
                    target.push(clean);
                } else if !value.trim().is_empty() {
                    *complete = false;
                }
            } else {
                *complete = false;
            }
        }
        fn set_single_header(target: &mut Option<String>, value: &str, complete: &mut bool) {
            if target.is_none() {
                if let Some(clean) = sanitize_bounded_cache_header(value, MAX_CACHE_HEADER_BYTES) {
                    *target = Some(clean);
                } else {
                    *complete = false;
                }
            } else {
                *complete = false;
            }
        }

        self.received_at_unix.get_or_insert(now_unix);
        if name.eq_ignore_ascii_case("set-cookie") {
            self.had_set_cookie_any_hop = true;
        } else if name.eq_ignore_ascii_case("etag") {
            if self.etag.is_none() {
                self.etag = sanitize_bounded_cache_header(value, MAX_CACHE_ETAG_BYTES);
            }
        } else if name.eq_ignore_ascii_case("last-modified") {
            if self.last_modified.is_none() {
                self.last_modified = sanitize_bounded_cache_header(value, MAX_CACHE_HEADER_BYTES);
            }
        } else if name.eq_ignore_ascii_case("cache-control") {
            push_header_list(
                &mut self.cache_control,
                value,
                &mut self.cache_evidence_complete,
            );
        } else if name.eq_ignore_ascii_case("vary") {
            push_header_list(&mut self.vary, value, &mut self.cache_evidence_complete);
        } else if name.eq_ignore_ascii_case("expires") {
            set_single_header(&mut self.expires, value, &mut self.cache_evidence_complete);
        } else if name.eq_ignore_ascii_case("date") {
            set_single_header(&mut self.date, value, &mut self.cache_evidence_complete);
        } else if name.eq_ignore_ascii_case("age") {
            if self.age_secs.is_some() {
                self.cache_evidence_complete = false;
            } else {
                let trimmed = value.trim();
                if let Ok(secs) = trimmed.parse::<u64>() {
                    self.age_secs = Some(secs);
                } else {
                    // Reject both empty and non-numeric Age headers (fail closed).
                    self.cache_evidence_complete = false;
                }
            }
        }
    }

    pub fn capture_header(&mut self, name: &str, value: &str) {
        self.capture_header_at(name, value, now_unix_secs());
    }
}

pub(crate) fn classify_single_hop_refusal_with(
    evidence: &HttpCacheEvidence,
    directives: &CacheControlDirectives,
) -> Option<PublicCaptureRefusal> {
    if evidence.transport_used_cookies {
        Some(PublicCaptureRefusal::TransportUsedCookies)
    } else if !evidence.cache_evidence_complete {
        Some(PublicCaptureRefusal::IncompleteHeaders)
    } else if evidence.had_set_cookie_any_hop {
        Some(PublicCaptureRefusal::SetCookie)
    } else if !is_vary_supported(&evidence.vary, evidence.anonymous_cache_request) {
        Some(PublicCaptureRefusal::UnsupportedVary)
    } else {
        directives.refusal()
    }
}

pub(crate) fn classify_hop_evidence_refusal_with(
    evidence: &HttpCacheEvidence,
    directives: &CacheControlDirectives,
) -> Option<PublicCaptureRefusal> {
    evidence
        .first_refusal
        .or_else(|| classify_single_hop_refusal_with(evidence, directives))
        .or(evidence
            .any_no_store
            .then_some(PublicCaptureRefusal::NoStore))
        .or(evidence
            .disqualified_any_hop
            .then_some(PublicCaptureRefusal::IncompleteHeaders))
}

pub fn classify_single_hop_refusal(evidence: &HttpCacheEvidence) -> Option<PublicCaptureRefusal> {
    let directives = parse_cache_control_directives(&evidence.cache_control);
    classify_single_hop_refusal_with(evidence, &directives)
}

/// Proof that the complete hop chain permits anonymous retention. This is
/// tied to the checked facts and does not establish public routing or freshness.
pub(crate) struct CustodyAdmission<'a> {
    evidence: &'a HttpCacheEvidence,
    directives: CacheControlDirectives,
}

impl<'a> CustodyAdmission<'a> {
    pub(crate) fn check(evidence: &'a HttpCacheEvidence) -> Result<Self, PublicCaptureRefusal> {
        let directives = parse_cache_control_directives(&evidence.cache_control);
        if let Some(refused) = classify_hop_evidence_refusal_with(evidence, &directives) {
            return Err(refused);
        }
        Ok(Self {
            evidence,
            directives,
        })
    }

    pub(crate) fn retention_ttl(&self, at: u64) -> Option<u64> {
        explicit_freshness_secs(&self.directives, self.evidence, at, false)
    }
}

pub fn classify_hop_evidence_refusal(evidence: &HttpCacheEvidence) -> Option<PublicCaptureRefusal> {
    CustodyAdmission::check(evidence).err()
}

/// Returns whether any contributing hop disqualifies anonymous cache or public capture admission.
pub fn is_hop_evidence_disqualifying(evidence: &HttpCacheEvidence) -> bool {
    classify_hop_evidence_refusal(evidence).is_some()
}

pub(crate) fn explicit_freshness_secs(
    directives: &CacheControlDirectives,
    evidence: &HttpCacheEvidence,
    now_unix: u64,
    treat_bare_must_revalidate_as_zero: bool,
) -> Option<u64> {
    let raw_ttl = if directives.refusal().is_some() || directives.must_revalidate_immediately {
        0
    } else if let Some(max_age) = directives.max_age_secs {
        max_age
    } else if let Some(exp_raw) = evidence.expires.as_deref() {
        // RFC 9111 §5.3: invalid/non-date Expires values (e.g. "0", "-1") are already expired.
        // Fall back to local receipt clock when Date is absent.
        match parse_http_date_unix(exp_raw) {
            Some(exp) => {
                let reference = evidence
                    .date
                    .as_deref()
                    .and_then(parse_http_date_unix)
                    .unwrap_or(now_unix);
                exp.saturating_sub(reference)
            }
            None => 0,
        }
    } else if treat_bare_must_revalidate_as_zero && directives.saw_must_revalidate {
        0
    } else {
        return None;
    };
    Some(raw_ttl.saturating_sub(evidence.age_secs.unwrap_or(0)))
}

/// Returns the absolute freshness deadline declared on a single HTTP hop at receipt time,
/// if any. Returns `None` when the hop declares no explicit freshness header (e.g. a bare `302`).
pub fn explicit_hop_deadline_unix(evidence: &HttpCacheEvidence, now_unix: u64) -> Option<u64> {
    let directives = parse_cache_control_directives(&evidence.cache_control);
    explicit_freshness_secs(&directives, evidence, now_unix, true)
        .map(|ttl| now_unix.saturating_add(ttl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_header_capture_respects_explicit_clock_limits_and_never_fabricates_egress() {
        let mut ev = HttpCacheEvidence::hop_accumulator(true);
        ev.markdown_discovery_checked = true;
        ev.capture_header_at(
            "Set-Cookie",
            "session=secret-token-value; HttpOnly",
            1_700_000_000,
        );
        // Subsequent captures keep the initial receipt timestamp.
        ev.capture_header_at("Cache-Control", "public, max-age=120", 1_700_000_999);
        ev.capture_header_at("ETag", "\"etag-1\"", 1_700_000_999);

        assert_eq!(ev.received_at_unix, Some(1_700_000_000));
        assert!(ev.had_set_cookie_any_hop);
        assert!(ev.cache_evidence_complete);

        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(
            !serialized.contains("secret-token-value"),
            "Set-Cookie payload must never be persisted in HttpCacheEvidence"
        );
        // Serde round-trip must never manufacture verified_public_egress or markdown_discovery_checked.
        let mut wire: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        wire["verified_public_egress"] = serde_json::Value::Bool(true);
        wire["markdown_discovery_checked"] = serde_json::Value::Bool(true);
        let round_tripped: HttpCacheEvidence = serde_json::from_value(wire).unwrap();
        assert!(!round_tripped.verified_public_egress);
        assert!(!round_tripped.markdown_discovery_checked);
        assert!(round_tripped.had_set_cookie_any_hop);

        // Oversized Cache-Control, oversized Date/Expires, duplicate Age, and >16 entries fail closed.
        let mut clipped_cc = HttpCacheEvidence::hop_accumulator(true);
        clipped_cc.capture_header_at(
            "Cache-Control",
            &"a".repeat(MAX_CACHE_CONTROL_HEADER_BYTES + 1),
            100,
        );
        assert!(!clipped_cc.cache_evidence_complete);
        assert_eq!(
            classify_single_hop_refusal(&clipped_cc),
            Some(PublicCaptureRefusal::IncompleteHeaders)
        );

        let mut too_many_vary = HttpCacheEvidence::hop_accumulator(true);
        for _ in 0..=MAX_CACHE_HEADER_ENTRIES {
            too_many_vary.capture_header_at("Vary", "Accept", 100);
        }
        assert!(!too_many_vary.cache_evidence_complete);

        let mut dup_age = HttpCacheEvidence::hop_accumulator(true);
        dup_age.capture_header_at("Age", "10", 100);
        assert!(dup_age.cache_evidence_complete);
        dup_age.capture_header_at("Age", "10", 100);
        assert!(!dup_age.cache_evidence_complete);

        let mut dup_date = HttpCacheEvidence::hop_accumulator(true);
        dup_date.capture_header_at("Date", "Sun, 06 Nov 1994 08:49:37 GMT", 100);
        assert!(dup_date.cache_evidence_complete);
        dup_date.capture_header_at("Date", "Sun, 06 Nov 1994 08:49:38 GMT", 100);
        assert!(!dup_date.cache_evidence_complete);

        let mut bad_age = HttpCacheEvidence::hop_accumulator(true);
        bad_age.capture_header_at("Age", "abc", 100);
        assert!(!bad_age.cache_evidence_complete);
    }

    #[test]
    fn three_hop_monotonic_merge_at_preserves_order_deadlines_validators_and_no_store() {
        // 3-hop chain with fixed receipt timestamps:
        // hop1: Set-Cookie + no-store + max-age=100 + ETag "h1" (t=1000)
        // hop2: private + max-age=20 + ETag "h2" (t=1005)
        // hop3: public, max-age=600 + ETag "h3" + Last-Modified (t=1012)
        let mut hop1 = HttpCacheEvidence::hop_accumulator(true);
        hop1.capture_header_at("Set-Cookie", "sid=1", 1000);
        hop1.capture_header_at("Cache-Control", "no-store, max-age=100", 1000);
        hop1.capture_header_at("ETag", "\"h1\"", 1000);
        hop1.redirect_urls.push("https://example.org/h1".into());

        let mut hop2 = HttpCacheEvidence::hop_accumulator(true);
        hop2.capture_header_at("Cache-Control", "private, max-age=20", 1005);
        hop2.capture_header_at("ETag", "\"h2\"", 1005);
        hop2.redirect_urls.push("https://example.org/h2".into());
        hop2.merge_hop_at(&hop1, 9999);

        let mut hop3 = HttpCacheEvidence::hop_accumulator(true);
        hop3.capture_header_at("Cache-Control", "public, max-age=600", 1012);
        hop3.capture_header_at("ETag", "\"h3\"", 1012);
        hop3.capture_header_at("Last-Modified", "Sun, 06 Nov 1994 08:49:37 GMT", 1012);
        hop3.redirect_urls.push("https://example.org/h3".into());
        hop3.merge_hop_at(&hop2, 9999);

        // Ordered first refusal comes from hop1 (SetCookie precedes Cache-Control in single-hop),
        // while any_no_store is still latched from hop1's no-store directive.
        assert_eq!(hop3.first_refusal, Some(PublicCaptureRefusal::SetCookie));
        assert!(hop3.had_set_cookie_any_hop);
        assert!(hop3.any_no_store);
        assert!(hop3.has_no_store_any_hop());
        assert!(hop3.disqualified_any_hop);
        // Earliest explicit deadline (hop1 had refusal -> ttl 0 at t=1000).
        assert_eq!(hop3.max_chain_expires_at_unix, Some(1000));
        // Final hop keeps its own validators and headers, while redirect order is preserved.
        assert_eq!(hop3.etag.as_deref(), Some("\"h3\""));
        assert_eq!(
            hop3.last_modified.as_deref(),
            Some("Sun, 06 Nov 1994 08:49:37 GMT")
        );
        assert_eq!(hop3.cache_control, vec!["public, max-age=600"]);
        assert_eq!(
            hop3.redirect_urls,
            vec![
                "https://example.org/h1",
                "https://example.org/h2",
                "https://example.org/h3",
            ]
        );

        // Missing received_at_unix uses explicit fallback_now_unix supplied to merge_hop_at.
        let mut hop_no_ts = HttpCacheEvidence::hop_accumulator(true);
        hop_no_ts.expires = Some("Sun, 06 Nov 1994 08:50:00 GMT".into());
        let fallback_now =
            crate::calendar::parse_http_date_unix("Sun, 06 Nov 1994 08:49:00 GMT").unwrap();
        let mut dest = HttpCacheEvidence::hop_accumulator(true);
        dest.capture_header_at("Cache-Control", "public, max-age=600", fallback_now + 5);
        dest.merge_hop_at(&hop_no_ts, fallback_now);
        assert_eq!(dest.max_chain_expires_at_unix, Some(fallback_now + 60));
    }

    #[test]
    fn diagnostic_headers_captures_sanitizes_and_detects_waf() {
        let mut diag = DiagnosticHeaders::default();
        assert!(diag.is_empty());

        diag.capture_header("Server", "  cloudflare\r\n  ");
        diag.capture_header("CF-Ray", "90123abc-SJC");
        diag.capture_header("CF-Mitigated", "challenge");
        diag.capture_header("Retry-After", " 15 ");
        diag.capture_header("WWW-Authenticate", "Bearer");
        diag.capture_header("X-Amzn-Waf-Action", "captcha");
        // First-seen wins for duplicate server header and oversized value truncates at char boundary <= 128 bytes.
        diag.capture_header("Server", "nginx");
        let mut long_diag = DiagnosticHeaders::default();
        let long_val = "é".repeat(80);
        long_diag.capture_header("Server", &long_val);
        assert!(long_diag.server.as_ref().unwrap().len() <= 128);

        assert!(!diag.is_empty());
        assert!(diag.is_edge_waf());
        assert_eq!(diag.server.as_deref(), Some("cloudflare"));
        assert_eq!(diag.cf_ray.as_deref(), Some("90123abc-SJC"));
        assert_eq!(diag.cf_mitigated.as_deref(), Some("challenge"));
        assert_eq!(diag.retry_after.as_deref(), Some("15"));
        assert_eq!(diag.www_authenticate.as_deref(), Some("Bearer"));
        assert_eq!(diag.waf_action.as_deref(), Some("aws-waf:captcha"));
        let summary = diag.summary().unwrap();
        assert!(summary.contains("server=cloudflare"));
        assert!(summary.contains("cf-mitigated=challenge"));
        assert!(summary.contains("cf-ray=90123abc-SJC"));
        assert!(summary.contains("waf=aws-waf:captcha"));
        assert!(summary.contains("retry-after=15"));

        let mut origin_only = DiagnosticHeaders::default();
        origin_only.capture_header("Server", "nginx/1.26");
        assert!(!origin_only.is_edge_waf());

        let mut datadome = DiagnosticHeaders::default();
        datadome.capture_header("X-DataDome", "protected");
        assert!(datadome.is_edge_waf());
        assert_eq!(datadome.waf_action.as_deref(), Some("datadome"));
    }
}
