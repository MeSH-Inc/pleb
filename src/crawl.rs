use anyhow::Result;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};
use url::Url;

use crate::auth::storage_state::CanonicalOrigin;
use crate::extract::{
    self, dom::LinkPriority, url::normalize_crawl_url, ExtractOptions, ExtractionScope,
    OutputFormat,
};
use crate::fetch::{
    self, public_egress, sanitize_diagnostic_origin, validate_public_runtime, ContentOutcome,
    FetchError, FetchOptions, PublicRequestError, PublicUrl,
};
use crate::fs_private::is_zero_usize;
use crate::policy::{RenderMode, SourceMode};
use crate::runtime::{Acquisition, RuntimeContext};
use crate::surface::{CrawlDepth, CrawlPageCount, MapAttempts, MapUrlCount};
use crate::usage::{
    record_failure_async, record_stats_async, FailureOp, PendingFailure, StatsEvent,
};

const DEFAULT_CRAWL_CONCURRENCY: usize = 4;
const DEFAULT_POLITE_SPACING: Duration = Duration::from_millis(100);
const MAX_SITEMAP_DEPTH: usize = 3;
const MAX_SITEMAPS: usize = 64;
const MAX_SITEMAP_DECOMPRESSED_BYTES: u64 = 32 * 1024 * 1024;
pub const DEFAULT_CRAWL_PER_PAGE_MAX_BYTES: usize = 10_000;
pub const DEFAULT_MAX_DISCOVERED_URLS: usize = 1_000;

/// Explicit termination reason for `crawl` and `map` exploration runs (Milestone 11 §2.1).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TraversalStopReason {
    /// Discovery frontier emptied naturally within all configured limits.
    #[default]
    FrontierExhausted,
    /// Returned page or URL count reached the configured result limit (`max_pages` / `limit`).
    ResultLimitReached,
    /// Attempted page acquisitions (including seed, failures, skips, and cache hits) reached `max_attempts`.
    AttemptLimitReached,
    /// Queued frontier discoveries reached `max_discovered_urls`.
    DiscoveryLimitReached,
    /// Aggregate output byte budget (`max_output_bytes`) was reached.
    OutputBudgetReached,
}

impl TraversalStopReason {
    /// Returns the canonical snake_case identifier for this stop reason.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FrontierExhausted => "frontier_exhausted",
            Self::ResultLimitReached => "result_limit_reached",
            Self::AttemptLimitReached => "attempt_limit_reached",
            Self::DiscoveryLimitReached => "discovery_limit_reached",
            Self::OutputBudgetReached => "output_budget_reached",
        }
    }
}

/// Non-HTML document or structured-data leaf type discovered during traversal (Milestone 11 §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DocumentLeafKind {
    Pdf,
    Json,
    Ndjson,
    Csv,
    Tsv,
    Feed,
}

impl DocumentLeafKind {
    /// Returns the canonical snake_case identifier for this leaf kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Json => "json",
            Self::Ndjson => "ndjson",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Feed => "feed",
        }
    }
}

/// Supported non-HTML document or dataset discovered during `map`/`crawl` inventory.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct DiscoveredDocumentLeaf {
    pub url: String,
    pub parent_url: String,
    pub kind: DocumentLeafKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub depth: u32,
}

#[derive(Debug, Clone)]
pub struct CrawlOptions {
    pub max_depth: u32,
    pub max_pages: u32,
    pub format: OutputFormat,
    pub scope: ExtractionScope,
    pub respect_robots: bool,
    pub path_filter: Option<String>,
    pub max_attempts: Option<u32>,
    pub max_discovered_urls: Option<usize>,
    pub max_output_bytes: Option<usize>,
    pub per_page_max_bytes: Option<usize>,
    pub focus: Option<String>,
    pub source: SourceMode,
    pub no_cache: bool,
    pub public_only: bool,
    pub include_document_leaves: bool,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self {
            max_depth: CrawlDepth::DEFAULT as u32,
            max_pages: CrawlPageCount::DEFAULT as u32,
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            respect_robots: true,
            path_filter: None,
            max_attempts: None,
            max_discovered_urls: None,
            max_output_bytes: None,
            per_page_max_bytes: None,
            focus: None,
            source: SourceMode::Auto,
            no_cache: false,
            public_only: false,
            include_document_leaves: false,
        }
    }
}

#[derive(Debug)]
pub struct PublicCrawlRequest {
    url: PublicUrl,
    options: CrawlOptions,
}

impl PublicCrawlRequest {
    pub fn new(
        ctx: &RuntimeContext,
        raw_url: &str,
        mut options: CrawlOptions,
    ) -> Result<Self, PublicRequestError> {
        let public_only = public_egress(ctx)?;
        let url = PublicUrl::parse(ctx, raw_url, "url")?;
        options.public_only = public_only;
        Ok(Self { url, options })
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }
    pub fn options(&self) -> &CrawlOptions {
        &self.options
    }
}

pub async fn crawl_public(
    ctx: &RuntimeContext,
    request: PublicCrawlRequest,
) -> Result<CrawlResult> {
    validate_public_runtime(ctx, request.options.public_only)?;
    crawl(ctx, request.url.as_str(), request.options).await
}

/// A clipped feed without a safe resume coordinate must identify the limiting step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedLimit {
    Extraction,
    Traversal,
    Wire,
}

impl FeedLimit {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Extraction => {
                "Feed extraction stopped without a safe offset. Check the entry and byte limits."
            }
            Self::Traversal => {
                "The traversal budget could not deliver a resumable feed. Fetch this URL directly."
            }
            Self::Wire => {
                "The response budget could not deliver a resumable feed. Fetch this URL directly."
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct CrawlPage {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alias_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub content_bytes: usize,
    pub depth: u32,
    pub status_code: u16,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_limit: Option<FeedLimit>,
    #[serde(skip)]
    pub feed_ends: Option<Vec<extract::FeedBoundary>>,
    #[serde(skip)]
    pub slice_origin: extract::SliceOrigin,
    pub acquired_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_outcome: Option<crate::extract::FocusOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_section: Option<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct CrawlFailure {
    pub url: String,
    pub depth: u32,
    pub error: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<crate::policy::BlockReason>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct CrawlResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_filter_hint: Option<String>,
    pub pages: Vec<CrawlPage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_final_origin: Option<String>,
    pub scope: ExtractionScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_pages: Vec<CrawlFailure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub document_leaves: Vec<DiscoveredDocumentLeaf>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_document_leaves: usize,
    pub urls_discovered: usize,
    pub pages_attempted: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub sitemaps_fetched: usize,
    pub output_bytes: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub remaining_frontier: usize,
    pub stop_reason: TraversalStopReason,
    pub timing_ms: u64,
}

struct FetchedCrawlPage {
    requested_url: String,
    page: CrawlPage,
    links: fetch::NavigationLinks,
    redirected_leaf: Option<(Url, String, DocumentLeafKind)>,
}

enum CrawlAttempt {
    Page(Box<FetchedCrawlPage>),
    Skipped,
    Failed(CrawlFailure),
}

enum CrawlSlot<'a> {
    Fetching(Pin<Box<dyn Future<Output = CrawlAttempt> + Send + 'a>>),
    Ready(CrawlAttempt),
}

// Links must wait until every redirect target in the committed prefix is
// known. Keep leaf inventory in that same order, including redirected leaves.
enum WaveDiscovery {
    Links {
        index: usize,
        links: fetch::NavigationLinks,
    },
    Leaf {
        target: Url,
        norm: String,
        requested_url: String,
        kind: DocumentLeafKind,
        title: Option<String>,
    },
}

// Rank only material supplied by the link. A matching label or path
// identifies a candidate, never evidence of the destination's contents.
#[derive(Default)]
struct LinkFocus {
    terms: HashSet<String>,
}

impl LinkFocus {
    fn new(query: Option<&str>) -> Self {
        use extract::focus::{filter_query_stopwords, tokenize_query_terms};
        let Some(query) = query else {
            return Self::default();
        };
        let terms = filter_query_stopwords(query, tokenize_query_terms(query));
        Self {
            terms: terms.into_iter().collect(),
        }
    }

    fn active(&self) -> bool {
        !self.terms.is_empty()
    }

    fn rank(&self, url: &Url, label: Option<&str>) -> Reverse<usize> {
        if !self.active() {
            return Reverse(0);
        }
        let mut hits = HashSet::new();
        let mut record = |_: usize, _: usize, term: &str| {
            if let Some(word) = self.terms.get(term) {
                hits.insert(word);
            }
        };
        if let Some(label) = label {
            extract::focus::for_each_term_span(label, &mut record);
        }
        let path = extract::url::percent_decode(url.path()).unwrap_or_else(|_| url.path().into());
        path.split('/')
            .for_each(|part| extract::focus::for_each_term_span(part, &mut record));
        Reverse(hits.len())
    }
}

struct DiscoveryPolicy<'a> {
    focus: LinkFocus,
    origin: String,
    authorized_seed_origin: Option<&'a CanonicalOrigin>,
    path_filter: Option<&'a str>,
}

enum CandidateKind {
    Page(String),
    DocumentLeaf(String, DocumentLeafKind),
    Skip,
}

impl<'a> DiscoveryPolicy<'a> {
    fn allows_origin(&self, url: &Url) -> bool {
        self.authorized_seed_origin.map_or_else(
            || is_same_origin(url, &self.origin),
            |auth_origin| CanonicalOrigin::from_url(url).ok().as_ref() == Some(auth_origin),
        )
    }

    fn allows_path(&self, url: &Url) -> bool {
        self.path_filter
            .is_none_or(|prefix| url.path().starts_with(prefix))
    }

    fn classify_candidate(&self, url: &Url) -> CandidateKind {
        if !matches!(url.scheme(), "http" | "https")
            || !self.allows_origin(url)
            || !self.allows_path(url)
        {
            return CandidateKind::Skip;
        }
        let norm = normalize_crawl_url(url);
        if let Some(kind) = classify_document_leaf(url) {
            CandidateKind::DocumentLeaf(norm, kind)
        } else if is_static_skip_extension(url) {
            CandidateKind::Skip
        } else {
            CandidateKind::Page(norm)
        }
    }
}

fn validate_public_seed(ctx: &dyn Acquisition, parsed: &Url, public_only: bool) -> Result<()> {
    if !public_only {
        return Ok(());
    }
    let bad = if ctx.is_authenticated() {
        Some("public-only traversal cannot run in authenticated mode")
    } else if ctx.proxy().is_active() {
        Some("public-only traversal cannot run when an explicit proxy is configured")
    } else if !matches!(parsed.scheme(), "http" | "https") {
        Some("public-only traversal requires an http:// or https:// seed URL")
    } else if !parsed.username().is_empty() || parsed.password().is_some() {
        Some("public-only traversal rejects URLs containing userinfo credentials")
    } else {
        None
    };
    if let Some(msg) = bad {
        anyhow::bail!("{msg}");
    }
    let Some(host) = parsed.host_str() else {
        anyhow::bail!("public-only traversal seed URL is missing a host");
    };
    if crate::policy::is_local_or_private_host(host) {
        anyhow::bail!("public-only traversal refuses local or private host '{host}'");
    }
    Ok(())
}

fn validate_authenticated_seed(
    ctx: &dyn Acquisition,
    parsed: &Url,
) -> Result<Option<CanonicalOrigin>> {
    let Some(session) = ctx.auth_session() else {
        return Ok(None);
    };
    let jar = session
        .jar
        .lock()
        .map_err(|_| anyhow::anyhow!("authenticated cookie jar lock poisoned"))?;
    Ok(Some(jar.pin().validate_target_url(parsed)?))
}

async fn resolve_polite_spacing(
    ctx: &dyn Acquisition,
    seed_url: &Url,
    respect_robots: bool,
    public_only: bool,
) -> Duration {
    if respect_robots {
        if let Ok(robots_client) = ctx.robots_client() {
            if let Some(delay) = ctx
                .robots()
                .crawl_delay_with_policy(&robots_client, seed_url.as_str(), public_only)
                .await
            {
                return delay;
            }
        }
    }
    DEFAULT_POLITE_SPACING
}

fn validate_seed(
    ctx: &dyn Acquisition,
    start_url: &str,
    public_only: bool,
) -> Result<(Url, Option<CanonicalOrigin>)> {
    let mut parsed = Url::parse(start_url)?;
    parsed.set_fragment(None);
    let authorized = validate_authenticated_seed(ctx, &parsed)?;
    validate_public_seed(ctx, &parsed, public_only)?;
    Ok((parsed, authorized))
}

fn is_authorized_origin(url: &Url, auth_origin: Option<&CanonicalOrigin>) -> bool {
    auth_origin
        .is_none_or(|expected| CanonicalOrigin::from_url(url).ok().as_ref() == Some(expected))
}

fn base_fetch_options(
    ctx: &dyn Acquisition,
    source: SourceMode,
    respect_robots: bool,
    no_cache: bool,
    public_only: bool,
    extract: ExtractOptions,
) -> FetchOptions {
    let authed = ctx.is_authenticated();
    FetchOptions {
        render: if authed {
            RenderMode::Cronet
        } else {
            RenderMode::Auto
        },
        source: if authed { SourceMode::Literal } else { source },
        respect_robots,
        no_cache,
        public_only,
        extract,
        ..Default::default()
    }
}

fn failure_target(ctx: &dyn Acquisition, raw_url: &str) -> String {
    if ctx.is_authenticated() {
        sanitize_diagnostic_origin(raw_url)
    } else {
        raw_url.to_string()
    }
}

fn http_error_failure(
    ctx: &dyn Acquisition,
    raw_url: &str,
    depth: u32,
    status_code: u16,
) -> CrawlFailure {
    CrawlFailure {
        url: failure_target(ctx, raw_url),
        depth,
        error: format!("HTTP {status_code}"),
        kind: "http_error".to_string(),
        block_reason: None,
    }
}

fn is_usable_nav(status_code: u16, empty: bool, outcome: ContentOutcome) -> bool {
    status_code < 400 && (!empty || outcome != ContentOutcome::Complete)
}

fn build_crawl_failure(
    ctx: &dyn Acquisition,
    raw_url: &str,
    depth: u32,
    err: &FetchError,
) -> CrawlFailure {
    let failure_url = failure_target(ctx, raw_url);
    if ctx.is_authenticated() {
        crate::log::debug!(
            "authenticated exploration failure origin={failure_url} kind={}",
            err.kind()
        );
    } else {
        crate::log::debug!("exploration failure {failure_url}: {err}");
    }
    CrawlFailure {
        url: failure_url,
        depth,
        error: err.to_string(),
        kind: err.kind().to_string(),
        block_reason: err.block_reason(),
    }
}

struct LeafInventory {
    limit: usize,
    seen: HashSet<String>,
    leaves: Vec<DiscoveredDocumentLeaf>,
    omitted: usize,
}

impl LeafInventory {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            seen: HashSet::new(),
            leaves: Vec::new(),
            omitted: 0,
        }
    }

    fn record(
        &mut self,
        norm: String,
        url: impl Into<String>,
        parent_url: impl Into<String>,
        kind: DocumentLeafKind,
        title: Option<String>,
        depth: u32,
    ) {
        if self.seen.contains(&norm) {
            return;
        }
        if self.leaves.len() >= self.limit {
            self.omitted += 1;
        } else {
            self.seen.insert(norm);
            self.leaves.push(DiscoveredDocumentLeaf {
                url: url.into(),
                parent_url: parent_url.into(),
                kind,
                title,
                depth,
            });
        }
    }
}

fn merge_alias_into_page(canonical: &mut CrawlPage, duplicate_requested_url: &str) {
    let final_norm = normalize_url(&canonical.url);
    for raw in canonical
        .requested_url
        .as_deref()
        .into_iter()
        .chain(std::iter::once(duplicate_requested_url))
    {
        let norm = normalize_url(raw);
        if norm != final_norm && !canonical.alias_urls.contains(&norm) {
            canonical.alias_urls.push(norm);
        }
    }
}

fn empty_crawl_result(
    scope: ExtractionScope,
    pages_attempted: usize,
    stop_reason: TraversalStopReason,
    start: Instant,
) -> CrawlResult {
    CrawlResult {
        path_filter_hint: None,
        pages: Vec::new(),
        seed_final_origin: None,
        scope,
        failed_pages: Vec::new(),
        document_leaves: Vec::new(),
        omitted_document_leaves: 0,
        urls_discovered: 0,
        pages_attempted,
        sitemaps_fetched: 0,
        output_bytes: 0,
        remaining_frontier: 0,
        stop_reason,
        timing_ms: start.elapsed().as_millis() as u64,
    }
}

fn record_crawl_stats<'a>(
    ctx: &'a dyn Acquisition,
    res: Option<&'a CrawlResult>,
    timing_ms: u64,
) -> impl Future<Output = ()> + 'a {
    record_stats_async(
        ctx,
        StatsEvent::Crawl {
            surface: ctx.caller_surface(),
            ok: res.is_some(),
            pages_crawled: res.map_or(0, |r| r.pages.len() as u64),
            pages_failed: res.map_or(0, |r| r.failed_pages.len() as u64),
            urls_discovered: res.map_or(0, |r| r.urls_discovered as u64),
            sitemaps_fetched: res.map_or(0, |r| r.sitemaps_fetched as u64),
            output_bytes: res.map_or(0, |r| r.output_bytes as u64),
            timing_ms: res.map_or(timing_ms, |r| r.timing_ms),
        },
    )
}

async fn record_traversal_failure(
    ctx: &dyn Acquisition,
    op: FailureOp,
    start_url: &str,
    kind: &'static str,
    err: &anyhow::Error,
    timing_ms: u64,
) {
    record_failure_async(ctx, |surface| {
        let mut pending = PendingFailure::new(surface, op, kind, timing_ms);
        pending.raw_target = Some(start_url.to_string());
        pending.raw_detail = Some(err.to_string());
        pending
    })
    .await;
}

pub async fn crawl(
    ctx: &dyn Acquisition,
    start_url: &str,
    options: CrawlOptions,
) -> Result<CrawlResult> {
    let scoped = ctx.scope(options.public_only)?;
    let ctx: &dyn Acquisition = &scoped;
    let start = Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let hist_focus = options.focus.clone();
    let (hist_depth, hist_max_pages) = (options.max_depth as usize, options.max_pages as usize);
    let result = crawl_inner(ctx, start_url, options, start).await;
    let timing_ms = start.elapsed().as_millis() as u64;
    record_crawl_stats(ctx, result.as_ref().ok(), timing_ms).await;
    if let Err(err) = &result {
        record_traversal_failure(
            ctx,
            FailureOp::Crawl,
            start_url,
            "crawl_error",
            err,
            timing_ms,
        )
        .await;
    }
    if hist_ticket.is_enabled() {
        let obs = match &result {
            Ok(res) => crate::history::CrawlObservation {
                seed_url: start_url.to_string(),
                seed_final_origin: res.seed_final_origin.clone(),
                focus: hist_focus,
                depth: hist_depth,
                max_pages: hist_max_pages,
                pages_attempted: res.pages_attempted,
                pages_succeeded: res.pages.len(),
                pages_failed: res.failed_pages.len(),
                urls_discovered: res.urls_discovered,
                output_bytes: res.output_bytes as u64,
                timing_ms: res.timing_ms,
                ok: true,
                delivery: crate::history::DeliveryStatus::Returned,
                stop_reason: Some(format!("{:?}", res.stop_reason)),
                pages: res
                    .pages
                    .iter()
                    .map(|p| crate::history::CrawlPageReceipt {
                        url: p.url.clone(),
                        query_redacted: false,
                        title: p.title.clone(),
                        acquired_sha256: Some(p.acquired_sha256.clone()),
                    })
                    .collect(),
                alias_hosts: res
                    .pages
                    .iter()
                    .flat_map(|p| p.alias_urls.iter())
                    .filter_map(|u| Url::parse(u).ok()?.host_str().map(str::to_string))
                    .collect(),
                error_kind: None,
            },
            Err(_) => crate::history::CrawlObservation {
                seed_url: start_url.to_string(),
                focus: hist_focus,
                depth: hist_depth,
                max_pages: hist_max_pages,
                timing_ms,
                ok: false,
                delivery: crate::history::DeliveryStatus::Failed,
                error_kind: Some("crawl_error".to_string()),
                ..Default::default()
            },
        };
        ctx.record_history_with_ticket_async(hist_ticket, move |rec| rec.record_crawl(&obs))
            .await;
    }
    result
}

async fn crawl_inner(
    ctx: &dyn Acquisition,
    start_url: &str,
    options: CrawlOptions,
    start: Instant,
) -> Result<CrawlResult> {
    let (parsed, authorized_seed_origin) = validate_seed(ctx, start_url, options.public_only)?;
    let start_url = parsed.as_str();
    let max_pages = options.max_pages as usize;
    let max_attempts = options.max_attempts.map_or_else(
        || max_pages.saturating_mul(2).max(max_pages.saturating_add(4)),
        |n| n as usize,
    );
    let max_discovered_urls = options
        .max_discovered_urls
        .unwrap_or(DEFAULT_MAX_DISCOVERED_URLS);
    let per_page_max_bytes = options
        .per_page_max_bytes
        .unwrap_or(DEFAULT_CRAWL_PER_PAGE_MAX_BYTES);
    let stop_reason = (max_pages == 0)
        .then_some(TraversalStopReason::ResultLimitReached)
        .or_else(|| (max_attempts == 0).then_some(TraversalStopReason::AttemptLimitReached))
        .or_else(|| {
            (options.max_output_bytes == Some(0))
                .then_some(TraversalStopReason::OutputBudgetReached)
        });
    if let Some(stop_reason) = stop_reason {
        return Ok(empty_crawl_result(options.scope, 0, stop_reason, start));
    }

    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(normalize_url(start_url));

    // Seed counts as attempt 1 before transport dispatch.
    let mut attempts_used: usize = 1;
    let seed_page_max_bytes = options
        .max_output_bytes
        .map_or(per_page_max_bytes, |budget| per_page_max_bytes.min(budget));
    let seed_fetch = PageFetchCtx {
        ctx,
        options: &options,
        per_page_max_bytes: seed_page_max_bytes,
        policy: None,
        requested_spacing: Duration::ZERO,
    };
    let Some(seed_fetched) = fetch_and_extract_page(&seed_fetch, start_url.to_string(), 0)
        .await
        .map_err(anyhow::Error::new)?
    else {
        return Ok(empty_crawl_result(
            options.scope,
            attempts_used,
            TraversalStopReason::FrontierExhausted,
            start,
        ));
    };

    // Under AuthenticatedRuntime, stay strictly bound to the validated initial
    // seed origin (never adopting a redirected foreign origin).
    let seed_final_url = Url::parse(&seed_fetched.page.url).unwrap_or_else(|_| parsed.clone());
    let origin = if let Some(ref auth_origin) = authorized_seed_origin {
        if !is_authorized_origin(&seed_final_url, Some(auth_origin)) {
            anyhow::bail!(
                "authenticated crawl seed redirected outside authorized origin {}",
                auth_origin.serialized()
            );
        }
        get_origin(&parsed)
    } else {
        get_origin(&seed_final_url)
    };
    let seed_final_norm = normalize_crawl_url(&seed_final_url);
    visited.insert(seed_final_norm.clone());

    let policy = build_policy(
        options.focus.as_deref(),
        origin.clone(),
        authorized_seed_origin.as_ref(),
        options.path_filter.as_deref(),
    );
    let polite_spacing = resolve_polite_spacing(
        ctx,
        &seed_final_url,
        options.respect_robots,
        options.public_only,
    )
    .await;

    let mut output_bytes = seed_fetched.page.content_bytes;
    let mut pages: Vec<CrawlPage> = vec![seed_fetched.page];
    let mut collected_by_final: HashMap<String, usize> = HashMap::new();
    collected_by_final.insert(seed_final_norm, 0);
    let mut failed_pages = Vec::new();
    let mut current_wave = PendingWave::default();
    let mut leaves = LeafInventory::new(max_discovered_urls);
    let mut frontier = CrawlFrontier {
        include_document_leaves: options.include_document_leaves,
        policy: &policy,
        max_discovered_urls,
        leaves: &mut leaves,
        urls_discovered: 1,
        hit_discovery_limit: false,
    };
    frontier.enqueue(
        &visited,
        &mut current_wave,
        0 < options.max_depth,
        seed_fetched.links,
        &pages[0].url,
        0,
    );

    let max_concurrency = if ctx.is_authenticated() {
        1
    } else {
        DEFAULT_CRAWL_CONCURRENCY
    };
    let mut output_budget_reached = options
        .max_output_bytes
        .is_some_and(|budget| output_bytes >= budget);
    let mut depth: u32 = 1;
    let mut remaining_frontier = current_wave.ordered.len();
    let wave_fetch = PageFetchCtx {
        ctx,
        options: &options,
        per_page_max_bytes,
        policy: Some(&policy),
        requested_spacing: polite_spacing,
    };

    while depth <= options.max_depth
        && pages.len() < max_pages
        && !output_budget_reached
        && attempts_used < max_attempts
        && !current_wave.ordered.is_empty()
    {
        // Stable across parents. Break equal relevance by landmark, then discovery order.
        visited.extend(current_wave.positions.drain().map(|(norm, _)| norm));
        let enqueue_next_depth = depth < options.max_depth;
        let mut window = VecDeque::new();
        let mut deferred = Vec::new();
        let mut unreturned = 0;

        while !output_budget_reached && pages.len() < max_pages {
            // A slot reserves one potential page. Narrow the window as the
            // budget fills, keeping a single slot for a final partial page.
            let width = options.max_output_bytes.map_or(max_concurrency, |budget| {
                let remaining = budget.saturating_sub(output_bytes);
                (remaining / per_page_max_bytes.max(1)).clamp(1, max_concurrency)
            });
            while window.len() < width
                && window.len() < max_pages - pages.len()
                && attempts_used < max_attempts
            {
                let Some((_, (url, _))) = current_wave.ordered.pop_first() else {
                    break;
                };
                // Charge before dispatch, including skips, aliases and failures.
                attempts_used += 1;

                let fetch_ref = &wave_fetch;
                window.push_back(CrawlSlot::Fetching(Box::pin(async move {
                    match fetch_and_extract_page(fetch_ref, url.clone(), depth).await {
                        Ok(Some(page)) => CrawlAttempt::Page(Box::new(page)),
                        Ok(None) => CrawlAttempt::Skipped,
                        Err(e) => CrawlAttempt::Failed(build_crawl_failure(ctx, &url, depth, &e)),
                    }
                })));
            }

            let mut item = match next_ordered(&mut window).await {
                Some(CrawlAttempt::Page(item)) => *item,
                Some(CrawlAttempt::Skipped) => continue,
                Some(CrawlAttempt::Failed(failure)) => {
                    failed_pages.push(failure);
                    continue;
                }
                None => break,
            };
            if let Some((target, norm, kind)) = item.redirected_leaf {
                deferred.push(WaveDiscovery::Leaf {
                    target,
                    norm,
                    requested_url: item.requested_url,
                    kind,
                    title: item.page.title,
                });
                continue;
            }
            let final_norm = normalize_url(&item.page.url);
            if let Some(&existing_idx) = collected_by_final.get(&final_norm) {
                merge_alias_into_page(&mut pages[existing_idx], &item.requested_url);
                continue;
            }
            visited.insert(final_norm.clone());
            if let Some(budget) = options.max_output_bytes {
                let residual = budget.saturating_sub(output_bytes);
                if item.page.content_bytes > residual {
                    output_budget_reached = true;
                    if residual < 128 && item.page.feed_ends.is_none() {
                        unreturned = 1;
                        break;
                    }
                    fit_crawl_page(&mut item.page, options.format, residual);
                }
            }

            output_bytes = output_bytes.saturating_add(item.page.content_bytes);
            let index = pages.len();
            collected_by_final.insert(final_norm, index);
            deferred.push(WaveDiscovery::Links {
                index,
                links: item.links,
            });
            pages.push(item.page);

            output_budget_reached |= options
                .max_output_bytes
                .is_some_and(|budget| output_bytes >= budget);
        }

        remaining_frontier = current_wave.ordered.len() + window.len() + unreturned;
        drop(window);
        let mut next_wave = PendingWave::default();
        for discovery in deferred {
            match discovery {
                WaveDiscovery::Links { index, links } => frontier.enqueue(
                    &visited,
                    &mut next_wave,
                    enqueue_next_depth,
                    links,
                    &pages[index].url,
                    depth,
                ),
                WaveDiscovery::Leaf {
                    target,
                    norm,
                    requested_url,
                    kind,
                    title,
                } => {
                    frontier
                        .leaves
                        .record(norm, target, requested_url, kind, title, depth);
                }
            }
        }
        remaining_frontier = remaining_frontier.saturating_add(next_wave.ordered.len());
        if pages.len() >= max_pages || output_budget_reached || attempts_used >= max_attempts {
            break;
        }
        current_wave = next_wave;
        depth += 1;
    }

    let (urls_discovered, hit_discovery_limit) =
        (frontier.urls_discovered, frontier.hit_discovery_limit);
    let stop_reason = if output_budget_reached {
        TraversalStopReason::OutputBudgetReached
    } else if pages.len() >= max_pages {
        TraversalStopReason::ResultLimitReached
    } else if attempts_used >= max_attempts && remaining_frontier > 0 {
        TraversalStopReason::AttemptLimitReached
    } else if hit_discovery_limit {
        TraversalStopReason::DiscoveryLimitReached
    } else {
        TraversalStopReason::FrontierExhausted
    };

    Ok(CrawlResult {
        path_filter_hint: options
            .path_filter
            .as_deref()
            .filter(|_| options.max_depth > 0 && urls_discovered == 1 && leaves.leaves.is_empty())
            .and_then(|filter| {
                redirect_filter_hint(&parsed, &seed_final_url, filter, ctx.is_authenticated())
            }),
        pages,
        seed_final_origin: Some(origin),
        scope: options.scope,
        failed_pages,
        document_leaves: leaves.leaves,
        omitted_document_leaves: leaves.omitted,
        urls_discovered,
        pages_attempted: attempts_used,
        sitemaps_fetched: 0,
        output_bytes,
        remaining_frontier,
        stop_reason,
        timing_ms: start.elapsed().as_millis() as u64,
    })
}

fn fit_crawl_page(page: &mut CrawlPage, format: OutputFormat, budget: usize) {
    let origin = &mut page.slice_origin;
    if let Some(ends) = &mut page.feed_ends {
        let (end, next) = fetch::select_feed_boundary(&page.content, ends, budget);
        page.content.truncate(end);
        ends.retain(|part| part.end <= end);
        page.content_bytes = end;
        page.next_offset = next;
        page.feed_limit = next.is_none().then_some(FeedLimit::Traversal);
        page.truncated = true;
        origin.source_bytes = origin.source_bytes.min(end);
        return;
    }
    let has_coordinates = origin.source_bytes > 0;
    let (content, _, delivered) = if format == OutputFormat::Markdown {
        extract::markdown::truncate_markdown_with_offset(&page.content, budget)
    } else {
        extract::truncate_utf8_with_offset(&page.content, budget)
    };
    origin.source_bytes = delivered
        .saturating_sub(origin.prefix_bytes)
        .min(origin.source_bytes);
    page.next_offset = (has_coordinates && origin.source_bytes > 0)
        .then(|| origin.start_offset + origin.source_bytes);
    page.content_bytes = content.len();
    page.content = content;
    page.truncated = true;
}

struct PageFetchCtx<'a> {
    ctx: &'a dyn Acquisition,
    options: &'a CrawlOptions,
    per_page_max_bytes: usize,
    policy: Option<&'a DiscoveryPolicy<'a>>,
    requested_spacing: Duration,
}

async fn fetch_and_extract_page(
    req: &PageFetchCtx<'_>,
    url: String,
    depth: u32,
) -> std::result::Result<Option<FetchedCrawlPage>, FetchError> {
    let options = req.options;
    let fetch_opts = base_fetch_options(
        req.ctx,
        options.source,
        options.respect_robots,
        options.no_cache,
        options.public_only,
        ExtractOptions {
            format: options.format,
            scope: options.scope,
            max_bytes: Some(req.per_page_max_bytes),
            focus: options.focus.clone(),
            condense_focus_misses: true,
            ..Default::default()
        },
    );

    let nav = crate::politeness::with_spacing(
        req.requested_spacing,
        fetch::fetch_document_with_links(req.ctx, &url, &fetch_opts, true),
    )
    .await?;
    let usable = is_usable_nav(
        nav.output.status_code,
        nav.output.content.is_empty(),
        nav.output.content_outcome,
    );
    let mut out = nav.output;
    if let Some(index) = out.final_url.find('#') {
        out.final_url.truncate(index);
    }
    let redirected_leaf = if let Some(policy) = req.policy {
        let Ok(page_url) = Url::parse(&out.final_url) else {
            return Ok(None);
        };
        match policy.classify_candidate(&page_url) {
            CandidateKind::Skip => return Ok(None),
            CandidateKind::DocumentLeaf(norm, kind) if !options.include_document_leaves => {
                Some((page_url, norm, kind))
            }
            _ => None,
        }
    } else {
        None
    };
    let feed_limited = out.feed_ends.is_some() && out.truncated && out.next_offset.is_none();
    if redirected_leaf.is_none() && !usable && !(feed_limited && out.status_code < 400) {
        return Ok(None);
    }

    let requested_url = (out.final_url != url).then_some(url.clone());
    Ok(Some(FetchedCrawlPage {
        requested_url: url,
        page: CrawlPage {
            url: out.final_url,
            requested_url,
            representation_url: out.representation_url,
            alias_urls: Vec::new(),
            content_type: out.content_type,
            title: out.title,
            content: out.content,
            content_bytes: out.content_bytes,
            depth,
            status_code: out.status_code,
            strategy: out.strategy,
            content_outcome: out.content_outcome,
            cached: out.cached,
            truncated: out.truncated,
            next_offset: out.next_offset,
            feed_limit: feed_limited.then_some(FeedLimit::Extraction),
            feed_ends: out.feed_ends,
            slice_origin: out.slice_origin,
            acquired_sha256: out.acquired_sha256,
            warning: out.warning,
            focus_outcome: out.focus_outcome,
            focus_section: out.focus_section,
        },
        links: nav.discovered_links_with_titles,
        redirected_leaf,
    }))
}

// Only the next depth is mutable. Keep the original sequence on promotion.
type LinkRank = (Reverse<usize>, LinkPriority);

#[derive(Default)]
struct PendingWave {
    positions: HashMap<String, (LinkRank, usize)>,
    ordered: BTreeMap<(LinkRank, usize), (String, String)>,
    sequence: usize,
}
impl PendingWave {
    fn offer(&mut self, norm: String, url: String, priority: LinkRank, full: bool) -> bool {
        if let Some(key) = self.positions.get_mut(&norm) {
            if priority < key.0 {
                let entry = self.ordered.remove(key).unwrap();
                key.0 = priority;
                self.ordered.insert(*key, entry);
            }
            return false;
        }
        if full {
            if self
                .ordered
                .last_key_value()
                .is_none_or(|(key, _)| key.0 <= priority)
            {
                return false;
            }
            let (_, (_, evicted)) = self.ordered.pop_last().unwrap();
            self.positions.remove(&evicted);
        }
        let key = (priority, self.sequence);
        self.sequence += 1;
        self.positions.insert(norm.clone(), key);
        self.ordered.insert(key, (url, norm));
        true
    }
}

struct CrawlFrontier<'a> {
    include_document_leaves: bool,
    policy: &'a DiscoveryPolicy<'a>,
    max_discovered_urls: usize,
    leaves: &'a mut LeafInventory,
    urls_discovered: usize,
    hit_discovery_limit: bool,
}

impl CrawlFrontier<'_> {
    fn enqueue(
        &mut self,
        visited: &HashSet<String>,
        queue: &mut PendingWave,
        enqueue_pages: bool,
        links: fetch::NavigationLinks,
        parent_url: &str,
        parent_depth: u32,
    ) {
        let child_depth = parent_depth.saturating_add(1);
        for (mut link, title, priority) in links {
            link.set_fragment(None);
            let norm = match self.policy.classify_candidate(&link) {
                CandidateKind::Skip => continue,
                CandidateKind::DocumentLeaf(norm, kind) => {
                    self.leaves.record(
                        norm.clone(),
                        link.as_str(),
                        parent_url,
                        kind,
                        title.clone(),
                        child_depth,
                    );
                    if !self.include_document_leaves {
                        continue;
                    }
                    norm
                }
                CandidateKind::Page(norm) => norm,
            };
            if !enqueue_pages || visited.contains(&norm) {
                continue;
            }
            let full = self.urls_discovered >= self.max_discovered_urls;
            if full && !queue.positions.contains_key(&norm) {
                self.hit_discovery_limit = true;
            }
            let rank = (self.policy.focus.rank(&link, title.as_deref()), priority);
            if queue.offer(norm, link.into(), rank, full) && !full {
                self.urls_discovered += 1;
            }
        }
    }
}

/// Poll the whole bounded window, committing only its head. A later completion
/// keeps its slot until its turn. Dropping the crawl drops all borrowed jobs.
async fn next_ordered(window: &mut VecDeque<CrawlSlot<'_>>) -> Option<CrawlAttempt> {
    let mut first = match window.pop_front()? {
        CrawlSlot::Ready(item) => return Some(item),
        CrawlSlot::Fetching(job) => job,
    };
    std::future::poll_fn(|cx| {
        if let Poll::Ready(item) = first.as_mut().poll(cx) {
            return Poll::Ready(Some(item));
        }
        for slot in window.iter_mut() {
            if let CrawlSlot::Fetching(job) = slot {
                if let Poll::Ready(item) = job.as_mut().poll(cx) {
                    *slot = CrawlSlot::Ready(item);
                }
            }
        }
        Poll::Pending
    })
    .await
}

pub(crate) fn scope_setting(mode: ExtractionScope, prefix: &str) -> String {
    match mode {
        ExtractionScope::Clean => String::new(),
        ExtractionScope::Article => format!("{prefix}article"),
        ExtractionScope::Full => format!("{prefix}full"),
    }
}

fn push_bounded_row(out: &mut String, row: &str, limit: usize, omitted: &mut usize) {
    if out.len() + row.len() <= limit {
        out.push_str(row);
    } else {
        *omitted += 1;
    }
}

fn append_traversal_sections(
    out: &mut String,
    leaves: &[DiscoveredDocumentLeaf],
    failures: &[CrawlFailure],
    limit: usize,
) -> (usize, usize) {
    let (mut omitted_leaves, mut omitted_failures) = (0, 0);
    if !leaves.is_empty() {
        out.push_str("\n## Discovered Document Leaves\n");
        for leaf in leaves {
            let title = leaf
                .title
                .as_deref()
                .map_or_else(String::new, |t| format!(" — {t}"));
            let row = format!("- [{}] {}{title}\n", leaf.kind.as_str(), leaf.url);
            push_bounded_row(out, &row, limit, &mut omitted_leaves);
        }
    }
    if !failures.is_empty() {
        out.push_str("\n## Failed Pages\n");
        for fail in failures {
            let reason = fail
                .block_reason
                .map_or_else(String::new, |r| format!(", block_reason={r}"));
            let row = format!(
                "- {} (kind={}{reason}, depth={}): {}\n",
                fail.url, fail.kind, fail.depth, fail.error
            );
            push_bounded_row(out, &row, limit, &mut omitted_failures);
        }
    }
    (omitted_leaves, omitted_failures)
}

fn append_optional_count(out: &mut String, count: usize, label: &str) {
    if count > 0 {
        out.push_str(&format!(" ({count} {label})"));
    }
}

fn append_omitted_leaves(out: &mut String, omitted: usize) {
    if omitted > 0 {
        out.push_str(&format!(
            "\n*{omitted} document leaves omitted at discovery.*\n"
        ));
    }
}

pub fn format_crawl_output(result: &CrawlResult, host: &str) -> String {
    let mut out = format!(
        "# Crawl Results: {}\nCrawled {} pages ({} attempted, stop_reason: {}) in {:.1}s",
        host,
        result.pages.len(),
        result.pages_attempted,
        result.stop_reason.as_str(),
        result.timing_ms as f64 / 1000.0
    );
    append_optional_count(&mut out, result.failed_pages.len(), "failed");
    append_optional_count(&mut out, result.document_leaves.len(), "document leaves");
    append_optional_count(&mut out, result.remaining_frontier, "queued remaining");
    out.push('\n');

    if let Some(hint) = &result.path_filter_hint {
        out.push_str(hint);
        out.push('\n');
    }
    const REPORT_LIMIT: usize = 100_000;
    const OMISSION_RESERVE: usize = 256;
    out.truncate(extract::floor_char_boundary(
        &out,
        REPORT_LIMIT - OMISSION_RESERVE,
    ));
    let mut omitted_pages = 0;
    for (i, page) in result.pages.iter().enumerate() {
        let mut body = String::new();
        if page.cached {
            body.push_str("> Cached: true\n\n");
        }
        for (label, val) in [
            ("Representation", page.representation_url.as_deref()),
            ("Warning", page.warning.as_deref()),
        ] {
            if let Some(v) = val {
                body.push_str(&format!("> {label}: {v}\n\n"));
            }
        }
        if !page.alias_urls.is_empty() {
            body.push_str(&format!("> Aliases: {}\n\n", page.alias_urls.join(", ")));
        }
        if let Some(next_offset) = page.next_offset {
            let extract = scope_setting(result.scope, " --scope ");
            body.push_str(&format!(
                "> Next-Offset: {next_offset} (follow up with `pleb fetch --offset {next_offset}{extract} --expect-sha256 {} {}`)\n\n",
                page.acquired_sha256, fetch::shell_quote(&page.url)
            ));
        } else if let Some(limit) = page.feed_limit {
            body.push_str(&format!(
                "> {} Digest: {}\n\n",
                limit.message(),
                page.acquired_sha256
            ));
        }
        body.push_str(&page.content);
        let section = extract::format_page_section(
            i + 1,
            result.pages.len(),
            page.title.as_deref(),
            &page.url,
            &body,
        );
        if out.len() + section.len() > REPORT_LIMIT - OMISSION_RESERVE {
            omitted_pages = result.pages.len() - i;
            break;
        }
        out.push_str(&section);
    }

    let (omitted_leaves, omitted_failures) = append_traversal_sections(
        &mut out,
        &result.document_leaves,
        &result.failed_pages,
        REPORT_LIMIT - OMISSION_RESERVE,
    );

    if omitted_pages + omitted_leaves + omitted_failures > 0 {
        out.push_str(&format!(
            "\n*Output truncated. {omitted_pages} pages, {omitted_leaves} document leaves and {omitted_failures} failed pages omitted.*\n"
        ));
    }
    append_omitted_leaves(&mut out, result.omitted_document_leaves);

    debug_assert!(out.len() <= REPORT_LIMIT);
    out
}

#[derive(Debug, Clone)]
pub struct MapOptions {
    pub focus: Option<String>,
    pub limit: u32,
    pub use_sitemap: bool,
    pub respect_robots: bool,
    pub path_filter: Option<String>,
    pub max_attempts: u32,
    pub no_cache: bool,
    pub public_only: bool,
}

impl Default for MapOptions {
    fn default() -> Self {
        Self {
            focus: None,
            limit: MapUrlCount::DEFAULT as u32,
            use_sitemap: true,
            respect_robots: true,
            path_filter: None,
            max_attempts: MapAttempts::DEFAULT as u32,
            no_cache: false,
            public_only: false,
        }
    }
}

#[derive(Debug)]
pub struct PublicMapRequest {
    url: PublicUrl,
    options: MapOptions,
}

impl PublicMapRequest {
    pub fn new(
        ctx: &RuntimeContext,
        raw_url: &str,
        mut options: MapOptions,
    ) -> Result<Self, PublicRequestError> {
        options.public_only = public_egress(ctx)?;
        let url = PublicUrl::parse(ctx, raw_url, "url")?;
        Ok(Self { url, options })
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub fn options(&self) -> &MapOptions {
        &self.options
    }
}

pub async fn map_public(ctx: &RuntimeContext, request: PublicMapRequest) -> Result<MapResult> {
    validate_public_runtime(ctx, request.options.public_only)?;
    map(ctx, request.url.as_str(), request.options).await
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct PrefixCount {
    pub prefix: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct MapResult {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prefix_counts: Vec<PrefixCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_filter_hint: Option<String>,
    pub urls: Vec<String>,
    pub timing_ms: u64,
    pub from_sitemap: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub from_docs_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_index_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sitemap_total_matching: Option<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sitemap_incomplete: bool,
    pub pages_attempted: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub sitemaps_fetched: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_pages: Vec<CrawlFailure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub document_leaves: Vec<DiscoveredDocumentLeaf>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_document_leaves: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_final_origin: Option<String>,
    pub stop_reason: TraversalStopReason,
}

pub async fn map(ctx: &dyn Acquisition, start_url: &str, options: MapOptions) -> Result<MapResult> {
    let scoped = ctx.scope(options.public_only)?;
    let ctx: &dyn Acquisition = &scoped;
    let start = Instant::now();
    let hist_ticket = ctx.capture_history_ticket_async().await;
    let hist_focus = options.focus.clone();
    let result = map_inner(ctx, start_url, options, start).await;
    let timing_ms = start.elapsed().as_millis() as u64;
    let ok_res = result.as_ref().ok();
    record_stats_async(
        ctx,
        StatsEvent::Map {
            surface: ctx.caller_surface(),
            ok: ok_res.is_some(),
            urls_found: ok_res.map_or(0, |r| r.urls.len() as u64),
            from_sitemap: ok_res.map_or(0, |r| r.from_sitemap as u64),
            pages_attempted: ok_res.map_or(0, |r| r.pages_attempted as u64),
            timing_ms: ok_res.map_or(timing_ms, |r| r.timing_ms),
        },
    )
    .await;
    if let Err(err) = &result {
        record_traversal_failure(ctx, FailureOp::Map, start_url, "map_error", err, timing_ms).await;
    }
    if hist_ticket.is_enabled() {
        let obs = match &result {
            Ok(res) => crate::history::MapObservation {
                seed_url: start_url.to_string(),
                seed_final_origin: res.seed_final_origin.clone(),
                focus: hist_focus,
                from_sitemap: res.from_sitemap,
                pages_attempted: res.pages_attempted,
                urls_found: res.urls.len(),
                timing_ms: res.timing_ms,
                ok: true,
                delivery: crate::history::DeliveryStatus::Returned,
                stop_reason: Some(format!("{:?}", res.stop_reason)),
                urls: res.urls.clone(),
                alias_hosts: Vec::new(),
                error_kind: None,
            },
            Err(_) => crate::history::MapObservation {
                seed_url: start_url.to_string(),
                focus: hist_focus,
                timing_ms,
                ok: false,
                delivery: crate::history::DeliveryStatus::Failed,
                error_kind: Some("map_error".to_string()),
                ..Default::default()
            },
        };
        ctx.record_history_with_ticket_async(hist_ticket, move |rec| rec.record_map(&obs))
            .await;
    }
    result
}

fn build_policy<'a>(
    focus: Option<&str>,
    origin: String,
    authorized_seed_origin: Option<&'a CanonicalOrigin>,
    path_filter: Option<&'a str>,
) -> DiscoveryPolicy<'a> {
    DiscoveryPolicy {
        focus: LinkFocus::new(focus),
        origin,
        authorized_seed_origin,
        path_filter,
    }
}

fn empty_map_result(origin: String, stop_reason: TraversalStopReason, start: Instant) -> MapResult {
    MapResult {
        prefix_counts: Vec::new(),
        path_filter_hint: None,
        urls: Vec::new(),
        timing_ms: start.elapsed().as_millis() as u64,
        from_sitemap: 0,
        from_docs_index: 0,
        docs_index_format: None,
        sitemap_total_matching: None,
        sitemap_incomplete: false,
        pages_attempted: 0,
        sitemaps_fetched: 0,
        failed_pages: Vec::new(),
        document_leaves: Vec::new(),
        omitted_document_leaves: 0,
        seed_final_origin: Some(origin),
        stop_reason,
    }
}

async fn map_inner(
    ctx: &dyn Acquisition,
    start_url: &str,
    options: MapOptions,
    start: Instant,
) -> Result<MapResult> {
    let (parsed, authorized_seed_origin) = validate_seed(ctx, start_url, options.public_only)?;
    let start_url = parsed.as_str();
    let limit = options.limit as usize;
    let max_attempts = options.max_attempts as usize;

    if limit == 0 {
        return Ok(empty_map_result(
            get_origin(&parsed),
            TraversalStopReason::ResultLimitReached,
            start,
        ));
    }

    let (mut discovered, mut listed_urls, mut queued_or_expanded) =
        (Vec::new(), HashSet::new(), HashSet::new());
    let mut leaves = LeafInventory::new(limit);
    let mut failed_pages: Vec<CrawlFailure> = Vec::new();
    let (mut pages_attempted, mut sitemaps_fetched) = (0usize, 0usize);
    let (mut origin, mut seed_base_url) = (get_origin(&parsed), parsed.clone());
    let (mut seed_links, mut seed_parent_url) = (Vec::new(), start_url.to_string());
    let mut seed_docs_hints = Vec::new();

    let map_fetch_opts = base_fetch_options(
        ctx,
        SourceMode::Auto,
        options.respect_robots,
        options.no_cache,
        options.public_only,
        ExtractOptions {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            max_bytes: Some(256),
            ..Default::default()
        },
    );

    if max_attempts > 0 {
        pages_attempted += 1;
        let seed_res =
            fetch::fetch_document_with_links(ctx, start_url, &map_fetch_opts, true).await;
        match seed_res {
            Ok(nav)
                if is_usable_nav(
                    nav.output.status_code,
                    nav.output.content.is_empty(),
                    nav.output.content_outcome,
                ) =>
            {
                let mut final_url =
                    Url::parse(&nav.output.final_url).unwrap_or_else(|_| parsed.clone());
                final_url.set_fragment(None);
                if !is_authorized_origin(&final_url, authorized_seed_origin.as_ref()) {
                    failed_pages.push(CrawlFailure {
                        url: failure_target(ctx, start_url),
                        depth: 0,
                        error: "authenticated map seed redirected outside authorized origin"
                            .to_string(),
                        kind: "auth_origin_mismatch".to_string(),
                        block_reason: None,
                    });
                } else {
                    if authorized_seed_origin.is_none() {
                        origin = get_origin(&final_url);
                    }
                    seed_base_url = final_url.clone();
                    seed_parent_url = final_url.to_string();
                    listed_urls.insert(normalize_url(start_url));
                    listed_urls.insert(normalize_crawl_url(&final_url));
                    queued_or_expanded.clone_from(&listed_urls);
                    seed_links = nav.discovered_links_with_titles;
                    seed_docs_hints = nav.docs_index_hints;
                }
            }
            Ok(nav) if nav.output.status_code >= 400 => {
                failed_pages.push(http_error_failure(
                    ctx,
                    start_url,
                    0,
                    nav.output.status_code,
                ));
            }
            Ok(_) => {}
            Err(err @ FetchError::Challenge { .. }) => return Err(anyhow::Error::new(err)),
            Err(e) => failed_pages.push(build_crawl_failure(ctx, start_url, 0, &e)),
        }
    }

    let policy = build_policy(
        options.focus.as_deref(),
        origin.clone(),
        authorized_seed_origin.as_ref(),
        options.path_filter.as_deref(),
    );
    let polite_spacing = resolve_polite_spacing(
        ctx,
        &seed_base_url,
        options.respect_robots,
        options.public_only,
    )
    .await;

    // A focused map spends its result slots on destinations, not the seed.
    if !policy.focus.active() && !listed_urls.is_empty() && policy.allows_path(&seed_base_url) {
        discovered.push(RankedUrl {
            rank: Reverse(0),
            url: seed_base_url.to_string(),
            source: DiscoverySource::Seed,
        });
    }
    let mut sitemap_total_matching = None;
    let mut discovery = SitemapDiscovery::default();
    let mut sitemap_incomplete = false;
    let mut use_html = true;
    let mut docs_index_format: Option<String> = None;

    if options.use_sitemap && !ctx.is_authenticated() {
        if let Some((index, fmt)) = crate::docs_index::discover_and_fetch_index_for_map(
            ctx,
            &seed_base_url,
            seed_docs_hints,
            options.respect_robots,
            options.public_only,
            options.no_cache,
            polite_spacing,
        )
        .await
        {
            docs_index_format = Some(fmt.as_str().to_string());
            if let Some(focus_query) = options.focus.as_deref() {
                if let Ok(hits) = crate::docs_index::query_docs_index_admitted(
                    index,
                    focus_query.to_string(),
                    limit.saturating_mul(4).max(32),
                )
                .await
                {
                    let mut anchors_per_page: std::collections::HashMap<String, usize> =
                        std::collections::HashMap::new();
                    let mut seen_exact: HashSet<String> = HashSet::new();
                    for (idx_pos, hit) in hits.into_iter().enumerate() {
                        let Ok(parsed_hit) = Url::parse(&hit.url) else {
                            continue;
                        };
                        let mut page_only = parsed_hit.clone();
                        page_only.set_fragment(None);
                        if !policy.allows_origin(&page_only) || !policy.allows_path(&page_only) {
                            continue;
                        }
                        let base_norm = normalize_crawl_url(&page_only);
                        let has_frag = parsed_hit.fragment().is_some_and(|f| !f.is_empty());
                        let exact_key = if has_frag {
                            format!("{base_norm}#{}", parsed_hit.fragment().unwrap_or(""))
                        } else {
                            base_norm.clone()
                        };
                        if !seen_exact.insert(exact_key) {
                            continue;
                        }
                        let slot = anchors_per_page.entry(base_norm.clone()).or_insert(0);
                        if *slot >= 3 {
                            continue;
                        }
                        *slot += 1;
                        listed_urls.insert(base_norm);
                        // Full-text searchable indexes (`Sphinx`, `MkDocs`, `RustdocAll`) match
                        // page body text and symbols absent from URL paths, so they outrank
                        // URL-only sitemap matches. Curated `/llms.txt` files are often sparse
                        // product hubs (e.g. links to `/<product>/llms.txt`) and must compete
                        // on the same `LinkFocus::rank` term-match scale as sitemap/HTML URLs so
                        // low-overlap hub entries cannot crowd out exact multi-term sitemap hits.
                        let rank = if fmt == crate::docs_index::DocsIndexFormat::LlmsTxt {
                            let is_sub_index = parsed_hit.path().ends_with("/llms.txt")
                                || parsed_hit.path().ends_with("/llms-full.txt");
                            let has_author_desc = !is_sub_index
                                && !hit.snippet.is_empty()
                                && !hit.snippet.starts_with("llms.txt ");
                            if has_author_desc {
                                let label = format!("{} {}", hit.title, hit.snippet);
                                policy.focus.rank(&parsed_hit, Some(label.as_str()))
                            } else {
                                policy.focus.rank(&parsed_hit, Some(hit.title.as_str()))
                            }
                        } else {
                            Reverse((10_000usize).saturating_sub(idx_pos))
                        };
                        discovered.push(RankedUrl {
                            rank,
                            url: hit.url,
                            source: DiscoverySource::DocsIndex,
                        });
                    }
                }
            } else {
                for raw_url in index.all_page_urls() {
                    let Ok(parsed_u) = Url::parse(&raw_url) else {
                        continue;
                    };
                    if let CandidateKind::Page(norm) = policy.classify_candidate(&parsed_u) {
                        if listed_urls.insert(norm) {
                            discovered.push(RankedUrl {
                                rank: Reverse(1),
                                url: raw_url,
                                source: DiscoverySource::DocsIndex,
                            });
                            if discovered.len() >= limit {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    if options.use_sitemap && (policy.focus.active() || discovered.len() < limit) {
        let sctx = SitemapCtx {
            ctx,
            base_url: &seed_base_url,
            policy: &policy,
            options: &options,
            limit: if policy.focus.active() {
                limit
            } else {
                limit.saturating_sub(discovered.len())
            },
            polite_spacing,
        };
        let sitemap_result = fetch_sitemap(&sctx, &listed_urls, &seed_links, &mut leaves).await;
        sitemaps_fetched = sitemap_result.sitemaps_fetched;
        sitemap_incomplete = sitemap_result.incomplete;
        use_html = sitemap_result.needs_html(limit.saturating_sub(discovered.len()));
        if sitemap_result.page_urls.len() + discovered.len() >= limit {
            sitemap_total_matching = Some(sitemap_result.matches.len());
        }
        discovery = sitemap_result;
        for ((rank, _), url) in std::mem::take(&mut discovery.page_urls) {
            if listed_urls.insert(normalize_url(&url)) {
                discovered.push(RankedUrl {
                    rank,
                    url,
                    source: DiscoverySource::Sitemap,
                });
                if !policy.focus.active() && discovered.len() >= limit {
                    break;
                }
            }
        }
    }

    let mut queue: VecDeque<(String, u32)> = VecDeque::new();
    if use_html {
        let mut frontier = MapFrontier {
            limit,
            policy: &policy,
            listed_urls: &mut listed_urls,
            queued_or_expanded: &mut queued_or_expanded,
            leaves: &mut leaves,
            discovered: &mut discovered,
            queue: &mut queue,
        };
        frontier.admit(seed_links, &seed_parent_url, 0);
    }

    while discovered.len() < limit && pages_attempted < max_attempts {
        let Some((url, depth)) = queue.pop_front() else {
            break;
        };

        let spacing = if pages_attempted == 0 {
            Duration::ZERO
        } else {
            polite_spacing
        };
        pages_attempted += 1;

        let nav = match crate::politeness::with_spacing(
            spacing,
            fetch::fetch_document_with_links(ctx, &url, &map_fetch_opts, true),
        )
        .await
        {
            Ok(n)
                if is_usable_nav(
                    n.output.status_code,
                    n.output.content.is_empty(),
                    n.output.content_outcome,
                ) =>
            {
                n
            }
            Ok(n) if n.output.status_code >= 400 => {
                remove_discovered_url(&mut discovered, &url);
                failed_pages.push(http_error_failure(ctx, &url, depth, n.output.status_code));
                continue;
            }
            Ok(_) => continue,
            Err(e) => {
                remove_discovered_url(&mut discovered, &url);
                failed_pages.push(build_crawl_failure(ctx, &url, depth, &e));
                continue;
            }
        };

        let mut page_url =
            Url::parse(&nav.output.final_url).unwrap_or_else(|_| seed_base_url.clone());
        page_url.set_fragment(None);
        if !policy.allows_origin(&page_url) {
            remove_discovered_url(&mut discovered, &url);
            continue;
        }

        let req_norm = normalize_url(&url);
        let final_norm = normalize_crawl_url(&page_url);
        if final_norm != req_norm {
            match policy.classify_candidate(&page_url) {
                CandidateKind::Page(canon_norm) => {
                    let expand = queued_or_expanded.insert(canon_norm.clone());
                    if listed_urls.insert(canon_norm) {
                        replace_discovered_url(&mut discovered, &url, page_url.to_string());
                    } else {
                        remove_discovered_url(&mut discovered, &url);
                    }
                    if !expand {
                        continue;
                    }
                }
                CandidateKind::DocumentLeaf(leaf_norm, kind) => {
                    remove_discovered_url(&mut discovered, &url);
                    leaves.record(leaf_norm, page_url, url, kind, None, depth);
                    continue;
                }
                CandidateKind::Skip => {
                    remove_discovered_url(&mut discovered, &url);
                    continue;
                }
            }
        }

        let mut frontier = MapFrontier {
            limit,
            policy: &policy,
            listed_urls: &mut listed_urls,
            queued_or_expanded: &mut queued_or_expanded,
            leaves: &mut leaves,
            discovered: &mut discovered,
            queue: &mut queue,
        };
        frontier.admit(nav.discovered_links_with_titles, page_url.as_str(), depth);
    }

    // URLs added by later parents can outrank earlier ones. Preserve
    // discovery order on ties, and lexical order for ordinary maps.
    if policy.focus.active() {
        discovered.sort_by_key(|item| item.rank);
        if discovered.len() > limit {
            discovered.truncate(limit);
        }
    } else {
        discovered.sort_by(|a, b| a.url.cmp(&b.url));
        if discovered.len() > limit {
            discovered.truncate(limit);
        }
    }
    let from_sitemap = discovered
        .iter()
        .filter(|item| item.source == DiscoverySource::Sitemap)
        .count();
    let from_docs_index = discovered
        .iter()
        .filter(|item| item.source == DiscoverySource::DocsIndex)
        .count();
    let discovered: Vec<_> = discovered.into_iter().map(|item| item.url).collect();

    let stop_reason = if discovered.len() >= limit {
        TraversalStopReason::ResultLimitReached
    } else if max_attempts == 0 || (pages_attempted >= max_attempts && !queue.is_empty()) {
        TraversalStopReason::AttemptLimitReached
    } else {
        TraversalStopReason::FrontierExhausted
    };
    let path_filter_hint = map_hint(
        &parsed,
        &seed_base_url,
        options
            .path_filter
            .as_deref()
            .filter(|_| discovered.is_empty()),
        ctx.is_authenticated(),
    );
    Ok(MapResult {
        prefix_counts: if stop_reason != TraversalStopReason::FrontierExhausted {
            discovery.combined_prefixes(&discovered, policy.path_filter)
        } else {
            Vec::new()
        },
        path_filter_hint,
        urls: discovered,
        timing_ms: start.elapsed().as_millis() as u64,
        from_sitemap,
        from_docs_index,
        docs_index_format,
        sitemap_total_matching,
        sitemap_incomplete,
        pages_attempted,
        sitemaps_fetched,
        failed_pages,
        document_leaves: leaves.leaves,
        omitted_document_leaves: leaves.omitted,
        seed_final_origin: Some(origin),
        stop_reason,
    })
}

// A limited, unfocused map is an inventory, not a relevance judgment.
// Compare only eligible siblings. Prefer article links with informative
// labels. Order explicit editions within a label family numerically and
// use the canonical URL to break equally descriptive ties.
fn inventory_ranks(
    links: &fetch::NavigationLinks,
    policy: &DiscoveryPolicy<'_>,
    listed: &HashSet<String>,
) -> HashMap<String, Reverse<usize>> {
    let mut candidates = Vec::new();
    let mut families = BTreeMap::new();
    for (url, label, priority) in links {
        let CandidateKind::Page(norm) = policy.classify_candidate(url) else {
            continue;
        };
        if listed.contains(&norm) {
            continue;
        }
        let label = label.as_deref().unwrap_or_default();
        let words = label
            .split_whitespace()
            .filter(|s| s.chars().any(char::is_alphanumeric))
            .take(6)
            .count();
        if let Some((stem, parts)) = extract::edition::inventory_version(label) {
            families
                .entry((*priority, stem))
                .or_insert_with(Vec::new)
                .push((Reverse(parts), candidates.len()));
        }
        candidates.push((*priority, Reverse(words), 0usize, norm));
    }
    // Compare positions within each family. A version number on a different
    // subject must not win merely because the number is larger.
    for versions in families.values_mut() {
        versions.sort_unstable();
        let mut tier = 0;
        for (i, (parts, slot)) in versions.iter().enumerate() {
            if i > 0 && versions[i - 1].0 != *parts {
                tier += 1;
            }
            candidates[*slot].2 = tier;
        }
    }
    candidates.sort_unstable();
    let count = candidates.len();
    candidates
        .into_iter()
        .enumerate()
        .map(|(i, (_, _, _, url))| (url, Reverse(count - i)))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoverySource {
    Seed,
    Sitemap,
    Html,
    DocsIndex,
}

#[derive(Debug, PartialEq, Eq)]
struct RankedUrl {
    rank: Reverse<usize>,
    url: String,
    source: DiscoverySource,
}

struct MapFrontier<'a> {
    limit: usize,
    policy: &'a DiscoveryPolicy<'a>,
    listed_urls: &'a mut HashSet<String>,
    queued_or_expanded: &'a mut HashSet<String>,
    leaves: &'a mut LeafInventory,
    discovered: &'a mut Vec<RankedUrl>,
    queue: &'a mut VecDeque<(String, u32)>,
}

impl MapFrontier<'_> {
    fn admit(&mut self, mut links: fetch::NavigationLinks, parent_url: &str, parent_depth: u32) {
        let child_depth = parent_depth.saturating_add(1);
        // Let this parent's best K compete with earlier destinations. A weak
        // index link must not displace one of two stronger, tied children.
        let admission_limit = if self.policy.focus.active() {
            links.sort_by_cached_key(|(url, title, _)| {
                self.policy.focus.rank(url, title.as_deref())
            });
            self.discovered.len().saturating_add(self.limit)
        } else {
            let slots = self.limit.saturating_sub(self.discovered.len());
            if links.len() > slots {
                let ranks = inventory_ranks(&links, self.policy, self.listed_urls);
                if ranks.len() > slots {
                    links.sort_by_cached_key(|(url, _, _)| {
                        ranks
                            .get(&normalize_crawl_url(url))
                            .copied()
                            .unwrap_or(Reverse(0))
                    });
                }
            }
            self.limit
        };
        for (mut link, title, _) in links {
            link.set_fragment(None);
            match self.policy.classify_candidate(&link) {
                CandidateKind::Skip => continue,
                CandidateKind::DocumentLeaf(norm, kind) => {
                    self.leaves
                        .record(norm, link.as_str(), parent_url, kind, title, child_depth);
                }
                CandidateKind::Page(norm) => {
                    if !self.listed_urls.contains(&norm) {
                        let rank = self.policy.focus.rank(&link, title.as_deref());
                        if self.discovered.len() >= admission_limit {
                            continue;
                        }
                        self.listed_urls.insert(norm.clone());
                        self.discovered.push(RankedUrl {
                            rank,
                            url: link.to_string(),
                            source: DiscoverySource::Html,
                        });
                    }
                    if self.queued_or_expanded.insert(norm) {
                        self.queue.push_back((link.to_string(), child_depth));
                    }
                }
            }
        }
    }
}

fn remove_discovered_url(discovered: &mut Vec<RankedUrl>, target: &str) {
    if let Some(pos) = discovered.iter().position(|item| item.url == target) {
        discovered.remove(pos);
    }
}

fn replace_discovered_url(discovered: &mut [RankedUrl], target: &str, replacement: String) {
    if let Some(item) = discovered.iter_mut().find(|item| item.url == target) {
        item.url = replacement;
    }
}

fn map_hint(seed: &Url, target: &Url, filter: Option<&str>, authenticated: bool) -> Option<String> {
    let hint = filter.and_then(|f| redirect_filter_hint(seed, target, f, authenticated));
    if authenticated || (seed.origin() == target.origin() && seed.path() == target.path()) {
        return hint;
    }
    let redirected = format!(
        "Seed redirected to {}.",
        fetch::diagnostic_path(target.as_str())
    );
    Some(match hint {
        Some(h) => format!("{redirected} {h}"),
        None => redirected,
    })
}

fn redirect_filter_hint(
    seed: &Url,
    target: &Url,
    filter: &str,
    authenticated: bool,
) -> Option<String> {
    if authenticated {
        return path_filter_hint(seed, filter);
    }
    // Substitute a redirected directory only on the same origin. A landing
    // page on another host still needs the shared-segment logic below.
    if seed.origin() == target.origin()
        && seed.path() != "/"
        && seed.path().ends_with('/')
        && target.path().ends_with('/')
        && !filter.starts_with(target.path())
    {
        if let Some(rest) = filter.strip_prefix(seed.path()) {
            let (parent, alias) = seed.path().strip_suffix('/')?.rsplit_once('/')?;
            let (destination, version) = target.path().strip_suffix('/')?.rsplit_once('/')?;
            if parent != destination
                || alias == version
                || !version
                    .trim_start_matches('v')
                    .starts_with(|c: char| c.is_ascii_digit())
            {
                return None;
            }
            return Some(filter_suggestion(
                filter,
                &format!("{}{rest}", target.path()),
            ));
        }
    }
    path_filter_hint(target, filter)
}

fn path_filter_hint(seed: &Url, filter: &str) -> Option<String> {
    let dir = seed.join(".").ok()?;
    let path = dir.path();
    if path == "/" || path.starts_with(filter) || filter.starts_with(path) {
        return None;
    }
    let suffix = filter.trim_start_matches('/');
    // Replace a landing-page suffix at the longest shared segment sequence.
    let mut base = path;
    let mut best = 0;
    for (i, _) in path.match_indices('/') {
        let start = i + 1;
        let overlap = path[start..]
            .split('/')
            .zip(suffix.split('/'))
            .take_while(|(a, b)| !a.is_empty() && a == b)
            .count();
        if overlap > best {
            base = &path[..start];
            best = overlap;
        }
    }
    let suggestion = format!("{base}{suffix}");
    (suggestion != filter).then(|| filter_suggestion(filter, &suggestion))
}

fn filter_suggestion(filter: &str, suggestion: &str) -> String {
    format!("0 URLs matched --path-filter {filter:?} (paths are matched from origin root; try {suggestion:?})")
}

#[derive(Clone, Default)]
struct PrefixBuckets {
    counts: HashMap<String, usize>,
    has_descendants: bool,
}

fn record_prefix(prefixes: &mut PrefixBuckets, url: &Url, filter: Option<&str>) {
    let path = url.path();
    let depth = filter
        .unwrap_or_default()
        .split('/')
        .filter(|s| !s.is_empty())
        .count();
    let prefix = path
        .match_indices('/')
        .nth(depth + 1)
        .map_or_else(|| if depth == 0 { "/" } else { path }, |(i, _)| &path[..=i]);
    // A direct leaf ending in / and a directory containing deeper URLs
    // have identical bucket keys. Retain depth before discarding the path.
    prefixes.has_descendants |= prefix.len() < path.len();
    *prefixes.counts.entry(prefix.to_owned()).or_default() += 1;
}

fn top_prefixes(prefixes: PrefixBuckets, filter: Option<&str>) -> Vec<PrefixCount> {
    if filter.is_some()
        && !prefixes.has_descendants
        && prefixes.counts.values().all(|&count| count == 1)
    {
        return Vec::new();
    }
    let mut counts: Vec<_> = prefixes
        .counts
        .into_iter()
        .map(|(prefix, count)| PrefixCount { prefix, count })
        .collect();
    counts.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.prefix.cmp(&b.prefix)));
    counts.truncate(8);
    for item in counts.iter_mut().filter(|i| i.prefix.len() > 128) {
        item.prefix.truncate(item.prefix.floor_char_boundary(125));
        item.prefix.push('…');
    }
    counts
}

impl MapResult {
    pub(crate) fn sitemap_cue(&self) -> Option<String> {
        self.sitemap_cue_with_prefixes(true)
    }
    pub(crate) fn sitemap_cue_with_prefixes(&self, include: bool) -> Option<String> {
        let mut cue = self.path_filter_hint.clone().unwrap_or_default();
        let mut push_part = |part: String| {
            if !cue.is_empty() {
                cue.push(' ');
            }
            cue.push_str(&part);
        };
        if let Some(total) = self.sitemap_total_matching {
            let qualifier = if self.sitemap_incomplete {
                "at least "
            } else {
                ""
            };
            push_part(format!(
                "Showing first {} of {qualifier}{total} matching sitemap URLs. Narrow with --path-filter or raise --limit.",
                self.from_sitemap
            ));
        }
        if include && !self.prefix_counts.is_empty() {
            let counts: Vec<_> = self
                .prefix_counts
                .iter()
                .map(|p| format!("{} ({})", p.prefix, p.count))
                .collect();
            push_part(format!("Top prefixes: {}", counts.join(", ")));
        }
        (!cue.is_empty()).then_some(cue)
    }
}

pub fn format_map_output(result: &MapResult, host: &str) -> String {
    let mut out = format!(
        "# Site Map: {}\nFound {} URLs (attempted: {}, stop_reason: {})",
        host,
        result.urls.len(),
        result.pages_attempted,
        result.stop_reason.as_str()
    );
    append_optional_count(&mut out, result.from_sitemap, "from sitemap.xml");
    if let Some(ref fmt) = result.docs_index_format {
        append_optional_count(
            &mut out,
            result.from_docs_index,
            &format!("from {fmt} index"),
        );
    } else {
        append_optional_count(&mut out, result.from_docs_index, "from docs index");
    }
    append_optional_count(&mut out, result.sitemaps_fetched, "sitemaps fetched");
    append_optional_count(&mut out, result.failed_pages.len(), "failed");
    if let Some(cue) = result.sitemap_cue() {
        out.push('\n');
        out.push_str(&cue);
    }
    out.push_str("\n\n");

    for url in &result.urls {
        out.push_str(&format!("- {}\n", url));
    }

    append_traversal_sections(
        &mut out,
        &result.document_leaves,
        &result.failed_pages,
        usize::MAX,
    );
    append_omitted_leaves(&mut out, result.omitted_document_leaves);
    out
}

enum ParsedSitemap {
    Index(Vec<String>),
    UrlSet(Vec<String>),
}

#[derive(Default)]
struct SitemapDiscovery {
    prefixes: PrefixBuckets,
    incomplete: bool,
    matches: HashSet<String>,
    page_urls: BTreeMap<(Reverse<usize>, usize), String>,
    sitemaps_fetched: usize,
}

impl SitemapDiscovery {
    fn combined_prefixes(
        mut self,
        discovered: &[String],
        filter: Option<&str>,
    ) -> Vec<PrefixCount> {
        // Sitemap counts include matches beyond the result limit. Add only
        // distinct final URLs from HTML, including any redirect replacements.
        for url in discovered.iter().filter_map(|u| Url::parse(u).ok()) {
            if !self.matches.contains(&normalize_crawl_url(&url)) {
                record_prefix(&mut self.prefixes, &url, filter);
            }
        }
        top_prefixes(self.prefixes, filter)
    }

    fn needs_html(&self, limit: usize) -> bool {
        self.page_urls.len() < limit && (self.page_urls.is_empty() || self.incomplete)
    }

    fn record_page(
        &mut self,
        url: Url,
        norm: String,
        limit: usize,
        filter: Option<&str>,
        rank: Reverse<usize>,
    ) {
        // Count through the current XML, even after filling the output.
        if self.matches.insert(norm) {
            record_prefix(&mut self.prefixes, &url, filter);
            // Keep only the best K originals while counting the entire XML.
            let key = (rank, self.matches.len());
            if self.page_urls.len() < limit
                || self
                    .page_urls
                    .last_key_value()
                    .is_some_and(|(last, _)| key < *last)
            {
                self.page_urls.insert(key, url.into());
                if self.page_urls.len() > limit {
                    self.page_urls.pop_last();
                }
            }
        }
    }
}

fn is_safe_sitemap_url(
    base_url: &Url,
    target: &Url,
    policy: &DiscoveryPolicy<'_>,
    same_origin: bool,
) -> bool {
    crate::policy::is_safe_subresource_url(base_url, target)
        && (policy.allows_origin(target)
            || (!same_origin
                && policy.authorized_seed_origin.is_none()
                && crate::policy::is_safe_alternate_url(base_url, target)))
}

struct SitemapCtx<'a> {
    ctx: &'a dyn Acquisition,
    base_url: &'a Url,
    policy: &'a DiscoveryPolicy<'a>,
    options: &'a MapOptions,
    limit: usize,
    polite_spacing: Duration,
}

impl SitemapCtx<'_> {
    fn safe_url(&self, raw: &str, same_origin: bool) -> Option<(Url, String)> {
        let parsed = Url::parse(raw).ok()?;
        is_safe_sitemap_url(self.base_url, &parsed, self.policy, same_origin).then(|| {
            let norm = normalize_crawl_url(&parsed);
            (parsed, norm)
        })
    }
}

async fn fetch_sitemap(
    sctx: &SitemapCtx<'_>,
    listed_urls: &HashSet<String>,
    seed_links: &fetch::NavigationLinks,
    leaves: &mut LeafInventory,
) -> SitemapDiscovery {
    let policy = sctx.policy;
    if policy.origin == "null" || sctx.limit == 0 {
        return SitemapDiscovery::default();
    }

    let inventory =
        (!policy.focus.active()).then(|| inventory_ranks(seed_links, policy, listed_urls));
    let mut labels = HashMap::new();
    if policy.focus.active() {
        for (url, title, _) in seed_links {
            if let Some(title) = title {
                labels.insert(normalize_crawl_url(url), title.as_str());
            }
        }
    }
    let mut queue = VecDeque::new();
    let mut queued_sitemaps: HashSet<String> = HashSet::new();
    let mut visited_sitemaps: HashSet<String> = HashSet::new();
    let mut result = SitemapDiscovery::default();

    let Ok(robots_client) = sctx.ctx.robots_client() else {
        return SitemapDiscovery::default();
    };

    let rules = sctx
        .ctx
        .robots()
        .sitemap_rules(
            &robots_client,
            sctx.base_url.as_str(),
            sctx.options.public_only,
        )
        .await;
    let mut queue_sitemap = |url: String| {
        if let Ok(parsed) = Url::parse(&url) {
            queued_sitemaps.insert(normalize_crawl_url(&parsed));
        }
        queue.push_back((url, 0, false));
    };
    if let Some(rules) = &rules {
        for url in &rules.sitemaps {
            queue_sitemap(url.clone());
        }
    }
    queue_sitemap(format!("{}/sitemap.xml", policy.origin));

    let mut fallback = sctx
        .base_url
        .join("sitemap.xml")
        .ok()
        .filter(|url| url.path() != "/sitemap.xml");
    while let Some((sitemap_url, depth, same_origin)) = queue.pop_front().or_else(|| {
        fallback
            .take()
            .filter(|_| result.matches.is_empty())
            .map(|url| (url.into(), 0, true))
    }) {
        let Some((parsed_sm, sitemap_norm)) = sctx.safe_url(&sitemap_url, same_origin) else {
            result.incomplete |= depth > 0;
            continue;
        };
        if visited_sitemaps.contains(&sitemap_norm) {
            continue;
        }
        if visited_sitemaps.len() >= MAX_SITEMAPS || result.page_urls.len() >= sctx.limit {
            result.incomplete = true;
            break;
        }
        visited_sitemaps.insert(sitemap_norm);

        let Some(resp) = get_sitemap(sctx, parsed_sm, same_origin).await else {
            result.incomplete |= depth > 0;
            continue;
        };

        let Some(parsed) =
            parse_sitemap_response(resp.status, &resp.body, resp.content_type.as_deref())
        else {
            result.incomplete |= depth > 0;
            continue;
        };
        result.sitemaps_fetched += 1;
        match parsed {
            ParsedSitemap::Index(children) => {
                if depth < MAX_SITEMAP_DEPTH {
                    for child in children {
                        let Some((_, norm)) = sctx.safe_url(&child, same_origin) else {
                            result.incomplete = true;
                            continue;
                        };
                        if visited_sitemaps.contains(&norm) || queued_sitemaps.contains(&norm) {
                            continue;
                        }
                        if visited_sitemaps.len() + queue.len() >= MAX_SITEMAPS {
                            result.incomplete = true;
                            break;
                        }
                        queued_sitemaps.insert(norm);
                        queue.push_back((child, depth + 1, same_origin));
                    }
                } else if !children.is_empty() {
                    result.incomplete = true;
                }
            }
            ParsedSitemap::UrlSet(urls) => {
                for url in urls {
                    let Ok(mut parsed_url) = Url::parse(&url) else {
                        continue;
                    };
                    parsed_url.set_fragment(None);
                    if sctx.options.respect_robots
                        && rules
                            .as_ref()
                            .is_some_and(|rules| !rules.is_url_allowed_parsed(&parsed_url))
                    {
                        continue;
                    }
                    match policy.classify_candidate(&parsed_url) {
                        CandidateKind::Skip => continue,
                        CandidateKind::DocumentLeaf(norm, kind) => {
                            leaves.record(norm, parsed_url, &sitemap_url, kind, None, 0);
                        }
                        CandidateKind::Page(norm) => {
                            if !listed_urls.contains(&norm) {
                                let rank = match &inventory {
                                    Some(ranks) => ranks.get(&norm).copied().unwrap_or(Reverse(0)),
                                    None => {
                                        policy.focus.rank(&parsed_url, labels.get(&norm).copied())
                                    }
                                };
                                result.record_page(
                                    parsed_url,
                                    norm,
                                    sctx.limit,
                                    policy.path_filter,
                                    rank,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    result
}

async fn get_sitemap(
    sctx: &SitemapCtx<'_>,
    mut url: Url,
    same_origin: bool,
) -> Option<crate::transport::HttpResponse> {
    let public_only = sctx.options.public_only;
    let options = crate::transport::RequestHeaderOptions {
        public_only,
        named_host: sctx.base_url.host_str().map(str::to_string),
        disable_redirects: true,
        ..Default::default()
    };
    let client = sctx.ctx.robots_client().ok()?;
    let deadline = tokio::time::Instant::now() + client.default_timeout();
    for _ in 0..=10 {
        if !is_safe_sitemap_url(sctx.base_url, &url, sctx.policy, same_origin)
            || (sctx.options.respect_robots
                && !sctx
                    .ctx
                    .robots()
                    .is_allowed_with_policy(&client, url.as_str(), public_only)
                    .await)
        {
            return None;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let response = tokio::time::timeout_at(
            deadline,
            crate::politeness::with_spacing(
                sctx.polite_spacing,
                client.get_with_request_options(
                    url.as_str(),
                    remaining,
                    crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES,
                    &options,
                ),
            ),
        )
        .await
        .ok()?
        .ok()?;
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Some(response);
        }
        let next = url.join(response.location_header.as_deref()?).ok()?;
        if !crate::policy::is_safe_redirect_url(&url, &next) {
            return None;
        }
        url = next;
    }
    None
}

fn parse_sitemap_response(
    status: u16,
    bytes: &[u8],
    content_type: Option<&str>,
) -> Option<ParsedSitemap> {
    if status >= 400 {
        return None;
    }
    parse_sitemap_xml(&decode_sitemap_body(bytes, content_type)?)
}

fn decode_sitemap_body(body: &[u8], content_type: Option<&str>) -> Option<String> {
    if body.starts_with(&[0x1f, 0x8b]) {
        let decoder = GzDecoder::new(body);
        let mut limited = decoder.take(MAX_SITEMAP_DECOMPRESSED_BYTES + 1);
        let mut out = Vec::new();
        limited.read_to_end(&mut out).ok()?;
        if out.len() as u64 > MAX_SITEMAP_DECOMPRESSED_BYTES {
            return None;
        }
        Some(extract::decode_text_bytes(&out, None))
    } else {
        Some(extract::decode_text_bytes(body, content_type))
    }
}

fn fuzz_policies() -> (Url, DiscoveryPolicy<'static>, DiscoveryPolicy<'static>) {
    let base_url = Url::parse("https://fuzz.example/").expect("valid static base URL");
    let unfiltered = DiscoveryPolicy {
        focus: LinkFocus::default(),
        origin: "https://fuzz.example".to_string(),
        authorized_seed_origin: None,
        path_filter: None,
    };
    let filtered = DiscoveryPolicy {
        focus: LinkFocus::default(),
        origin: "https://fuzz.example".to_string(),
        authorized_seed_origin: None,
        path_filter: Some("/docs/"),
    };
    (base_url, unfiltered, filtered)
}

fn assert_safe_sitemap_target(target: &Url, expected_origin: Option<&str>) {
    assert_eq!(target.scheme(), "https");
    if let Some(origin) = expected_origin {
        assert_eq!(target.origin().ascii_serialization(), origin);
    }
    assert!(target.username().is_empty() && target.password().is_none());
    let host = target.host_str().expect("https URL has host");
    assert!(!crate::policy::is_local_or_private_host(host));
}

/// Fuzz/regression entry point exercising XML sitemap parsing and sitemap URL admission
/// (`DiscoveryPolicy::classify_candidate` + `is_safe_sitemap_url`, mirroring `fetch_sitemap`).
#[doc(hidden)]
pub fn fuzz_parse_sitemap(xml: &str) {
    let (base_url, unfiltered, filtered) = fuzz_policies();

    let Some(parsed) = parse_sitemap_xml(xml) else {
        return;
    };
    match parsed {
        ParsedSitemap::Index(children) => {
            for child in children.into_iter().take(256) {
                let Ok(target) = Url::parse(&child) else {
                    continue;
                };
                let safe_same = is_safe_sitemap_url(&base_url, &target, &unfiltered, true);
                let safe_alt = is_safe_sitemap_url(&base_url, &target, &unfiltered, false);
                if safe_same {
                    assert!(
                        safe_alt,
                        "same-origin safe sitemap URL must also be safe when alternate domains are allowed"
                    );
                    assert_safe_sitemap_target(&target, Some(&unfiltered.origin));
                }
                if safe_alt {
                    assert_safe_sitemap_target(&target, None);
                }
            }
        }
        ParsedSitemap::UrlSet(urls) => {
            for mut parsed_url in urls
                .into_iter()
                .take(256)
                .filter_map(|u| Url::parse(&u).ok())
            {
                parsed_url.set_fragment(None);
                let (unfiltered_kind, filtered_kind) = (
                    unfiltered.classify_candidate(&parsed_url),
                    filtered.classify_candidate(&parsed_url),
                );
                match &unfiltered_kind {
                    CandidateKind::Page(norm) | CandidateKind::DocumentLeaf(norm, _) => {
                        assert!(matches!(parsed_url.scheme(), "http" | "https"));
                        assert_eq!(parsed_url.origin().ascii_serialization(), unfiltered.origin);
                        assert!(!norm.contains('#'));
                        if matches!(unfiltered_kind, CandidateKind::Page(_)) {
                            assert!(!is_static_skip_extension(&parsed_url));
                        }
                    }
                    CandidateKind::Skip => assert!(
                        matches!(filtered_kind, CandidateKind::Skip),
                        "path_filter must be strictly narrower than unfiltered admission"
                    ),
                }
                if !matches!(filtered_kind, CandidateKind::Skip) {
                    assert!(
                        parsed_url.path().starts_with("/docs/"),
                        "admitted filtered candidate escaped /docs/ path_filter: {parsed_url}"
                    );
                }
            }
        }
    }
}

/// Fuzz/regression helper asserting sitemap URL admission rejects cross-origin, non-HTTP(S),
/// credential-bearing, scheme-downgrade, and SSRF targets while admitting valid same-origin paths.
#[doc(hidden)]
pub fn fuzz_check_sitemap_url_admission(candidate: &str) {
    let (base_url, unfiltered, filtered) = fuzz_policies();

    for blocked in [
        "http://127.0.0.1/sitemap.xml",
        "https://127.0.0.1/sitemap.xml",
        "https://169.254.169.254/latest/meta-data/",
        "https://user:pass@fuzz.example/sitemap.xml",
        "http://fuzz.example/sitemap.xml",
        "https://evil.example/sitemap.xml",
        "javascript:alert(1)",
        "file:///etc/passwd",
    ] {
        if let Ok(u) = Url::parse(blocked) {
            for same_origin in [true, false] {
                assert!(
                    !is_safe_sitemap_url(&base_url, &u, &unfiltered, same_origin),
                    "sitemap index must reject unsafe URL (same_origin={same_origin}): {blocked}"
                );
            }
            if u.origin().ascii_serialization() != unfiltered.origin {
                assert!(
                    matches!(unfiltered.classify_candidate(&u), CandidateKind::Skip),
                    "urlset admission must reject cross-origin/non-http URL: {blocked}"
                );
            }
        }
    }

    // Exercise arbitrary fuzzed candidate through both index safety and urlset admission.
    if let Ok(mut u) = Url::parse(candidate) {
        if is_safe_sitemap_url(&base_url, &u, &unfiltered, true) {
            assert_safe_sitemap_target(&u, Some(&unfiltered.origin));
        }
        u.set_fragment(None);
        if !matches!(filtered.classify_candidate(&u), CandidateKind::Skip) {
            assert_eq!(u.origin().ascii_serialization(), unfiltered.origin);
            assert!(u.path().starts_with("/docs/"));
            assert!(!matches!(
                unfiltered.classify_candidate(&u),
                CandidateKind::Skip
            ));
        }
    }
}

// Validate the sitemap envelope and nesting without building a DOM tree.
fn parse_sitemap_xml(xml: &str) -> Option<ParsedSitemap> {
    use quick_xml::events::Event;
    let mut reader = extract::xml::new_ns_reader(xml, true);
    let (mut depth, mut index, mut root_ns, mut in_entry) = (0usize, None, None, false);
    let (mut urls, mut location): (Vec<String>, Option<String>) = (Vec::new(), None);
    loop {
        match reader.read_resolved_event() {
            Ok((_, Event::Decl(_) | Event::DocType(_))) if index.is_none() => {}
            Ok((_, Event::PI(_) | Event::Comment(_))) => {}
            Ok((ns, ref ev @ (Event::Start(ref e) | Event::Empty(ref e)))) => {
                if location.is_some() || depth >= extract::xml::MAX_XML_DEPTH {
                    return None;
                }
                let (local, elem_ns) = (
                    e.local_name().into_inner(),
                    extract::xml::NsRef::from_resolve(ns),
                );
                if depth == 0 {
                    if index.is_some() {
                        return None;
                    }
                    index = Some(match local {
                        "sitemapindex" => true,
                        "urlset" => false,
                        _ => return None,
                    });
                    root_ns = Some(extract::xml::RootNs::from_ref(elem_ns));
                } else if matches!(ev, Event::Start(_))
                    && root_ns.as_ref().is_some_and(|r| r.matches(&elem_ns))
                {
                    if depth == 1 {
                        in_entry = local == if index? { "sitemap" } else { "url" };
                    } else if depth == 2 && in_entry && local == "loc" {
                        location = Some(String::new());
                    }
                }
                depth += usize::from(matches!(ev, Event::Start(_)));
            }
            Ok((_, Event::End(_))) => {
                depth = depth.checked_sub(1)?;
                in_entry &= depth != 1;
                if let Some(v) = location.take() {
                    urls.push(v.trim().to_owned());
                }
            }
            Ok((_, ref ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_)))) => {
                if depth == 0 && !matches!(ev, Event::Text(t) if t.trim().is_empty()) {
                    return None;
                }
                if let Some(v) = &mut location {
                    v.push_str(&extract::xml::event_text(ev).unwrap());
                }
            }
            Ok((_, Event::Eof)) => break,
            Ok((_, Event::Decl(_) | Event::DocType(_))) | Err(_) => return None,
        }
    }
    let is_index = index?;
    (depth == 0).then_some(if is_index {
        ParsedSitemap::Index(urls)
    } else {
        ParsedSitemap::UrlSet(urls)
    })
}

fn normalize_url(url: &str) -> String {
    Url::parse(url).map_or_else(|_| url.to_string(), |u| normalize_crawl_url(&u))
}

/// Returns the URL host string for display output, falling back to `raw`.
pub fn url_host_or_raw(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| raw.to_string())
}

fn get_origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

fn is_same_origin(url: &Url, origin: &str) -> bool {
    url.origin().ascii_serialization() == origin
}

const STATIC_SKIP_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".gif", ".svg", ".webp", ".ico", ".bmp", ".zip", ".tar", ".gz",
    ".rar", ".css", ".js", ".woff", ".woff2", ".ttf", ".eot", ".mp3", ".mp4", ".avi", ".mov",
    ".wmv", ".flv", ".xml",
];

/// Classifies a URL path into a supported non-HTML document or dataset leaf kind.
pub fn classify_document_leaf(url: &Url) -> Option<DocumentLeafKind> {
    let ext = url.path().rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => Some(DocumentLeafKind::Pdf),
        "json" => Some(DocumentLeafKind::Json),
        "ndjson" | "jsonl" => Some(DocumentLeafKind::Ndjson),
        "csv" => Some(DocumentLeafKind::Csv),
        "tsv" => Some(DocumentLeafKind::Tsv),
        "rss" | "atom" => Some(DocumentLeafKind::Feed),
        _ => None,
    }
}

fn is_static_skip_extension(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    STATIC_SKIP_EXTENSIONS.iter().any(|ext| path.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_prioritizes_content_and_map_hints_use_the_seed_directory() {
        let url = Url::parse("https://example.org/uv/").unwrap();
        let html = extract::ParsedHtml::parse(
            r#"<header><a href="/nav">Nav</a></header>
            <a href="/normal">Other</a><main><a href="/guide">Guide</a></main>
            <article><a href="/doc">Doc</a></article><div role="main"><a href="/api">API</a></div>"#,
        );
        let links = html.links(&url);
        assert_eq!(
            links.iter().map(Url::path).collect::<Vec<_>>(),
            ["/guide", "/doc", "/api", "/normal", "/nav"]
        );
        assert!(path_filter_hint(&url, "/concepts/")
            .unwrap()
            .contains("/uv/concepts/"));
        assert!(path_filter_hint(&url, "/uv/concepts/").is_none());
        assert!(path_filter_hint(&url, "/uv/").is_none());
    }

    #[test]
    fn redirected_directory_replaces_the_original_prefix() {
        let seed = Url::parse("https://example.org/docs/stable/").unwrap();
        let target = seed.join("/docs/2.0/?secret").unwrap();
        let filter = Some("/docs/stable/data/");
        for path in ["/login/", "/maintenance/", "/docs/login/"] {
            assert!(redirect_filter_hint(
                &seed,
                &seed.join(path).unwrap(),
                "/docs/stable/data/",
                false
            )
            .is_none());
        }
        assert!(redirect_filter_hint(
            &seed.join("/en/latest/").unwrap(),
            &seed.join("/en/v3/").unwrap(),
            "/en/latest/data/",
            false
        )
        .unwrap()
        .contains("/en/v3/data/"));
        let hint = map_hint(&seed, &target, filter, false).unwrap();
        assert!(
            hint.contains(r#"try "/docs/2.0/data/""#) && !hint.contains("secret"),
            "{hint}"
        );
        assert!(map_hint(&seed, &target, filter, true).is_none());
        assert!(
            !map_hint(&seed, &target, Some("/docs/stablex/data/"), false)
                .unwrap()
                .contains("/docs/2.0/data/")
        );
    }

    #[test]
    fn redirected_filter_uses_shared_path_once() {
        let seed = Url::parse("https://docs.example.org/latest/").unwrap();
        let target =
            Url::parse("https://example.org/docs/validation/latest/get-started/?secret#hidden")
                .unwrap();
        let hint = map_hint(&seed, &target, Some("/latest/concepts/"), false).unwrap();
        assert!(hint.contains("https://example.org/docs/validation/latest/get-started/"));
        assert!(hint.contains("/docs/validation/latest/concepts/"));
        assert!(!hint.contains("get-started/latest") && !hint.contains("secret"));
        assert!(map_hint(&seed, &target, None, true).is_none());
    }

    #[test]
    fn incomplete_sitemap_combines_html_prefixes_at_limit() {
        let mut discovery = SitemapDiscovery {
            incomplete: true,
            ..Default::default()
        };
        let filter = Some("/docs/");
        let url = Url::parse("https://example.org/docs/a/").unwrap();
        discovery.record_page(
            url.clone(),
            normalize_crawl_url(&url),
            2,
            filter,
            Reverse(0),
        );
        assert!(discovery.needs_html(2));
        let mut urls: Vec<_> = discovery.page_urls.values().cloned().collect();
        urls.push("https://example.org/docs/models/foo".into());
        let counts = discovery.combined_prefixes(&urls, filter);
        assert_eq!(counts.len(), 2);
        assert_eq!(counts[1].prefix, "/docs/models/");
        assert!(counts.iter().all(|c| c.count == 1));
    }

    #[test]
    fn filtered_prefixes_go_one_level_deeper() {
        let mut counts = PrefixBuckets::default();
        let url = Url::parse("https://example.org/docs/latest/api/start").unwrap();
        record_prefix(&mut counts, &url, Some("/docs/latest/"));
        assert_eq!(counts.counts["/docs/latest/api/"], 1);
    }

    #[test]
    fn flat_filtered_leaf_counts_are_silent_unless_a_bucket_is_useful() {
        let counts = |paths: &[&str]| {
            let mut buckets = PrefixBuckets::default();
            let filter = Some("/docs/");
            for path in paths {
                let url = Url::parse(&format!("https://example.org/docs/{path}")).unwrap();
                record_prefix(&mut buckets, &url, filter);
            }
            top_prefixes(buckets, filter)
        };
        assert!(counts(&["a.html", "b.html"]).is_empty());
        assert!(counts(&["a/", "b/", "c"]).is_empty());
        assert_eq!(counts(&["a/", "b/child/"]).len(), 2);
        assert_eq!(counts(&["a/?v=1", "a/?v=2"])[0].count, 2);
        assert_eq!(counts(&["a/one/", "a/two/", "b/"])[0].count, 2);
        assert_eq!(counts(&["a.html", "api/item"]).len(), 2);
        let repeated = counts(&["a.html?v=1", "a.html?v=2", "b.html"]);
        assert_eq!(repeated.len(), 2);
        assert_eq!(repeated[0].count, 2);
        assert_eq!(
            top_prefixes(
                PrefixBuckets {
                    counts: HashMap::from([("/a.html".into(), 1)]),
                    ..Default::default()
                },
                None
            )
            .len(),
            1
        );
    }

    #[test]
    fn deep_link_priority_propagates_and_wrapped_navbars_rank_last() {
        let url = Url::parse("https://example.org").unwrap();
        let links = (0..2000)
            .map(|i| format!("<a href='/{i}'>Item</a>"))
            .collect::<String>();
        let deep = format!(
            "<nav><article>{}{links}{} </article></nav><main><a href='/first'>First</a></main>",
            "<div>".repeat(4000),
            "</div>".repeat(4000)
        );
        let ranked = extract::ParsedHtml::parse(&deep).navigation_links(&url);
        assert_eq!(ranked.len(), 2001);
        assert_eq!(ranked[0].2, LinkPriority::Content);
        assert!(ranked[1..].iter().all(|l| l.2 == LinkPriority::Chrome));
        let row = "<tr><td><a href='/a'>A</a> | <a href='/b'>B</a> | <a href='/c'>C</a></td></tr>";
        for prefix in [
            "<div><center>",
            "<img class=logo>",
            "<a href='/'><img class=logo></a><div>",
            "<header>Banner</header>",
        ] {
            for (extra, priority) in [
                ("", LinkPriority::Chrome),
                ("<tr><td>Data</td></tr>", LinkPriority::Normal),
                ("<tr><th>Label</th></tr>", LinkPriority::Normal),
            ] {
                let html =
                    format!("{prefix}<table>{row}{extra}</table><p><a href='/story'>Story</a></p>");
                let ranked = extract::ParsedHtml::parse(&html).navigation_links(&url);
                assert_eq!(
                    ranked.iter().find(|l| l.0.path() == "/a").unwrap().2,
                    priority,
                    "{html}"
                );
            }
        }
    }

    #[test]
    fn bounded_navigation_prefers_content_over_legacy_and_nested_menus() {
        let url = Url::parse("https://example.org/").unwrap();
        let html = extract::ParsedHtml::parse(
            r#"
            <table><tr><td><a href="/home">Home</a></td><td><a href="/about">About</a></td><td><a href="/download">Download</a></td></tr></table>
            <a href="/home"><img class="logo" alt="Home"></a>
            <div class="menu mainmenu"><a href="/docs">Docs</a></div>
            <div class="menu submenu"><a href="/more">More</a></div>
            <nav><article><a href="/promo">Promo</a></article></nav>
            <p><a href="/prose">Prose</a></p>
            <main><header><a href="/banner">Banner</a></header>
            <table><tr><th>Item</th><td><a href="/data">Data</a></td></tr></table>
            <article><a href="/details">Details</a></article>
            <footer><a href="/contact">Contact</a></footer></main>"#,
        );
        let links = html.navigation_links(&url);
        assert_eq!(
            links.iter().take(3).map(|l| l.0.path()).collect::<Vec<_>>(),
            ["/data", "/details", "/prose"]
        );
        assert_eq!(links.len(), 11);
        assert!(links[3..].iter().all(|l| l.2 == LinkPriority::Chrome));
    }

    #[test]
    fn focused_links_use_distinct_label_and_path_terms_only() {
        let focus = LinkFocus::new(Some("What is the refund window for v3.2?"));
        let score = |url, label| focus.rank(&Url::parse(url).unwrap(), Some(label)).0;
        assert_eq!(
            score(
                "https://refund.example/other?window=v3.2#refund",
                "What is the"
            ),
            0
        );
        let repeated = score("https://example.org/refund", "Refund refund refund");
        assert_eq!(repeated, 1);
        let older = score("https://example.org/v3.1", "Refund window");
        assert_eq!(older, score("https://example.org/13", "Refund window"));
        assert_eq!(older, 2);
        assert_eq!(score("https://example.org/v3.20", "Refund window"), older);
        assert!(score("https://example.org/v3.2/refund%20window", "Details") > older);
    }

    #[test]
    fn inventory_ranks_versions_within_eligible_article_labels_only() {
        let base = Url::parse("https://example.org/").unwrap();
        let policy = DiscoveryPolicy {
            focus: LinkFocus::new(None),
            origin: get_origin(&base),
            authorized_seed_origin: None,
            path_filter: Some("/docs/"),
        };
        use LinkPriority::{Chrome, Content};
        let mut links: fetch::NavigationLinks = [
            ("docs/a", "Record format v1", Content),
            ("docs/b", "Record format v2.10", Content),
            ("docs/c", "Record format v2.9", Content),
            ("docs/d", "Header format v99", Content),
            ("docs/e", "Record format v3", Chrome),
            ("docs/f", "Record format v4", Content),
            ("outside", "Record format v5", Content),
        ]
        .into_iter()
        .map(|(path, label, priority)| (base.join(path).unwrap(), Some(label.into()), priority))
        .collect();
        let listed = HashSet::from([base.join("docs/f").unwrap().to_string()]);
        for _ in 0..2 {
            let mut ranks: Vec<_> = inventory_ranks(&links, &policy, &listed)
                .into_iter()
                .collect();
            ranks.sort_by_key(|(_, rank)| *rank);
            assert_eq!(
                ranks
                    .iter()
                    .map(|(url, _)| url.rsplit('/').next().unwrap())
                    .collect::<Vec<_>>(),
                ["b", "d", "c", "a", "e"]
            );
            links.reverse();
        }
    }

    #[test]
    fn focused_sitemap_keeps_the_best_bounded_prefix_and_counts_every_match() {
        let focus = LinkFocus::new(Some("worker queue"));
        let mut discovery = SitemapDiscovery::default();
        for path in [
            "a",
            "queue",
            "worker",
            "worker/queue",
            "worker/queue",
            "other",
        ] {
            let url = Url::parse(&format!("https://example.org/{path}")).unwrap();
            let rank = focus.rank(&url, None);
            discovery.record_page(url.clone(), normalize_crawl_url(&url), 2, None, rank);
            assert!(discovery.page_urls.len() <= 2);
        }
        assert_eq!(discovery.matches.len(), 5);
        assert_eq!(
            discovery.page_urls.into_values().collect::<Vec<_>>(),
            [
                "https://example.org/worker/queue",
                "https://example.org/queue"
            ]
        );
    }

    #[test]
    fn focused_crawl_promotes_a_later_parent_without_widening_scope() {
        let base = Url::parse("https://example.org/").unwrap();
        let policy = DiscoveryPolicy {
            focus: LinkFocus::new(Some("rotate signing keys")),
            origin: get_origin(&base),
            authorized_seed_origin: None,
            path_filter: Some("/docs/"),
        };
        let mut wave = PendingWave::default();
        let mut leaves = LeafInventory::new(1);
        let visited = HashSet::new();
        let mut frontier = CrawlFrontier {
            include_document_leaves: false,
            policy: &policy,
            max_discovered_urls: 1,
            leaves: &mut leaves,
            urls_discovered: 0,
            hit_discovery_limit: false,
        };
        for (path, label) in [
            ("/docs/x", "Start"),
            ("/docs/y", "Signing keys"),
            ("/docs/x#part", "Rotate signing keys"),
            ("https://other.example/docs/rotate", "Rotate signing keys"),
            ("/other", "Rotate signing keys"),
        ] {
            frontier.enqueue(
                &visited,
                &mut wave,
                true,
                vec![(
                    base.join(path).unwrap(),
                    Some(label.to_owned()),
                    LinkPriority::Content,
                )],
                base.as_str(),
                0,
            );
        }
        assert!(frontier.hit_discovery_limit);
        assert_eq!(frontier.urls_discovered, 1);
        assert_eq!(
            wave.ordered.into_values().next().unwrap().0,
            "https://example.org/docs/x"
        );
    }

    #[test]
    fn cross_parent_promotion_and_eviction_at_capacity() {
        use LinkPriority::*;
        let mut wave = PendingWave::default();
        let base = Url::parse("https://example.org/").unwrap();
        let policy = DiscoveryPolicy {
            focus: LinkFocus::default(),
            origin: get_origin(&base),
            authorized_seed_origin: None,
            path_filter: None,
        };
        let visited = HashSet::new();
        let mut leaves = LeafInventory::new(2);
        let mut frontier = CrawlFrontier {
            include_document_leaves: false,
            policy: &policy,
            max_discovered_urls: 2,
            leaves: &mut leaves,
            urls_discovered: 0,
            hit_discovery_limit: false,
        };
        for (parent, links) in [
            ("a", [("/guide", Chrome), ("/nav", Chrome)]),
            ("b", [("/guide#intro", Content), ("/article", Content)]),
        ] {
            let links = links
                .map(|(path, priority)| (base.join(path).unwrap(), None, priority))
                .to_vec();
            frontier.enqueue(
                &visited,
                &mut wave,
                true,
                links,
                base.join(parent).unwrap().as_str(),
                1,
            );
        }
        assert!(frontier.hit_discovery_limit);
        assert_eq!(frontier.urls_discovered, 2);
        assert_eq!(
            wave.ordered
                .into_iter()
                .map(|(((_, priority), _), (url, _))| (priority, url))
                .collect::<Vec<_>>(),
            [
                (Content, base.join("/guide").unwrap().to_string()),
                (Content, base.join("/article").unwrap().to_string())
            ]
        );
    }

    #[test]
    fn subpath_sitemaps_reject_related_hosts_even_without_auth() {
        let base = Url::parse("https://docs.example.org/uv/").unwrap();
        let auth = CanonicalOrigin::from_url(&base).unwrap();
        for pin in [None, Some(&auth)] {
            let policy = DiscoveryPolicy {
                focus: LinkFocus::default(),
                origin: get_origin(&base),
                authorized_seed_origin: pin,
                path_filter: None,
            };
            assert!(is_safe_sitemap_url(
                &base,
                &base.join("index.xml").unwrap(),
                &policy,
                true
            ));
            for host in ["example.org", "cdn.example.org"] {
                let target = Url::parse(&format!("https://{host}/child.xml")).unwrap();
                assert!(!is_safe_sitemap_url(&base, &target, &policy, true));
                assert_eq!(
                    is_safe_sitemap_url(&base, &target, &policy, false),
                    pin.is_none()
                );
            }
        }
    }

    #[test]
    fn prefix_length_is_bounded_at_unicode_boundary() {
        let counts = top_prefixes(
            PrefixBuckets {
                counts: HashMap::from([(format!("/{}/", "界".repeat(100)), 1)]),
                ..Default::default()
            },
            None,
        );
        assert!(counts[0].prefix.len() <= 128 && counts[0].prefix.ends_with('…'));
    }

    #[test]
    fn sitemap_counts_distinct_matches_past_limit() {
        let mut discovery = SitemapDiscovery::default();
        for n in (0..250).chain(0..5) {
            let url = Url::parse(&format!("https://example.org/docs/{n}")).unwrap();
            let norm = normalize_crawl_url(&url);
            discovery.record_page(url, norm, 100, None, Reverse(0));
        }
        assert_eq!(discovery.page_urls.len(), 100);
        assert_eq!(discovery.matches.len(), 250);
        assert_eq!(discovery.prefixes.counts["/docs/"], 250);
        for n in 0..10 {
            discovery
                .prefixes
                .counts
                .insert(format!("/topic{n}/"), n + 1);
        }
        let counts = top_prefixes(discovery.prefixes.clone(), None);
        assert_eq!(counts.len(), 8);
        assert_eq!(counts[0].prefix, "/docs/");
        assert_eq!(counts[7].count, 4);
        assert!(!discovery.needs_html(200));
        discovery.incomplete = true;
        assert!(discovery.needs_html(200));
        assert!(!discovery.needs_html(100));
    }

    #[test]
    fn filtered_map_uses_fragment_free_links_and_rejects_failed_sitemaps() {
        let policy = DiscoveryPolicy {
            focus: LinkFocus::default(),
            origin: "https://example.org".into(),
            authorized_seed_origin: None,
            path_filter: Some("/docs/"),
        };
        let seed = Url::parse("https://example.org/index").unwrap();
        assert!(!policy.allows_path(&seed));
        let mut discovered = Vec::new();
        let mut queue = VecDeque::new();
        let links = ["/docs/a#one", "/docs/a#two", "/index#x"]
            .map(|s| (seed.join(s).unwrap(), None, Default::default()))
            .to_vec();
        let mut listed = HashSet::new();
        let mut queued = HashSet::new();
        let mut leaves = LeafInventory::new(100);
        let mut frontier = MapFrontier {
            limit: 100,
            policy: &policy,
            listed_urls: &mut listed,
            queued_or_expanded: &mut queued,
            leaves: &mut leaves,
            discovered: &mut discovered,
            queue: &mut queue,
        };
        frontier.admit(links, seed.as_str(), 0);
        assert_eq!(
            discovered,
            [RankedUrl {
                rank: Reverse(0),
                url: "https://example.org/docs/a".to_string(),
                source: DiscoverySource::Html,
            }]
        );
        assert_eq!(queue.pop_front(), Some((discovered[0].url.clone(), 1)));
        assert!(queue.is_empty());
        assert!(parse_sitemap_response(404, b"<urlset/>", None).is_none());
        assert!(parse_sitemap_response(200, b"<html/>", None).is_none());
        let xml = "<sm:urlset><sm:url><sm:loc><![CDATA[https://example.org/docs/a?x=1&y=2]]></sm:loc></sm:url></sm:urlset>";
        let Some(ParsedSitemap::UrlSet(urls)) = parse_sitemap_response(200, xml.as_bytes(), None)
        else {
            panic!()
        };
        assert_eq!(urls, ["https://example.org/docs/a?x=1&y=2"]);
    }

    #[test]
    fn sitemap_extended_xml_and_large_trailing_padding() {
        let entry = r#"<url title="x > y"><news:title><![CDATA[<x>]]></news:title>
            <image:loc>bad</image:loc><image:image><loc>bad</loc></image:image>
            <loc>https://example.org/&#97;<!-- comment --><?pi ok?>&#x62;?x=&amp;lt;<![CDATA[&amp;]]></loc></url>"#;
        let xml = format!(
            "<urlset><loc>bad</loc>{}</urlset>{}",
            entry.repeat(2048),
            " ".repeat(1_000_000)
        );
        let Some(ParsedSitemap::UrlSet(urls)) = parse_sitemap_xml(&xml) else {
            panic!()
        };
        assert_eq!(urls, vec!["https://example.org/ab?x=&lt;&amp;"; 2048]);
    }

    #[test]
    fn parse_sitemap_xml_handles_non_ascii_tag_start_without_panicking() {
        let xml = "<é><loc>https://example.com/a</loc><\u{FFFD}><loc>https://example.com/b</loc>";
        assert!(parse_sitemap_xml(xml).is_none());
        assert!(parse_sitemap_xml("<urlset><url></urlset>").is_none());
        assert!(parse_sitemap_xml("<html></html>").is_none());
    }

    #[test]
    fn parse_sitemap_xml_resolves_equivalent_namespace_aliases() {
        let xml = r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
            xmlns:s="http://www.sitemaps.org/schemas/sitemap/0.9"
            xmlns:image="http://www.google.com/schemas/sitemap-image/1.1">
            <s:url><s:loc>https://example.org/a</s:loc></s:url>
            <url><image:image><image:loc>https://example.org/img.png</image:loc></image:image>
            <loc>https://example.org/b</loc></url>
        </urlset>"#;
        let Some(ParsedSitemap::UrlSet(urls)) = parse_sitemap_xml(xml) else {
            panic!("expected aliased namespace sitemap to parse");
        };
        assert_eq!(urls, ["https://example.org/a", "https://example.org/b"]);
    }
}
