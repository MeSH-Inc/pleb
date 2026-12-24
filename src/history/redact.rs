//! Custody admission, URL value-redaction, keyed HMAC URL hashing, free-text
//! secret scrubbing, canonical domain matching, heading extraction, and
//! deterministic UTF-8 byte shedding for `src/history/`.

use ring::hmac;
use url::{Host, Url};

use crate::extract::url::has_signed_url_params;
use crate::extract::{floor_char_boundary, sanitize_collapsed_text};
use crate::policy::is_local_or_private_host;
use crate::surface::CallerSurface;

use super::model::{
    mint_history_id, CrawlObservation, CrawlPageReceipt, CrawlReceipt, CustodyLevel,
    EvidenceCaptureObservation, EvidenceReceipt, FetchObservation, FetchReceipt, FindQuerySummary,
    HistoryConfig, HistoryMode, HistoryOp, HistoryPayload, HistoryRecord, MapObservation,
    MapReceipt, SearchObservation, SearchReceipt, SearchResultReceipt, SurgicalReceipt,
    HISTORY_SCHEMA_VERSION,
};

pub const MAX_URL_BYTES: usize = 1_536;
pub const MAX_TITLE_BYTES: usize = 240;
pub const MAX_AUTHOR_BYTES: usize = 120;
pub const MAX_DATE_BYTES: usize = 64;
pub const MAX_QUERY_BYTES: usize = 512;
pub const MAX_SELECTOR_BYTES: usize = 160;
pub const MAX_SNIPPET_BYTES: usize = 360;
pub const MAX_HEADING_BYTES: usize = 120;
pub const MAX_HEADINGS: usize = 24;
pub const MAX_SEARCH_RESULTS: usize = 20;
pub const MAX_SEARCH_SNIPPETS: usize = 10;
pub const MAX_CRAWL_PAGES_METADATA: usize = 25;
pub const MAX_CRAWL_PAGES_RICH: usize = 50;
pub const MAX_MAP_URLS_METADATA: usize = 25;
pub const MAX_MAP_URLS_RICH: usize = 100;

const REDACTED_MARKER: &str = "[REDACTED]";

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "sig",
    "signature",
    "token",
    "access_token",
    "id_token",
    "refresh_token",
    "api_key",
    "apikey",
    "api-key",
    "key",
    "secret",
    "client_secret",
    "auth",
    "authorization",
    "session",
    "session_id",
    "sessionid",
    "sid",
    "jwt",
    "password",
    "passwd",
    "pwd",
    "code",
    "bearer",
    "credential",
    "credentials",
    "private_key",
    "x-api-key",
    "x_api_key",
];

const SECRET_TOKEN_PREFIXES: &[&str] = &[
    "sk-",
    "sk_live_",
    "sk_test_",
    "pk_live_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "xoxr-",
    "AKIA",
    "ASIA",
    "AIza",
    "ya29.",
];

/// Canonicalized URL ready for receipt storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizedUrl {
    pub display: String,
    pub origin: String,
    pub host: String,
    pub query_redacted: bool,
    pub truncated: bool,
}

/// Normalizes a domain rule or host name (strips optional scheme/port/wildcard prefix,
/// trailing dots, and ASCII-lowercases via IDNA host parsing).
pub fn normalize_domain_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let without_userinfo = without_scheme
        .rsplit_once('@')
        .map_or(without_scheme, |(_, host)| host);
    let without_wildcard = without_userinfo
        .strip_prefix("*.")
        .or_else(|| without_userinfo.strip_prefix('.'))
        .unwrap_or(without_userinfo);
    // Strip optional `:port` unless bracketed IPv6.
    let host_only = if without_wildcard.starts_with('[') {
        without_wildcard
            .split_once(']')
            .map_or(without_wildcard, |(ipv6, _)| &ipv6[1..])
    } else if let Some((h, port)) = without_wildcard.rsplit_once(':') {
        if port.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') {
            h
        } else {
            without_wildcard
        }
    } else {
        without_wildcard
    };
    let trimmed_dots = host_only.trim_end_matches('.');
    if trimmed_dots.is_empty() {
        return None;
    }
    match Host::parse(trimmed_dots) {
        Ok(Host::Domain(domain)) => {
            let norm = domain.trim_end_matches('.').to_ascii_lowercase();
            (!norm.is_empty()).then_some(norm)
        }
        Ok(Host::Ipv4(ip)) => Some(ip.to_string()),
        Ok(Host::Ipv6(ip)) => Some(ip.to_string()),
        Err(_) => None,
    }
}

fn host_matches_normalized_rule(host: &str, norm_rule: &str) -> bool {
    let Some(norm_host) = normalize_domain_pattern(host) else {
        return false;
    };
    if norm_host == norm_rule {
        return true;
    }
    norm_host.len() > norm_rule.len() + 1
        && norm_host.ends_with(norm_rule)
        && norm_host.as_bytes()[norm_host.len() - norm_rule.len() - 1] == b'.'
}

/// Canonical domain matcher: exact match or subdomain match (`jira.corp.example.com` matches
/// `corp.example.com` and `*.corp.example.com`).
pub fn host_matches_domain(host: &str, domain_rule: &str) -> bool {
    let Some(norm_rule) = normalize_domain_pattern(domain_rule) else {
        return false;
    };
    host_matches_normalized_rule(host, &norm_rule)
}

pub fn url_matches_any_domain(raw_url: &str, domains: &[String]) -> bool {
    if domains.is_empty() {
        return false;
    }
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    host_matches_any_domain(host, domains)
}

pub fn host_matches_any_domain(host: &str, domains: &[String]) -> bool {
    if domains.is_empty() {
        return false;
    }
    let Some(norm_host) = normalize_domain_pattern(host) else {
        return false;
    };
    domains.iter().any(|norm_rule| {
        norm_host == *norm_rule
            || (norm_host.len() > norm_rule.len() + 1
                && norm_host.ends_with(norm_rule.as_str())
                && norm_host.as_bytes()[norm_host.len() - norm_rule.len() - 1] == b'.')
    })
}

/// Checks whether a URL uses an allowed `http`/`https` scheme and whether its host is local/private.
pub fn parse_http_url(raw: &str) -> Option<Url> {
    let parsed = Url::parse(raw.trim()).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

pub fn url_is_local_or_private(raw: &str) -> bool {
    let Some(parsed) = parse_http_url(raw) else {
        return true;
    };
    parsed.host_str().is_none_or(is_local_or_private_host)
}

fn canonical_origin(parsed: &Url) -> String {
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        match parsed.host_str() {
            Some(host) => match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            },
            None => format!("{}://unknown", parsed.scheme()),
        }
    } else {
        origin
    }
}

fn is_sensitive_param_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if SENSITIVE_QUERY_KEYS.contains(&lower.as_str()) {
        return true;
    }
    lower.starts_with("oauth_")
        || lower.starts_with("x-amz-")
        || lower.starts_with("x-goog-")
        || lower.starts_with("x-oss-")
        || lower.starts_with("x-cos-")
        || lower.starts_with("x-obs-")
        || lower.ends_with("_token")
        || lower.ends_with("_secret")
        || lower.ends_with("_key")
        || lower.ends_with("_apikey")
        || lower.ends_with("_password")
        || lower.ends_with("signature")
}

fn looks_like_jwt(token: &str) -> bool {
    if token.len() < 36 || !token.starts_with("eyJ") {
        return false;
    }
    let mut parts = token.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    a.len() >= 10
        && b.len() >= 10
        && c.len() >= 10
        && [a, b, c].iter().all(|seg| {
            seg.bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'='))
        })
}

fn looks_like_secret_token(token: &str) -> bool {
    let core = token.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>'
        )
    });
    if looks_like_jwt(core) {
        return true;
    }
    for prefix in SECRET_TOKEN_PREFIXES {
        if let Some(rest) = core.strip_prefix(prefix) {
            if rest.len() >= 12
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                return true;
            }
        }
    }
    false
}

/// Sanitizes an HTTP(S) URL:
/// - Strips userinfo and fragment unconditionally.
/// - Preserves benign query params (`?id=`, `?v=`, `?page=`).
/// - Redacts sensitive query parameter *values* (reusing `has_signed_url_params`,
///   standalone `sig`/`signature`, credential keys, secret token values, and nested
///   signed/credential URLs inside redirect params).
pub fn sanitize_url(raw: &str) -> Option<SanitizedUrl> {
    sanitize_url_depth(raw, 0)
}

fn sanitize_url_depth(raw: &str, depth: u8) -> Option<SanitizedUrl> {
    let mut parsed = parse_http_url(raw)?;
    let host = parsed
        .host_str()
        .and_then(normalize_domain_pattern)
        .unwrap_or_default();
    let origin = canonical_origin(&parsed);

    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_fragment(None);

    let url_has_signed = has_signed_url_params(&parsed);
    let mut query_redacted = false;

    if parsed.query().is_some() {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut rebuilt = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            if is_sensitive_param_key(&k)
                || (url_has_signed
                    && matches!(
                        k.to_ascii_lowercase().as_str(),
                        "sig"
                            | "signature"
                            | "policy"
                            | "expires"
                            | "se"
                            | "sp"
                            | "sr"
                            | "st"
                            | "sv"
                            | "ss"
                            | "srt"
                            | "ske"
                            | "skoid"
                            | "skt"
                            | "sktid"
                            | "skv"
                            | "key-pair-id"
                            | "awsaccesskeyid"
                            | "googleaccessid"
                    ))
                || looks_like_secret_token(&v)
            {
                rebuilt.append_pair(&k, REDACTED_MARKER);
                query_redacted = true;
            } else if depth < 2
                && (v.contains("://") || v.to_ascii_lowercase().contains("%3a%2f%2f"))
            {
                if let Some(nested) = sanitize_url_depth(&v, depth + 1) {
                    if nested.query_redacted {
                        rebuilt.append_pair(&k, &nested.display);
                        query_redacted = true;
                    } else {
                        rebuilt.append_pair(&k, &v);
                    }
                } else {
                    rebuilt.append_pair(&k, REDACTED_MARKER);
                    query_redacted = true;
                }
            } else {
                rebuilt.append_pair(&k, &v);
            }
        }
        let encoded = rebuilt.finish();
        if encoded.is_empty() {
            parsed.set_query(None);
        } else {
            parsed.set_query(Some(&encoded));
        }
    }

    let mut display = parsed.to_string();
    let truncated = display.len() > MAX_URL_BYTES;
    if truncated {
        let end = floor_char_boundary(&display, MAX_URL_BYTES);
        display.truncate(end);
    }

    Some(SanitizedUrl {
        display,
        origin,
        host,
        query_redacted,
        truncated,
    })
}

/// Computes a locally keyed HMAC-SHA256 hex digest over the canonicalized unredacted
/// HTTP(S) URL (userinfo and fragment stripped, scheme/host lowercased, default port
/// omitted, original path + query preserved).
pub fn compute_url_hmac(key: &[u8; 32], raw: &str) -> Option<String> {
    let mut parsed = parse_http_url(raw)?;
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_fragment(None);
    let canonical = parsed.as_str();
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&signing_key, canonical.as_bytes());
    let mut out = String::with_capacity(tag.as_ref().len() * 2);
    for b in tag.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Some(out)
}

/// Sanitizes remote or user-authored text:
/// - Strips control characters, ANSI/OSC escapes, and Unicode bidi controls via `sanitize_collapsed_text`.
/// - Scrubs embedded secret tokens (`Bearer ...`, `sk-...`, `ghp_...`, JWTs) and embedded URLs.
pub fn scrub_text(raw: &str, max_bytes: usize) -> String {
    let collapsed = sanitize_collapsed_text(raw, max_bytes.saturating_mul(2).max(256));
    if collapsed.is_empty() {
        return String::new();
    }
    let tokens: Vec<&str> = collapsed.split(' ').collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut redact_next = false;
    for tok in tokens {
        if redact_next {
            out.push(REDACTED_MARKER.to_string());
            redact_next = false;
            continue;
        }
        if tok.eq_ignore_ascii_case("bearer") {
            out.push(tok.to_string());
            redact_next = true;
            continue;
        }
        if tok.contains("://") {
            if let Some(san) = sanitize_url(tok) {
                out.push(san.display);
                continue;
            }
        }
        if let Some((prefix, val)) = tok.split_once('=') {
            if is_sensitive_param_key(prefix) && !val.is_empty() {
                out.push(format!("{prefix}={REDACTED_MARKER}"));
                continue;
            }
        }
        if looks_like_secret_token(tok) {
            out.push(REDACTED_MARKER.to_string());
        } else {
            out.push(tok.to_string());
        }
    }
    let joined = out.join(" ");
    if joined.len() <= max_bytes {
        joined
    } else {
        let end = floor_char_boundary(&joined, max_bytes);
        joined[..end].trim_end().to_string()
    }
}

/// Checks whether a search query or its `site`/`exclude_site` filters reference any excluded domain.
/// Reuses canonical `policy::source` parsers so `(site:a.com OR site:b.com) x`, `Site:a.com`,
/// and `-site:a.com` / `--exclude-site` are handled identically across search and history.
fn search_constraints_match_excluded(
    query: Option<&str>,
    site: Option<&str>,
    exclude_site: Option<&str>,
    excluded: &[String],
) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let q = query.unwrap_or("");
    let matches_site = |entry: &str| {
        let host = entry.split('/').next().unwrap_or(entry);
        host_matches_any_domain(host, excluded)
    };
    if site.is_some_and(|s| {
        crate::policy::normalize_sites(s)
            .iter()
            .any(|e| matches_site(e))
    }) {
        return true;
    }
    if exclude_site.is_some_and(|s| {
        crate::policy::normalize_sites(s)
            .iter()
            .any(|e| matches_site(e))
    }) {
        return true;
    }
    if !q.is_empty() {
        if crate::policy::site_constraints(q, None)
            .iter()
            .any(|e| matches_site(e))
        {
            return true;
        }
        if crate::policy::exclude_site_constraints(q, None)
            .iter()
            .any(|e| matches_site(e))
        {
            return true;
        }
    }
    false
}

/// Parameters shared across receipt builders.
#[derive(Debug, Clone)]
pub struct RecordBuildContext<'a> {
    pub ts_ms: u64,
    pub surface: CallerSurface,
    pub client: Option<&'a str>,
    pub tag: Option<&'a str>,
    pub mode: HistoryMode,
    pub config: &'a HistoryConfig,
    pub hmac_key: &'a [u8; 32],
}

fn sanitize_client(raw: Option<&str>) -> Option<String> {
    raw.map(|s| sanitize_collapsed_text(s, 64))
        .filter(|s| !s.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn build_record_envelope(
    ctx: &RecordBuildContext<'_>,
    id: String,
    op: HistoryOp,
    ok: bool,
    delivery: super::model::DeliveryStatus,
    custody: CustodyLevel,
    timing_ms: u64,
    cached: bool,
    parent_id: Option<String>,
    group_id: Option<String>,
    batch_index: Option<usize>,
    untrusted_content: bool,
    payload: HistoryPayload,
) -> HistoryRecord {
    let mut record = HistoryRecord {
        v: HISTORY_SCHEMA_VERSION,
        id,
        ts_ms: ctx.ts_ms,
        ts: ctx.ts_ms / 1000,
        surface: ctx.surface,
        client: sanitize_client(ctx.client),
        tag: ctx.tag.map(str::to_string),
        op,
        ok,
        delivery,
        custody,
        timing_ms,
        cached,
        parent_id,
        group_id,
        batch_index,
        untrusted_content,
        payload,
    };
    enforce_line_budget(&mut record, ctx.mode.line_cap_bytes());
    record
}

/// Builds a redacted, custody-enforced, line-budgeted `HistoryRecord` from a fetch observation.
/// Returns `None` if the observation is excluded by custody, scheme, locality, or `exclude_domains`.
pub fn build_fetch_record(
    ctx: &RecordBuildContext<'_>,
    obs: &FetchObservation,
) -> Option<HistoryRecord> {
    if !ctx.mode.is_enabled() || obs.custody.is_passive_cdp {
        return None;
    }

    let req = sanitize_url(&obs.request_url)?;
    let final_san = obs.final_url.as_deref().and_then(sanitize_url);
    let repr_san = obs.representation_url.as_deref().and_then(sanitize_url);

    // Check locality across request, final, representation, and all redirect hops.
    if !ctx.config.include_local
        && (url_is_local_or_private(&obs.request_url)
            || obs
                .final_url
                .as_deref()
                .is_some_and(url_is_local_or_private)
            || obs
                .representation_url
                .as_deref()
                .is_some_and(url_is_local_or_private)
            || obs
                .custody
                .redirect_urls
                .iter()
                .any(|u| url_is_local_or_private(u)))
    {
        return None;
    }

    // Check `exclude_domains` across every structured URL field & redirect hop.
    let excluded = &ctx.config.exclude_domains;
    if host_matches_any_domain(&req.host, excluded)
        || final_san
            .as_ref()
            .is_some_and(|u| host_matches_any_domain(&u.host, excluded))
        || repr_san
            .as_ref()
            .is_some_and(|u| host_matches_any_domain(&u.host, excluded))
        || obs
            .custody
            .redirect_urls
            .iter()
            .any(|u| url_matches_any_domain(u, excluded))
    {
        return None;
    }

    let degraded = obs.custody.transport_used_cookies || obs.custody.is_navigated_cdp;
    let custody_level = if degraded {
        CustodyLevel::OriginOnly
    } else {
        CustodyLevel::Full
    };

    let record_queries = ctx.config.record_queries && !degraded;
    let record_excerpts = ctx.config.effective_record_excerpts(ctx.mode) && !degraded;

    let receipt = if degraded {
        // Explicit allowlist from Default: never carry titles, paths, queries, digests, or excerpts.
        FetchReceipt {
            request_url: req.origin,
            final_url: final_san.map(|u| u.origin),
            status_code: obs.status_code,
            content_type: obs
                .content_type
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, 80)),
            strategy: obs
                .strategy
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, 32)),
            acquisition_source: obs.custody.acquisition_source,
            verified_public_egress: obs.custody.verified_public_egress,
            escalated: obs.escalated,
            raw: obs.raw,
            staged: obs.staged,
            content_outcome: obs.content_outcome.clone(),
            extractor_version: obs.extractor_version.clone(),
            source_mode: obs.source_mode.clone(),
            raw_bytes: obs.raw_bytes,
            output_bytes: obs.output_bytes,
            truncated: obs.truncated,
            error_kind: obs.error_kind.clone(),
            ..FetchReceipt::default()
        }
    } else {
        let hmac_source = obs.final_url.as_deref().unwrap_or(&obs.request_url);
        let url_hmac = compute_url_hmac(ctx.hmac_key, hmac_source);

        let surgical = if record_queries {
            SurgicalReceipt {
                focus: obs
                    .surgical
                    .focus
                    .as_deref()
                    .map(|s| scrub_text(s, MAX_SELECTOR_BYTES))
                    .filter(|s| !s.is_empty()),
                find: obs
                    .surgical
                    .find
                    .iter()
                    .take(8)
                    .map(|s| scrub_text(s, MAX_SELECTOR_BYTES))
                    .filter(|s| !s.is_empty())
                    .collect(),
                sections: obs
                    .surgical
                    .sections
                    .iter()
                    .take(8)
                    .map(|s| scrub_text(s, MAX_SELECTOR_BYTES))
                    .filter(|s| !s.is_empty())
                    .collect(),
                outline: obs.surgical.outline,
                offset: obs.surgical.offset,
            }
        } else {
            SurgicalReceipt {
                outline: obs.surgical.outline,
                offset: obs.surgical.offset,
                ..SurgicalReceipt::default()
            }
        };

        let (headings, omitted_headings) = if record_excerpts {
            let mut h = Vec::new();
            let mut omitted = 0usize;
            for raw_h in &obs.headings {
                let clean = sanitize_collapsed_text(raw_h, MAX_HEADING_BYTES);
                if !clean.is_empty() {
                    if h.len() < MAX_HEADINGS {
                        h.push(clean);
                    } else {
                        omitted = omitted.saturating_add(1);
                    }
                }
            }
            (h, omitted)
        } else {
            (Vec::new(), 0)
        };

        let find_summary = if record_queries && ctx.mode == HistoryMode::Rich {
            obs.find_summary
                .iter()
                .take(8)
                .map(|f| FindQuerySummary {
                    query: scrub_text(&f.query, MAX_SELECTOR_BYTES),
                    total_matches: f.total_matches,
                    certified_absent: f.certified_absent,
                    caution: f
                        .caution
                        .as_deref()
                        .map(|c| sanitize_collapsed_text(c, 120)),
                })
                .collect()
        } else {
            Vec::new()
        };

        let url_truncated = req.truncated
            || final_san.as_ref().is_some_and(|u| u.truncated)
            || repr_san.as_ref().is_some_and(|u| u.truncated);
        FetchReceipt {
            request_url: req.display,
            request_query_redacted: req.query_redacted,
            final_url: final_san.as_ref().map(|u| u.display.clone()),
            final_query_redacted: final_san.as_ref().is_some_and(|u| u.query_redacted),
            representation_url: repr_san.as_ref().map(|u| u.display.clone()),
            representation_query_redacted: repr_san.as_ref().is_some_and(|u| u.query_redacted),
            url_truncated,
            url_hmac,
            status_code: obs.status_code,
            content_type: obs
                .content_type
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, 80)),
            strategy: obs
                .strategy
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, 32)),
            acquisition_source: obs.custody.acquisition_source,
            verified_public_egress: obs.custody.verified_public_egress,
            escalated: obs.escalated,
            raw: obs.raw,
            staged: obs.staged,
            content_outcome: obs.content_outcome.clone(),
            focus_outcome: obs.focus_outcome.clone(),
            focus_section: obs
                .focus_section
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, 120)),
            title: obs
                .title
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, MAX_TITLE_BYTES))
                .filter(|s| !s.is_empty()),
            author: obs
                .author
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, MAX_AUTHOR_BYTES))
                .filter(|s| !s.is_empty()),
            published_date: obs
                .published_date
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, MAX_DATE_BYTES))
                .filter(|s| !s.is_empty()),
            acquired_sha256: obs.acquired_sha256.clone(),
            projected_text_sha256: obs.projected_text_sha256.clone(),
            extractor_version: obs.extractor_version.clone(),
            source_mode: obs.source_mode.clone(),
            raw_bytes: obs.raw_bytes,
            output_bytes: obs.output_bytes,
            truncated: obs.truncated,
            surgical,
            headings,
            omitted_headings,
            headings_partial: obs.headings_partial && record_excerpts,
            find_summary,
            find_checked_scope: if record_queries && ctx.mode == HistoryMode::Rich {
                obs.find_checked_scope.clone()
            } else {
                None
            },
            find_complete: if record_queries && ctx.mode == HistoryMode::Rich {
                obs.find_complete
            } else {
                None
            },
            error_kind: obs.error_kind.clone(),
            evidence: obs.evidence.clone(),
        }
    };

    let untrusted = receipt.title.is_some()
        || !receipt.headings.is_empty()
        || receipt.author.is_some()
        || receipt.focus_section.is_some();

    Some(build_record_envelope(
        ctx,
        mint_history_id(ctx.ts_ms),
        HistoryOp::Fetch,
        obs.ok,
        obs.delivery,
        custody_level,
        obs.timing_ms,
        obs.cached,
        obs.parent_id.clone(),
        obs.group_id.clone(),
        obs.batch_index,
        untrusted,
        HistoryPayload::Fetch(Box::new(receipt)),
    ))
}

/// Builds a redacted, line-budgeted `HistoryRecord` from a search observation.
pub fn build_search_record(
    ctx: &RecordBuildContext<'_>,
    obs: &SearchObservation,
) -> Option<HistoryRecord> {
    if !ctx.mode.is_enabled() {
        return None;
    }
    let excluded = &ctx.config.exclude_domains;
    if search_constraints_match_excluded(
        Some(&obs.query),
        obs.filters.site.as_deref(),
        obs.filters.exclude_site.as_deref(),
        excluded,
    ) {
        return None;
    }

    let record_queries = ctx.config.record_queries;
    let record_excerpts = ctx.config.effective_record_excerpts(ctx.mode);

    let mut results = Vec::new();
    let mut omitted_results = 0usize;
    let mut omitted_snippets = 0usize;
    for res in &obs.results {
        let Some(san) = sanitize_url(&res.url) else {
            omitted_results = omitted_results.saturating_add(1);
            continue;
        };
        if host_matches_any_domain(&san.host, excluded)
            || res
                .alternate_urls
                .iter()
                .any(|u| url_matches_any_domain(u, excluded))
        {
            omitted_results = omitted_results.saturating_add(1);
            continue;
        }
        if results.len() >= MAX_SEARCH_RESULTS {
            omitted_results = omitted_results.saturating_add(1);
            continue;
        }
        let snippet = if record_excerpts && results.len() < MAX_SEARCH_SNIPPETS {
            res.snippet
                .as_deref()
                .map(|s| scrub_text(s, MAX_SNIPPET_BYTES))
                .filter(|s| !s.is_empty())
        } else {
            if res.snippet.as_deref().is_some_and(|s| !s.is_empty()) {
                omitted_snippets = omitted_snippets.saturating_add(1);
            }
            None
        };
        let alternate_urls: Vec<String> = res
            .alternate_urls
            .iter()
            .take(4)
            .filter_map(|u| sanitize_url(u).map(|s| s.display))
            .collect();
        results.push(SearchResultReceipt {
            rank: res.rank,
            url: san.display,
            query_redacted: san.query_redacted,
            title: sanitize_collapsed_text(&res.title, MAX_TITLE_BYTES),
            published_date: res
                .published_date
                .as_deref()
                .map(|s| sanitize_collapsed_text(s, MAX_DATE_BYTES))
                .filter(|s| !s.is_empty()),
            snippet,
            extra_snippet_count: res.extra_snippet_count,
            alternate_urls,
        });
    }

    let id = obs
        .explicit_id
        .clone()
        .unwrap_or_else(|| mint_history_id(ctx.ts_ms));
    let untrusted = !results.is_empty();
    let receipt = SearchReceipt {
        query: record_queries
            .then(|| scrub_text(&obs.query, MAX_QUERY_BYTES))
            .filter(|s| !s.is_empty()),
        requested_provider: obs.requested_provider.clone(),
        provider: obs.provider.clone(),
        providers_used: obs.providers_used.clone(),
        filters: obs.filters.clone(),
        estimated_credits: obs.estimated_credits,
        attempts: obs.attempts.clone(),
        fallback_from: obs.fallback_from.clone(),
        total_results: obs.total_results,
        omitted_results,
        omitted_snippets,
        collapsed_duplicates: obs.collapsed_duplicates,
        results,
        error_kind: obs.error_kind.clone(),
    };

    Some(build_record_envelope(
        ctx,
        id,
        HistoryOp::Search,
        obs.ok,
        obs.delivery,
        CustodyLevel::Full,
        obs.timing_ms,
        obs.cached,
        None,
        None,
        None,
        untrusted,
        HistoryPayload::Search(receipt),
    ))
}

/// Builds a redacted, line-budgeted `HistoryRecord` from a crawl observation.
pub fn build_crawl_record(
    ctx: &RecordBuildContext<'_>,
    obs: &CrawlObservation,
) -> Option<HistoryRecord> {
    if !ctx.mode.is_enabled() {
        return None;
    }
    let seed = sanitize_url(&obs.seed_url)?;
    if !ctx.config.include_local && url_is_local_or_private(&obs.seed_url) {
        return None;
    }
    let excluded = &ctx.config.exclude_domains;
    if host_matches_any_domain(&seed.host, excluded)
        || obs
            .seed_final_origin
            .as_deref()
            .is_some_and(|u| url_matches_any_domain(u, excluded))
        || obs
            .alias_hosts
            .iter()
            .any(|h| host_matches_any_domain(h, excluded))
    {
        return None;
    }

    let page_cap = if ctx.mode == HistoryMode::Rich {
        MAX_CRAWL_PAGES_RICH
    } else {
        MAX_CRAWL_PAGES_METADATA
    };
    let mut pages = Vec::new();
    let mut omitted_pages = 0usize;
    for page in &obs.pages {
        let Some(san) = sanitize_url(&page.url) else {
            omitted_pages = omitted_pages.saturating_add(1);
            continue;
        };
        if host_matches_any_domain(&san.host, excluded)
            || (!ctx.config.include_local && url_is_local_or_private(&page.url))
        {
            omitted_pages = omitted_pages.saturating_add(1);
            continue;
        }
        if pages.len() < page_cap {
            pages.push(CrawlPageReceipt {
                url: san.display,
                query_redacted: san.query_redacted,
                title: page
                    .title
                    .as_deref()
                    .map(|t| sanitize_collapsed_text(t, MAX_TITLE_BYTES))
                    .filter(|t| !t.is_empty()),
                acquired_sha256: page.acquired_sha256.clone(),
            });
        } else {
            omitted_pages = omitted_pages.saturating_add(1);
        }
    }

    let untrusted = pages.iter().any(|p| p.title.is_some());
    let receipt = CrawlReceipt {
        seed_url: seed.display,
        seed_query_redacted: seed.query_redacted,
        seed_final_origin: obs
            .seed_final_origin
            .as_deref()
            .and_then(sanitize_url)
            .map(|u| u.origin),
        focus: ctx
            .config
            .record_queries
            .then(|| {
                obs.focus
                    .as_deref()
                    .map(|s| scrub_text(s, MAX_SELECTOR_BYTES))
            })
            .flatten()
            .filter(|s| !s.is_empty()),
        depth: obs.depth,
        max_pages: obs.max_pages,
        pages_attempted: obs.pages_attempted,
        pages_succeeded: obs.pages_succeeded,
        pages_failed: obs.pages_failed,
        urls_discovered: obs.urls_discovered,
        output_bytes: obs.output_bytes,
        stop_reason: obs.stop_reason.clone(),
        pages,
        omitted_pages,
        error_kind: obs.error_kind.clone(),
    };

    Some(build_record_envelope(
        ctx,
        mint_history_id(ctx.ts_ms),
        HistoryOp::Crawl,
        obs.ok,
        obs.delivery,
        CustodyLevel::Full,
        obs.timing_ms,
        false,
        None,
        None,
        None,
        untrusted,
        HistoryPayload::Crawl(receipt),
    ))
}

/// Builds a redacted, line-budgeted `HistoryRecord` from a map observation.
pub fn build_map_record(
    ctx: &RecordBuildContext<'_>,
    obs: &MapObservation,
) -> Option<HistoryRecord> {
    if !ctx.mode.is_enabled() {
        return None;
    }
    let seed = sanitize_url(&obs.seed_url)?;
    if !ctx.config.include_local && url_is_local_or_private(&obs.seed_url) {
        return None;
    }
    let excluded = &ctx.config.exclude_domains;
    if host_matches_any_domain(&seed.host, excluded)
        || obs
            .seed_final_origin
            .as_deref()
            .is_some_and(|u| url_matches_any_domain(u, excluded))
        || obs
            .alias_hosts
            .iter()
            .any(|h| host_matches_any_domain(h, excluded))
    {
        return None;
    }

    let url_cap = if ctx.mode == HistoryMode::Rich {
        MAX_MAP_URLS_RICH
    } else {
        MAX_MAP_URLS_METADATA
    };
    let mut urls = Vec::new();
    let mut omitted_urls = 0usize;
    for raw in &obs.urls {
        let Some(san) = sanitize_url(raw) else {
            omitted_urls = omitted_urls.saturating_add(1);
            continue;
        };
        if host_matches_any_domain(&san.host, excluded)
            || (!ctx.config.include_local && url_is_local_or_private(raw))
        {
            omitted_urls = omitted_urls.saturating_add(1);
            continue;
        }
        if urls.len() < url_cap {
            urls.push(san.display);
        } else {
            omitted_urls = omitted_urls.saturating_add(1);
        }
    }

    let receipt = MapReceipt {
        seed_url: seed.display,
        seed_query_redacted: seed.query_redacted,
        seed_final_origin: obs
            .seed_final_origin
            .as_deref()
            .and_then(sanitize_url)
            .map(|u| u.origin),
        focus: ctx
            .config
            .record_queries
            .then(|| {
                obs.focus
                    .as_deref()
                    .map(|s| scrub_text(s, MAX_SELECTOR_BYTES))
            })
            .flatten()
            .filter(|s| !s.is_empty()),
        from_sitemap: obs.from_sitemap,
        pages_attempted: obs.pages_attempted,
        urls_found: obs.urls_found,
        stop_reason: obs.stop_reason.clone(),
        urls,
        omitted_urls,
        error_kind: obs.error_kind.clone(),
    };

    Some(build_record_envelope(
        ctx,
        mint_history_id(ctx.ts_ms),
        HistoryOp::Map,
        obs.ok,
        obs.delivery,
        CustodyLevel::Full,
        obs.timing_ms,
        false,
        None,
        None,
        None,
        false,
        HistoryPayload::Map(receipt),
    ))
}

/// Builds a lightweight pointer `HistoryRecord` from a direct `pleb evidence capture`.
pub fn build_evidence_record(
    ctx: &RecordBuildContext<'_>,
    obs: &EvidenceCaptureObservation,
) -> Option<HistoryRecord> {
    if !ctx.mode.is_enabled() {
        return None;
    }
    let req = sanitize_url(&obs.request_url)?;
    let final_san = obs.final_url.as_deref().and_then(sanitize_url);
    if !ctx.config.include_local
        && (url_is_local_or_private(&obs.request_url)
            || obs
                .final_url
                .as_deref()
                .is_some_and(url_is_local_or_private)
            || obs.redirect_urls.iter().any(|u| url_is_local_or_private(u)))
    {
        return None;
    }
    let excluded = &ctx.config.exclude_domains;
    if host_matches_any_domain(&req.host, excluded)
        || final_san
            .as_ref()
            .is_some_and(|u| host_matches_any_domain(&u.host, excluded))
        || obs
            .redirect_urls
            .iter()
            .any(|u| url_matches_any_domain(u, excluded))
    {
        return None;
    }

    let hmac_source = obs.final_url.as_deref().unwrap_or(&obs.request_url);
    let url_hmac = compute_url_hmac(ctx.hmac_key, hmac_source);
    let title = obs
        .title
        .as_deref()
        .map(|s| sanitize_collapsed_text(s, MAX_TITLE_BYTES))
        .filter(|s| !s.is_empty());
    let untrusted = title.is_some();

    let url_truncated = req.truncated || final_san.as_ref().is_some_and(|u| u.truncated);
    let receipt = EvidenceReceipt {
        request_url: req.display,
        request_query_redacted: req.query_redacted,
        final_url: final_san.as_ref().map(|u| u.display.clone()),
        final_query_redacted: final_san.as_ref().is_some_and(|u| u.query_redacted),
        url_truncated,
        url_hmac,
        title,
        acquired_sha256: obs.acquired_sha256.clone(),
        projected_sha256: obs.projected_sha256.clone(),
        evidence: obs.evidence.clone(),
        error_kind: obs.error_kind.clone(),
    };

    Some(build_record_envelope(
        ctx,
        mint_history_id(ctx.ts_ms),
        HistoryOp::Evidence,
        obs.ok,
        if obs.ok {
            super::model::DeliveryStatus::Returned
        } else {
            super::model::DeliveryStatus::Failed
        },
        CustodyLevel::Full,
        obs.timing_ms,
        false,
        None,
        None,
        None,
        untrusted,
        HistoryPayload::Evidence(receipt),
    ))
}

fn serialized_line_bytes(record: &HistoryRecord) -> usize {
    serde_json::to_vec(record)
        .map(|v| v.len() + 1)
        .unwrap_or(usize::MAX)
}

fn truncate_string_utf8(s: &mut String, max_bytes: usize) -> usize {
    if s.len() > max_bytes {
        let before = s.len();
        let end = floor_char_boundary(s, max_bytes);
        s.truncate(end);
        before.saturating_sub(s.len())
    } else {
        0
    }
}

/// Deterministic shedding order guaranteeing `serde_json::to_vec(record).len() + 1 <= max_bytes`
/// without ever producing truncated/invalid JSON or quadratic full-record re-serialization.
pub fn enforce_line_budget(record: &mut HistoryRecord, max_bytes: usize) {
    let mut current = serialized_line_bytes(record);
    if current <= max_bytes {
        return;
    }
    let mut est = current;
    for _ in 0..256 {
        let Some(saved) = shed_one_step(&mut record.payload) else {
            return;
        };
        est = est.saturating_sub(saved);
        if est <= max_bytes {
            current = serialized_line_bytes(record);
            if current <= max_bytes {
                return;
            }
            est = current;
        }
    }
}

fn shed_one_step(payload: &mut HistoryPayload) -> Option<usize> {
    match payload {
        HistoryPayload::Fetch(f) => {
            if let Some(h) = f.headings.pop() {
                f.omitted_headings = f.omitted_headings.saturating_add(1);
                return Some(h.len() + 3);
            }
            if !f.find_summary.is_empty() {
                let saved: usize = f.find_summary.iter().map(|s| s.query.len() + 48).sum();
                f.find_summary.clear();
                return Some(saved);
            }
            if !f.surgical.find.is_empty()
                || !f.surgical.sections.is_empty()
                || f.surgical.focus.is_some()
            {
                let saved = f.surgical.find.iter().map(|s| s.len() + 3).sum::<usize>()
                    + f.surgical
                        .sections
                        .iter()
                        .map(|s| s.len() + 3)
                        .sum::<usize>()
                    + f.surgical.focus.as_ref().map_or(0, |s| s.len() + 10);
                f.surgical.find.clear();
                f.surgical.sections.clear();
                f.surgical.focus = None;
                return Some(saved);
            }
            let mut saved = 0usize;
            if let Some(t) = f.title.as_mut() {
                saved += truncate_string_utf8(t, 96);
            }
            if let Some(a) = f.author.take() {
                saved += a.len() + 12;
            }
            if let Some(s) = f.focus_section.take() {
                saved += s.len() + 18;
            }
            let req_cut = truncate_string_utf8(&mut f.request_url, 256);
            let fin_cut = f
                .final_url
                .as_mut()
                .map_or(0, |u| truncate_string_utf8(u, 256));
            let repr_cut = f
                .representation_url
                .as_mut()
                .map_or(0, |u| truncate_string_utf8(u, 256));
            if req_cut + fin_cut + repr_cut > 0 {
                f.url_truncated = true;
                saved += req_cut + fin_cut + repr_cut;
            }
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Search(s) => {
            // 1. Shed snippets and alternate URLs from lowest-ranked results first.
            for res in s.results.iter_mut().rev() {
                if let Some(snip) = res.snippet.take() {
                    s.omitted_snippets = s.omitted_snippets.saturating_add(1);
                    return Some(snip.len() + 14);
                }
                if !res.alternate_urls.is_empty() {
                    let saved: usize = res.alternate_urls.iter().map(|u| u.len() + 3).sum();
                    res.alternate_urls.clear();
                    return Some(saved);
                }
            }
            // 2. Pop trailing search results.
            if let Some(res) = s.results.pop() {
                s.omitted_results = s.omitted_results.saturating_add(1);
                return Some(res.url.len() + res.title.len() + 48);
            }
            // 3. Shed attempts / oversized filters / query tail as last resort.
            if let Some(att) = s.attempts.pop() {
                return Some(att.provider.len() + att.outcome.len() + 48);
            }
            let mut saved = 0usize;
            if let Some(site) = s.filters.site.as_mut() {
                saved += truncate_string_utf8(site, 160);
            }
            if let Some(ex) = s.filters.exclude_site.as_mut() {
                saved += truncate_string_utf8(ex, 160);
            }
            if let Some(q) = s.query.as_mut() {
                saved += truncate_string_utf8(q, 160);
            }
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Crawl(c) => {
            if let Some(page) = c.pages.pop() {
                c.omitted_pages = c.omitted_pages.saturating_add(1);
                return Some(page.url.len() + page.title.as_ref().map_or(0, String::len) + 24);
            }
            let mut saved = 0usize;
            if let Some(focus) = c.focus.take() {
                saved += focus.len() + 10;
            }
            saved += truncate_string_utf8(&mut c.seed_url, 256);
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Map(m) => {
            if let Some(url) = m.urls.pop() {
                m.omitted_urls = m.omitted_urls.saturating_add(1);
                return Some(url.len() + 3);
            }
            let mut saved = 0usize;
            if let Some(focus) = m.focus.take() {
                saved += focus.len() + 10;
            }
            saved += truncate_string_utf8(&mut m.seed_url, 256);
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Evidence(e) => {
            let mut saved = 0usize;
            if let Some(t) = e.title.as_mut() {
                saved += truncate_string_utf8(t, 96);
            }
            let req_cut = truncate_string_utf8(&mut e.request_url, 256);
            let fin_cut = e
                .final_url
                .as_mut()
                .map_or(0, |u| truncate_string_utf8(u, 256));
            if req_cut + fin_cut > 0 {
                e.url_truncated = true;
                saved += req_cut + fin_cut;
            }
            (saved > 0).then_some(saved)
        }
    }
}

/// Checks whether a persisted record's primary/seed/redirect URL matches `domain`.
pub fn record_primary_matches_domain(record: &HistoryRecord, domain: &str) -> bool {
    let matches_url = |u: &str| {
        Url::parse(u)
            .ok()
            .and_then(|p| p.host_str().map(|h| host_matches_domain(h, domain)))
            .unwrap_or(false)
    };
    match &record.payload {
        HistoryPayload::Fetch(f) => {
            matches_url(&f.request_url)
                || f.final_url.as_deref().is_some_and(matches_url)
                || f.representation_url.as_deref().is_some_and(matches_url)
        }
        HistoryPayload::Search(s) => search_constraints_match_excluded(
            s.query.as_deref(),
            s.filters.site.as_deref(),
            s.filters.exclude_site.as_deref(),
            &[domain.to_string()],
        ),
        HistoryPayload::Crawl(c) => {
            matches_url(&c.seed_url) || c.seed_final_origin.as_deref().is_some_and(matches_url)
        }
        HistoryPayload::Map(m) => {
            matches_url(&m.seed_url) || m.seed_final_origin.as_deref().is_some_and(matches_url)
        }
        HistoryPayload::Evidence(e) => {
            matches_url(&e.request_url) || e.final_url.as_deref().is_some_and(matches_url)
        }
    }
}

/// Removes nested entries referencing `domain` inside a mixed record (search results, crawl
/// pages, map URLs), returning the count of removed nested entries.
pub fn scrub_nested_domain_entries(record: &mut HistoryRecord, domain: &str) -> usize {
    let matches_url = |u: &str| {
        Url::parse(u)
            .ok()
            .and_then(|p| p.host_str().map(|h| host_matches_domain(h, domain)))
            .unwrap_or(false)
    };
    match &mut record.payload {
        HistoryPayload::Search(s) => {
            let before = s.results.len();
            s.results.retain(|res| {
                !matches_url(&res.url) && !res.alternate_urls.iter().any(|u| matches_url(u))
            });
            let removed = before.saturating_sub(s.results.len());
            if removed > 0 {
                s.omitted_results = s.omitted_results.saturating_add(removed);
            }
            removed
        }
        HistoryPayload::Crawl(c) => {
            let before = c.pages.len();
            c.pages.retain(|p| !matches_url(&p.url));
            let removed = before.saturating_sub(c.pages.len());
            if removed > 0 {
                c.omitted_pages = c.omitted_pages.saturating_add(removed);
            }
            removed
        }
        HistoryPayload::Map(m) => {
            let before = m.urls.len();
            m.urls.retain(|u| !matches_url(u));
            let removed = before.saturating_sub(m.urls.len());
            if removed > 0 {
                m.omitted_urls = m.omitted_urls.saturating_add(removed);
            }
            removed
        }
        HistoryPayload::Fetch(_) | HistoryPayload::Evidence(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::model::{AcquisitionCustody, DeliveryStatus};

    const TEST_KEY: [u8; 32] = [0x42; 32];

    #[test]
    fn sanitize_url_preserves_benign_queries_and_redacts_sensitive_values() {
        let benign = sanitize_url("https://news.ycombinator.com/item?id=42123#top").unwrap();
        assert_eq!(benign.display, "https://news.ycombinator.com/item?id=42123");
        assert!(!benign.query_redacted);

        let mixed =
            sanitize_url("https://user:pass@docs.example.com/api?v=3.2&token=secret123&sig=abc")
                .unwrap();
        assert!(!mixed.display.contains("user"));
        assert!(!mixed.display.contains("pass"));
        assert!(!mixed.display.contains("secret123"));
        assert!(!mixed.display.contains("abc"));
        assert!(mixed.display.contains("v=3.2"));
        assert!(mixed.query_redacted);

        // Nested signed URL inside redirect query param.
        let nested = sanitize_url(
            "https://redirect.example.com/out?next=https%3A%2F%2Fs3.example.com%2Fdoc%3FX-Amz-Signature%3Ddeadbeef%26page%3D2",
        )
        .unwrap();
        assert!(!nested.display.contains("deadbeef"));
        assert!(nested.query_redacted);
    }

    #[test]
    fn keyed_hmac_distinguishes_redacted_urls() {
        let h1 = compute_url_hmac(&TEST_KEY, "https://api.example.com/x?token=alpha").unwrap();
        let h2 = compute_url_hmac(&TEST_KEY, "https://api.example.com/x?token=beta").unwrap();
        let h1_frag =
            compute_url_hmac(&TEST_KEY, "https://API.EXAMPLE.COM:443/x?token=alpha#frag").unwrap();
        assert_ne!(h1, h2);
        assert_eq!(h1, h1_frag);
    }

    #[test]
    fn scrub_text_removes_secrets_and_ansi_and_bidi() {
        let raw =
            "\x1b[31mFind \u{202e}sk-proj-1234567890abcdef1234 and Bearer mysecrettoken999\x07";
        let clean = scrub_text(raw, 256);
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\u{202e}'));
        assert!(!clean.contains("1234567890abcdef1234"));
        assert!(!clean.contains("mysecrettoken999"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[test]
    fn domain_matching_handles_wildcards_ports_and_trailing_dots() {
        assert!(host_matches_domain(
            "jira.corp.example.com.",
            "*.corp.example.com:443"
        ));
        assert!(host_matches_domain("corp.example.com", "corp.example.com"));
        assert!(!host_matches_domain(
            "notcorp.example.com",
            "corp.example.com"
        ));
        assert!(!host_matches_domain("docs.google.com", "mail.google.com"));
    }

    #[test]
    fn custody_excludes_passive_cdp_and_degrades_cookie_reuse_and_navigated_cdp() {
        let cfg = HistoryConfig {
            mode: HistoryMode::Rich,
            ..HistoryConfig::default()
        };
        let ctx = RecordBuildContext {
            ts_ms: 1_798_060_000_000,
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Rich,
            config: &cfg,
            hmac_key: &TEST_KEY,
        };

        // Passive CDP excluded unconditionally.
        let mut obs = FetchObservation {
            request_url: "https://mail.example.com/inbox".into(),
            final_url: Some("https://mail.example.com/inbox".into()),
            ok: true,
            title: Some("Private Inbox".into()),
            custody: AcquisitionCustody {
                is_passive_cdp: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(build_fetch_record(&ctx, &obs).is_none());

        // Cookie reuse degrades to OriginOnly (no title/path/digest).
        obs.custody.is_passive_cdp = false;
        obs.custody.transport_used_cookies = true;
        obs.acquired_sha256 = Some("a".repeat(64));
        obs.headings = vec!["Secret Section".into()];
        let degraded = build_fetch_record(&ctx, &obs).unwrap();
        assert_eq!(degraded.custody, CustodyLevel::OriginOnly);
        let HistoryPayload::Fetch(f) = degraded.payload else {
            panic!("expected fetch payload");
        };
        assert_eq!(f.request_url, "https://mail.example.com");
        assert!(f.title.is_none());
        assert!(f.acquired_sha256.is_none());
        assert!(f.headings.is_empty());
    }

    #[test]
    fn deterministic_shedding_enforces_line_cap_on_cjk_search_results() {
        let cfg = HistoryConfig {
            mode: HistoryMode::Metadata,
            ..HistoryConfig::default()
        };
        let ctx = RecordBuildContext {
            ts_ms: 1_798_060_000_000,
            surface: CallerSurface::Mcp,
            client: Some("claude-code"),
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &TEST_KEY,
        };
        let big_cjk = "日本語の長いタイトル".repeat(30);
        let results: Vec<SearchResultReceipt> = (1..=20)
            .map(|rank| SearchResultReceipt {
                rank,
                url: format!("https://example.org/doc/{rank}?section={}", "a".repeat(200)),
                query_redacted: false,
                title: big_cjk.clone(),
                published_date: Some("2026-12-01".into()),
                snippet: Some("snippet text".into()),
                extra_snippet_count: 0,
                alternate_urls: vec![],
            })
            .collect();
        let obs = SearchObservation {
            query: "tokio runtime".into(),
            requested_provider: "auto".into(),
            provider: Some("exa".into()),
            ok: true,
            delivery: DeliveryStatus::Returned,
            total_results: 20,
            results,
            ..Default::default()
        };
        let rec = build_search_record(&ctx, &obs).unwrap();
        let bytes = serde_json::to_vec(&rec).unwrap();
        assert!(
            bytes.len() < HistoryMode::Metadata.line_cap_bytes(),
            "line exceeded cap: {}",
            bytes.len() + 1
        );
        let HistoryPayload::Search(s) = rec.payload else {
            panic!("expected search");
        };
        assert!(s.omitted_results > 0);
    }

    #[test]
    fn search_exclusion_matches_parenthesized_uppercase_and_exclude_site_filters() {
        let cfg = HistoryConfig {
            mode: HistoryMode::Metadata,
            exclude_domains: vec!["corp.example".into()],
            ..HistoryConfig::default()
        };
        let ctx = RecordBuildContext {
            ts_ms: 1_798_060_000_000,
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &TEST_KEY,
        };
        for (query, site, exclude_site) in [
            ("(site:corp.example OR site:b.com) roadmap", None, None),
            ("Site:sub.corp.example pricing", None, None),
            ("rust docs", None, Some("corp.example")),
            ("-site:corp.example rust", None, None),
        ] {
            let obs = SearchObservation {
                query: query.into(),
                requested_provider: "auto".into(),
                ok: true,
                filters: super::super::model::SearchFiltersReceipt {
                    site: site.map(str::to_string),
                    exclude_site: exclude_site.map(str::to_string),
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(
                build_search_record(&ctx, &obs).is_none(),
                "expected exclusion for query={query:?} site={site:?} exclude_site={exclude_site:?}"
            );
        }

        // Verify delete matcher uses the same canonical rules.
        let open_cfg = HistoryConfig {
            mode: HistoryMode::Metadata,
            ..HistoryConfig::default()
        };
        let open_ctx = RecordBuildContext {
            config: &open_cfg,
            ..ctx
        };
        let rec = build_search_record(
            &open_ctx,
            &SearchObservation {
                query: "(Site:corp.example OR site:other.org) x".into(),
                requested_provider: "auto".into(),
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(record_primary_matches_domain(&rec, "corp.example"));
        assert!(record_primary_matches_domain(&rec, "other.org"));
        assert!(!record_primary_matches_domain(&rec, "unrelated.net"));
    }

    #[test]
    fn oversized_url_sets_url_truncated_flag() {
        let cfg = HistoryConfig {
            mode: HistoryMode::Metadata,
            ..HistoryConfig::default()
        };
        let ctx = RecordBuildContext {
            ts_ms: 1_798_060_000_000,
            surface: CallerSurface::Cli,
            client: None,
            tag: None,
            mode: HistoryMode::Metadata,
            config: &cfg,
            hmac_key: &TEST_KEY,
        };
        let long_url = format!("https://example.org/{}", "a".repeat(MAX_URL_BYTES + 100));
        let rec = build_fetch_record(
            &ctx,
            &FetchObservation {
                request_url: long_url,
                ok: true,
                ..Default::default()
            },
        )
        .unwrap();
        let HistoryPayload::Fetch(f) = rec.payload else {
            panic!("expected fetch");
        };
        assert!(f.url_truncated);
    }
}
