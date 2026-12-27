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
    domains.iter().any(|rule| {
        norm_host == *rule
            || (norm_host.len() > rule.len() + 1
                && norm_host.ends_with(rule.as_str())
                && norm_host.as_bytes()[norm_host.len() - rule.len() - 1] == b'.')
    })
}

fn url_matches_domain(raw_url: &str, domain: &str) -> bool {
    Url::parse(raw_url)
        .ok()
        .and_then(|p| p.host_str().map(|h| host_matches_domain(h, domain)))
        .unwrap_or(false)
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

    if let Some(raw_query) = parsed.query() {
        // Decode for inspection only. A form serializer would change ?flag to
        // ?flag= and %20 to +, even when no field needed redaction.
        let mut rebuilt = String::with_capacity(raw_query.len());
        for (index, raw_pair) in raw_query.split('&').enumerate() {
            if index != 0 {
                rebuilt.push('&');
            }
            let Some((k, v)) = url::form_urlencoded::parse(raw_pair.as_bytes()).next() else {
                continue;
            };
            let replacement = if is_sensitive_param_key(&k)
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
                Some(REDACTED_MARKER.to_string())
            } else if depth < 2
                && (v.contains("://") || v.to_ascii_lowercase().contains("%3a%2f%2f"))
            {
                match sanitize_url_depth(&v, depth + 1) {
                    Some(nested)
                        if nested.query_redacted || nested.truncated || nested.display != v =>
                    {
                        Some(nested.display)
                    }
                    Some(_) => None,
                    None => Some(REDACTED_MARKER.to_string()),
                }
            } else {
                None
            };
            if let Some(value) = replacement {
                query_redacted = true;
                rebuilt.push_str(raw_pair.split_once('=').map_or(raw_pair, |(key, _)| key));
                rebuilt.push('=');
                rebuilt.extend(url::form_urlencoded::byte_serialize(value.as_bytes()));
            } else {
                rebuilt.push_str(raw_pair);
            }
        }
        if query_redacted {
            parsed.set_query(Some(&rebuilt));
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

/// Older receipts may have undergone lossy form encoding. Reacquire only
/// when the stored display URL is still the original keyed request identity.
pub fn verify_promotion_target(
    state_dir: &std::path::Path,
    target: &str,
    recorded_hmac: Option<&str>,
) -> anyhow::Result<()> {
    let key = super::storage::load_hmac_key_readonly(state_dir)
        .ok_or_else(|| anyhow::anyhow!("history URL identity key unavailable"))?;
    if target.len() > MAX_URL_BYTES
        || !sanitize_url(target)
            .is_some_and(|url| !url.query_redacted && !url.truncated && url.display == target)
        || recorded_hmac.is_none()
        || compute_url_hmac(&key, target).as_deref() != recorded_hmac
    {
        return Err(super::invalid_input(
            "cannot verify exact history URL replay. Run `pleb evidence capture` with the original URL explicitly",
        ));
    }
    Ok(())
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

fn clean_opt(raw: Option<&str>, max_bytes: usize) -> Option<String> {
    raw.map(|s| sanitize_collapsed_text(s, max_bytes))
        .filter(|s| !s.is_empty())
}

fn scrub_opt(raw: Option<&str>, max_bytes: usize) -> Option<String> {
    raw.map(|s| scrub_text(s, max_bytes))
        .filter(|s| !s.is_empty())
}

fn scrub_vec(items: &[String], take: usize, max_bytes: usize) -> Vec<String> {
    items
        .iter()
        .take(take)
        .map(|s| scrub_text(s, max_bytes))
        .filter(|s| !s.is_empty())
        .collect()
}

fn sanitize_client(raw: Option<&str>) -> Option<String> {
    clean_opt(raw, 64)
}

/// Validates mode, primary/secondary URL syntax, locality (`include_local`), and `exclude_domains`.
fn admit_record_urls(
    ctx: &RecordBuildContext<'_>,
    primary_raw: &str,
    final_raw: Option<&str>,
    repr_raw: Option<&str>,
    redirect_urls: &[String],
    exclude_only_urls: &[&str],
    alias_hosts: &[String],
) -> Option<(SanitizedUrl, Option<SanitizedUrl>, Option<SanitizedUrl>)> {
    if !ctx.mode.is_enabled() {
        return None;
    }
    let req = sanitize_url(primary_raw)?;
    let final_san = final_raw.and_then(sanitize_url);
    let repr_san = repr_raw.and_then(sanitize_url);
    if !ctx.config.include_local
        && (url_is_local_or_private(primary_raw)
            || final_raw.is_some_and(url_is_local_or_private)
            || repr_raw.is_some_and(url_is_local_or_private)
            || redirect_urls.iter().any(|u| url_is_local_or_private(u)))
    {
        return None;
    }
    let ex = &ctx.config.exclude_domains;
    if host_matches_any_domain(&req.host, ex)
        || final_san
            .as_ref()
            .is_some_and(|u| host_matches_any_domain(&u.host, ex))
        || repr_san
            .as_ref()
            .is_some_and(|u| host_matches_any_domain(&u.host, ex))
        || redirect_urls.iter().any(|u| url_matches_any_domain(u, ex))
        || exclude_only_urls
            .iter()
            .any(|u| url_matches_any_domain(u, ex))
        || alias_hosts.iter().any(|h| host_matches_any_domain(h, ex))
    {
        return None;
    }
    Some((req, final_san, repr_san))
}

struct RecordMeta {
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
}

impl RecordMeta {
    fn simple(
        ts_ms: u64,
        op: HistoryOp,
        ok: bool,
        delivery: super::model::DeliveryStatus,
        timing_ms: u64,
        untrusted_content: bool,
    ) -> Self {
        Self {
            id: mint_history_id(ts_ms),
            op,
            ok,
            delivery,
            custody: CustodyLevel::Full,
            timing_ms,
            cached: false,
            parent_id: None,
            group_id: None,
            batch_index: None,
            untrusted_content,
        }
    }
}

fn finish_record(
    ctx: &RecordBuildContext<'_>,
    meta: RecordMeta,
    payload: HistoryPayload,
) -> HistoryRecord {
    let mut record = HistoryRecord {
        v: HISTORY_SCHEMA_VERSION,
        id: meta.id,
        ts_ms: ctx.ts_ms,
        ts: ctx.ts_ms / 1000,
        surface: ctx.surface,
        client: sanitize_client(ctx.client),
        tag: ctx.tag.map(str::to_string),
        op: meta.op,
        ok: meta.ok,
        delivery: meta.delivery,
        custody: meta.custody,
        timing_ms: meta.timing_ms,
        cached: meta.cached,
        parent_id: meta.parent_id,
        group_id: meta.group_id,
        batch_index: meta.batch_index,
        untrusted_content: meta.untrusted_content,
        payload,
    };
    enforce_line_budget(&mut record, ctx.mode.line_cap_bytes());
    record
}

fn sanitize_capped_items<T, U>(
    items: &[T],
    cap: usize,
    ctx: &RecordBuildContext<'_>,
    raw_url: impl Fn(&T) -> &str,
    map_item: impl Fn(&T, SanitizedUrl) -> U,
) -> (Vec<U>, usize) {
    let excluded = &ctx.config.exclude_domains;
    let mut kept = Vec::new();
    let mut omitted = 0usize;
    for item in items {
        let raw = raw_url(item);
        let Some(san) = sanitize_url(raw) else {
            omitted = omitted.saturating_add(1);
            continue;
        };
        if host_matches_any_domain(&san.host, excluded)
            || (!ctx.config.include_local && url_is_local_or_private(raw))
            || kept.len() >= cap
        {
            omitted = omitted.saturating_add(1);
            continue;
        }
        kept.push(map_item(item, san));
    }
    (kept, omitted)
}

fn admit_seed_urls(
    ctx: &RecordBuildContext<'_>,
    seed_url: &str,
    seed_final_origin: Option<&str>,
    alias_hosts: &[String],
) -> Option<(SanitizedUrl, Option<String>)> {
    let extra = seed_final_origin.into_iter().collect::<Vec<_>>();
    let (seed, _, _) = admit_record_urls(ctx, seed_url, None, None, &[], &extra, alias_hosts)?;
    let final_origin = seed_final_origin.and_then(sanitize_url).map(|u| u.origin);
    Some((seed, final_origin))
}

/// Builds a redacted, custody-enforced, line-budgeted `HistoryRecord` from a fetch observation.
/// Returns `None` if the observation is excluded by custody, scheme, locality, or `exclude_domains`.
pub fn build_fetch_record(
    ctx: &RecordBuildContext<'_>,
    obs: &FetchObservation,
) -> Option<HistoryRecord> {
    if obs.custody.is_passive_cdp {
        return None;
    }
    let (req, final_san, repr_san) = admit_record_urls(
        ctx,
        &obs.request_url,
        obs.final_url.as_deref(),
        obs.representation_url.as_deref(),
        &obs.custody.redirect_urls,
        &[],
        &[],
    )?;

    let degraded = obs.custody.transport_used_cookies || obs.custody.is_navigated_cdp;
    let custody_level = if degraded {
        CustodyLevel::OriginOnly
    } else {
        CustodyLevel::Full
    };

    // Base allowlist safe for both OriginOnly (degraded) and Full custody.
    let mut receipt = FetchReceipt {
        request_url: if degraded { req.origin } else { req.display },
        final_url: final_san
            .as_ref()
            .map(|u| if degraded { &u.origin } else { &u.display }.clone()),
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
    };

    if !degraded {
        let record_queries = ctx.config.record_queries;
        let record_excerpts = ctx.config.effective_record_excerpts(ctx.mode);
        let rich_queries = record_queries && ctx.mode == HistoryMode::Rich;
        let hmac_source = obs.final_url.as_deref().unwrap_or(&obs.request_url);

        receipt.request_query_redacted = req.query_redacted;
        receipt.final_query_redacted = final_san.as_ref().is_some_and(|u| u.query_redacted);
        receipt.representation_url = repr_san.as_ref().map(|u| u.display.clone());
        receipt.representation_query_redacted = repr_san.as_ref().is_some_and(|u| u.query_redacted);
        receipt.url_truncated = req.truncated
            || final_san.as_ref().is_some_and(|u| u.truncated)
            || repr_san.as_ref().is_some_and(|u| u.truncated);
        receipt.url_hmac = compute_url_hmac(ctx.hmac_key, hmac_source);
        receipt.focus_outcome = obs.focus_outcome.clone();
        receipt.focus_section = clean_opt(obs.focus_section.as_deref(), 120);
        receipt.title = clean_opt(obs.title.as_deref(), MAX_TITLE_BYTES);
        receipt.author = clean_opt(obs.author.as_deref(), MAX_AUTHOR_BYTES);
        receipt.published_date = clean_opt(obs.published_date.as_deref(), MAX_DATE_BYTES);
        receipt.acquired_sha256 = obs.acquired_sha256.clone();
        receipt.projected_text_sha256 = obs.projected_text_sha256.clone();
        receipt.evidence = obs.evidence.clone();
        receipt.surgical = SurgicalReceipt {
            focus: record_queries
                .then(|| scrub_opt(obs.surgical.focus.as_deref(), MAX_SELECTOR_BYTES))
                .flatten(),
            find: if record_queries {
                scrub_vec(&obs.surgical.find, 8, MAX_SELECTOR_BYTES)
            } else {
                Vec::new()
            },
            sections: if record_queries {
                scrub_vec(&obs.surgical.sections, 8, MAX_SELECTOR_BYTES)
            } else {
                Vec::new()
            },
            outline: obs.surgical.outline,
            offset: obs.surgical.offset,
        };
        if record_excerpts {
            for raw_h in &obs.headings {
                let clean = sanitize_collapsed_text(raw_h, MAX_HEADING_BYTES);
                if !clean.is_empty() {
                    if receipt.headings.len() < MAX_HEADINGS {
                        receipt.headings.push(clean);
                    } else {
                        receipt.omitted_headings = receipt.omitted_headings.saturating_add(1);
                    }
                }
            }
            receipt.headings_partial = obs.headings_partial;
        }
        if rich_queries {
            receipt.find_summary = obs
                .find_summary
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
                .collect();
            receipt.find_checked_scope = obs.find_checked_scope.clone();
            receipt.find_complete = obs.find_complete;
        }
    }

    let untrusted = receipt.title.is_some()
        || !receipt.headings.is_empty()
        || receipt.author.is_some()
        || receipt.focus_section.is_some();

    Some(finish_record(
        ctx,
        RecordMeta {
            id: mint_history_id(ctx.ts_ms),
            op: HistoryOp::Fetch,
            ok: obs.ok,
            delivery: obs.delivery,
            custody: custody_level,
            timing_ms: obs.timing_ms,
            cached: obs.cached,
            parent_id: obs.parent_id.clone(),
            group_id: obs.group_id.clone(),
            batch_index: obs.batch_index,
            untrusted_content: untrusted,
        },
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
            || results.len() >= MAX_SEARCH_RESULTS
        {
            omitted_results = omitted_results.saturating_add(1);
            continue;
        }
        let snippet = if record_excerpts && results.len() < MAX_SEARCH_SNIPPETS {
            scrub_opt(res.snippet.as_deref(), MAX_SNIPPET_BYTES)
        } else {
            if res.snippet.as_deref().is_some_and(|s| !s.is_empty()) {
                omitted_snippets = omitted_snippets.saturating_add(1);
            }
            None
        };
        let alternate_urls = res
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
            published_date: clean_opt(res.published_date.as_deref(), MAX_DATE_BYTES),
            snippet,
            extra_snippet_count: res.extra_snippet_count,
            alternate_urls,
        });
    }

    let untrusted = !results.is_empty();
    let receipt = SearchReceipt {
        query: ctx
            .config
            .record_queries
            .then(|| scrub_opt(Some(&obs.query), MAX_QUERY_BYTES))
            .flatten(),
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

    let mut meta = RecordMeta::simple(
        ctx.ts_ms,
        HistoryOp::Search,
        obs.ok,
        obs.delivery,
        obs.timing_ms,
        untrusted,
    );
    if let Some(id) = obs.explicit_id.clone() {
        meta.id = id;
    }
    meta.cached = obs.cached;
    Some(finish_record(ctx, meta, HistoryPayload::Search(receipt)))
}

/// Builds a redacted, line-budgeted `HistoryRecord` from a crawl observation.
pub fn build_crawl_record(
    ctx: &RecordBuildContext<'_>,
    obs: &CrawlObservation,
) -> Option<HistoryRecord> {
    let (seed, seed_final_origin) = admit_seed_urls(
        ctx,
        &obs.seed_url,
        obs.seed_final_origin.as_deref(),
        &obs.alias_hosts,
    )?;
    let page_cap = if ctx.mode == HistoryMode::Rich {
        MAX_CRAWL_PAGES_RICH
    } else {
        MAX_CRAWL_PAGES_METADATA
    };
    let (pages, omitted_pages) = sanitize_capped_items(
        &obs.pages,
        page_cap,
        ctx,
        |p| &p.url,
        |p, san| CrawlPageReceipt {
            url: san.display,
            query_redacted: san.query_redacted,
            title: clean_opt(p.title.as_deref(), MAX_TITLE_BYTES),
            acquired_sha256: p.acquired_sha256.clone(),
        },
    );
    let untrusted = pages.iter().any(|p| p.title.is_some());
    let receipt = CrawlReceipt {
        seed_url: seed.display,
        seed_query_redacted: seed.query_redacted,
        seed_final_origin,
        focus: ctx
            .config
            .record_queries
            .then(|| scrub_opt(obs.focus.as_deref(), MAX_SELECTOR_BYTES))
            .flatten(),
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
    Some(finish_record(
        ctx,
        RecordMeta::simple(
            ctx.ts_ms,
            HistoryOp::Crawl,
            obs.ok,
            obs.delivery,
            obs.timing_ms,
            untrusted,
        ),
        HistoryPayload::Crawl(receipt),
    ))
}

/// Builds a redacted, line-budgeted `HistoryRecord` from a map observation.
pub fn build_map_record(
    ctx: &RecordBuildContext<'_>,
    obs: &MapObservation,
) -> Option<HistoryRecord> {
    let (seed, seed_final_origin) = admit_seed_urls(
        ctx,
        &obs.seed_url,
        obs.seed_final_origin.as_deref(),
        &obs.alias_hosts,
    )?;
    let url_cap = if ctx.mode == HistoryMode::Rich {
        MAX_MAP_URLS_RICH
    } else {
        MAX_MAP_URLS_METADATA
    };
    let (urls, omitted_urls) =
        sanitize_capped_items(&obs.urls, url_cap, ctx, String::as_str, |_, san| {
            san.display
        });
    let receipt = MapReceipt {
        seed_url: seed.display,
        seed_query_redacted: seed.query_redacted,
        seed_final_origin,
        focus: ctx
            .config
            .record_queries
            .then(|| scrub_opt(obs.focus.as_deref(), MAX_SELECTOR_BYTES))
            .flatten(),
        from_sitemap: obs.from_sitemap,
        pages_attempted: obs.pages_attempted,
        urls_found: obs.urls_found,
        stop_reason: obs.stop_reason.clone(),
        urls,
        omitted_urls,
        error_kind: obs.error_kind.clone(),
    };
    Some(finish_record(
        ctx,
        RecordMeta::simple(
            ctx.ts_ms,
            HistoryOp::Map,
            obs.ok,
            obs.delivery,
            obs.timing_ms,
            false,
        ),
        HistoryPayload::Map(receipt),
    ))
}

/// Builds a lightweight pointer `HistoryRecord` from a direct `pleb evidence capture`.
pub fn build_evidence_record(
    ctx: &RecordBuildContext<'_>,
    obs: &EvidenceCaptureObservation,
) -> Option<HistoryRecord> {
    let (req, final_san, _) = admit_record_urls(
        ctx,
        &obs.request_url,
        obs.final_url.as_deref(),
        None,
        &obs.redirect_urls,
        &[],
        &[],
    )?;
    let hmac_source = obs.final_url.as_deref().unwrap_or(&obs.request_url);
    let url_hmac = compute_url_hmac(ctx.hmac_key, hmac_source);
    let title = clean_opt(obs.title.as_deref(), MAX_TITLE_BYTES);
    let untrusted = title.is_some();
    let receipt = EvidenceReceipt {
        request_url: req.display,
        request_query_redacted: req.query_redacted,
        final_url: final_san.as_ref().map(|u| u.display.clone()),
        final_query_redacted: final_san.as_ref().is_some_and(|u| u.query_redacted),
        url_truncated: req.truncated || final_san.as_ref().is_some_and(|u| u.truncated),
        url_hmac,
        title,
        acquired_sha256: obs.acquired_sha256.clone(),
        projected_sha256: obs.projected_sha256.clone(),
        evidence: obs.evidence.clone(),
        error_kind: obs.error_kind.clone(),
    };
    let delivery = if obs.ok {
        super::model::DeliveryStatus::Returned
    } else {
        super::model::DeliveryStatus::Failed
    };
    Some(finish_record(
        ctx,
        RecordMeta::simple(
            ctx.ts_ms,
            HistoryOp::Evidence,
            obs.ok,
            delivery,
            obs.timing_ms,
            untrusted,
        ),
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
            if let Some(saved) =
                pop_and_count(&mut f.headings, &mut f.omitted_headings, |h| h.len() + 3)
            {
                return Some(saved);
            }
            if !f.find_summary.is_empty() {
                let saved = f.find_summary.iter().map(|s| s.query.len() + 48).sum();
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
            let mut saved = truncate_opt(&mut f.title, 96)
                + f.author.take().map_or(0, |a| a.len() + 12)
                + f.focus_section.take().map_or(0, |s| s.len() + 18);
            let url_cut = truncate_string_utf8(&mut f.request_url, 256)
                + truncate_opt(&mut f.final_url, 256)
                + truncate_opt(&mut f.representation_url, 256);
            if url_cut > 0 {
                f.url_truncated = true;
                saved += url_cut;
            }
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Search(s) => {
            for res in s.results.iter_mut().rev() {
                if let Some(snip) = res.snippet.take() {
                    s.omitted_snippets = s.omitted_snippets.saturating_add(1);
                    return Some(snip.len() + 14);
                }
                if !res.alternate_urls.is_empty() {
                    let saved = res.alternate_urls.iter().map(|u| u.len() + 3).sum();
                    res.alternate_urls.clear();
                    return Some(saved);
                }
            }
            if let Some(saved) = pop_and_count(&mut s.results, &mut s.omitted_results, |r| {
                r.url.len() + r.title.len() + 48
            }) {
                return Some(saved);
            }
            if let Some(att) = s.attempts.pop() {
                return Some(att.provider.len() + att.outcome.len() + 48);
            }
            let saved = truncate_opt(&mut s.filters.site, 160)
                + truncate_opt(&mut s.filters.exclude_site, 160)
                + truncate_opt(&mut s.query, 160);
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Crawl(c) => {
            if let Some(saved) = pop_and_count(&mut c.pages, &mut c.omitted_pages, |p| {
                p.url.len() + p.title.as_ref().map_or(0, String::len) + 24
            }) {
                return Some(saved);
            }
            let saved = c.focus.take().map_or(0, |f| f.len() + 10)
                + truncate_string_utf8(&mut c.seed_url, 256);
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Map(m) => {
            if let Some(saved) = pop_and_count(&mut m.urls, &mut m.omitted_urls, |u| u.len() + 3) {
                return Some(saved);
            }
            let saved = m.focus.take().map_or(0, |f| f.len() + 10)
                + truncate_string_utf8(&mut m.seed_url, 256);
            (saved > 0).then_some(saved)
        }
        HistoryPayload::Evidence(e) => {
            let mut saved = truncate_opt(&mut e.title, 96);
            let url_cut =
                truncate_string_utf8(&mut e.request_url, 256) + truncate_opt(&mut e.final_url, 256);
            if url_cut > 0 {
                e.url_truncated = true;
                saved += url_cut;
            }
            (saved > 0).then_some(saved)
        }
    }
}

fn truncate_opt(field: &mut Option<String>, max_bytes: usize) -> usize {
    field
        .as_mut()
        .map_or(0, |s| truncate_string_utf8(s, max_bytes))
}

fn pop_and_count<T>(
    items: &mut Vec<T>,
    omitted: &mut usize,
    cost: impl FnOnce(T) -> usize,
) -> Option<usize> {
    let item = items.pop()?;
    *omitted = omitted.saturating_add(1);
    Some(cost(item))
}

fn retain_domain_free<T>(
    items: &mut Vec<T>,
    omitted: &mut usize,
    drop_if: impl Fn(&T) -> bool,
) -> usize {
    let before = items.len();
    items.retain(|item| !drop_if(item));
    let removed = before.saturating_sub(items.len());
    if removed > 0 {
        *omitted = omitted.saturating_add(removed);
    }
    removed
}

/// Checks whether a persisted record's primary/seed/redirect URL matches `domain`.
pub fn record_primary_matches_domain(record: &HistoryRecord, domain: &str) -> bool {
    let hit = |u: &str| url_matches_domain(u, domain);
    match &record.payload {
        HistoryPayload::Fetch(f) => {
            hit(&f.request_url)
                || f.final_url.as_deref().is_some_and(hit)
                || f.representation_url.as_deref().is_some_and(hit)
        }
        HistoryPayload::Search(s) => search_constraints_match_excluded(
            s.query.as_deref(),
            s.filters.site.as_deref(),
            s.filters.exclude_site.as_deref(),
            &[domain.to_string()],
        ),
        HistoryPayload::Crawl(c) => {
            hit(&c.seed_url) || c.seed_final_origin.as_deref().is_some_and(hit)
        }
        HistoryPayload::Map(m) => {
            hit(&m.seed_url) || m.seed_final_origin.as_deref().is_some_and(hit)
        }
        HistoryPayload::Evidence(e) => {
            hit(&e.request_url) || e.final_url.as_deref().is_some_and(hit)
        }
    }
}

/// Removes nested entries referencing `domain` inside a mixed record (search results, crawl
/// pages, map URLs), returning the count of removed nested entries.
pub fn scrub_nested_domain_entries(record: &mut HistoryRecord, domain: &str) -> usize {
    let hit = |u: &str| url_matches_domain(u, domain);
    match &mut record.payload {
        HistoryPayload::Search(s) => {
            retain_domain_free(&mut s.results, &mut s.omitted_results, |res| {
                hit(&res.url) || res.alternate_urls.iter().any(|u| hit(u))
            })
        }
        HistoryPayload::Crawl(c) => {
            retain_domain_free(&mut c.pages, &mut c.omitted_pages, |p| hit(&p.url))
        }
        HistoryPayload::Map(m) => retain_domain_free(&mut m.urls, &mut m.omitted_urls, |u| hit(u)),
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
