use crate::extract::html_tree::{has_ancestor_class, Html};
use crate::runtime::SearchDispatchError;
pub(crate) use crate::runtime::SearchHttpTransport;
use crate::transport::http1::header::{CONTENT_TYPE, RETRY_AFTER};
use crate::transport::http1::SearchExchangeError;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::runtime::RuntimeContext;

use super::budget::parse_brave_rate_headers;
use super::state::{exa_start_published_date, now_epoch_secs, parse_retry_after};
use super::{
    build_effective_query, build_filtered_query, exclude_site_constraints, normalize_sites,
    site_constraints, ConcreteProvider, Freshness, ProviderEndpoints, SearchOptions, SearchResult,
};

#[derive(Debug, Clone)]
pub(crate) struct ProviderFailure {
    pub status: Option<u16>,
    pub cooldown_secs: u64,
    pub message: String,
    pub timed_out: bool,
    pub blocked: bool,
}

impl ProviderFailure {
    fn new(status: Option<u16>, cooldown_secs: u64, message: String) -> Self {
        Self {
            status,
            cooldown_secs,
            message,
            timed_out: false,
            blocked: false,
        }
    }

    fn accounting(error: anyhow::Error) -> Self {
        let mut failure = Self::new(None, 0, format!("search credit accounting: {error:#}"));
        failure.blocked = true;
        failure
    }

    fn with_timed_out(mut self, timed_out: bool) -> Self {
        self.timed_out = timed_out;
        self
    }
}

impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderFailure {}

const MAX_SEARCH_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Results of one successful provider dispatch.
#[derive(Debug, Clone)]
pub(crate) struct ProviderSuccess {
    pub results: Vec<SearchResult>,
    /// Candidates excluded before the provider's local result limit.
    pub site_drops: usize,
    /// Exact provider-reported request cost in micro-USD (1 USD = 1_000_000), when present.
    pub reported_cost_micro_usd: Option<u64>,
}

impl ProviderSuccess {
    pub(super) fn new(results: Vec<SearchResult>) -> Self {
        Self {
            results,
            site_drops: 0,
            reported_cost_micro_usd: None,
        }
    }
}

pub(crate) struct SearchRequestSpec {
    method: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    timeout: Duration,
}

impl SearchRequestSpec {
    fn get(url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            method: "GET",
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout,
        }
    }

    fn post(url: impl Into<String>, timeout: Duration, body: Vec<u8>) -> Self {
        Self {
            method: "POST",
            url: url.into(),
            headers: Vec::new(),
            body,
            timeout,
        }
    }

    fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

async fn execute_provider_request(
    call: &ProviderCall<'_>,
    spec: SearchRequestSpec,
) -> Result<String, ProviderFailure> {
    let provider = call.provider;
    let now_secs = call.now_secs;
    let oversized = |status_code: Option<u16>| {
        ProviderFailure::new(
            status_code,
            60,
            format!(
                "{} search response exceeded {MAX_SEARCH_RESPONSE_BYTES} byte limit",
                provider.as_str()
            ),
        )
    };

    let attempt = super::credits::Active::begin(
        call.admission,
        provider,
        super::state::key_fingerprint(call.secret),
        super::budget::estimated_cost(provider, call.limit, call.options),
    )
    .await
    .map_err(ProviderFailure::accounting)?;
    if let Some(flag) = call.admission.dispatched {
        flag.store(true, std::sync::atomic::Ordering::Release);
    }
    let response = call
        .transport
        .exchange(crate::runtime::SearchRequest {
            method: spec.method,
            url: &spec.url,
            headers: spec.headers,
            body: spec.body,
            timeout: spec.timeout,
            max_body_bytes: MAX_SEARCH_RESPONSE_BYTES,
            transmitted: attempt.transmitted(),
        })
        .await;
    let response = match response {
        Ok(r) => r,
        Err(err) => {
            match &err {
                SearchDispatchError::Unsent(_) => attempt
                    .unsent()
                    .await
                    .map_err(ProviderFailure::accounting)?,
                SearchDispatchError::Exchange(SearchExchangeError::TooLarge {
                    status_code,
                    ..
                }) if (200..300).contains(status_code) => attempt
                    .charged(None)
                    .await
                    .map_err(ProviderFailure::accounting)?,
                SearchDispatchError::Exchange(SearchExchangeError::TooLarge {
                    status_code,
                    ..
                }) if super::state::is_quota_error(Some(*status_code)) => attempt
                    .quota_denied()
                    .await
                    .map_err(ProviderFailure::accounting)?,
                _ => {} // A transport failure does not prove the request was free.
            }
            return Err(match err {
                SearchDispatchError::Unsent(msg) => req_failed(provider, None, msg),
                SearchDispatchError::Exchange(err) => match err {
                    SearchExchangeError::TooLarge { status_code, .. } => {
                        oversized(Some(status_code))
                    }
                    SearchExchangeError::Timeout(msg) => {
                        req_failed(provider, None, msg).with_timed_out(true)
                    }
                    SearchExchangeError::Redirect(redir) => req_failed(provider, None, redir),
                    SearchExchangeError::Transport(msg) => req_failed(provider, None, msg),
                },
            });
        }
    };
    let crate::transport::http1::SearchExchangeResponse {
        status_code,
        content_type,
        response_headers,
        body,
    } = response;

    let header = |needle: &str| {
        let mut values = response_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(needle));
        let (_, value) = values.next()?;
        values.next().is_none().then_some(value.as_str())
    };
    if (200..300).contains(&status_code) {
        let observed_budget = (provider == ConcreteProvider::Brave)
            .then(|| {
                parse_brave_rate_headers(
                    header("x-ratelimit-limit"),
                    header("x-ratelimit-remaining"),
                    header("x-ratelimit-reset"),
                    now_epoch_secs(),
                )
            })
            .flatten();
        attempt
            .charged(observed_budget)
            .await
            .map_err(ProviderFailure::accounting)?;
        let body = String::from_utf8(body)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
        return Ok(body);
    }

    let body_text = String::from_utf8_lossy(&body);
    let names_quota = status_code == 400 && reports_exhausted_credits(&body_text);
    if names_quota || super::state::is_quota_error(Some(status_code)) {
        // A denial can invalidate a positive report. A status alone is not
        // proof that the provider waived the charge.
        attempt
            .quota_denied()
            .await
            .map_err(ProviderFailure::accounting)?;
    }
    if names_quota {
        return Err(ProviderFailure::new(
            Some(402),
            86_400,
            format!(
                "{} search credits exhausted (HTTP 400 naming credits or quota)",
                provider.as_str()
            ),
        ));
    }
    let content_type = content_type.map(|s| s.to_ascii_lowercase());
    let detail = matches!(status_code, 400 | 404 | 422)
        .then(|| extract_provider_error_detail(&body_text))
        .flatten();
    Err(classify_http_failure(
        provider,
        status_code,
        header(RETRY_AFTER),
        content_type.as_deref(),
        detail.as_deref(),
        now_secs,
    ))
}

/// Extracts a short, sanitized error message from a JSON 4xx provider error body without
/// echoing credentials or multi-line dumps.
fn extract_provider_error_detail(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let raw = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("detail").and_then(serde_json::Value::as_str))
        .or_else(|| {
            value.get("error").and_then(|e| {
                e.as_str()
                    .or_else(|| e.get("message").and_then(serde_json::Value::as_str))
            })
        })?;
    let cleaned = collapse_whitespace(
        &raw.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>(),
    );
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if [
        "bearer ",
        "api_key",
        "x-api-key",
        "authorization",
        "sk-",
        "tvly-",
        "fc-",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return None;
    }
    const MAX_DETAIL_CHARS: usize = 160;
    if cleaned.chars().count() > MAX_DETAIL_CHARS {
        let mut truncated: String = cleaned.chars().take(MAX_DETAIL_CHARS - 1).collect();
        truncated.push('…');
        Some(truncated)
    } else {
        Some(cleaned)
    }
}

/// Whether an error body says the account is out of credits or quota, as opposed to the
/// query being malformed.
fn reports_exhausted_credits(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    [
        "not enough credits",
        "insufficient credits",
        "out of credits",
        "no credits",
        "credits exhausted",
        "credit limit",
        "quota exceeded",
        "exceeded your quota",
        "usage limit",
        "plan limit",
    ]
    .iter()
    .any(|needle| body.contains(needle))
}

fn classify_http_failure(
    provider: ConcreteProvider,
    status_code: u16,
    retry_after: Option<&str>,
    content_type: Option<&str>,
    detail: Option<&str>,
    now_secs: u64,
) -> ProviderFailure {
    let name = provider.as_str();
    let (cooldown, message, timed_out) = match status_code {
        429 => (
            retry_after
                .and_then(|raw| parse_retry_after(raw, now_secs))
                .unwrap_or(15),
            format!("{name} search rate-limited (HTTP 429)"),
            false,
        ),
        401 | 402 | 403 | 432 | 433 if provider == ConcreteProvider::Searxng => (
            300,
            format!("searxng search rejected (HTTP {status_code}; verify format=json is enabled)"),
            false,
        ),
        403 if content_type.is_some_and(|ct| !ct.contains("json")) => (
            300,
            format!("{name} search blocked by WAF (HTTP 403)"),
            false,
        ),
        401 | 402 | 403 | 432 | 433 => (
            86_400,
            format!("{name} search authentication/quota failed (HTTP {status_code})"),
            false,
        ),
        500..=599 | 408 => (
            60,
            format!("{name} search failed (HTTP {status_code})"),
            matches!(status_code, 408 | 504),
        ),
        400 | 404 | 422 => (
            0,
            match detail {
                Some(detail) => {
                    format!("{name} search rejected query (HTTP {status_code}: {detail})")
                }
                None => format!("{name} search rejected query (HTTP {status_code})"),
            },
            false,
        ),
        _ => (
            0,
            format!("{name} search failed (HTTP {status_code})"),
            false,
        ),
    };
    ProviderFailure::new(Some(status_code), cooldown, message).with_timed_out(timed_out)
}

/// Splits normalized `--site` and `--exclude-site` into `(query_text, include_domains, exclude_domains)`
/// for providers with native domain filter arrays (Tavily and Exa).
fn site_query_and_domains(
    raw_query: &str,
    options: &SearchOptions,
) -> (String, Option<Vec<String>>, Option<Vec<String>>) {
    let sites = options
        .site
        .as_deref()
        .map(normalize_sites)
        .unwrap_or_default();
    let has_path = sites.iter().any(|s| s.contains('/'));
    let mut hosts: Vec<String> = Vec::new();
    for host in sites
        .iter()
        .filter_map(|s| s.split('/').next())
        .filter(|h| !h.is_empty())
    {
        if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
            hosts.push(host.to_string());
        }
    }
    let query_text = if has_path {
        build_effective_query(raw_query, options.site.as_deref())
    } else {
        raw_query.trim().to_string()
    };
    // Only pass host-only exclusions to provider APIs; path-scoped exclusions stay in the
    // exact post-filter so sibling paths on the same host are never over-dropped.
    let exclude_hosts: Vec<String> =
        exclude_site_constraints(raw_query, options.exclude_site.as_deref())
            .into_iter()
            .filter(|entry| !entry.contains('/'))
            .collect();
    (
        query_text,
        (!hosts.is_empty()).then_some(hosts),
        (!exclude_hosts.is_empty()).then_some(exclude_hosts),
    )
}

fn effective_after_date(
    freshness: Option<Freshness>,
    after: Option<&str>,
    now_secs: u64,
) -> Option<String> {
    let date = after?;
    let Some(f) = freshness else {
        return Some(date.to_string());
    };
    let freshness_day = exa_start_published_date(f, now_secs);
    Some(date.max(&freshness_day[..10]).to_string())
}

fn effective_exa_start_published_date(
    freshness: Option<Freshness>,
    after: Option<&str>,
    now_secs: u64,
) -> Option<String> {
    [
        freshness.map(|f| exa_start_published_date(f, now_secs)),
        after.map(|date| format!("{date}T00:00:00.000Z")),
    ]
    .into_iter()
    .flatten()
    .max()
}

fn req_failed(
    provider: ConcreteProvider,
    status: Option<u16>,
    err: impl std::fmt::Display,
) -> ProviderFailure {
    ProviderFailure::new(
        status,
        60,
        format!("{} search request failed: {err}", provider.as_str()),
    )
}

fn parse_failure(provider: ConcreteProvider, err: anyhow::Error) -> ProviderFailure {
    ProviderFailure::new(
        Some(200),
        60,
        format!("{} search response parse failed: {err}", provider.as_str()),
    )
}

fn take_clean_extras<'a>(enabled: bool, items: impl Iterator<Item = &'a str>) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    items
        .map(clean_html_text)
        .filter(|s| !s.is_empty())
        .take(super::MAX_EXTRA_SNIPPETS)
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct Admission<'a> {
    pub check: &'a std::sync::Arc<super::DispatchCheck>,
    pub dir: &'a std::path::Path,
    pub work: &'a crate::runtime::BackgroundWork,
    pub commits: Option<&'a super::credits::Commits>,
    pub policy: Option<super::BudgetPolicy>,
    pub dispatched: Option<&'a std::sync::atomic::AtomicBool>,
}

pub(crate) struct JsonProviderRequest<'a> {
    pub(super) admission: Admission<'a>,
    pub transport: &'a SearchHttpTransport,
    pub timeout: Duration,
    pub provider: ConcreteProvider,
    pub secret: &'a str,
    pub raw_query: &'a str,
    pub limit: usize,
    pub options: &'a SearchOptions,
    pub endpoints: &'a ProviderEndpoints,
}

struct ProviderCall<'a> {
    admission: Admission<'a>,
    transport: &'a SearchHttpTransport,
    timeout: Duration,
    provider: ConcreteProvider,
    endpoint: &'a str,
    secret: &'a str,
    raw_query: &'a str,
    effective_query: &'a str,
    limit: usize,
    options: &'a SearchOptions,
    now_secs: u64,
}

impl ProviderCall<'_> {
    async fn send_and_parse<T>(
        &self,
        req: SearchRequestSpec,
        parse: impl FnOnce(&str) -> Result<T>,
    ) -> Result<T, ProviderFailure> {
        let req = req.header("Accept", "application/json");
        let body = execute_provider_request(self, req).await?;
        parse(&body).map_err(|err| parse_failure(self.provider, err))
    }

    async fn post_json_success<Req: Serialize>(
        &self,
        auth_name: &str,
        auth_value: impl Into<String>,
        payload: &Req,
        parse: impl FnOnce(&str) -> Result<ProviderSuccess>,
    ) -> Result<ProviderSuccess, ProviderFailure> {
        let body =
            serde_json::to_vec(payload).map_err(|err| parse_failure(self.provider, err.into()))?;
        let req = SearchRequestSpec::post(self.endpoint, self.timeout, body)
            .header(auth_name, auth_value)
            .header(CONTENT_TYPE, "application/json");
        self.send_and_parse(req, parse).await
    }

    async fn post_json<Req: Serialize>(
        &self,
        auth_name: &str,
        auth_value: impl Into<String>,
        payload: &Req,
        parse: impl FnOnce(&str) -> Result<Vec<SearchResult>>,
    ) -> Result<ProviderSuccess, ProviderFailure> {
        self.post_json_success(auth_name, auth_value, payload, |body| {
            parse(body).map(ProviderSuccess::new)
        })
        .await
    }
}

pub(crate) async fn execute_json_provider(
    req: &JsonProviderRequest<'_>,
) -> Result<ProviderSuccess, ProviderFailure> {
    let endpoint = match req.provider {
        ConcreteProvider::Brave => req.endpoints.brave_url.as_str(),
        ConcreteProvider::Tavily => req.endpoints.tavily_url.as_str(),
        ConcreteProvider::Serper => req.endpoints.serper_url.as_str(),
        ConcreteProvider::Exa => req.endpoints.exa_url.as_str(),
        ConcreteProvider::Searxng => req.secret,
        ConcreteProvider::Firecrawl => req.endpoints.firecrawl_url.as_str(),
        ConcreteProvider::Parallel => req.endpoints.parallel_url.as_str(),
        ConcreteProvider::DuckDuckGo => {
            return Err(ProviderFailure::new(
                None,
                0,
                "duckduckgo must be dispatched via TransportClient".to_string(),
            ));
        }
    };
    let effective_query = build_filtered_query(
        req.raw_query,
        req.options.site.as_deref(),
        req.options.exclude_site.as_deref(),
        req.options.after.as_deref(),
    );
    let call = ProviderCall {
        admission: req.admission,
        transport: req.transport,
        timeout: req.timeout,
        provider: req.provider,
        endpoint,
        secret: req.secret,
        raw_query: req.raw_query,
        effective_query: &effective_query,
        limit: req.limit,
        options: req.options,
        now_secs: now_epoch_secs(),
    };
    match req.provider {
        ConcreteProvider::Brave => search_brave(&call).await,
        ConcreteProvider::Tavily => search_tavily(&call).await,
        ConcreteProvider::Serper => search_serper(&call).await,
        ConcreteProvider::Exa => search_exa(&call).await,
        ConcreteProvider::Searxng => search_searxng(&call).await,
        ConcreteProvider::Firecrawl => search_firecrawl(&call).await,
        ConcreteProvider::Parallel => search_parallel(&call).await,
        ConcreteProvider::DuckDuckGo => unreachable!("handled above"),
    }
}

async fn search_brave(call: &ProviderCall<'_>) -> Result<ProviderSuccess, ProviderFailure> {
    let url = super::build_brave_search_url_at(
        call.endpoint,
        call.effective_query,
        call.limit,
        call.options.freshness,
        call.options.extra_snippets,
    );
    let req = SearchRequestSpec::get(url, call.timeout).header("X-Subscription-Token", call.secret);
    let results = call
        .send_and_parse(req, |body| {
            parse_brave_json(body, call.limit, call.options.extra_snippets)
        })
        .await?;
    Ok(ProviderSuccess::new(results))
}

fn insert_opt<T: Serialize>(payload: &mut serde_json::Value, key: &str, val: Option<T>) {
    if let Some(v) = val {
        payload.as_object_mut().expect("object payload").insert(
            key.to_string(),
            serde_json::to_value(v).expect("serializable field"),
        );
    }
}

async fn search_tavily(call: &ProviderCall<'_>) -> Result<ProviderSuccess, ProviderFailure> {
    let (query_text, include_domains, exclude_domains) =
        site_query_and_domains(call.raw_query, call.options);
    let start_date = effective_after_date(
        call.options.freshness,
        call.options.after.as_deref(),
        call.now_secs,
    );
    let time_range = start_date
        .is_none()
        .then(|| call.options.freshness.map(Freshness::time_range_param))
        .flatten();
    let mut payload = serde_json::json!({
        "query": query_text,
        "max_results": call.limit,
        "search_depth": if call.options.extra_snippets { "advanced" } else { "basic" },
    });
    insert_opt(
        &mut payload,
        "chunks_per_source",
        call.options.extra_snippets.then_some(3u32),
    );
    insert_opt(&mut payload, "time_range", time_range);
    insert_opt(&mut payload, "start_date", start_date);
    insert_opt(&mut payload, "include_domains", include_domains);
    insert_opt(&mut payload, "exclude_domains", exclude_domains);
    call.post_json(
        "Authorization",
        format!("Bearer {}", call.secret),
        &payload,
        |body| parse_tavily_json(body, call.limit, call.options.extra_snippets),
    )
    .await
}

async fn search_serper(call: &ProviderCall<'_>) -> Result<ProviderSuccess, ProviderFailure> {
    let mut payload = serde_json::json!({ "q": call.effective_query, "num": call.limit });
    insert_opt(
        &mut payload,
        "tbs",
        call.options.freshness.map(Freshness::serper_tbs),
    );
    call.post_json("X-API-KEY", call.secret, &payload, |body| {
        parse_serper_json(body, call.limit, call.options.extra_snippets)
    })
    .await
}

/// Exa search type: `lite` unless `PLEB_EXA_SEARCH_TYPE=auto`. A paired pilot (docs/39) found
/// lite 2.9x faster and 43% cheaper with no significant quality loss overall. Every field pleb
/// sends is one `lite` accepts.
pub(crate) fn exa_search_type() -> &'static str {
    match std::env::var("PLEB_EXA_SEARCH_TYPE")
        .unwrap_or_default()
        .trim()
    {
        "auto" => "auto",
        "lite" | "" => "lite",
        other => {
            crate::log::warn!("ignoring PLEB_EXA_SEARCH_TYPE={other:?}; expected lite or auto");
            "lite"
        }
    }
}

async fn search_exa(call: &ProviderCall<'_>) -> Result<ProviderSuccess, ProviderFailure> {
    let (query_text, include_domains, exclude_domains) =
        site_query_and_domains(call.raw_query, call.options);
    let mut payload = serde_json::json!({
        "query": query_text,
        "type": exa_search_type(),
        "numResults": call.limit,
        "contents": {
            "highlights": {
                "maxCharacters": if call.options.extra_snippets { 1200 } else { 400 },
            }
        },
    });
    insert_opt(
        &mut payload,
        "startPublishedDate",
        effective_exa_start_published_date(
            call.options.freshness,
            call.options.after.as_deref(),
            call.now_secs,
        ),
    );
    insert_opt(&mut payload, "includeDomains", include_domains);
    insert_opt(&mut payload, "excludeDomains", exclude_domains);
    call.post_json_success("x-api-key", call.secret, &payload, |body| {
        parse_exa_response(body, call.limit, call.options.extra_snippets)
    })
    .await
}

/// Parallel Search mode: `fast` ($1 / 1,000 requests, ~700ms) unless overridden by
/// `PLEB_PARALLEL_MODE` (`turbo`, `fast`, `basic`, or `advanced`).
pub(crate) fn parallel_search_mode() -> &'static str {
    match std::env::var("PLEB_PARALLEL_MODE")
        .unwrap_or_default()
        .trim()
    {
        "turbo" => "turbo",
        "fast" | "" => "fast",
        "basic" => "basic",
        "advanced" => "advanced",
        other => {
            crate::log::warn!(
                "ignoring PLEB_PARALLEL_MODE={other:?}; expected turbo, fast, basic, or advanced"
            );
            "fast"
        }
    }
}

fn effective_parallel_after_date(
    freshness: Option<Freshness>,
    after: Option<&str>,
    now_secs: u64,
) -> Option<String> {
    [
        freshness.map(|f| exa_start_published_date(f, now_secs)[..10].to_string()),
        after.map(str::to_string),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// Maps `--site` / `--exclude-site` to Parallel `advanced_settings.source_policy`.
/// Parallel accepts plain domains and domain/path prefixes in `fast`/`basic`/`advanced`
/// (plain domains only in `turbo`), forbids ports/schemes, and caps the combined list at 200.
fn parallel_source_policy(
    raw_query: &str,
    options: &SearchOptions,
    mode: &str,
) -> (String, Option<Vec<String>>, Option<Vec<String>>) {
    const MAX_POLICY_DOMAINS: usize = 200;
    let (query_text, mut include, mut exclude) = if mode == "turbo" {
        site_query_and_domains(raw_query, options)
    } else {
        let sites = options
            .site
            .as_deref()
            .map(normalize_sites)
            .unwrap_or_default();
        let has_port = sites.iter().any(|s| s.contains(':'));
        let mut inc: Vec<String> = Vec::new();
        for entry in sites.into_iter().filter(|s| !s.contains(':')) {
            if !inc.iter().any(|existing| existing == &entry) {
                inc.push(entry);
            }
        }
        let query_text = if has_port {
            build_effective_query(raw_query, options.site.as_deref())
        } else {
            raw_query.trim().to_string()
        };
        let exc: Vec<String> = exclude_site_constraints(raw_query, options.exclude_site.as_deref())
            .into_iter()
            .filter(|entry| !entry.contains(':'))
            .collect();
        (
            query_text,
            (!inc.is_empty()).then_some(inc),
            (!exc.is_empty()).then_some(exc),
        )
    };
    let strip_ports = |list: Option<Vec<String>>| {
        list.map(|v| {
            v.into_iter()
                .filter(|s| !s.contains(':'))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
    };
    include = strip_ports(include);
    exclude = strip_ports(exclude);
    let inc_len = if let Some(inc) = include.as_mut() {
        inc.truncate(MAX_POLICY_DOMAINS);
        inc.len()
    } else {
        0
    };
    if let Some(exc) = exclude.as_mut() {
        exc.truncate(MAX_POLICY_DOMAINS.saturating_sub(inc_len));
        if exc.is_empty() {
            exclude = None;
        }
    }
    (query_text, include, exclude)
}

/// Parallel `/v1/search` requires at least one keyword query (<= 200 chars each) and warns
/// against sending identical text as both `objective` and `search_queries[0]`. Keep normal
/// queries in `search_queries` alone; only split out `objective` when a query exceeds 200 chars.
fn parallel_query_fields(query_text: &str) -> (Option<String>, Vec<String>) {
    const MAX_QUERY_CHARS: usize = 200;
    const MAX_OBJECTIVE_CHARS: usize = 5_000;
    if query_text.chars().count() <= MAX_QUERY_CHARS {
        return (None, vec![query_text.to_string()]);
    }
    let objective: String = query_text.chars().take(MAX_OBJECTIVE_CHARS).collect();
    let prefix: String = query_text.chars().take(MAX_QUERY_CHARS).collect();
    let shortened = prefix
        .rfind(char::is_whitespace)
        .map(|idx| prefix[..idx].trim_end())
        .filter(|s| !s.is_empty())
        .unwrap_or(prefix.trim_end())
        .to_string();
    (Some(objective), vec![shortened])
}

fn parallel_request_payload(
    raw_query: &str,
    options: &SearchOptions,
    limit: usize,
    mode: &str,
    now_secs: u64,
) -> serde_json::Value {
    let (query_text, include_domains, exclude_domains) =
        parallel_source_policy(raw_query, options, mode);
    let after_date =
        effective_parallel_after_date(options.freshness, options.after.as_deref(), now_secs);
    let (objective, search_queries) = parallel_query_fields(&query_text);
    let mut payload = serde_json::json!({
        "mode": mode,
        "search_queries": search_queries,
    });
    insert_opt(&mut payload, "objective", objective);
    let mut advanced = serde_json::json!({
        "max_results": limit.clamp(1, 20),
    });
    if include_domains.is_some() || exclude_domains.is_some() || after_date.is_some() {
        let mut policy = serde_json::json!({});
        insert_opt(&mut policy, "include_domains", include_domains);
        insert_opt(&mut policy, "exclude_domains", exclude_domains);
        insert_opt(&mut policy, "after_date", after_date);
        insert_opt(&mut advanced, "source_policy", Some(policy));
    }
    insert_opt(&mut payload, "advanced_settings", Some(advanced));
    payload
}

/// Parallel Search `/v1/search` (`x-api-key`, `fast` default mode).
async fn search_parallel(call: &ProviderCall<'_>) -> Result<ProviderSuccess, ProviderFailure> {
    let mode = parallel_search_mode();
    let payload = parallel_request_payload(
        call.raw_query,
        call.options,
        call.limit,
        mode,
        call.now_secs,
    );
    call.post_json("x-api-key", call.secret, &payload, |body| {
        parse_parallel_json(body, call.limit, call.options.extra_snippets)
    })
    .await
}

/// Firecrawl search without `scrapeOptions`: pleb fetches pages itself, so a search costs only
/// the base search credits (docs/34).
async fn search_firecrawl(call: &ProviderCall<'_>) -> Result<ProviderSuccess, ProviderFailure> {
    let mut source = serde_json::json!({ "type": "web" });
    insert_opt(
        &mut source,
        "tbs",
        call.options.freshness.map(Freshness::serper_tbs),
    );
    let payload = serde_json::json!({
        "query": call.effective_query,
        "limit": call.limit,
        "sources": [source],
        "enrichment": false,
    });
    call.post_json(
        "Authorization",
        format!("Bearer {}", call.secret),
        &payload,
        |body| parse_firecrawl_json(body, call.limit),
    )
    .await
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ResultsPayload<T> {
    results: Vec<T>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FirecrawlPayload {
    data: Option<FirecrawlData>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FirecrawlData {
    Sources {
        #[serde(default)]
        web: Vec<FirecrawlResult>,
    },
    Legacy(Vec<FirecrawlResult>),
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FirecrawlResult {
    url: String,
    title: Option<String>,
    description: Option<String>,
}

fn build_search_result(
    raw_title: &str,
    raw_url: &str,
    snippet: String,
    published_date: Option<String>,
    extra_snippets: Vec<String>,
    url_as_title_fallback: bool,
) -> Option<SearchResult> {
    let url = raw_url.trim().to_string();
    if url.is_empty() {
        return None;
    }
    let cleaned_title = clean_html_text(raw_title);
    let title = if cleaned_title.is_empty() {
        if url_as_title_fallback {
            url.clone()
        } else {
            return None;
        }
    } else {
        cleaned_title
    };
    Some(SearchResult {
        title,
        url,
        snippet,
        published_date,
        extra_snippets,
        alternate_urls: Vec::new(),
        is_image: false,
        note: None,
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ParallelResult {
    url: String,
    title: Option<String>,
    publish_date: Option<String>,
    excerpts: Vec<String>,
}

/// Parses Parallel `/v1/search` JSON responses (`results[] {url, title, publish_date, excerpts}`).
pub(crate) fn parse_parallel_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: ResultsPayload<ParallelResult> = serde_json::from_str(json_str)?;
    Ok(payload
        .results
        .into_iter()
        .filter_map(|r| {
            let mut excerpts = r.excerpts.iter().map(String::as_str);
            let snippet = excerpts
                .by_ref()
                .map(clean_html_text)
                .find(|e| !e.is_empty())
                .unwrap_or_default();
            build_search_result(
                r.title.as_deref().unwrap_or_default(),
                &r.url,
                snippet,
                normalize_published_date(r.publish_date.as_deref()),
                take_clean_extras(extra_snippets, excerpts),
                true,
            )
        })
        .take(max)
        .collect())
}

/// Parses Firecrawl `/v2/search` (`data.web[]`) and the legacy `/v1/search` (`data[]`) shapes.
pub(crate) fn parse_firecrawl_json(json_str: &str, max: usize) -> Result<Vec<SearchResult>> {
    let payload: FirecrawlPayload = serde_json::from_str(json_str)?;
    let web = match payload.data {
        Some(FirecrawlData::Sources { web }) | Some(FirecrawlData::Legacy(web)) => web,
        None => Vec::new(),
    };
    Ok(web
        .into_iter()
        .filter_map(|r| {
            build_search_result(
                r.title.as_deref().unwrap_or_default(),
                &r.url,
                clean_html_text(r.description.as_deref().unwrap_or_default()),
                None,
                Vec::new(),
                true,
            )
        })
        .take(max)
        .collect())
}

pub(crate) fn build_searxng_search_url(
    base_url: &str,
    query: &str,
    freshness: Option<Freshness>,
) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let root = trimmed.strip_suffix("/search").unwrap_or(trimmed);
    let encoded = crate::extract::url::percent_encode(query);
    let mut url = format!("{root}/search?format=json&q={encoded}&pageno=1");
    if let Some(f) = freshness {
        url.push_str("&time_range=");
        url.push_str(f.time_range_param());
    }
    url
}

async fn search_searxng(call: &ProviderCall<'_>) -> Result<ProviderSuccess, ProviderFailure> {
    let url = build_searxng_search_url(call.endpoint, call.effective_query, call.options.freshness);
    let req = SearchRequestSpec::get(url, call.timeout);
    let sites = site_constraints(call.raw_query, call.options.site.as_deref());
    let exclude_sites =
        exclude_site_constraints(call.raw_query, call.options.exclude_site.as_deref());
    call.send_and_parse(req, |body| {
        parse_searxng_json(
            body,
            call.limit,
            &sites,
            &exclude_sites,
            call.options.after.as_deref(),
            call.options.read_results,
        )
    })
    .await
}

pub(crate) async fn search_ddg(
    ctx: &RuntimeContext,
    endpoint: &str,
    effective_query: &str,
    limit: usize,
    freshness: Option<Freshness>,
) -> Result<Vec<SearchResult>, ProviderFailure> {
    let search_url = super::build_ddg_search_url_at(endpoint, effective_query, freshness);
    let client = ctx.client().map_err(|err| {
        ProviderFailure::new(
            None,
            0,
            format!("duckduckgo search client init failed: {err}"),
        )
    })?;
    let resp = client
        .get_with_options(
            &search_url,
            client.default_timeout(),
            MAX_SEARCH_RESPONSE_BYTES,
            false,
        )
        .await
        .map_err(|err| {
            let timed_out = crate::transport::transport_error_kind(&err)
                == Some(crate::transport::TransportErrorKind::Timeout);
            req_failed(ConcreteProvider::DuckDuckGo, None, err).with_timed_out(timed_out)
        })?;

    if matches!(resp.status, 202 | 429) {
        return Err(ProviderFailure::new(
            Some(resp.status),
            15,
            format!("duckduckgo search rate-limited (HTTP {})", resp.status),
        ));
    }
    if resp.status >= 400 {
        let cooldown = if matches!(resp.status, 400 | 404 | 422) {
            0
        } else {
            60
        };
        return Err(ProviderFailure::new(
            Some(resp.status),
            cooldown,
            format!("duckduckgo search failed (HTTP {})", resp.status),
        )
        .with_timed_out(matches!(resp.status, 408 | 504)));
    }

    let (body, status) = (resp.text(), resp.status);
    let results = parse_ddg_html(&body, limit).map_err(|err| {
        ProviderFailure::new(
            Some(status),
            60,
            format!("duckduckgo search parse failed: {err}"),
        )
    })?;
    if results.is_empty() && is_ddg_challenge_body(&body) {
        return Err(ProviderFailure::new(
            Some(status),
            15,
            "duckduckgo search blocked by anomaly challenge".to_string(),
        ));
    }
    Ok(results)
}

fn is_ddg_challenge_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("anomaly-modal")
        || lower.contains("challenge-form")
        || lower.contains("bots use duckduckgo")
}

// --- Response parsers ---

#[derive(Deserialize)]
struct BraveApiPayload {
    web: Option<ResultsPayload<BraveWebResult>>,
}

fn valid_rfc_time(time: &str, zone: &str) -> bool {
    let (pair_ok, mut parts) = (
        |s: &str, limit: u8| {
            s.len() == 2
                && s.parse::<u8>().is_ok_and(|n| n < limit)
                && s.bytes().all(|b| b.is_ascii_digit())
        },
        time.split(':'),
    );
    if !parts.next().is_some_and(|h| pair_ok(h, 24))
        || !parts.next().is_some_and(|m| pair_ok(m, 60))
        || parts.next().is_some_and(|s| !pair_ok(s, 60))
        || parts.next().is_some()
    {
        return false;
    }
    matches!(
        zone.to_ascii_uppercase().as_str(),
        "GMT" | "UTC" | "UT" | "EST" | "EDT" | "CST" | "CDT" | "MST" | "MDT" | "PST" | "PDT"
    ) || (zone.len() == 5
        && zone.is_ascii()
        && zone.starts_with(['+', '-'])
        && pair_ok(&zone[1..3], 24)
        && pair_ok(&zone[3..], 60))
}

fn english_date(text: &str) -> Option<String> {
    let mut parts = text.split_ascii_whitespace();
    let mut first = parts.next()?;
    if first.ends_with(',')
        && ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
            .iter()
            .any(|day| first[..first.len() - 1].eq_ignore_ascii_case(day))
    {
        first = parts.next()?;
    }
    let second = parts.next()?;
    let year = parts.next()?;
    let (month, day) = if first.as_bytes()[0].is_ascii_digit() {
        (second, first)
    } else {
        (first, second.strip_suffix(',').unwrap_or(second))
    };
    if year.len() != 4
        || day.len() > 2
        || !year.bytes().chain(day.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if let Some(time) = parts.next() {
        // Only accept a trailing time and zone, as in an RFC 2822 date.
        if !valid_rfc_time(time, parts.next()?) || parts.next().is_some() {
            return None;
        }
    }
    let (month, year, day) = (
        crate::calendar::english_month(month)?,
        year.parse::<i64>().ok()?,
        day.parse::<u32>().ok()?,
    );
    crate::calendar::calendar_date(year, month, day)
        .then(|| format!("{year:04}-{month:02}-{day:02}"))
}

fn normalize_published_date(raw: Option<&str>) -> Option<String> {
    let cleaned = clean_html_text(raw?);
    if cleaned.is_empty() {
        return None;
    }
    if let Some(day) = cleaned.get(..10) {
        if crate::calendar::is_iso_date(day)
            && matches!(cleaned.as_bytes().get(10), None | Some(b'T' | b't' | b' '))
        {
            return Some(day.to_owned());
        }
    }
    if let Some(date) = english_date(&cleaned) {
        return Some(date);
    }
    if cleaned.len() <= 40 && !cleaned.bytes().any(|b| b < 0x20 || b == 0x7f) {
        Some(cleaned)
    } else {
        None
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BraveWebResult {
    title: String,
    url: String,
    description: String,
    page_age: Option<String>,
    age: Option<String>,
    extra_snippets: Vec<String>,
}

pub fn parse_brave_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: BraveApiPayload = serde_json::from_str(json_str)?;
    Ok(payload
        .web
        .map(|w| w.results)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| {
            let extras =
                take_clean_extras(extra_snippets, r.extra_snippets.iter().map(String::as_str));
            let published_date = normalize_published_date(r.page_age.as_deref())
                .or_else(|| normalize_published_date(r.age.as_deref()));
            build_search_result(
                &r.title,
                &r.url,
                clean_html_text(&r.description),
                published_date,
                extras,
                false,
            )
        })
        .take(max)
        .collect())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TavilyResult {
    title: String,
    url: String,
    content: String,
    published_date: Option<String>,
}

pub fn parse_tavily_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: ResultsPayload<TavilyResult> = serde_json::from_str(json_str)?;
    Ok(payload
        .results
        .into_iter()
        .filter_map(|r| {
            let mut chunks = r.content.split(" [...] ");
            let snippet = chunks
                .by_ref()
                .map(clean_html_text)
                .find(|c| !c.is_empty())
                .unwrap_or_default();
            build_search_result(
                &r.title,
                &r.url,
                snippet,
                normalize_published_date(r.published_date.as_deref()),
                take_clean_extras(extra_snippets, chunks),
                false,
            )
        })
        .take(max)
        .collect())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SerperPayload {
    organic: Vec<SerperOrganicResult>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SerperOrganicResult {
    title: String,
    link: String,
    snippet: String,
    date: Option<String>,
    sitelinks: Vec<SerperSitelink>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SerperSitelink {
    title: String,
    link: String,
    snippet: String,
}

pub(crate) fn parse_serper_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: SerperPayload = serde_json::from_str(json_str)?;
    Ok(payload
        .organic
        .into_iter()
        .filter_map(|r| {
            let extras = if !extra_snippets {
                Vec::new()
            } else {
                r.sitelinks
                    .into_iter()
                    .filter_map(|sl| {
                        let t = clean_html_text(&sl.title);
                        if t.is_empty() {
                            return None;
                        }
                        let s = clean_html_text(&sl.snippet);
                        let l = sl.link.trim();
                        Some(if !s.is_empty() {
                            format!("{t}: {s}")
                        } else if !l.is_empty() {
                            format!("{t} ({l})")
                        } else {
                            t
                        })
                    })
                    .take(super::MAX_EXTRA_SNIPPETS)
                    .collect()
            };
            build_search_result(
                &r.title,
                &r.link,
                clean_html_text(&r.snippet),
                normalize_published_date(r.date.as_deref()),
                extras,
                false,
            )
        })
        .take(max)
        .collect())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExaResult {
    title: String,
    url: String,
    #[serde(rename = "publishedDate")]
    published_date: Option<String>,
    highlights: Vec<String>,
    text: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExaCostDollars {
    total: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExaPayload {
    results: Vec<ExaResult>,
    #[serde(rename = "costDollars")]
    cost_dollars: Option<ExaCostDollars>,
}

fn parse_exa_cost_micro_usd(cost: Option<&ExaCostDollars>) -> Option<u64> {
    let total = cost?.total?;
    (total.is_finite() && (0.0..=100.0).contains(&total))
        .then(|| (total * 1_000_000.0).round() as u64)
}

pub(crate) fn parse_exa_response(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<ProviderSuccess> {
    let payload: ExaPayload = serde_json::from_str(json_str)?;
    let reported_cost_micro_usd = parse_exa_cost_micro_usd(payload.cost_dollars.as_ref());
    let results = payload
        .results
        .into_iter()
        .filter_map(|r| {
            let mut highlights = r.highlights.iter().map(String::as_str);
            let snippet = highlights
                .by_ref()
                .map(clean_html_text)
                .find(|h| !h.is_empty())
                .unwrap_or_else(|| clean_html_text(&r.text));
            build_search_result(
                &r.title,
                &r.url,
                snippet,
                normalize_published_date(r.published_date.as_deref()),
                take_clean_extras(extra_snippets, highlights),
                true,
            )
        })
        .take(max)
        .collect();
    Ok(ProviderSuccess {
        results,
        site_drops: 0,
        reported_cost_micro_usd,
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SearxngResult {
    title: String,
    url: String,
    content: String,
    #[serde(rename = "publishedDate")]
    published_date: Option<String>,
}

fn parse_searxng_json(
    json_str: &str,
    max: usize,
    sites: &[String],
    exclude_sites: &[String],
    after: Option<&str>,
    read: bool,
) -> Result<ProviderSuccess> {
    let payload: ResultsPayload<SearxngResult> = serde_json::from_str(json_str)?;
    // SearXNG returns a whole page regardless of the requested result count.
    // Spend the local cap on in-scope hits without issuing another request.
    let mut dropped = 0;
    let mut results: Vec<SearchResult> = payload
        .results
        .into_iter()
        .filter_map(|r| {
            let mut result =
                build_search_result(&r.title, &r.url, String::new(), None, Vec::new(), false)?;
            let url = &result.url;
            let out_of_scope = (!sites.is_empty()
                && if read {
                    !crate::policy::in_any_read_scope(url, sites)
                } else {
                    !crate::policy::result_matches_any_site(url, sites)
                })
                || (!exclude_sites.is_empty()
                    && crate::policy::result_matches_any_site(url, exclude_sites));
            if out_of_scope {
                dropped += 1;
                return None;
            }
            let published_date = normalize_published_date(r.published_date.as_deref());
            if after.is_some_and(|a| super::published_date_before(published_date.as_deref(), a)) {
                return None;
            }
            result.snippet = clean_html_text(&r.content);
            result.published_date = published_date;
            Some(result)
        })
        .collect();
    if read {
        // Prefer distinct pages over secondary anchors within `max` while allowing up to
        // MAX_ANCHORS_PER_PAGE validated anchors per page when spare slots remain.
        super::retain_read_results_with_anchor_budget(&mut results, max);
    } else {
        results.truncate(max);
    }
    if !sites.is_empty() {
        super::warn_site_drops(&sites.join(","), dropped);
    }
    Ok(ProviderSuccess {
        results,
        site_drops: dropped,
        reported_cost_micro_usd: None,
    })
}

fn is_plain_normalized_candidate(input: &str) -> bool {
    let mut prev_space = false;
    input.bytes().all(|b| match b {
        b'<' | b'&' | b'\t' | b'\n' | b'\r' | 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f => {
            false
        }
        b' ' => !std::mem::replace(&mut prev_space, true),
        _ => {
            prev_space = false;
            true
        }
    })
}

pub(crate) fn clean_html_text(input: &str) -> String {
    if is_plain_normalized_candidate(input) {
        let trimmed = input.trim();
        if !trimmed.chars().any(|c| c != ' ' && c.is_whitespace()) {
            return trimmed.to_string();
        }
    }
    clean_html_text_via_html5ever(input)
}

fn clean_html_text_via_html5ever(input: &str) -> String {
    collapse_whitespace(
        &Html::parse_fragment(input)
            .root_element()
            .text()
            .collect::<String>(),
    )
}

pub(crate) fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn parse_ddg_html(html: &str, max: usize) -> Result<Vec<SearchResult>> {
    let doc = Html::parse_document(html);
    let mut results = Vec::new();
    for (element, _) in doc
        .elements()
        .filter(|(_, el)| el.has_class("result__body") || el.has_class("web-result__body"))
    {
        if results.len() >= max {
            break;
        }
        let Some((title_node, title_el)) = element.elements().find(|&(n, el)| {
            el.has_class("result__a")
                || (el.name() == "a" && has_ancestor_class(n, "result__title"))
        }) else {
            continue;
        };
        let title = collapse_whitespace(&title_node.text().collect::<String>());
        let url = clean_ddg_url(title_el.attr("href").unwrap_or("").trim());
        if title.is_empty() || url.is_empty() || is_internal_ddg_url(&url) {
            continue;
        }
        let snippet = element
            .elements()
            .find(|(_, el)| el.has_class("result__snippet"))
            .map(|(node, _)| collapse_whitespace(&node.text().collect::<String>()))
            .unwrap_or_default();
        results.push(SearchResult {
            title,
            url,
            snippet,
            published_date: None,
            extra_snippets: Vec::new(),
            alternate_urls: Vec::new(),
            is_image: false,
            note: None,
        });
    }
    Ok(results)
}

pub fn clean_ddg_url(href: &str) -> String {
    if let Some(pos) = href.find("uddg=") {
        let encoded = &href[pos + 5..];
        let end = encoded.find('&').unwrap_or(encoded.len());
        if let Ok(decoded) = crate::extract::url::percent_decode(&encoded[..end]) {
            return decoded.into_owned();
        }
    }
    href.to_string()
}

fn is_internal_ddg_url(url: &str) -> bool {
    if url.starts_with('/') {
        return true;
    }
    url::Url::parse(url)
        .ok()
        .and_then(|p| {
            p.host_str()
                .map(|h| h.eq_ignore_ascii_case("duckduckgo.com") || h.ends_with(".duckduckgo.com"))
        })
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firecrawl_parses_v2_and_legacy_shapes() {
        let v2 = r#"{"success":true,"data":{"web":[{"url":" https://a.example/ ","title":"A &amp; B","description":"desc"},{"url":""},{"url":"https://b.example/"}]}}"#;
        let results = parse_firecrawl_json(v2, 10).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://a.example/");
        assert_eq!(results[0].title, "A & B");
        assert_eq!(results[1].title, "https://b.example/");
        let legacy = r#"{"success":true,"data":[{"url":"https://c.example/","title":"C","description":"d"}]}"#;
        assert_eq!(
            parse_firecrawl_json(legacy, 10).unwrap()[0].url,
            "https://c.example/"
        );
        assert!(
            parse_firecrawl_json(r#"{"success":true,"data":{"web":[]}}"#, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn parallel_parses_v1_excerpts_dates_and_fallback_titles() {
        let raw = r#"{
            "search_id": "search_123",
            "session_id": "session_123",
            "results": [
                {
                    "url": " https://docs.example.org/guide ",
                    "title": "Guide &amp; Reference",
                    "publish_date": "2026-07-15",
                    "excerpts": ["  ", "Primary excerpt", "Second excerpt", "Third excerpt"]
                },
                {"url": "", "title": "Drop me", "excerpts": ["unused"]},
                {
                    "url": "https://untitled.example.org/page",
                    "title": null,
                    "publish_date": null,
                    "excerpts": ["Only excerpt"]
                }
            ]
        }"#;
        let compact = parse_parallel_json(raw, 10, false).unwrap();
        assert_eq!(compact.len(), 2);
        assert_eq!(compact[0].url, "https://docs.example.org/guide");
        assert_eq!(compact[0].title, "Guide & Reference");
        assert_eq!(compact[0].published_date.as_deref(), Some("2026-07-15"));
        assert_eq!(compact[0].snippet, "Primary excerpt");
        assert!(compact[0].extra_snippets.is_empty());
        assert_eq!(compact[1].title, "https://untitled.example.org/page");
        assert_eq!(compact[1].snippet, "Only excerpt");

        let expanded = parse_parallel_json(raw, 10, true).unwrap();
        assert_eq!(
            expanded[0].extra_snippets,
            vec!["Second excerpt", "Third excerpt"]
        );
        assert!(parse_parallel_json(
            r#"{"search_id":"s","session_id":"x","results":[]}"#,
            10,
            false
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn parallel_query_fields_avoid_duplicate_objective_and_split_long_queries() {
        let (objective, queries) = parallel_query_fields("tokio async runtime");
        assert_eq!(objective, None);
        assert_eq!(queries, vec!["tokio async runtime"]);

        let long = "rust ".repeat(60).trim().to_string();
        assert!(long.len() > 200);
        let (objective, queries) = parallel_query_fields(&long);
        assert_eq!(objective.as_deref(), Some(long.as_str()));
        assert_eq!(queries.len(), 1);
        assert!(queries[0].chars().count() <= 200);
        assert_ne!(objective.as_deref(), Some(queries[0].as_str()));
    }

    #[test]
    fn parallel_source_policy_respects_mode_paths_ports_and_cap() {
        let opts = SearchOptions {
            site: Some("docs.python.org/3,wikipedia.org".to_string()),
            exclude_site: Some("youtube.com/shorts,reddit.com".to_string()),
            ..Default::default()
        };
        let (fast_q, fast_inc, fast_exc) = parallel_source_policy("asyncio tasks", &opts, "fast");
        assert_eq!(fast_q, "asyncio tasks");
        assert_eq!(
            fast_inc.as_deref(),
            Some(&["docs.python.org/3".to_string(), "wikipedia.org".to_string()][..])
        );
        assert_eq!(
            fast_exc.as_deref(),
            Some(&["youtube.com/shorts".to_string(), "reddit.com".to_string()][..])
        );

        let (turbo_q, turbo_inc, turbo_exc) =
            parallel_source_policy("asyncio tasks", &opts, "turbo");
        assert!(turbo_q.contains("site:docs.python.org/3"));
        assert_eq!(
            turbo_inc.as_deref(),
            Some(&["docs.python.org".to_string(), "wikipedia.org".to_string()][..])
        );
        assert_eq!(turbo_exc.as_deref(), Some(&["reddit.com".to_string()][..]));

        let port_opts = SearchOptions {
            site: Some("localhost:8080/docs,docs.rs".to_string()),
            ..Default::default()
        };
        let (port_q, port_inc, _) = parallel_source_policy("hello", &port_opts, "fast");
        assert!(port_q.contains("site:localhost:8080/docs"));
        assert_eq!(port_inc.as_deref(), Some(&["docs.rs".to_string()][..]));
    }

    #[test]
    fn published_dates_preserve_calendar_day_and_unrecognized_labels() {
        for raw in [
            "Nov 12, 2026",
            "12 Nov 2026",
            "November 12, 2026",
            "Thu, 12 Nov 2026 23:45:00 -0700",
            "2026-11-12T15:00:00Z",
        ] {
            assert_eq!(
                normalize_published_date(Some(raw)).as_deref(),
                Some("2026-11-12")
            );
        }
        for raw in [
            "2025-02-31T15:00:00Z",
            "0000-01-01T00:00:00Z",
            "12 Nov 0000",
            "12 Nov 2026 nonsense:time bogus",
            "12 Nov 2026 24:00 UTC",
            "12 Nov 2026 12:03 +2460",
            "12 Nov 2026 12:03 bogus",
            "3 days ago",
            "Feb 29, 2025",
            "Nov 12, 2026 update",
        ] {
            assert_eq!(normalize_published_date(Some(raw)).as_deref(), Some(raw));
        }
    }

    #[test]
    fn dedup_destinations_before_spending_a_read_slot() {
        let url = "https://example.org/manual/a?view=1";
        for repeat in [url, "https://example.org/manual/a?view=1#policy"] {
            let payload = serde_json::json!({"results": [
                {"title":"Booking", "url":url, "content":"Studio policy."},
                {"title":"Booking", "url":repeat, "content":"Studio policy."},
                {"title":"Booking", "url":"https://example.org/manual/a?view=2", "content":"Studio policy."}
            ]}).to_string();
            let sites = vec!["example.org/manual".to_string()];
            let read = parse_searxng_json(&payload, 2, &sites, &[], None, true).unwrap();
            assert_eq!(read.results.len(), 2);
            assert_eq!(read.results[0].url, url);
            assert_eq!(read.results[1].url, "https://example.org/manual/a?view=2");
            let links = parse_searxng_json(&payload, 2, &[], &[], None, false).unwrap();
            assert_eq!(links.results[1].url, repeat);
        }
    }

    #[test]
    fn clean_html_text_fast_path_matches_html5ever() {
        let cases = [
            "",
            "   ",
            "Plain title",
            "  Leading and trailing  ",
            "café latte — résumé",
            "a > b",
            "a < b",
            "a &amp; b",
            "<b>bold</b> text",
            "two  spaces",
            "tab\there",
            "new\nline",
            "cr\r\nline",
            "nbsp\u{00a0}here",
            "em\u{2003}space",
            "nul\0byte",
            "bell\x07char",
            "del\x7fchar",
            "form\x0cfeed",
        ];
        for input in cases {
            assert_eq!(
                clean_html_text(input),
                clean_html_text_via_html5ever(input),
                "mismatch for {input:?}"
            );
        }
    }

    #[test]
    fn local_focus_is_never_serialized_into_parallel_request_payload() {
        let plan = crate::arguments::search::SearchArguments::validate(
            serde_json::from_value(serde_json::json!({
                "query": "rust async cancellation",
                "read_bytes": 2000,
                "focus": "SECRET_LOCAL_FOCUS_9911"
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            plan.read.as_ref().and_then(|r| r.focus.as_deref()),
            Some("SECRET_LOCAL_FOCUS_9911")
        );
        let payload = parallel_request_payload(
            &plan.query,
            &plan.options,
            plan.options.limit.as_usize(),
            "fast",
            1_796_083_200,
        );
        let wire = payload.to_string();
        assert!(!wire.contains("SECRET_LOCAL_FOCUS_9911"), "{wire}");
        assert!(payload.get("objective").is_none(), "{wire}");
        assert_eq!(
            payload["search_queries"],
            serde_json::json!(["rust async cancellation"])
        );
    }

    #[test]
    fn exa_parses_reported_cost_dollars_and_rejects_invalid_values() {
        let with_cost = r#"{
            "results": [{"title": "Rust", "url": "https://rust-lang.org", "highlights": ["fast"]}],
            "costDollars": {"total": 0.005, "search": {"neural": 0.005}}
        }"#;
        let parsed = parse_exa_response(with_cost, 5, false).unwrap();
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.reported_cost_micro_usd, Some(5_000));

        let fractional = r#"{"results": [], "costDollars": {"total": 0.0045}}"#;
        assert_eq!(
            parse_exa_response(fractional, 5, false)
                .unwrap()
                .reported_cost_micro_usd,
            Some(4_500)
        );

        let zero = r#"{"results": [], "costDollars": {"total": 0.0}}"#;
        assert_eq!(
            parse_exa_response(zero, 5, false)
                .unwrap()
                .reported_cost_micro_usd,
            Some(0)
        );

        let absent = r#"{"results": []}"#;
        assert_eq!(
            parse_exa_response(absent, 5, false)
                .unwrap()
                .reported_cost_micro_usd,
            None
        );

        for invalid in [
            r#"{"results": [], "costDollars": {"total": -0.01}}"#,
            r#"{"results": [], "costDollars": {"total": 1000.0}}"#,
        ] {
            assert_eq!(
                parse_exa_response(invalid, 5, false)
                    .unwrap()
                    .reported_cost_micro_usd,
                None,
                "invalid cost should be ignored: {invalid}"
            );
        }
    }

    #[test]
    fn provider_error_detail_extracts_clean_messages_and_redacts_secrets() {
        assert_eq!(
            extract_provider_error_detail(r#"{"message":"Query\n\tfailed","statusCode":400}"#)
                .as_deref(),
            Some("Query failed")
        );
        assert_eq!(
            extract_provider_error_detail(r#"{"error":{"message":"Invalid query syntax"}}"#)
                .as_deref(),
            Some("Invalid query syntax")
        );
        assert_eq!(
            extract_provider_error_detail(r#"{"detail":"limit must be <= 20"}"#).as_deref(),
            Some("limit must be <= 20")
        );
        // Secret-shaped strings and non-JSON bodies are ignored.
        assert_eq!(
            extract_provider_error_detail(r#"{"message":"Invalid Bearer sk-12345"}"#),
            None
        );
        assert_eq!(
            extract_provider_error_detail("<html>Bad Request</html>"),
            None
        );
        // Long messages are bounded to 160 chars.
        let long = serde_json::json!({"message": "x".repeat(300)}).to_string();
        let extracted = extract_provider_error_detail(&long).unwrap();
        assert_eq!(extracted.chars().count(), 160);
        assert!(extracted.ends_with('…'));
    }
}
