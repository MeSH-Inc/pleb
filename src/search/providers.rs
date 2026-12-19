use crate::extract::html_tree::{has_ancestor_class, Html};
use crate::transport::http1::header::{CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER};
use crate::transport::http1::Http1Client;
use anyhow::Result;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

use crate::context::{RuntimeContext, SearchRedirectError};

use super::budget::{parse_brave_rate_headers, BudgetSnapshot};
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
}

impl ProviderFailure {
    fn new(status: Option<u16>, cooldown_secs: u64, message: String) -> Self {
        Self {
            status,
            cooldown_secs,
            message,
            timed_out: false,
        }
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
    /// Remaining credits reported by the response itself (Brave headers).
    pub observed_budget: Option<BudgetSnapshot>,
}

impl ProviderSuccess {
    pub(super) fn new(results: Vec<SearchResult>) -> Self {
        Self {
            results,
            site_drops: 0,
            observed_budget: None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum SearchHttpTransport {
    Local(Http1Client),
    #[cfg(unix)]
    Daemon {
        state_dir: PathBuf,
        idle_timeout: Duration,
        verbose: bool,
        daemon_executable: Option<PathBuf>,
    },
}

impl SearchHttpTransport {
    pub(crate) fn from_context(ctx: &RuntimeContext) -> Result<Self> {
        #[cfg(unix)]
        if ctx.config.use_daemon && !ctx.config.proxy.is_active() && !ctx.is_authenticated() {
            return Ok(Self::Daemon {
                state_dir: ctx.config.state_dir.clone(),
                idle_timeout: ctx.config.daemon_idle_timeout,
                verbose: ctx.config.verbose,
                daemon_executable: ctx.config.daemon_executable.clone(),
            });
        }
        Ok(Self::Local(ctx.http_client()?))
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

pub(crate) async fn execute_provider_request(
    transport: &SearchHttpTransport,
    provider: ConcreteProvider,
    spec: SearchRequestSpec,
    now_secs: u64,
) -> Result<(String, Option<BudgetSnapshot>), ProviderFailure> {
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

    #[cfg(unix)]
    if let SearchHttpTransport::Daemon {
        state_dir,
        idle_timeout,
        verbose,
        daemon_executable,
    } = transport
    {
        let resp = crate::daemon::daemon_search_http(
            state_dir,
            spec.method,
            &spec.url,
            spec.headers,
            &spec.body,
            spec.timeout,
            MAX_SEARCH_RESPONSE_BYTES,
            *idle_timeout,
            *verbose,
            daemon_executable.as_deref(),
        )
        .await
        .map_err(|err| {
            let kind = crate::transport::transport_error_kind(&err);
            if kind == Some(crate::transport::TransportErrorKind::ResponseTooLarge) {
                oversized(None)
            } else {
                ProviderFailure::new(
                    None,
                    60,
                    format!("{} search request failed: {err}", provider.as_str()),
                )
                .with_timed_out(kind == Some(crate::transport::TransportErrorKind::Timeout))
            }
        })?;

        let status_code = resp.status_code;
        let header = |needle: &str| {
            resp.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(needle))
                .map(|(_, v)| v.as_str())
        };
        if (200..300).contains(&status_code) {
            let observed_budget = if provider == ConcreteProvider::Brave {
                parse_brave_rate_headers(
                    header("x-ratelimit-limit"),
                    header("x-ratelimit-remaining"),
                    header("x-ratelimit-reset"),
                    now_secs,
                )
            } else {
                None
            };
            let body = String::from_utf8(resp.body)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
            return Ok((body, observed_budget));
        }

        if status_code == 400 && reports_exhausted_credits(&String::from_utf8_lossy(&resp.body)) {
            return Err(ProviderFailure::new(
                Some(402),
                86_400,
                format!(
                    "{} search credits exhausted (HTTP 400 naming credits or quota)",
                    provider.as_str()
                ),
            ));
        }
        let content_type = resp.content_type.map(|s| s.to_ascii_lowercase());
        return Err(classify_http_failure(
            provider,
            status_code,
            header(RETRY_AFTER),
            content_type.as_deref(),
            now_secs,
        ));
    }

    let SearchHttpTransport::Local(client) = transport else {
        unreachable!("handled daemon branch above")
    };
    let mut request = if spec.method == "POST" {
        client.post(&spec.url)
    } else {
        client.get(&spec.url)
    };
    request = request.timeout(spec.timeout);
    for (name, value) in spec.headers {
        request = request.header(name, value);
    }
    if !spec.body.is_empty() {
        request = request.body(spec.body);
    }

    let mut resp = request.send().await.map_err(|err| {
        let timed_out = err.is_timeout();
        let err = anyhow::Error::new(err.without_url());
        let detail = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<SearchRedirectError>())
            .map_or_else(|| err.to_string(), ToString::to_string);
        ProviderFailure::new(
            None,
            60,
            format!("{} search request failed: {detail}", provider.as_str()),
        )
        .with_timed_out(timed_out)
    })?;

    let status = resp.status();
    let status_code = status.as_u16();
    if status.is_success() {
        let observed_budget = if provider == ConcreteProvider::Brave {
            let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
            parse_brave_rate_headers(
                header("x-ratelimit-limit"),
                header("x-ratelimit-remaining"),
                header("x-ratelimit-reset"),
                now_secs,
            )
        } else {
            None
        };
        let is_encoded = crate::transport::encoding::parse_content_encodings(resp.headers())
            .ok()
            .flatten()
            .is_some();
        if !is_encoded
            && resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
                .is_some_and(|length| length > MAX_SEARCH_RESPONSE_BYTES as u64)
        {
            return Err(oversized(Some(status_code)));
        }
        let body = crate::transport::encoding::read_http1_body_bounded(
            &mut resp,
            MAX_SEARCH_RESPONSE_BYTES,
        )
        .await
        .map_err(|err| match err {
            crate::transport::encoding::BodyReadError::TooLarge { .. } => {
                oversized(Some(status_code))
            }
            crate::transport::encoding::BodyReadError::Transport(err) => {
                let timed_out = err.is_timeout();
                ProviderFailure::new(
                    Some(status_code),
                    60,
                    format!(
                        "{} search body read failed: {}",
                        provider.as_str(),
                        err.without_url()
                    ),
                )
                .with_timed_out(timed_out)
            }
            crate::transport::encoding::BodyReadError::Decode(msg)
            | crate::transport::encoding::BodyReadError::UnsupportedEncoding(msg) => {
                ProviderFailure::new(
                    Some(status_code),
                    60,
                    format!("{} search body read failed: {msg}", provider.as_str()),
                )
            }
        })?;
        let body = String::from_utf8(body)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
        return Ok((body, observed_budget));
    }

    let retry_after = resp
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase());

    // Some providers report spent credits as a plain 400 with the reason in the body. Read a
    // small bounded prefix so such a key is benched like any other exhausted one instead of
    // being retried first on every query.
    if status_code == 400 {
        if let Ok(body) =
            crate::transport::encoding::read_http1_body_bounded(&mut resp, ERROR_BODY_PEEK_BYTES)
                .await
        {
            if reports_exhausted_credits(&String::from_utf8_lossy(&body)) {
                return Err(ProviderFailure::new(
                    Some(402),
                    86_400,
                    format!(
                        "{} search credits exhausted (HTTP 400 naming credits or quota)",
                        provider.as_str()
                    ),
                ));
            }
        }
    }

    Err(classify_http_failure(
        provider,
        status_code,
        retry_after.as_deref(),
        content_type.as_deref(),
        now_secs,
    ))
}

const ERROR_BODY_PEEK_BYTES: usize = 8 * 1024;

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
    now_secs: u64,
) -> ProviderFailure {
    match status_code {
        429 => {
            let cooldown_secs = retry_after
                .and_then(|raw| parse_retry_after(raw, now_secs))
                .unwrap_or(15);
            ProviderFailure::new(
                Some(429),
                cooldown_secs,
                format!("{} search rate-limited (HTTP 429)", provider.as_str()),
            )
        }
        401 | 402 | 403 | 432 | 433 => {
            if provider == ConcreteProvider::Searxng {
                ProviderFailure::new(
                    Some(status_code),
                    300,
                    format!(
                        "searxng search rejected (HTTP {status_code}; verify format=json is enabled)"
                    ),
                )
            } else if status_code == 403 && content_type.is_some_and(|ct| !ct.contains("json")) {
                ProviderFailure::new(
                    Some(403),
                    300,
                    format!("{} search blocked by WAF (HTTP 403)", provider.as_str()),
                )
            } else {
                ProviderFailure::new(
                    Some(status_code),
                    86_400,
                    format!(
                        "{} search authentication/quota failed (HTTP {status_code})",
                        provider.as_str()
                    ),
                )
            }
        }
        500..=599 | 408 => ProviderFailure::new(
            Some(status_code),
            60,
            format!("{} search failed (HTTP {status_code})", provider.as_str()),
        )
        .with_timed_out(matches!(status_code, 408 | 504)),
        400 | 404 | 422 => ProviderFailure::new(
            Some(status_code),
            0,
            format!(
                "{} search rejected query (HTTP {status_code})",
                provider.as_str()
            ),
        ),
        _ => ProviderFailure::new(
            Some(status_code),
            0,
            format!("{} search failed (HTTP {status_code})", provider.as_str()),
        ),
    }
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
    let include_domains = if sites.is_empty() {
        None
    } else {
        let mut hosts = Vec::new();
        for site in &sites {
            let host = site.split('/').next().unwrap_or_default();
            if !host.is_empty() && !hosts.iter().any(|h: &String| h.eq_ignore_ascii_case(host)) {
                hosts.push(host.to_string());
            }
        }
        (!hosts.is_empty()).then_some(hosts)
    };
    let query_text = if has_path {
        build_effective_query(raw_query, options.site.as_deref())
    } else {
        raw_query.trim().to_string()
    };

    // Only pass host-only exclusions to provider APIs; path-scoped exclusions stay in the
    // exact post-filter so sibling paths on the same host are never over-dropped.
    let excludes = exclude_site_constraints(raw_query, options.exclude_site.as_deref());
    let exclude_hosts: Vec<String> = excludes
        .into_iter()
        .filter(|entry| !entry.contains('/'))
        .collect();
    let exclude_domains = (!exclude_hosts.is_empty()).then_some(exclude_hosts);

    (query_text, include_domains, exclude_domains)
}

fn effective_after_date(
    freshness: Option<Freshness>,
    after: Option<&str>,
    now_secs: u64,
) -> Option<String> {
    match (freshness, after) {
        (None, None) => None,
        (None, Some(date)) => Some(date.to_string()),
        (Some(f), Some(date)) => {
            let freshness_day = &exa_start_published_date(f, now_secs)[..10];
            Some(date.max(freshness_day).to_string())
        }
        (Some(_), None) => None,
    }
}

fn effective_exa_start_published_date(
    freshness: Option<Freshness>,
    after: Option<&str>,
    now_secs: u64,
) -> Option<String> {
    let from_freshness = freshness.map(|f| exa_start_published_date(f, now_secs));
    let from_after = after.map(|date| format!("{date}T00:00:00.000Z"));
    match (from_freshness, from_after) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn parse_failure(provider: ConcreteProvider, err: anyhow::Error) -> ProviderFailure {
    ProviderFailure::new(
        Some(200),
        60,
        format!("{} search response parse failed: {err}", provider.as_str()),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_json_provider(
    transport: &SearchHttpTransport,
    timeout: Duration,
    provider: ConcreteProvider,
    secret: &str,
    raw_query: &str,
    limit: usize,
    options: &SearchOptions,
    endpoints: &ProviderEndpoints,
) -> Result<ProviderSuccess, ProviderFailure> {
    let now_secs = now_epoch_secs();
    let effective_query = build_filtered_query(
        raw_query,
        options.site.as_deref(),
        options.exclude_site.as_deref(),
        options.after.as_deref(),
    );

    if provider == ConcreteProvider::Brave {
        return search_brave(
            transport,
            timeout,
            &endpoints.brave_url,
            &effective_query,
            limit,
            secret,
            options,
            now_secs,
        )
        .await;
    }
    let results = match provider {
        ConcreteProvider::Brave => unreachable!("brave is dispatched above"),
        ConcreteProvider::Tavily => {
            search_tavily(
                transport,
                timeout,
                &endpoints.tavily_url,
                raw_query,
                limit,
                secret,
                options,
                now_secs,
            )
            .await
        }
        ConcreteProvider::Serper => {
            search_serper(
                transport,
                timeout,
                &endpoints.serper_url,
                &effective_query,
                limit,
                secret,
                options,
                now_secs,
            )
            .await
        }
        ConcreteProvider::Exa => {
            search_exa(
                transport,
                timeout,
                &endpoints.exa_url,
                raw_query,
                limit,
                secret,
                options,
                now_secs,
            )
            .await
        }
        ConcreteProvider::Searxng => {
            return search_searxng(
                transport,
                timeout,
                secret,
                raw_query,
                &effective_query,
                limit,
                options,
                now_secs,
            )
            .await
        }
        ConcreteProvider::Firecrawl => {
            search_firecrawl(
                transport,
                timeout,
                &endpoints.firecrawl_url,
                &effective_query,
                limit,
                secret,
                options,
                now_secs,
            )
            .await
        }
        ConcreteProvider::DuckDuckGo => Err(ProviderFailure::new(
            None,
            0,
            "duckduckgo must be dispatched via TransportClient".to_string(),
        )),
    }?;
    Ok(ProviderSuccess::new(results))
}

#[allow(clippy::too_many_arguments)]
async fn search_brave(
    transport: &SearchHttpTransport,
    timeout: Duration,
    endpoint: &str,
    effective_query: &str,
    limit: usize,
    api_key: &str,
    options: &SearchOptions,
    now_secs: u64,
) -> Result<ProviderSuccess, ProviderFailure> {
    let encoded = crate::extract::url::percent_encode(effective_query);
    let mut url = format!("{endpoint}?count={limit}&q={encoded}");
    if let Some(f) = options.freshness {
        url.push_str("&freshness=");
        url.push_str(f.brave_param());
    }
    if options.extra_snippets {
        url.push_str("&extra_snippets=true");
    }

    let req = SearchRequestSpec::get(url, timeout)
        .header("X-Subscription-Token", api_key)
        .header("Accept", "application/json");
    let (body, observed_budget) =
        execute_provider_request(transport, ConcreteProvider::Brave, req, now_secs).await?;
    let results = parse_brave_json(&body, limit, options.extra_snippets)
        .map_err(|err| parse_failure(ConcreteProvider::Brave, err))?;
    Ok(ProviderSuccess {
        results,
        site_drops: 0,
        observed_budget,
    })
}

#[derive(Serialize)]
struct TavilyRequest<'a> {
    query: &'a str,
    max_results: usize,
    search_depth: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunks_per_source: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_range: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exclude_domains: Option<Vec<String>>,
}

#[allow(clippy::too_many_arguments)]
async fn search_tavily(
    transport: &SearchHttpTransport,
    timeout: Duration,
    endpoint: &str,
    raw_query: &str,
    limit: usize,
    api_key: &str,
    options: &SearchOptions,
    now_secs: u64,
) -> Result<Vec<SearchResult>, ProviderFailure> {
    let (query_text, include_domains, exclude_domains) = site_query_and_domains(raw_query, options);
    let start_date = effective_after_date(options.freshness, options.after.as_deref(), now_secs);
    let time_range = if start_date.is_some() {
        None
    } else {
        options.freshness.map(Freshness::time_range_param)
    };

    let payload = TavilyRequest {
        query: &query_text,
        max_results: limit,
        search_depth: if options.extra_snippets {
            "advanced"
        } else {
            "basic"
        },
        chunks_per_source: options.extra_snippets.then_some(3),
        time_range,
        start_date,
        include_domains,
        exclude_domains,
    };

    let body_bytes = serde_json::to_vec(&payload)
        .map_err(|err| parse_failure(ConcreteProvider::Tavily, err.into()))?;
    let req = SearchRequestSpec::post(endpoint, timeout, body_bytes)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .header(CONTENT_TYPE, "application/json");
    let (body, _) =
        execute_provider_request(transport, ConcreteProvider::Tavily, req, now_secs).await?;
    parse_tavily_json(&body, limit, options.extra_snippets)
        .map_err(|err| parse_failure(ConcreteProvider::Tavily, err))
}

#[derive(Serialize)]
struct SerperRequest<'a> {
    q: &'a str,
    num: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    tbs: Option<&'static str>,
}

#[allow(clippy::too_many_arguments)]
async fn search_serper(
    transport: &SearchHttpTransport,
    timeout: Duration,
    endpoint: &str,
    effective_query: &str,
    limit: usize,
    api_key: &str,
    options: &SearchOptions,
    now_secs: u64,
) -> Result<Vec<SearchResult>, ProviderFailure> {
    let payload = SerperRequest {
        q: effective_query,
        num: limit,
        tbs: options.freshness.map(Freshness::serper_tbs),
    };

    let body_bytes = serde_json::to_vec(&payload)
        .map_err(|err| parse_failure(ConcreteProvider::Serper, err.into()))?;
    let req = SearchRequestSpec::post(endpoint, timeout, body_bytes)
        .header("X-API-KEY", api_key)
        .header("Accept", "application/json")
        .header(CONTENT_TYPE, "application/json");
    let (body, _) =
        execute_provider_request(transport, ConcreteProvider::Serper, req, now_secs).await?;
    parse_serper_json(&body, limit, options.extra_snippets)
        .map_err(|err| parse_failure(ConcreteProvider::Serper, err))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExaHighlightsConfig {
    max_characters: usize,
}

#[derive(Serialize)]
struct ExaContentsConfig {
    highlights: ExaHighlightsConfig,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExaRequest<'a> {
    query: &'a str,
    #[serde(rename = "type")]
    search_type: &'static str,
    num_results: usize,
    contents: ExaContentsConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_published_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exclude_domains: Option<Vec<String>>,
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

#[allow(clippy::too_many_arguments)]
async fn search_exa(
    transport: &SearchHttpTransport,
    timeout: Duration,
    endpoint: &str,
    raw_query: &str,
    limit: usize,
    api_key: &str,
    options: &SearchOptions,
    now_secs: u64,
) -> Result<Vec<SearchResult>, ProviderFailure> {
    let (query_text, include_domains, exclude_domains) = site_query_and_domains(raw_query, options);

    let payload = ExaRequest {
        query: &query_text,
        search_type: exa_search_type(),
        num_results: limit,
        contents: ExaContentsConfig {
            highlights: ExaHighlightsConfig {
                max_characters: if options.extra_snippets { 1200 } else { 400 },
            },
        },
        start_published_date: effective_exa_start_published_date(
            options.freshness,
            options.after.as_deref(),
            now_secs,
        ),
        include_domains,
        exclude_domains,
    };

    let body_bytes = serde_json::to_vec(&payload)
        .map_err(|err| parse_failure(ConcreteProvider::Exa, err.into()))?;
    let req = SearchRequestSpec::post(endpoint, timeout, body_bytes)
        .header("x-api-key", api_key)
        .header("Accept", "application/json")
        .header(CONTENT_TYPE, "application/json");
    let (body, _) =
        execute_provider_request(transport, ConcreteProvider::Exa, req, now_secs).await?;
    parse_exa_json(&body, limit, options.extra_snippets)
        .map_err(|err| parse_failure(ConcreteProvider::Exa, err))
}

#[derive(Serialize)]
struct FirecrawlSource {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tbs: Option<&'static str>,
}

#[derive(Serialize)]
struct FirecrawlRequest<'a> {
    query: &'a str,
    limit: usize,
    sources: [FirecrawlSource; 1],
    enrichment: bool,
}

/// Firecrawl search without `scrapeOptions`: pleb fetches pages itself, so a search costs only
/// the base search credits (docs/34).
#[allow(clippy::too_many_arguments)]
async fn search_firecrawl(
    transport: &SearchHttpTransport,
    timeout: Duration,
    endpoint: &str,
    effective_query: &str,
    limit: usize,
    api_key: &str,
    options: &SearchOptions,
    now_secs: u64,
) -> Result<Vec<SearchResult>, ProviderFailure> {
    let payload = FirecrawlRequest {
        query: effective_query,
        limit,
        sources: [FirecrawlSource {
            kind: "web",
            tbs: options.freshness.map(Freshness::serper_tbs),
        }],
        enrichment: false,
    };
    let body_bytes = serde_json::to_vec(&payload)
        .map_err(|err| parse_failure(ConcreteProvider::Firecrawl, err.into()))?;
    let req = SearchRequestSpec::post(endpoint, timeout, body_bytes)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .header(CONTENT_TYPE, "application/json");
    let (body, _) =
        execute_provider_request(transport, ConcreteProvider::Firecrawl, req, now_secs).await?;
    parse_firecrawl_json(&body, limit)
        .map_err(|err| parse_failure(ConcreteProvider::Firecrawl, err))
}

#[derive(Deserialize)]
struct FirecrawlPayload {
    #[serde(default)]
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

#[derive(Deserialize)]
struct FirecrawlResult {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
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
            let url = r.url.trim().to_string();
            if url.is_empty() {
                return None;
            }
            let title = clean_html_text(r.title.as_deref().unwrap_or_default());
            Some(SearchResult {
                title: if title.is_empty() { url.clone() } else { title },
                url,
                snippet: clean_html_text(r.description.as_deref().unwrap_or_default()),
                published_date: None,
                extra_snippets: Vec::new(),
                alternate_urls: Vec::new(),
            })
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

#[allow(clippy::too_many_arguments)]
async fn search_searxng(
    transport: &SearchHttpTransport,
    timeout: Duration,
    base_url: &str,
    raw_query: &str,
    effective_query: &str,
    limit: usize,
    options: &SearchOptions,
    now_secs: u64,
) -> Result<ProviderSuccess, ProviderFailure> {
    let url = build_searxng_search_url(base_url, effective_query, options.freshness);
    let req = SearchRequestSpec::get(url, timeout).header("Accept", "application/json");
    let (body, _) =
        execute_provider_request(transport, ConcreteProvider::Searxng, req, now_secs).await?;
    let sites = site_constraints(raw_query, options.site.as_deref());
    let exclude_sites = exclude_site_constraints(raw_query, options.exclude_site.as_deref());
    parse_searxng_json(
        &body,
        limit,
        &sites,
        &exclude_sites,
        options.after.as_deref(),
        options.read_results,
    )
    .map_err(|err| parse_failure(ConcreteProvider::Searxng, err))
}

pub(crate) async fn search_ddg(
    ctx: &RuntimeContext,
    endpoint: &str,
    effective_query: &str,
    limit: usize,
    freshness: Option<Freshness>,
) -> Result<Vec<SearchResult>, ProviderFailure> {
    let encoded = crate::extract::url::percent_encode(effective_query);
    let mut search_url = format!("{endpoint}?q={encoded}");
    if let Some(f) = freshness {
        search_url.push_str("&df=");
        search_url.push_str(f.ddg_param());
    }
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
            ProviderFailure::new(None, 60, format!("duckduckgo search request failed: {err}"))
                .with_timed_out(timed_out)
        })?;

    if resp.status == 202 || resp.status == 429 {
        return Err(ProviderFailure::new(
            Some(resp.status),
            15,
            format!("duckduckgo search rate-limited (HTTP {})", resp.status),
        ));
    }
    if resp.status >= 400 {
        let cooldown_secs = if matches!(resp.status, 400 | 404 | 422) {
            0
        } else {
            60
        };
        return Err(ProviderFailure::new(
            Some(resp.status),
            cooldown_secs,
            format!("duckduckgo search failed (HTTP {})", resp.status),
        )
        .with_timed_out(matches!(resp.status, 408 | 504)));
    }

    let body = resp.text();
    let results = parse_ddg_html(&body, limit).map_err(|err| {
        ProviderFailure::new(
            Some(resp.status),
            60,
            format!("duckduckgo search parse failed: {err}"),
        )
    })?;

    if results.is_empty() && is_ddg_challenge_body(&body) {
        return Err(ProviderFailure::new(
            Some(resp.status),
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
    web: Option<BraveWebBlock>,
}

#[derive(Deserialize)]
struct BraveWebBlock {
    #[serde(default)]
    results: Vec<BraveWebResult>,
}

pub(crate) fn calendar_date(year: i64, month: u32, day: u32) -> bool {
    (1..=9999).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && super::civil_from_days(super::days_from_civil(year, month, day)) == (year, month, day)
}

fn valid_rfc_time(time: &str, zone: &str) -> bool {
    let pair = |s: &str, limit: u8| {
        s.len() == 2
            && s.bytes().all(|b| b.is_ascii_digit())
            && s.parse::<u8>().is_ok_and(|n| n < limit)
    };
    let mut parts = time.split(':');
    if !parts.next().is_some_and(|h| pair(h, 24))
        || !parts.next().is_some_and(|m| pair(m, 60))
        || parts.next().is_some_and(|s| !pair(s, 60))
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
        && pair(&zone[1..3], 24)
        && pair(&zone[3..], 60))
}

pub(crate) fn english_month(month: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(month) || m[..3].eq_ignore_ascii_case(month))
        .map(|index| index as u32 + 1)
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
    let month = english_month(month)?;
    let year = year.parse::<i64>().ok()?;
    let day = day.parse::<u32>().ok()?;
    if !calendar_date(year, month, day) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn normalize_published_date(raw: Option<&str>) -> Option<String> {
    let cleaned = clean_html_text(raw?);
    if cleaned.is_empty() {
        return None;
    }
    if let Some(day) = cleaned.get(..10) {
        if super::is_iso_date(day)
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

#[derive(Deserialize)]
struct BraveWebResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    page_age: Option<String>,
    #[serde(default)]
    age: Option<String>,
    #[serde(default)]
    extra_snippets: Vec<String>,
}

pub fn parse_brave_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: BraveApiPayload = serde_json::from_str(json_str)?;
    let raw_results = payload.web.map(|w| w.results).unwrap_or_default();

    let results = raw_results
        .into_iter()
        .filter_map(|r| {
            let title = clean_html_text(&r.title);
            let url = r.url.trim().to_string();
            if title.is_empty() || url.is_empty() {
                return None;
            }
            let extra_snippets = if extra_snippets {
                r.extra_snippets
                    .into_iter()
                    .map(|s| clean_html_text(&s))
                    .filter(|s| !s.is_empty())
                    .take(super::MAX_EXTRA_SNIPPETS)
                    .collect()
            } else {
                Vec::new()
            };
            let published_date = normalize_published_date(r.page_age.as_deref())
                .or_else(|| normalize_published_date(r.age.as_deref()));
            Some(SearchResult {
                title,
                url,
                snippet: clean_html_text(&r.description),
                published_date,
                extra_snippets,
                alternate_urls: Vec::new(),
            })
        })
        .take(max)
        .collect();

    Ok(results)
}

#[derive(Deserialize)]
struct TavilyPayload {
    #[serde(default)]
    results: Vec<TavilyResult>,
}

#[derive(Deserialize)]
struct TavilyResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    published_date: Option<String>,
}

pub fn parse_tavily_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: TavilyPayload = serde_json::from_str(json_str)?;
    let results = payload
        .results
        .into_iter()
        .filter_map(|r| {
            let title = clean_html_text(&r.title);
            let url = r.url.trim().to_string();
            if title.is_empty() || url.is_empty() {
                return None;
            }
            let mut chunks = r
                .content
                .split(" [...] ")
                .map(clean_html_text)
                .filter(|chunk| !chunk.is_empty());
            let snippet = chunks.next().unwrap_or_default();
            let extras = if extra_snippets {
                chunks.take(super::MAX_EXTRA_SNIPPETS).collect()
            } else {
                Vec::new()
            };
            Some(SearchResult {
                title,
                url,
                snippet,
                published_date: normalize_published_date(r.published_date.as_deref()),
                extra_snippets: extras,
                alternate_urls: Vec::new(),
            })
        })
        .take(max)
        .collect();
    Ok(results)
}

#[derive(Deserialize)]
struct SerperPayload {
    #[serde(default)]
    organic: Vec<SerperOrganicResult>,
}

#[derive(Deserialize)]
struct SerperOrganicResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    sitelinks: Vec<SerperSitelink>,
}

#[derive(Deserialize)]
struct SerperSitelink {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    snippet: String,
}

pub(crate) fn parse_serper_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: SerperPayload = serde_json::from_str(json_str)?;
    let results = payload
        .organic
        .into_iter()
        .filter_map(|r| {
            let title = clean_html_text(&r.title);
            let url = r.link.trim().to_string();
            if title.is_empty() || url.is_empty() {
                return None;
            }
            let extras = if extra_snippets {
                r.sitelinks
                    .into_iter()
                    .filter_map(|sl| {
                        let sl_title = clean_html_text(&sl.title);
                        if sl_title.is_empty() {
                            return None;
                        }
                        let sl_snippet = clean_html_text(&sl.snippet);
                        let sl_link = sl.link.trim();
                        if !sl_snippet.is_empty() {
                            Some(format!("{sl_title}: {sl_snippet}"))
                        } else if !sl_link.is_empty() {
                            Some(format!("{sl_title} ({sl_link})"))
                        } else {
                            Some(sl_title)
                        }
                    })
                    .take(super::MAX_EXTRA_SNIPPETS)
                    .collect()
            } else {
                Vec::new()
            };
            Some(SearchResult {
                title,
                url,
                snippet: clean_html_text(&r.snippet),
                published_date: normalize_published_date(r.date.as_deref()),
                extra_snippets: extras,
                alternate_urls: Vec::new(),
            })
        })
        .take(max)
        .collect();
    Ok(results)
}

#[derive(Deserialize)]
struct ExaPayload {
    #[serde(default)]
    results: Vec<ExaResult>,
}

#[derive(Deserialize)]
struct ExaResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "publishedDate")]
    published_date: Option<String>,
    #[serde(default)]
    highlights: Vec<String>,
    #[serde(default)]
    text: String,
}

pub(crate) fn parse_exa_json(
    json_str: &str,
    max: usize,
    extra_snippets: bool,
) -> Result<Vec<SearchResult>> {
    let payload: ExaPayload = serde_json::from_str(json_str)?;
    let results = payload
        .results
        .into_iter()
        .filter_map(|r| {
            let url = r.url.trim().to_string();
            if url.is_empty() {
                return None;
            }
            let cleaned_title = clean_html_text(&r.title);
            let title = if cleaned_title.is_empty() {
                url.clone()
            } else {
                cleaned_title
            };
            let cleaned_highlights: Vec<String> = r
                .highlights
                .into_iter()
                .map(|h| clean_html_text(&h))
                .filter(|h| !h.is_empty())
                .collect();
            let snippet = cleaned_highlights
                .first()
                .cloned()
                .unwrap_or_else(|| clean_html_text(&r.text));
            let extras = if extra_snippets && cleaned_highlights.len() > 1 {
                cleaned_highlights
                    .into_iter()
                    .skip(1)
                    .take(super::MAX_EXTRA_SNIPPETS)
                    .collect()
            } else {
                Vec::new()
            };
            Some(SearchResult {
                title,
                url,
                snippet,
                published_date: normalize_published_date(r.published_date.as_deref()),
                extra_snippets: extras,
                alternate_urls: Vec::new(),
            })
        })
        .take(max)
        .collect();
    Ok(results)
}

#[derive(Deserialize)]
struct SearxngPayload {
    #[serde(default)]
    results: Vec<SearxngResult>,
}

#[derive(Deserialize)]
struct SearxngResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default, rename = "publishedDate")]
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
    let payload: SearxngPayload = serde_json::from_str(json_str)?;
    // SearXNG returns a whole page regardless of the requested result count.
    // Spend the local cap on in-scope hits without issuing another request.
    let mut dropped = 0;
    let mut destinations = std::collections::HashSet::new();
    let results = payload
        .results
        .into_iter()
        .filter_map(|r| {
            let title = clean_html_text(&r.title);
            let url = r.url.trim().to_string();
            if title.is_empty() || url.is_empty() {
                return None;
            }
            if !sites.is_empty()
                && if read {
                    !super::in_any_read_scope(&url, sites)
                } else {
                    !super::result_matches_any_site(&url, sites)
                }
            {
                dropped += 1;
                return None;
            }
            if !exclude_sites.is_empty() && super::result_matches_any_site(&url, exclude_sites) {
                dropped += 1;
                return None;
            }
            let published_date = normalize_published_date(r.published_date.as_deref());
            if let Some(after) = after {
                if super::published_date_before(published_date.as_deref(), after) {
                    return None;
                }
            }
            if read && !destinations.insert(super::read_destination(&url).to_owned()) {
                return None;
            }
            Some(SearchResult {
                title,
                url,
                snippet: clean_html_text(&r.content),
                published_date,
                extra_snippets: Vec::new(),
                alternate_urls: Vec::new(),
            })
        })
        .take(max)
        .collect();
    if !sites.is_empty() {
        super::warn_site_drops(&sites.join(","), dropped);
    }
    Ok(ProviderSuccess {
        results,
        site_drops: dropped,
        observed_budget: None,
    })
}

pub(crate) fn clean_html_text(input: &str) -> String {
    let fragment = Html::parse_fragment(input);
    let raw: String = fragment.root_element().text().collect();
    collapse_whitespace(&raw)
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
        let raw_href = title_el.attr("href").unwrap_or("").trim();
        let url = clean_ddg_url(raw_href);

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
    let Ok(parsed) = url::Url::parse(url) else {
        return true;
    };
    let Some(host) = parsed.host_str() else {
        return true;
    };
    host.eq_ignore_ascii_case("duckduckgo.com") || host.ends_with(".duckduckgo.com")
}

#[test]
fn firecrawl_parses_v2_and_legacy_shapes() {
    let v2 = r#"{"success":true,"data":{"web":[{"url":" https://a.example/ ","title":"A &amp; B","description":"desc"},{"url":""},{"url":"https://b.example/"}]}}"#;
    let results = parse_firecrawl_json(v2, 10).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].url, "https://a.example/");
    assert_eq!(results[0].title, "A & B");
    assert_eq!(results[1].title, "https://b.example/");
    let legacy =
        r#"{"success":true,"data":[{"url":"https://c.example/","title":"C","description":"d"}]}"#;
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
