use crate::extract::dom;
use crate::http_evidence::DiagnosticHeaders;
pub use crate::policy::{parse_retry_after_secs, BlockReason};

const LARGE_HTML_CLASSIFY_THRESHOLD: usize = 2_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseClassification {
    Ok,
    Blocked {
        status: u16,
        reason: BlockReason,
    },
    RateLimited {
        status: u16,
        retry_after_secs: Option<u64>,
    },
    Challenge {
        status: u16,
        block_reason: BlockReason,
        reason: String,
    },
    JavaScriptShell {
        reason: String,
    },
    HttpError {
        status: u16,
    },
}

pub fn classify_response(status: u16, is_html: bool, body: &str) -> ResponseClassification {
    let mut parsed = None;
    classify_response_with_parsed(status, is_html, body, &mut parsed)
}

pub fn classify_response_with_parsed(
    status: u16,
    is_html: bool,
    body: &str,
    parsed: &mut Option<dom::ParsedHtml>,
) -> ResponseClassification {
    classify_response_with_context(status, is_html, None, None, body, parsed)
}

pub fn classify_response_with_context(
    status: u16,
    is_html: bool,
    requested_url: Option<&str>,
    final_url: Option<&str>,
    body: &str,
    parsed: &mut Option<dom::ParsedHtml>,
) -> ResponseClassification {
    classify_response_with_headers(
        status,
        is_html,
        requested_url,
        final_url,
        body,
        &DiagnosticHeaders::default(),
        parsed,
    )
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub(crate) enum DefinitiveChallenge {
    #[error("Cloudflare managed challenge (cf-mitigated)")]
    Cloudflare,
    #[error("AWS WAF challenge (x-amzn-waf-action)")]
    AwsWaf,
}

impl DefinitiveChallenge {
    pub(crate) const fn block_reason(self) -> BlockReason {
        match self {
            Self::Cloudflare => BlockReason::CloudflareChallenge,
            Self::AwsWaf => BlockReason::BotChallenge,
        }
    }
}

pub(crate) fn classify_definitive_challenge_headers(
    status: u16,
    headers: &DiagnosticHeaders,
) -> Option<DefinitiveChallenge> {
    if matches!(status, 403 | 503)
        && headers
            .cf_mitigated
            .as_deref()
            .is_some_and(|value| crate::contains_ascii_ci(value.as_bytes(), b"challenge"))
    {
        return Some(DefinitiveChallenge::Cloudflare);
    }
    if headers.waf_action.as_deref().is_some_and(|value| {
        (matches!(status, 202 | 403 | 503) && value.eq_ignore_ascii_case("aws-waf:challenge"))
            || (matches!(status, 405 | 403 | 503) && value.eq_ignore_ascii_case("aws-waf:captcha"))
    }) {
        return Some(DefinitiveChallenge::AwsWaf);
    }
    None
}

pub fn classify_response_with_headers(
    status: u16,
    is_html: bool,
    requested_url: Option<&str>,
    final_url: Option<&str>,
    body: &str,
    headers: &DiagnosticHeaders,
    parsed: &mut Option<dom::ParsedHtml>,
) -> ResponseClassification {
    let kind = if is_html {
        ResponseBody::Html
    } else {
        ResponseBody::Other
    };
    classify_body(
        status,
        kind,
        requested_url,
        final_url,
        body,
        headers,
        parsed,
    )
}

pub(crate) fn classify_rendered_html(
    status: u16,
    requested_url: Option<&str>,
    final_url: &str,
    body: &str,
    headers: &DiagnosticHeaders,
    parsed: &mut Option<dom::ParsedHtml>,
) -> ResponseClassification {
    classify_body(
        status,
        ResponseBody::RenderedHtml,
        requested_url,
        Some(final_url),
        body,
        headers,
        parsed,
    )
}

enum ResponseBody {
    Other,
    Html,
    RenderedHtml,
}

fn classify_body(
    status: u16,
    kind: ResponseBody,
    requested_url: Option<&str>,
    final_url: Option<&str>,
    body: &str,
    headers: &DiagnosticHeaders,
    parsed: &mut Option<dom::ParsedHtml>,
) -> ResponseClassification {
    let is_html = !matches!(kind, ResponseBody::Other);
    let rendered = matches!(kind, ResponseBody::RenderedHtml);
    if let Some(challenge) = classify_definitive_challenge_headers(status, headers) {
        return ResponseClassification::Challenge {
            status,
            block_reason: challenge.block_reason(),
            reason: challenge.to_string(),
        };
    }
    if status == 403 || status == 503 {
        let lower = body.to_ascii_lowercase();
        if let Some((block_reason, reason)) = detect_challenge_lower(&lower) {
            return ResponseClassification::Challenge {
                status,
                block_reason,
                reason,
            };
        }
        if is_html && lower.contains("<form") {
            let doc = parsed.get_or_insert_with(|| dom::ParsedHtml::parse(body));
            if doc.text_metrics().prose_bytes < 600 && doc.has_hidden_js_challenge_form() {
                return ResponseClassification::Challenge {
                    status,
                    block_reason: BlockReason::BotChallenge,
                    reason: "JavaScript challenge form interstitial".to_string(),
                };
            }
        }
        let reason = if status == 403 && is_login_redirect(requested_url, final_url) {
            BlockReason::LoginWall
        } else if headers.is_edge_waf() {
            BlockReason::EdgeWafBlock
        } else {
            BlockReason::OriginForbidden
        };
        return ResponseClassification::Blocked { status, reason };
    }

    if matches!(status, 200 | 429) && final_url.or(requested_url).is_some_and(is_google_sorry_url) {
        let lower = body.to_ascii_lowercase();
        if lower.contains("unusual traffic")
            || (lower.contains("<form")
                && (lower.contains("g-recaptcha") || lower.contains("captcha-form")))
        {
            return ResponseClassification::Challenge {
                status,
                block_reason: BlockReason::BotChallenge,
                reason: "Unusual traffic verification interstitial".into(),
            };
        }
    }
    if status == 429 {
        if is_html {
            if let Some((block_reason, reason)) =
                detect_interstitial_challenge_with_parsed(body, parsed)
            {
                return ResponseClassification::Challenge {
                    status,
                    block_reason,
                    reason,
                };
            }
        }
        return ResponseClassification::RateLimited {
            status,
            retry_after_secs: parse_retry_after_secs(headers.retry_after.as_deref()),
        };
    }

    if status >= 400 || status == 206 {
        if is_html && status >= 400 {
            if let Some((block_reason, reason)) =
                detect_interstitial_challenge_with_parsed(body, parsed)
            {
                return ResponseClassification::Challenge {
                    status,
                    block_reason,
                    reason,
                };
            }
        }
        return ResponseClassification::HttpError { status };
    }

    if is_html {
        if body.len() > LARGE_HTML_CLASSIFY_THRESHOLD {
            let m = parsed
                .get_or_insert_with(|| dom::ParsedHtml::parse(body))
                .text_metrics();
            if !has_pending_or_unhydrated(&m, rendered)
                && m.prose_bytes >= 600
                && m.unhidden_visible_text_len >= 200
            {
                if is_login_wall(&m, parsed.as_ref(), requested_url, final_url) {
                    return ResponseClassification::Blocked {
                        status,
                        reason: BlockReason::LoginWall,
                    };
                }
                return ResponseClassification::Ok;
            }
            if let Some(reason) = detect_interstitial_challenge_ci(body, true) {
                return ResponseClassification::Challenge {
                    status,
                    block_reason: reason.0,
                    reason: reason.1,
                };
            }
            if has_hidden_challenge_form_opt(parsed.as_ref(), |needle| {
                crate::contains_ascii_ci(body.as_bytes(), needle.as_bytes())
            }) {
                return hidden_challenge_form_response(status);
            }
            if is_http_203_challenge(status, &m, |needle| {
                crate::contains_ascii_ci(body.as_bytes(), needle.as_bytes())
            }) {
                return http_203_challenge_response(status);
            }
            if is_login_wall(&m, parsed.as_ref(), requested_url, final_url) {
                return ResponseClassification::Blocked {
                    status,
                    reason: BlockReason::LoginWall,
                };
            }
            if let Some(reason) = detect_js_shell_with_parsed(body, None, parsed, rendered) {
                return ResponseClassification::JavaScriptShell { reason };
            }
            if is_soft_404(&m, parsed.as_ref()) {
                return ResponseClassification::HttpError { status: 404 };
            }
            return ResponseClassification::Ok;
        }

        let cookie_redirect = status == 200
            && final_url
                .and_then(|url| url::Url::parse(url).ok())
                .is_some_and(|url| {
                    url.path()
                        .trim_end_matches('/')
                        .eq_ignore_ascii_case("/action/cookieAbsent")
                });
        // Skip the extra DOM walk when no wall vocabulary is possible.
        // Only visible prose can confirm a wall, even on short SPA shells.
        let cookie_wall = (cookie_redirect
            || crate::contains_ascii_ci(body.as_bytes(), b"cookie")
            || crate::contains_ascii_ci(body.as_bytes(), b"before")
            || body.contains("&#"))
            && {
                let text = parsed
                    .get_or_insert_with(|| dom::ParsedHtml::parse(body))
                    .visible_wall_text();
                text.len() < if status == 200 { 600 } else { 400 }
                    && (cookie_redirect || is_cookie_wall_lower(&text.to_ascii_lowercase()))
            };
        let metrics_if_large = if body.len() >= 600 {
            let m = parsed
                .get_or_insert_with(|| dom::ParsedHtml::parse(body))
                .text_metrics();
            if !cookie_wall
                && !has_pending_or_unhydrated(&m, rendered)
                && m.prose_bytes >= 600
                && m.unhidden_visible_text_len >= 200
            {
                if is_login_wall(&m, parsed.as_ref(), requested_url, final_url) {
                    return ResponseClassification::Blocked {
                        status,
                        reason: BlockReason::LoginWall,
                    };
                }
                return ResponseClassification::Ok;
            }
            Some(m)
        } else {
            None
        };

        let lower = body.to_ascii_lowercase();
        if let Some((block_reason, reason)) =
            detect_interstitial_challenge_lower(&lower, body.len(), true)
        {
            return ResponseClassification::Challenge {
                status,
                block_reason,
                reason,
            };
        }
        if lower.contains("<form") {
            let doc = parsed.get_or_insert_with(|| dom::ParsedHtml::parse(body));
            if doc.has_hidden_js_challenge_form() {
                return hidden_challenge_form_response(status);
            }
        }
        if status == 203 {
            let metrics = metrics_if_large.unwrap_or_else(|| {
                let doc = parsed.get_or_insert_with(|| dom::ParsedHtml::parse(body));
                doc.text_metrics()
            });
            if is_http_203_challenge(status, &metrics, |needle| lower.contains(needle)) {
                return http_203_challenge_response(status);
            }
        }
        if cookie_wall {
            return ResponseClassification::Blocked {
                status,
                reason: BlockReason::CookieWall,
            };
        }
        // A visible login wall takes precedence over an app mount point.
        // Preserve the no-DOM fast path for plain JavaScript prompt pages.
        if lower.contains("<input") || is_login_redirect(requested_url, final_url) {
            let doc = parsed.get_or_insert_with(|| dom::ParsedHtml::parse(body));
            if is_login_wall(&doc.text_metrics(), Some(doc), requested_url, final_url) {
                return ResponseClassification::Blocked {
                    status,
                    reason: BlockReason::LoginWall,
                };
            }
        }
        if let Some(reason) = detect_js_shell_with_parsed(body, Some(&lower), parsed, rendered) {
            return ResponseClassification::JavaScriptShell { reason };
        }
        let metrics = metrics_if_large.unwrap_or_else(|| {
            parsed
                .get_or_insert_with(|| dom::ParsedHtml::parse(body))
                .text_metrics()
        });
        if is_soft_404(&metrics, parsed.as_ref()) {
            return ResponseClassification::HttpError { status: 404 };
        }
    }

    ResponseClassification::Ok
}

fn is_auth_path(raw_url: &str) -> bool {
    let path = url::Url::parse(raw_url)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|_| raw_url.to_ascii_lowercase());
    ["/login", "/signin", "/sign-in", "/sso", "/auth", "/oauth"]
        .iter()
        .any(|seg| {
            path.strip_prefix(seg).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with('/') || rest.starts_with('?')
            })
        })
}

fn is_login_redirect(requested_url: Option<&str>, final_url: Option<&str>) -> bool {
    let (Some(req), Some(fin)) = (requested_url, final_url) else {
        return false;
    };
    !is_auth_path(req) && is_auth_path(fin)
}

fn is_login_wall(
    metrics: &dom::DomTextMetrics,
    parsed: Option<&dom::ParsedHtml>,
    requested_url: Option<&str>,
    final_url: Option<&str>,
) -> bool {
    if metrics.prose_bytes >= 2000 || requested_url.is_some_and(is_auth_path) {
        return false;
    }
    if metrics.prose_bytes < 400 && metrics.has_visible_password_input {
        return true;
    }
    if (metrics.prose_bytes < 600 || metrics.has_password_input)
        && is_login_redirect(requested_url, final_url)
    {
        return true;
    }
    metrics.prose_bytes >= 400
        && metrics.has_visible_login_form
        && (final_url.is_some_and(is_auth_path)
            || parsed
                .and_then(dom::ParsedHtml::title)
                .as_deref()
                .is_some_and(title_is_login))
}

fn contains_word_or_phrase(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn title_is_instructional(normalized: &str, segments: &[&str]) -> bool {
    const INSTRUCTIONAL_PHRASES: &[&str] = &[
        "tutorial",
        "tutorials",
        "guide",
        "guides",
        "examples",
        "how to",
        "documentation",
        "reference",
        "demo",
        "demos",
        "building a",
        "creating a",
        "designing",
        "walkthrough",
        "code example",
        "form example",
        "live example",
        "sample",
        "samples",
    ];
    if INSTRUCTIONAL_PHRASES
        .iter()
        .any(|phrase| contains_word_or_phrase(normalized, phrase))
    {
        return true;
    }
    segments
        .iter()
        .any(|seg| matches!(seg.trim(), "docs" | "example"))
}

fn login_segment_is_instructional(seg: &str, after_prefix: Option<&str>) -> bool {
    if let Some(rest) = after_prefix {
        let rest = rest.trim_start();
        if rest.starts_with("to ") || rest.starts_with("into ") || rest.starts_with("with ") {
            return false;
        }
    }
    contains_word_or_phrase(seg, "example") || contains_word_or_phrase(seg, "docs")
}

const TITLE_SEPARATORS: &[&str] = &[" - ", " :: ", ": ", "|", "—", "–", "·", "•"];

fn title_is_login(title: &str) -> bool {
    let normalized = title.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    let root = normalized.as_str();
    let mut split_buf: Vec<&str>;
    let segments: &[&str] = if TITLE_SEPARATORS.iter().any(|sep| root.contains(sep)) {
        split_buf = vec![root];
        for sep in TITLE_SEPARATORS {
            if root.contains(sep) {
                split_buf = split_buf
                    .into_iter()
                    .flat_map(|seg| seg.split(sep))
                    .collect();
            }
        }
        &split_buf
    } else {
        std::slice::from_ref(&root)
    };
    if title_is_instructional(&normalized, segments) {
        return false;
    }
    segments.iter().copied().any(|raw| {
        let seg = raw.trim();
        if matches!(
            seg,
            "login"
                | "log in"
                | "log-in"
                | "signin"
                | "sign in"
                | "sign-in"
                | "authenticate"
                | "authentication"
                | "authentication required"
                | "login required"
                | "log in required"
                | "sign in required"
                | "single sign-on"
                | "sso"
        ) {
            return true;
        }
        if let Some(rest) = [
            "login ",
            "log in ",
            "log-in ",
            "signin ",
            "sign in ",
            "sign-in ",
            "authenticate ",
        ]
        .iter()
        .find_map(|prefix| seg.strip_prefix(prefix))
        {
            return !login_segment_is_instructional(seg, Some(rest));
        }
        if [
            " login", " log in", " log-in", " signin", " sign in", " sign-in",
        ]
        .iter()
        .any(|suffix| seg.ends_with(suffix))
        {
            return !login_segment_is_instructional(seg, None);
        }
        false
    })
}

fn is_cookie_wall_lower(lower: &str) -> bool {
    [
        "before you continue to",
        "accept cookies to continue",
        "enable cookies to continue",
        "cookies turned off",
        "browser needs to accept cookies",
    ]
    .iter()
    .any(|sig| lower.contains(sig))
}

fn hidden_challenge_form_response(status: u16) -> ResponseClassification {
    ResponseClassification::Challenge {
        status,
        block_reason: BlockReason::BotChallenge,
        reason: "JavaScript challenge form interstitial".to_string(),
    }
}

fn has_hidden_challenge_form_opt(
    parsed: Option<&dom::ParsedHtml>,
    has: impl Fn(&str) -> bool,
) -> bool {
    has("<form") && parsed.is_some_and(dom::ParsedHtml::has_hidden_js_challenge_form)
}

fn is_http_203_challenge(
    status: u16,
    metrics: &dom::DomTextMetrics,
    has: impl Fn(&str) -> bool,
) -> bool {
    status == 203
        && metrics.unhidden_visible_text_len < 100
        && metrics.script_count >= 1
        && ["challenge", "captcha", "cookie", "verify"]
            .iter()
            .any(|sig| has(sig))
}

fn http_203_challenge_response(status: u16) -> ResponseClassification {
    ResponseClassification::Challenge {
        status,
        block_reason: BlockReason::BotChallenge,
        reason: "HTTP 203 proof-of-work or browser challenge interstitial".to_string(),
    }
}

fn is_soft_404(metrics: &dom::DomTextMetrics, parsed: Option<&dom::ParsedHtml>) -> bool {
    metrics.prose_bytes < 300
        && parsed
            .and_then(dom::ParsedHtml::title)
            .as_deref()
            .is_some_and(is_soft_404_title)
}

fn is_soft_404_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    lower == "404"
        || lower == "not found"
        || lower.starts_with("404 ")
        || lower.starts_with("404:")
        || lower.starts_with("404 -")
        || lower.contains("404 not found")
        || lower.contains("page not found")
}

fn detect_challenge_lower(lower: &str) -> Option<(BlockReason, String)> {
    let signals = [
        (
            "challenges.cloudflare.com",
            BlockReason::CloudflareChallenge,
            "Cloudflare Turnstile/challenge",
        ),
        (
            "cf-browser-verification",
            BlockReason::CloudflareChallenge,
            "Cloudflare browser verification",
        ),
        (
            "just a moment...",
            BlockReason::CloudflareChallenge,
            "Cloudflare challenge interstitial",
        ),
        (
            "checking your browser",
            BlockReason::BotChallenge,
            "Browser verification challenge",
        ),
        (
            "google.com/recaptcha",
            BlockReason::BotChallenge,
            "Google reCAPTCHA",
        ),
        (
            "hcaptcha.com",
            BlockReason::BotChallenge,
            "hCaptcha challenge",
        ),
        (
            "captcha-delivery.com",
            BlockReason::BotChallenge,
            "DataDome challenge",
        ),
        (
            "px-captcha",
            BlockReason::BotChallenge,
            "PerimeterX challenge",
        ),
        ("awswaf", BlockReason::BotChallenge, "AWS WAF challenge"),
        (
            "prove your humanity",
            BlockReason::BotChallenge,
            "Bot verification challenge",
        ),
        (
            "verify you are human",
            BlockReason::BotChallenge,
            "Bot verification challenge",
        ),
    ];
    for (sig, block_reason, label) in signals {
        if lower.contains(sig) {
            return Some((block_reason, label.to_string()));
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn detect_interstitial_challenge_typed(body: &str) -> Option<(BlockReason, String)> {
    detect_interstitial_challenge_with_parsed(body, &mut None)
}

fn is_google_sorry_url(raw: &str) -> bool {
    url::Url::parse(raw).ok().is_some_and(|u| {
        u.path() == "/sorry/index"
            && u.host_str()
                .is_some_and(|h| h == "google.com" || h.ends_with(".google.com"))
    })
}

fn may_have_hidden_js_challenge_form_bytes(bytes: &[u8]) -> bool {
    if !crate::contains_ascii_ci(bytes, b"<form") || !crate::contains_ascii_ci(bytes, b"<script") {
        return false;
    }
    // `b"solution"` subsumes `pow_solution` and `challenge_solution` in substring scans.
    const MARKERS: &[&[u8]] = &[
        b"js_challenge",
        b"jsc_token",
        b"jschl_vc",
        b"jschl_answer",
        b"challenge_token",
        b"solution",
    ];
    MARKERS
        .iter()
        .any(|marker| crate::contains_ascii_ci(bytes, marker))
}

pub(crate) fn detect_download_2xx_challenge(
    status: u16,
    final_url: &str,
    body: &[u8],
    content_type: Option<&str>,
) -> Option<(BlockReason, String)> {
    let is_utf16 = body.starts_with(&[0xFF, 0xFE])
        || body.starts_with(&[0xFE, 0xFF])
        || content_type.is_some_and(|ct| crate::contains_ascii_ci(ct.as_bytes(), b"utf-16"));
    let decoded_utf16 = is_utf16.then(|| crate::extract::decode_text_bytes(body, content_type));
    let scan_bytes: &[u8] = decoded_utf16.as_deref().map_or(body, str::as_bytes);
    if status == 200
        && is_google_sorry_url(final_url)
        && (crate::contains_ascii_ci(scan_bytes, b"unusual traffic")
            || (crate::contains_ascii_ci(scan_bytes, b"<form")
                && (crate::contains_ascii_ci(scan_bytes, b"g-recaptcha")
                    || crate::contains_ascii_ci(scan_bytes, b"captcha-form"))))
    {
        return Some((
            BlockReason::BotChallenge,
            "Unusual traffic verification interstitial".into(),
        ));
    }

    let within_dom_bound = scan_bytes.len() <= LARGE_HTML_CLASSIFY_THRESHOLD;
    let marker_hit =
        detect_interstitial_challenge_with_matcher(scan_bytes.len(), within_dom_bound, |needle| {
            crate::contains_ascii_ci(scan_bytes, needle.as_bytes())
        });
    let has_challenge_form =
        within_dom_bound && may_have_hidden_js_challenge_form_bytes(scan_bytes);
    let has_203_signal = status == 203
        && within_dom_bound
        && ["challenge", "captcha", "cookie", "verify"]
            .iter()
            .any(|sig| crate::contains_ascii_ci(scan_bytes, sig.as_bytes()));

    if marker_hit.is_none() && !has_challenge_form && !has_203_signal {
        return None;
    }
    if marker_hit.is_some() && (scan_bytes.len() < 600 || !within_dom_bound) {
        return marker_hit;
    }

    let decoded = match decoded_utf16.as_deref() {
        Some(text) => std::borrow::Cow::Borrowed(text),
        None => crate::extract::decode_text_bytes_cow(body, content_type),
    };
    let doc = dom::ParsedHtml::parse(&decoded);
    let m = doc.text_metrics();
    if let Some(found) = marker_hit {
        if m.prose_bytes >= 600 && m.unhidden_visible_text_len >= 200 {
            return None;
        }
        return Some(found);
    }
    if has_challenge_form && m.prose_bytes < 600 && doc.has_hidden_js_challenge_form() {
        return Some((
            BlockReason::BotChallenge,
            "JavaScript challenge form interstitial".to_string(),
        ));
    }
    if has_203_signal && m.unhidden_visible_text_len < 100 && m.script_count >= 1 {
        return Some((
            BlockReason::BotChallenge,
            "HTTP 203 proof-of-work or browser challenge interstitial".to_string(),
        ));
    }
    None
}

enum InterstitialHit {
    Immediate(BlockReason, String),
    ProseGated(BlockReason, String),
}

/// Evaluates unconditional and prose-gated interstitial signals in at most one scan
/// per signal, preserving exact precedence and the 50k/100k byte boundaries.
fn match_interstitial_single_pass(
    body_len: usize,
    has: impl Fn(&str) -> bool,
) -> Option<InterstitialHit> {
    if has("just a moment")
        && (has("performing security verification")
            || has("checking your browser")
            || has("challenge-platform"))
    {
        return Some(InterstitialHit::Immediate(
            BlockReason::CloudflareChallenge,
            "Cloudflare challenge interstitial".to_string(),
        ));
    }

    let mut prose_gated: Option<(BlockReason, String)> = None;
    if has("captcha-delivery.com") {
        let hit = (
            BlockReason::BotChallenge,
            "DataDome interstitial".to_string(),
        );
        if body_len < 50_000 {
            return Some(InterstitialHit::Immediate(hit.0, hit.1));
        }
        prose_gated = Some(hit);
    }

    let mut challenge_ctx = None;
    let mut has_challenge_ctx = || {
        *challenge_ctx.get_or_insert_with(|| {
            has("challenge")
                || has("captcha")
                || has("bot")
                || has("real person")
                || has("security check")
        })
    };
    let candidate = if (has("prove your humanity")
        || has("verify you are human")
        || has("confirm you are human")
        || has("are you a robot")
        || has("complete the challenge below"))
        && has_challenge_ctx()
    {
        Some((
            BlockReason::BotChallenge,
            "Bot verification challenge interstitial".to_string(),
        ))
    } else {
        let has_browser_verify = has("verifying your browser") || has("verify your browser");
        let has_check_below = has("complete the check below") || has("complete the verification");
        if (has_browser_verify && (has_check_below || has("verification") || has_challenge_ctx()))
            || (has_check_below && (has("verification") || has("browser") || has_challenge_ctx()))
        {
            Some((
                BlockReason::BotChallenge,
                "Browser verification challenge interstitial".to_string(),
            ))
        } else if (has("challengeid") || has("challenge_id"))
            && (has("const bits")
                || has("let bits")
                || has("var bits")
                || has("proof-of-work")
                || has("cookies must be enabled"))
        {
            Some((
                BlockReason::BotChallenge,
                "Proof-of-work browser challenge interstitial".to_string(),
            ))
        } else {
            None
        }
    };

    if let Some((reason, label)) = candidate {
        if body_len < 100_000 {
            return Some(InterstitialHit::Immediate(reason, label));
        }
        if prose_gated.is_none() {
            prose_gated = Some((reason, label));
        }
    }

    prose_gated.map(|(reason, label)| InterstitialHit::ProseGated(reason, label))
}

pub(crate) fn detect_interstitial_challenge_with_parsed(
    body: &str,
    parsed: &mut Option<dom::ParsedHtml>,
) -> Option<(BlockReason, String)> {
    let (candidate, has_form) = if body.len() > LARGE_HTML_CLASSIFY_THRESHOLD {
        let hit = match_interstitial_single_pass(body.len(), |needle| {
            crate::contains_ascii_ci(body.as_bytes(), needle.as_bytes())
        });
        let candidate = match hit {
            Some(InterstitialHit::Immediate(reason, label)) => return Some((reason, label)),
            Some(InterstitialHit::ProseGated(reason, label)) => Some((reason, label)),
            None => None,
        };
        (
            candidate,
            may_have_hidden_js_challenge_form_bytes(body.as_bytes()),
        )
    } else {
        let lower = body.to_ascii_lowercase();
        let hit = match_interstitial_single_pass(body.len(), |needle| lower.contains(needle));
        let candidate = match hit {
            Some(InterstitialHit::Immediate(reason, label)) => return Some((reason, label)),
            Some(InterstitialHit::ProseGated(reason, label)) => Some((reason, label)),
            None => None,
        };
        (candidate, lower.contains("<form"))
    };

    if candidate.is_some() || has_form {
        let doc = parsed.get_or_insert_with(|| dom::ParsedHtml::parse(body));
        if doc.text_metrics().prose_bytes < 600 {
            if let Some(found) = candidate {
                return Some(found);
            }
            if has_form && doc.has_hidden_js_challenge_form() {
                return Some((
                    BlockReason::BotChallenge,
                    "JavaScript challenge form interstitial".to_string(),
                ));
            }
        }
    }
    None
}

fn detect_interstitial_challenge_ci(
    body: &str,
    prose_verified_small: bool,
) -> Option<(BlockReason, String)> {
    detect_interstitial_challenge_with_matcher(body.len(), prose_verified_small, |needle| {
        crate::contains_ascii_ci(body.as_bytes(), needle.as_bytes())
    })
}

fn detect_interstitial_challenge_lower(
    lower: &str,
    body_len: usize,
    prose_verified_small: bool,
) -> Option<(BlockReason, String)> {
    detect_interstitial_challenge_with_matcher(body_len, prose_verified_small, |needle| {
        lower.contains(needle)
    })
}

fn detect_interstitial_challenge_with_matcher(
    body_len: usize,
    prose_verified_small: bool,
    has: impl Fn(&str) -> bool,
) -> Option<(BlockReason, String)> {
    match match_interstitial_single_pass(body_len, has) {
        Some(InterstitialHit::Immediate(reason, label)) => Some((reason, label)),
        Some(InterstitialHit::ProseGated(reason, label)) if prose_verified_small => {
            Some((reason, label))
        }
        _ => None,
    }
}

fn has_unhydrated_reactive_bindings(m: &dom::DomTextMetrics, rendered: bool) -> bool {
    if m.js_script_count == 0 || m.reactive_binding_empty < 3 {
        return false;
    }
    let empty = m.reactive_binding_empty as u64;
    let total = m.reactive_binding_total as u64;
    if rendered {
        empty * 10 >= total * 9
    } else {
        empty * 5 >= total * 3
    }
}

fn has_effective_busy_skeleton(m: &dom::DomTextMetrics, rendered: bool) -> bool {
    if !m.has_plain_busy_skeleton {
        return false;
    }
    if !rendered {
        return true;
    }
    // After browser rendering, residual plain div/section aria-busy skeleton nodes
    // beside substantial populated content (e.g. off-screen or auxiliary promos)
    // do not make the entire document an incomplete shell.
    m.visible_text_len.min(m.unhidden_visible_text_len) < 1_000
}

fn has_chrome_only_client_shell(m: &dom::DomTextMetrics, rendered: bool) -> bool {
    !rendered
        && m.js_script_count >= 3
        && m.non_chrome_visible_text_len < 120
        && (m.has_custom_skeleton_element
            || m.has_empty_spa_root
            || m.has_large_hydration_payload
            || (m.non_chrome_visible_text_len == 0 && m.empty_custom_element_count >= 2))
}

fn has_pending_or_unhydrated(m: &dom::DomTextMetrics, rendered: bool) -> bool {
    m.has_pending_content
        || has_effective_busy_skeleton(m, rendered)
        || has_unhydrated_reactive_bindings(m, rendered)
        || has_chrome_only_client_shell(m, rendered)
}

pub fn detect_js_shell(body: &str) -> Option<String> {
    let mut parsed = None;
    let lower = (body.len() <= LARGE_HTML_CLASSIFY_THRESHOLD).then(|| body.to_ascii_lowercase());
    detect_js_shell_with_parsed(body, lower.as_deref(), &mut parsed, false)
}

fn detect_js_shell_with_parsed(
    body: &str,
    lower: Option<&str>,
    parsed: &mut Option<dom::ParsedHtml>,
    rendered: bool,
) -> Option<String> {
    if crate::extract::youtube::has_embedded_youtube_metadata(body) {
        return None;
    }

    const SIGNALS: &[&str] = &[
        "javascript is not available",
        "we've detected that javascript is disabled",
        "we’ve detected that javascript is disabled",
        "you need to enable javascript to run this app",
        "please enable javascript to continue",
        "enable javascript and cookies to continue",
        "this site requires javascript",
        "necessary to enable javascript",
        "enable javascript to see google maps",
        "when you have eliminated the javascript",
    ];
    let find_signal = || {
        SIGNALS
            .iter()
            .find(|sig| match lower {
                Some(lower) => lower.contains(**sig),
                None => crate::contains_ascii_ci(body.as_bytes(), sig.as_bytes()),
            })
            .map(|sig| format!("noscript signal ({sig})"))
    };
    let mut signal = None;
    if lower.is_some() {
        signal = find_signal();
        if !rendered && signal.is_some() {
            return signal;
        }
    }
    let doc = parsed.get_or_insert_with(|| dom::ParsedHtml::parse(body));
    let metrics = doc.text_metrics();
    // A remaining busy landmark/table/tabpanel is still incomplete after rendering.
    // Plain div/section skeleton containers remain gated by `has_effective_busy_skeleton`.
    if metrics.has_pending_content || has_effective_busy_skeleton(&metrics, rendered) {
        return Some("visible content region is still aria-busy".into());
    }
    if has_unhydrated_reactive_bindings(&metrics, rendered) {
        return Some(format!(
            "unhydrated reactive bindings ({}/{} empty)",
            metrics.reactive_binding_empty, metrics.reactive_binding_total
        ));
    }
    if has_chrome_only_client_shell(&metrics, rendered) {
        return Some(format!(
            "chrome-only client shell (non_chrome_text={}, scripts={}, hydration={}, custom_skeleton={}, empty_custom={})",
            metrics.non_chrome_visible_text_len,
            metrics.js_script_count,
            metrics.has_large_hydration_payload,
            metrics.has_custom_skeleton_element,
            metrics.empty_custom_element_count,
        ));
    }
    let effective_visible = metrics
        .visible_text_len
        .min(metrics.unhidden_visible_text_len);
    let empty_shell = (effective_visible == 0 && metrics.js_script_count >= 1)
        || (effective_visible < 200
            && (metrics.has_empty_spa_root || metrics.js_script_count >= 3));
    if lower.is_none() && (!empty_shell || rendered) {
        signal = find_signal();
    }
    if signal.is_none() && !empty_shell {
        return None;
    }
    // Hydration leaves inert JS prompts and script bundles in the DOM. Only
    // discount them when a visible landmark contains independent content.
    if rendered {
        if let Some(text) = doc.visible_main_text().filter(|text| text.len() >= 30) {
            let visible = text.to_ascii_lowercase();
            if !SIGNALS.iter().any(|sig| visible.contains(sig)) {
                return None;
            }
        }
    }
    if signal.is_some() {
        return signal;
    }
    Some(format!(
        "empty SPA shell (visible_text_len={}, scripts={}, empty_root={})",
        effective_visible, metrics.js_script_count, metrics.has_empty_spa_root
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_regions_require_visible_sparse_content_and_javascript() {
        let classify = |body: &str| classify_response(200, true, body);
        let chrome = "surrounding material ".repeat(50);
        let panel = r#"<div role="tabpanel" aria-busy="TRUE">Loading the selected file</div>"#;
        for busy in [
            panel.to_owned(),
            format!("<main aria-busy=true>Report<div hidden>{chrome}</div></main>"),
            "<section role=main aria-busy=true>Preparing…</section>".into(),
            "<table><tbody aria-busy=true></tbody></table>".into(),
        ] {
            let html =
                format!("<header>{chrome}</header>{busy}<script type=module>void 0</script>");
            assert!(matches!(
                classify(&html),
                ResponseClassification::JavaScriptShell { .. }
            ));
            assert!(matches!(
                classify_rendered_html(
                    200,
                    None,
                    "https://example.com",
                    &html,
                    &DiagnosticHeaders::default(),
                    &mut None
                ),
                ResponseClassification::JavaScriptShell { .. }
            ));
        }
        for content in [
            format!("<aside>{panel}</aside>"),
            format!("<section hidden>{panel}</section>"),
            format!("<details><summary>More</summary>{panel}</details>"),
            format!("<nav>{panel}</nav>"),
            format!("<main aria-busy=true>{chrome}</main>"),
            "<main aria-busy=false>Already loaded</main>".into(),
            "<button aria-busy=true>Save</button>".into(),
            "<pre>&lt;main aria-busy=true&gt;</pre>".into(),
        ] {
            let html = format!("<h1>Release notes</h1>{content}<script src='/ui.js'></script>");
            assert_eq!(classify(&html), ResponseClassification::Ok, "{content}");
        }
        assert_eq!(
            classify(&format!(
                "{panel}<script type='application/json'>{{}}</script>"
            )),
            ResponseClassification::Ok
        );
        let challenge = format!(
            "{panel}<script src='/ui.js'></script><h1>Prove your humanity</h1>Complete the challenge below"
        );
        assert!(matches!(
            classify(&challenge),
            ResponseClassification::Challenge { .. }
        ));
    }

    #[test]
    fn busy_panel_survives_large_html_fast_path_and_resolves_only_when_ready() {
        let html = format!(
            "<main><p>{}</p><section role=tabpanel aria-busy=true>Loading</section></main><script>{}</script>",
            "Related published report. ".repeat(40),
            " ".repeat(LARGE_HTML_CLASSIFY_THRESHOLD)
        );
        assert!(matches!(
            classify_response(200, true, &html),
            ResponseClassification::JavaScriptShell { .. }
        ));
        assert_eq!(
            classify_response(
                200,
                true,
                &html.replace("aria-busy=true", "aria-busy=false")
            ),
            ResponseClassification::Ok
        );
    }

    #[test]
    fn a3_rendered_plain_skeleton_with_populated_content_is_complete_while_semantic_busy_stays_incomplete(
    ) {
        let populated =
            "Experience More plan details $200/mo for 3 lines with unlimited 5G data. ".repeat(30);
        let rendered_tmobile = format!(
            "<html><body><main><h1>Plans</h1><p>{populated}</p>\
             <div class=\"shimmer\" aria-busy=\"true\" data-skeleton=\"true\">Promo</div>\
             </main><script src=\"/alpine.js\"></script></body></html>"
        );
        // Unrendered static HTML still triggers JavaScriptShell -> CEF escalation.
        assert!(matches!(
            classify_response(200, true, &rendered_tmobile),
            ResponseClassification::JavaScriptShell { .. }
        ));
        // Once browser-rendered with substantial visible content, residual plain skeleton stays Ok.
        assert_eq!(
            classify_rendered_html(
                200,
                None,
                "https://example.com/plans",
                &rendered_tmobile,
                &DiagnosticHeaders::default(),
                &mut None,
            ),
            ResponseClassification::Ok
        );
        // Semantic landmark/tabpanel aria-busy="true" still stays incomplete after rendering.
        let rendered_semantic = format!(
            "<html><body><main><p>{populated}</p>\
             <section role=\"tabpanel\" aria-busy=\"true\">Loading report</section>\
             </main><script src=\"/app.js\"></script></body></html>"
        );
        assert!(matches!(
            classify_rendered_html(
                200,
                None,
                "https://example.com/report",
                &rendered_semantic,
                &DiagnosticHeaders::default(),
                &mut None,
            ),
            ResponseClassification::JavaScriptShell { .. }
        ));
    }

    #[test]
    fn chrome_only_custom_element_shell_triggers_static_and_respects_inverses() {
        let chrome = format!(
            "<header><nav>{}</nav></header><footer><p>{}</p></footer>",
            "<a href='/p'>Navigation link entry for site menu</a> ".repeat(20),
            "Footer legal disclaimer and corporate disclosures for travelers. ".repeat(15),
        );
        let scripts = "<script src='/a.js'></script><script src='/b.js'></script><script src='/c.js'></script>";
        let next_data = format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"data":"{}"}}</script>"#,
            "x".repeat(6000)
        );

        // Positive 1: Chrome > 600B + 0 non-chrome text + custom skeleton + >=3 scripts -> JavaScriptShell.
        let skeleton_shell = format!(
            "<html><body>{chrome}<div class='page'><auro-skeleton></auro-skeleton><borealis-json-gtr></borealis-json-gtr></div>{scripts}</body></html>"
        );
        assert!(matches!(
            classify_response(200, true, &skeleton_shell),
            ResponseClassification::JavaScriptShell { .. }
        ));

        // Positive 2: Chrome > 600B + 0 non-chrome text + large __NEXT_DATA__ + >=3 scripts -> JavaScriptShell.
        let next_shell = format!(
            "<html><body>{chrome}<div id='page'><borealis-json-gtr></borealis-json-gtr></div>{next_data}{scripts}</body></html>"
        );
        assert!(matches!(
            classify_response(200, true, &next_shell),
            ResponseClassification::JavaScriptShell { .. }
        ));

        // Positive 3: Chrome > 600B + 0 non-chrome text + >=2 empty custom elements + >=3 scripts -> JavaScriptShell.
        let custom_shell = format!(
            "<html><body>{chrome}<div><fee-table></fee-table><policy-drawer></policy-drawer></div>{scripts}</body></html>"
        );
        assert!(matches!(
            classify_response(200, true, &custom_shell),
            ResponseClassification::JavaScriptShell { .. }
        ));

        // Inverse 1: Once browser-rendered, does not loop as chrome-only shell.
        assert_eq!(
            classify_rendered_html(
                200,
                None,
                "https://airline.example.com/bags",
                &skeleton_shell,
                &DiagnosticHeaders::default(),
                &mut None,
            ),
            ResponseClassification::Ok
        );

        // Inverse 2: Real non-chrome prose (>=120 non-whitespace bytes) stays Ok even with skeleton/hydration scripts.
        let real_page = format!(
            "<html><body>{chrome}<div class='page'><p>Checked baggage fees are $45 USD for the first standard bag and $55 USD for the second standard bag up to 50 pounds and 62 linear inches. Overweight bags from 51 to 70 pounds incur an additional $100 USD fee per direction.</p><auro-skeleton></auro-skeleton></div>{next_data}{scripts}</body></html>"
        );
        assert_eq!(
            classify_response(200, true, &real_page),
            ResponseClassification::Ok
        );

        // Inverse 3: Fewer than 3 JS scripts stays Ok.
        let few_scripts = format!(
            "<html><body>{chrome}<div><fee-table></fee-table><policy-drawer></policy-drawer></div><script src='/a.js'></script></body></html>"
        );
        assert_eq!(
            classify_response(200, true, &few_scripts),
            ResponseClassification::Ok
        );

        // Inverse 4: Decorative custom icons alone do not trigger chrome-only shell.
        let icons_only = format!(
            "<html><body>{chrome}<div><ui-icon></ui-icon><brand-logo></brand-logo><row-divider></row-divider></div>{scripts}</body></html>"
        );
        assert_eq!(
            classify_response(200, true, &icons_only),
            ResponseClassification::Ok
        );

        // Inverse 5: Active challenge still takes precedence over chrome-only shell.
        let challenge_shell = format!(
            "<html><body>{chrome}<div><auro-skeleton></auro-skeleton><p>Verify you are human. Complete the challenge below.</p></div>{scripts}</body></html>"
        );
        assert!(matches!(
            classify_response(200, true, &challenge_shell),
            ResponseClassification::Challenge { .. }
        ));
    }

    #[test]
    fn sorry_interstitial_precedes_rate_limit() {
        let classify = |status, url, body| {
            classify_response_with_headers(
                status,
                true,
                None,
                Some(url),
                body,
                &DiagnosticHeaders::default(),
                &mut None,
            )
        };
        let sorry = "https://www.google.com/sorry/index?continue=redacted";
        for status in [200, 429] {
            for body in [
                "<html>Our systems have detected unusual traffic from your computer network.</html>",
                "<form id='captcha-form'></form>",
            ] {
                let ResponseClassification::Challenge {
                    block_reason,
                    reason,
                    ..
                } = classify(status, sorry, body)
                else {
                    panic!("expected a challenge")
                };
                let err = crate::fetch::FetchError::Challenge {
                    url: sorry.into(),
                    status,
                    block_reason,
                    reason,
                };
                assert_eq!(err.exit_code(), 2);
                assert_eq!(err.block_reason(), Some(BlockReason::BotChallenge));
            }
        }
        for url in [sorry, "https://api.example.org/quota"] {
            assert!(matches!(
                classify(429, url, "Too many requests"),
                ResponseClassification::RateLimited { .. }
            ));
        }
    }

    #[test]
    fn large_bundle_human_challenge_classifies_while_long_article_stays_ok() {
        let padding = "x".repeat(120_000);
        let challenge_html = format!(
            "<!doctype html><html><head><title>Forum - Prove your humanity</title><style>/*{padding}*/</style></head>\
             <body><main><h1>Prove your humanity</h1><p>We are committed to safety. Not for bots. Complete the challenge below.</p></main></body></html>"
        );
        let mut parsed = None;
        let cls = classify_response_with_headers(
            200,
            true,
            Some("https://forum.example.com/r/rust/"),
            Some("https://forum.example.com/r/rust/"),
            &challenge_html,
            &DiagnosticHeaders::default(),
            &mut parsed,
        );
        assert!(matches!(cls, ResponseClassification::Challenge { .. }));
        assert!(detect_interstitial_challenge_typed(&challenge_html).is_some());

        let article_prose = "Modern anti-bot engineering compares cryptographic attestation against interactive challenges. ".repeat(15);
        let article_html = format!(
            "<!doctype html><html><head><title>Anti-bot Engineering</title><style>/*{padding}*/</style></head>\
             <body><main><article><h1>Why Sites Ask You to Prove Your Humanity</h1>\
             <p>When a site displays a complete the challenge below prompt for bots, engineers inspect the response.</p>\
             <p>{article_prose}</p></article></main></body></html>"
        );
        let mut parsed_art = None;
        let cls_art = classify_response_with_headers(
            200,
            true,
            Some("https://blog.example.com/anti-bot"),
            Some("https://blog.example.com/anti-bot"),
            &article_html,
            &DiagnosticHeaders::default(),
            &mut parsed_art,
        );
        assert!(matches!(cls_art, ResponseClassification::Ok));
        assert!(detect_interstitial_challenge_typed(&article_html).is_none());
    }

    #[test]
    fn non_redirect_visible_login_wall_and_inverse_guards() {
        let prose_700 = "Access your private workspace documents, notifications, and team settings after verifying your credentials below. ".repeat(7);
        let prose_500 = "Access your private workspace documents, notifications, and team settings after verifying your credentials below. ".repeat(5);

        // Non-redirect login wall with >= 600 prose bytes (< 2000), visible login form, and login title.
        for (prose, title) in [
            (&prose_700, "Sign in to Workspace"),
            (&prose_500, "Acme Portal | Log in"),
            (&prose_700, "Member Login - Portal"),
            (&prose_700, "Authentication Required"),
        ] {
            let html = format!(
                r#"<html><head><title>{title}</title></head><body><main><h1>Sign in</h1><p>{prose}</p><form method="post"><input type="text" name="u"><input type="password" name="p"><button type="submit">Log in</button></form></main></body></html>"#
            );
            let mut parsed = None;
            assert_eq!(
                classify_response_with_context(
                    200,
                    true,
                    Some("https://app.example.com/reports/q4"),
                    Some("https://app.example.com/reports/q4"),
                    &html,
                    &mut parsed,
                ),
                ResponseClassification::Blocked {
                    status: 200,
                    reason: BlockReason::LoginWall,
                },
                "expected LoginWall for title={title:?}"
            );
        }

        // Hidden modal login form must NOT trigger LoginWall even with a login title.
        let hidden_modal = format!(
            r#"<html><head><title>Sign in - Docs</title></head><body><main><h1>Overview</h1><p>{prose_700}</p></main><div hidden><form><input type="password"><button>Sign in</button></form></div><dialog open><form><input type="password"><button>Log in</button></form></dialog><header><form><input type="password"><button>Log in</button></form></header></body></html>"#
        );
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://docs.example.com/overview"),
                Some("https://docs.example.com/overview"),
                &hidden_modal,
                &mut None,
            ),
            ResponseClassification::Ok
        );

        // Bare login form without login title or auth path must NOT trigger LoginWall.
        let non_login_title = format!(
            r#"<html><head><title>How to Build an Auth Service</title></head><body><main><h1>Demo</h1><p>{prose_700}</p><form><input type="password"><button>Log in</button></form></main></body></html>"#
        );
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://blog.example.com/auth-demo"),
                Some("https://blog.example.com/auth-demo"),
                &non_login_title,
                &mut None,
            ),
            ResponseClassification::Ok
        );

        // Direct navigation to /login preserves ResponseClassification::Ok even with visible login form and login title.
        let direct_login = format!(
            r#"<html><head><title>Sign in</title></head><body><main><h1>Sign in</h1><p>{prose_700}</p><form><input type="password"><button>Sign in</button></form></main></body></html>"#
        );
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://app.example.com/login"),
                Some("https://app.example.com/login"),
                &direct_login,
                &mut None,
            ),
            ResponseClassification::Ok
        );

        // Short (< 400 B) public page with a hidden/chrome/dialog login modal must stay Ok,
        // while a short page with a visible password input still classifies as LoginWall.
        for hidden_markup in [
            r#"<div hidden><form><input type="password"><button>Sign in</button></form></div>"#,
            r#"<dialog><form><input type="password"><button>Sign in</button></form></dialog>"#,
            r#"<header><form><input type="password"><button>Sign in</button></form></header>"#,
        ] {
            let short_public = format!(
                r#"<html><head><title>Status Notice</title></head><body>{hidden_markup}<main><h1>Service Status</h1><p>All regional endpoints are operating normally.</p></main></body></html>"#
            );
            let mut parsed_short = None;
            assert_eq!(
                classify_response_with_context(
                    200,
                    true,
                    Some("https://status.example.com/"),
                    Some("https://status.example.com/"),
                    &short_public,
                    &mut parsed_short,
                ),
                ResponseClassification::Ok,
                "hidden short-page modal must stay Ok: {hidden_markup}"
            );
            let m = parsed_short.unwrap().text_metrics();
            assert!(m.prose_bytes < 400 && m.has_password_input && !m.has_visible_password_input);
        }

        let short_visible_wall = r#"<html><head><title>Portal</title></head><body><main><p>Enter passcode to continue.</p><input type="password" name="pw"></main></body></html>"#;
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://portal.example.com/"),
                Some("https://portal.example.com/"),
                short_visible_wall,
                &mut None,
            ),
            ResponseClassification::Blocked {
                status: 200,
                reason: BlockReason::LoginWall,
            }
        );

        // Prose >= 2000 bytes never triggers non-redirect LoginWall.
        let long_prose =
            "Detailed documentation covering deployment topology and session recovery. ".repeat(35);
        let long_html = format!(
            r#"<html><head><title>Sign in</title></head><body><main><p>{long_prose}</p><form><input type="password"><button>Sign in</button></form></main></body></html>"#
        );
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://app.example.com/guide"),
                Some("https://app.example.com/guide"),
                &long_html,
                &mut None,
            ),
            ResponseClassification::Ok
        );
    }

    #[test]
    fn login_tutorial_page_with_visible_demo_form_stays_ok() {
        let prose_700 = "Follow this step-by-step walkthrough to build an accessible email and password authentication form with client validation and error states. ".repeat(5);
        assert!(prose_700.len() >= 650 && prose_700.len() < 1200);
        let tutorial_html = format!(
            r#"<!doctype html><html><head><title>Login form tutorial</title></head><body><main><h1>Login form tutorial</h1><p>{prose_700}</p><form method="post"><input type="text" name="user"><input type="password" name="pass"><button type="submit">Log in</button></form></main></body></html>"#
        );
        let mut parsed = None;
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://docs.example.com/guides/forms"),
                Some("https://docs.example.com/guides/forms"),
                &tutorial_html,
                &mut parsed,
            ),
            ResponseClassification::Ok
        );
        assert!(parsed.unwrap().text_metrics().has_visible_login_form);

        for non_wall_title in [
            "Login form tutorial",
            "Login Form Example",
            "Login Examples | CSS Docs",
            "Sign in Guide - Developer Docs",
            "How to Build a Login",
            "Building a Login",
            "Creating a Sign in",
            "Designing a Login",
            "Login Documentation",
            "Login | Docs",
            "Login Reference",
            "Log in Demo",
        ] {
            assert!(
                !title_is_login(non_wall_title),
                "instructional title should not match login wall: {non_wall_title:?}"
            );
        }

        for real_wall_title in [
            "Sign in — App",
            "Sign in — Example App",
            "Log in to Example",
            "Login | Portal",
            "Login",
            "Sign in to Workspace",
            "Member Login - Portal",
            "Authentication Required",
        ] {
            assert!(
                title_is_login(real_wall_title),
                "real login wall title should match: {real_wall_title:?}"
            );
        }
    }

    #[test]
    fn unsolicited_http_206_is_rejected_as_http_error() {
        for is_html in [true, false] {
            assert_eq!(
                classify_response(
                    206,
                    is_html,
                    "<html><body><main><p>Partial</p></main></body></html>"
                ),
                ResponseClassification::HttpError { status: 206 }
            );
        }
    }

    #[test]
    fn over_2mb_script_padded_js_shell_classifies_as_shell_while_large_article_stays_ok() {
        let padding = " ".repeat(2_000_001);
        let huge_shell = format!(
            "<!doctype html><html><body><div id=\"root\"></div><script>{padding}</script></body></html>"
        );
        assert!(huge_shell.len() > 2_000_000);
        let mut parsed = None;
        let cls = classify_response_with_parsed(200, true, &huge_shell, &mut parsed);
        assert!(
            matches!(cls, ResponseClassification::JavaScriptShell { .. }),
            "expected JavaScriptShell for >2MB script-padded shell, got {cls:?}"
        );
        assert!(parsed.is_some());

        let prose =
            "Server rendered documentation explaining protocol invariants and cache rules. "
                .repeat(15);
        let huge_article = format!(
            "<!doctype html><html><body><main><h1>Docs</h1><p>{prose}</p></main><script>{padding}</script></body></html>"
        );
        assert!(huge_article.len() > 2_000_000);
        assert_eq!(
            classify_response(200, true, &huge_article),
            ResponseClassification::Ok
        );
    }

    #[test]
    fn over_2mb_script_padded_challenge_classifies_as_challenge_before_js_shell() {
        let padding = " ".repeat(2_000_001);
        let cf_challenge = format!(
            "<!doctype html><html><head><title>Just a moment...</title></head>\
             <body><div id=\"root\"></div><p>Performing security verification</p>\
             <script>{padding}</script></body></html>"
        );
        assert!(cf_challenge.len() > 2_000_000);
        let mut parsed = None;
        let cls = classify_response_with_parsed(200, true, &cf_challenge, &mut parsed);
        assert!(
            matches!(
                cls,
                ResponseClassification::Challenge {
                    status: 200,
                    block_reason: BlockReason::CloudflareChallenge,
                    ..
                }
            ),
            "expected Challenge for >2MB Cloudflare interstitial, got {cls:?}"
        );
        assert!(parsed.is_some());

        let human_gate = format!(
            "<!doctype html><html><body><div id=\"root\"></div>\
             <p>Verify you are human. Complete the challenge below.</p>\
             <script>{padding}</script></body></html>"
        );
        assert!(matches!(
            classify_response(200, true, &human_gate),
            ResponseClassification::Challenge {
                status: 200,
                block_reason: BlockReason::BotChallenge,
                ..
            }
        ));
        assert!(detect_interstitial_challenge_typed(&human_gate).is_some());

        let hidden_form = format!(
            "<!doctype html><html><body><form id=\"challenge-form\" action=\"/verify\" method=\"post\">\
             <input type=\"hidden\" name=\"jschl_vc\" value=\"abc\">\
             <input type=\"hidden\" name=\"jschl_answer\" value=\"\">\
             </form><script>{padding}</script></body></html>"
        );
        assert!(matches!(
            classify_response(200, true, &hidden_form),
            ResponseClassification::Challenge {
                status: 200,
                block_reason: BlockReason::BotChallenge,
                ..
            }
        ));
        assert!(detect_interstitial_challenge_typed(&hidden_form).is_some());

        // Inverse guard: >2MB real article discussing challenges stays Ok.
        let prose = "Modern anti-bot engineering compares cryptographic attestation against interactive challenges. ".repeat(15);
        let huge_article = format!(
            "<!doctype html><html><body><main><h1>Verify you are human</h1>\
             <p>When a site asks you to complete the challenge below, inspect headers.</p>\
             <p>{prose}</p></main><script>{padding}</script></body></html>"
        );
        assert_eq!(
            classify_response(200, true, &huge_article),
            ResponseClassification::Ok
        );
        assert!(detect_interstitial_challenge_typed(&huge_article).is_none());
    }

    #[test]
    fn short_direct_login_navigation_stays_ok_while_non_auth_path_blocks() {
        let short_form = r#"<html><head><title>Sign in</title></head><body><main><p>Enter passcode.</p><form><input type="password" name="pw"><button>Sign in</button></form></main></body></html>"#;
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://app.example.com/login"),
                Some("https://app.example.com/login"),
                short_form,
                &mut None,
            ),
            ResponseClassification::Ok
        );
        assert_eq!(
            classify_response_with_context(
                200,
                true,
                Some("https://app.example.com/dashboard"),
                Some("https://app.example.com/dashboard"),
                short_form,
                &mut None,
            ),
            ResponseClassification::Blocked {
                status: 200,
                reason: BlockReason::LoginWall,
            }
        );
    }

    #[test]
    fn download_2xx_challenge_handles_utf16_single_decode_and_solution_forms() {
        let to_utf16le = |s: &str| {
            let mut out = vec![0xFFu8, 0xFEu8];
            for unit in s.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            out
        };
        let pad = " ".repeat(700);
        let u16_challenge = to_utf16le(&format!(
            "<html><head><title>Verify you are human</title></head><body><p>Verify you are human. Complete the challenge below.</p><!--{pad}--></body></html>"
        ));
        assert!(detect_download_2xx_challenge(
            200,
            "https://example.org/file",
            &u16_challenge,
            Some("text/html; charset=utf-16"),
        )
        .is_some());

        let prose = "Modern anti-bot engineering compares cryptographic attestation against interactive challenges. ".repeat(12);
        let u16_article = to_utf16le(&format!(
            "<html><body><main><h1>Verify you are human</h1><p>Complete the challenge below.</p><p>{prose}</p></main></body></html>"
        ));
        assert!(detect_download_2xx_challenge(
            200,
            "https://example.org/article",
            &u16_article,
            Some("text/html; charset=utf-16"),
        )
        .is_none());

        for name in ["pow_solution", "challenge_solution", "solution"] {
            let form = format!(
                r#"<html><body><form hidden><input type="hidden" name="nonce" value="1"><input type="hidden" name="{name}" value=""></form><script>solve()</script></body></html>"#
            );
            assert!(
                detect_download_2xx_challenge(
                    200,
                    "https://example.org/dl",
                    form.as_bytes(),
                    Some("text/html"),
                )
                .is_some(),
                "must detect hidden JS challenge form for input name={name}"
            );
        }
    }

    #[test]
    fn http_406_and_400_challenge_html_classify_as_challenge_not_http_error() {
        let cf_body = "<!doctype html><html><head><title>Just a moment...</title></head><body><div id=\"cf-wrapper\">Checking your browser before accessing example.com.</div></body></html>";
        for status in [400u16, 406u16, 418u16] {
            let mut parsed = None;
            let cls = classify_response_with_headers(
                status,
                true,
                Some("https://example.com/doc"),
                Some("https://example.com/doc"),
                cf_body,
                &DiagnosticHeaders::default(),
                &mut parsed,
            );
            assert!(
                matches!(
                    cls,
                    ResponseClassification::Challenge {
                        status: s,
                        block_reason: BlockReason::CloudflareChallenge,
                        ..
                    } if s == status
                ),
                "expected Challenge for HTTP {status} WAF body, got {cls:?}"
            );
        }

        // Inverse: ordinary 404/406 HTML pages remain HttpError.
        for status in [404u16, 406u16] {
            let mut parsed = None;
            let cls = classify_response_with_headers(
                status,
                true,
                Some("https://example.com/doc"),
                Some("https://example.com/doc"),
                "<html><body><h1>Not Acceptable</h1><p>No matching representation.</p></body></html>",
                &DiagnosticHeaders::default(),
                &mut parsed,
            );
            assert_eq!(cls, ResponseClassification::HttpError { status });
        }
    }

    #[test]
    fn plain_div_skeleton_aria_busy_and_empty_reactive_bindings_classify_as_shell() {
        let prose = "Compare mobile phone plans, international roaming options, and account benefits across families. ".repeat(12);
        let classify = |body: &str| classify_response(200, true, body);
        let classify_rendered = |body: &str| {
            classify_rendered_html(
                200,
                None,
                "https://example.com/plans",
                body,
                &DiagnosticHeaders::default(),
                &mut None,
            )
        };

        // 1. Plain <div aria-busy="true" data-skeleton="true"> (T-Mobile cell-phone-plans class).
        let skeleton_busy = format!(
            "<html><body><main><h1>Plans</h1><p>{prose}</p>\
             <div class=\"xpr-wrapper\" aria-busy=\"true\" data-skeleton=\"true\">Loading</div>\
             </main><script src=\"/app.js\"></script></body></html>"
        );
        assert!(matches!(
            classify(&skeleton_busy),
            ResponseClassification::JavaScriptShell { .. }
        ));
        // Rendered with substantial populated prose (>1 KB): residual plain skeleton stays Ok.
        assert_eq!(
            classify_rendered(&skeleton_busy),
            ResponseClassification::Ok
        );
        // Rendered while still sparse (<1 KB): plain skeleton still classifies incomplete.
        let sparse_skeleton = "<html><body><main><h1>Plans</h1><p>Loading mobile plans.</p>\
             <div class=\"xpr-wrapper\" aria-busy=\"true\" data-skeleton=\"true\">Loading</div>\
             </main><script src=\"/app.js\"></script></body></html>";
        assert!(matches!(
            classify_rendered(sparse_skeleton),
            ResponseClassification::JavaScriptShell { .. }
        ));

        // 2. Repeated sparse plain <div aria-busy="true"> loading containers (no data-skeleton).
        let multi_plain_busy = format!(
            "<html><body><main><h1>Plans</h1><p>{prose}</p>\
             <div aria-busy=\"true\">Loading tier</div>\
             <section aria-busy=\"true\">Loading tier</section>\
             </main><script src=\"/app.js\"></script></body></html>"
        );
        assert!(matches!(
            classify(&multi_plain_busy),
            ResponseClassification::JavaScriptShell { .. }
        ));

        // 3. Inverse guard: single plain <div aria-busy="true"> spinner or shimmer class without aria-busy stays Ok.
        let single_spinner = format!(
            "<html><body><main><h1>Docs</h1><p>{prose}</p>\
             <div aria-busy=\"true\">Saving</div></main><script src=\"/app.js\"></script></body></html>"
        );
        assert_eq!(classify(&single_spinner), ResponseClassification::Ok);
        let shimmer_no_busy = format!(
            "<html><body><main><h1>Support</h1><p>{prose}</p>\
             <div class=\"skeleton shimmer\"></div></main><script src=\"/app.js\"></script></body></html>"
        );
        assert_eq!(classify(&shimmer_no_busy), ResponseClassification::Ok);

        // 4. Empty reactive bindings without aria-busy (T-Mobile military-discount-plans class).
        let empty_alpine = format!(
            "<html><body><main><h1>Military Plans</h1><p>{prose}</p>\
             <span x-text=\"plan.name\"></span>\
             <span x-text=\"plan.price\"></span>\
             <span x-text=\"plan.promo\"></span>\
             <span x-text=\"plan.note\"></span>\
             </main><script src=\"/alpine.js\"></script></body></html>"
        );
        assert!(matches!(
            classify(&empty_alpine),
            ResponseClassification::JavaScriptShell { .. }
        ));
        // Over-2MB fast path also catches unhydrated reactive bindings.
        let huge_alpine = format!(
            "{empty_alpine}<script>{}</script>",
            " ".repeat(LARGE_HTML_CLASSIFY_THRESHOLD)
        );
        assert!(matches!(
            classify(&huge_alpine),
            ResponseClassification::JavaScriptShell { .. }
        ));

        // Vue / Angular directives behave identically.
        let empty_vue = format!(
            "<html><body><main><h1>Catalog</h1><p>{prose}</p>\
             <div v-text=\"item.a\"></div><div v-text=\"item.b\"></div><div ng-bind=\"item.c\"></div>\
             </main><script src=\"/vue.js\"></script></body></html>"
        );
        assert!(matches!(
            classify(&empty_vue),
            ResponseClassification::JavaScriptShell { .. }
        ));

        // 5. Inverse guards: hydrated bindings, optional empty promos after render, <template>, <header>, <nav>, <footer>, no JS.
        let mostly_hydrated_rendered = format!(
            "<html><body><main><h1>Plans</h1><p>{prose}</p>\
             <span x-text=\"a\">$200</span><span x-text=\"b\">$130</span>\
             <span x-text=\"c\"></span><span x-text=\"d\"></span><span x-text=\"e\"></span>\
             </main><script src=\"/alpine.js\"></script></body></html>"
        );
        // 3/5 (60%) empty -> unrendered escalates, rendered stays Ok (allows optional empty promos).
        assert!(matches!(
            classify(&mostly_hydrated_rendered),
            ResponseClassification::JavaScriptShell { .. }
        ));
        assert_eq!(
            classify_rendered(&mostly_hydrated_rendered),
            ResponseClassification::Ok
        );
        let non_content_bindings = format!(
            "<html><body><header><span x-text=\"u\"></span><span x-text=\"v\"></span><span x-text=\"w\"></span></header>\
             <footer><span x-text=\"f1\"></span><span x-text=\"f2\"></span><span x-text=\"f3\"></span></footer>\
             <template><span x-text=\"t1\"></span><span x-text=\"t2\"></span><span x-text=\"t3\"></span></template>\
             <main><h1>Article</h1><p>{prose}</p></main><script src=\"/alpine.js\"></script></body></html>"
        );
        assert_eq!(classify(&non_content_bindings), ResponseClassification::Ok);
        let no_js = format!(
            "<html><body><main><h1>Mockup</h1><p>{prose}</p>\
             <span x-text=\"a\"></span><span x-text=\"b\"></span><span x-text=\"c\"></span>\
             </main><script type=\"application/json\">{{}}</script></body></html>"
        );
        assert_eq!(classify(&no_js), ResponseClassification::Ok);
    }

    #[test]
    fn react_streaming_rc_resolution_runs_before_partial_hydration_check() {
        let prose = "Published quarterly metrics detailing throughput, latency percentiles, and reliability targets. ".repeat(10);
        let unresolved = "<html><body><main><h1>Report</h1>\
             <!--$?--><template id=\"B:0\"></template><div aria-busy=\"true\" data-skeleton=\"true\">Loading...</div><!--/$-->\
             </main><script src=\"/react.js\"></script></body></html>";
        assert!(matches!(
            classify_response(200, true, unresolved),
            ResponseClassification::JavaScriptShell { .. }
        ));

        let resolved = format!(
            "<html><body><main><h1>Report</h1>\
             <!--$?--><template id=\"B:0\"></template><div aria-busy=\"true\" data-skeleton=\"true\">Loading...</div><!--/$-->\
             </main>\
             <div hidden id=\"S:0\"><section><p>{prose}</p></section></div>\
             <script>$RC(\"B:0\",\"S:0\")</script>\
             <script src=\"/react.js\"></script></body></html>"
        );
        assert_eq!(
            classify_response(200, true, &resolved),
            ResponseClassification::Ok
        );
    }

    #[test]
    fn hydration_payload_metric_distinguishes_large_state_from_analytics_and_ssr_docs() {
        let hero = "Compare plans and find answers in our billing FAQ. ".repeat(20);
        let init_blob = "x".repeat(12_000);
        let airtable_like = format!(
            "<html><body><h1>Plans</h1><p>{hero}</p>\
             <script>window.initData = {{\"data\":\"{init_blob}\"}};</script>\
             <script src=\"/app.js\"></script></body></html>"
        );
        let doc = dom::ParsedHtml::parse(&airtable_like);
        assert!(doc.text_metrics().has_large_hydration_payload);
        // Normal non-find fetch stays Ok (zero blanket CEF escalation).
        assert_eq!(
            classify_response(200, true, &airtable_like),
            ResponseClassification::Ok
        );

        let next_data = format!(
            "<html><body><h1>Pricing</h1><p>{hero}</p>\
             <script id=\"__NEXT_DATA__\" type=\"application/json\">{{\"props\":\"{}\"}}</script>\
             <script src=\"/_next/static/app.js\"></script></body></html>",
            "y".repeat(6_000)
        );
        assert!(
            dom::ParsedHtml::parse(&next_data)
                .text_metrics()
                .has_large_hydration_payload
        );

        // Inverse 1: large vanilla-JS footer/analytics script without hydration assignment stays false.
        let analytics = format!(
            "<html><body><main><h1>Support</h1><p>{hero}</p></main>\
             <script>(function(){{'use strict';var CONFIG = \"{init_blob}\";}})();</script>\
             <script>window.__KB_DATA__ = {{\"endpoint\":\"/gql\"}};</script></body></html>"
        );
        assert!(
            !dom::ParsedHtml::parse(&analytics)
                .text_metrics()
                .has_large_hydration_payload
        );

        // Inverse 2: full SSR article whose visible text exceeds the hydration blob stays false.
        let long_article = "Complete server-rendered technical reference documenting every configuration flag and limit. ".repeat(200);
        let ssr_doc = format!(
            "<html><body><main><h1>Reference</h1><p>{long_article}</p></main>\
             <script>window.initData = {{\"data\":\"{init_blob}\"}};</script></body></html>"
        );
        assert!(
            !dom::ParsedHtml::parse(&ssr_doc)
                .text_metrics()
                .has_large_hydration_payload
        );

        // Inverse 3: equality check `window.initData ===` does not trigger.
        let eq_check = format!(
            "<html><body><main><h1>Docs</h1><p>{hero}</p></main>\
             <script>if (window.initData === undefined) {{ /* {init_blob} */ }}</script></body></html>"
        );
        assert!(
            !dom::ParsedHtml::parse(&eq_check)
                .text_metrics()
                .has_large_hydration_payload
        );
    }
}
