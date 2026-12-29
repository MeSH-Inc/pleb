use std::sync::Arc;

use crate::extract::ExtractOptions;
use crate::fetch::{
    fetch_public_batch, public_egress, BatchItemResult, FetchOptions, PublicFetchRequest,
    PublicRequestError, SearchSnippetFallback,
};
use crate::policy::SourceMode;
use crate::runtime::RuntimeContext;

use super::{
    derive_read_focus, resolve_search_read_sites, search, SearchOptions, SearchResponse,
    SearchResult,
};

/// Validated search-and-read projection settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchReadPlan {
    pub max_bytes: usize,
    pub focus: Option<String>,
    pub outline: bool,
    pub no_links: bool,
}

/// Prepared public fetch requests paired with their search snippet fallbacks.
pub struct PreparedSearchReadRequests {
    pub requests: Vec<PublicFetchRequest>,
    pub snippets: Vec<SearchSnippetFallback>,
    pub omitted: usize,
    pub max_bytes: usize,
}

impl PreparedSearchReadRequests {
    /// Links search-and-read child fetches to their parent search history receipt ID.
    pub fn set_history_parent_id(&mut self, parent_id: Option<String>) {
        if let Some(pid) = parent_id {
            for req in &mut self.requests {
                req.set_history_parent_id(Some(pid.clone()));
            }
        }
    }

    pub fn urls(&self) -> impl Iterator<Item = &str> {
        self.requests.iter().map(PublicFetchRequest::url)
    }
}

fn snippet_fallback(hit: &SearchResult) -> SearchSnippetFallback {
    SearchSnippetFallback {
        title: hit.title.clone(),
        snippet: hit.snippet.clone(),
        published_date: hit.published_date.clone(),
        extra_snippets: hit.extra_snippets.clone(),
        origin_verified: false,
    }
}

/// Builds bounded public fetch requests for search-and-read hits.
///
/// Uses `SourceMode::Auto` (enabling `raw_source`, `markdown_mirror`, and `feed_rewrite`) when no
/// site pin is active, and forces `SourceMode::Literal` + `no_cache` + redirect host enforcement
/// only when `sites` is non-empty.
pub fn prepare_search_read_requests(
    ctx: &RuntimeContext,
    hits: &[SearchResult],
    query: &str,
    sites: Vec<String>,
    read_plan: &SearchReadPlan,
) -> std::result::Result<PreparedSearchReadRequests, PublicRequestError> {
    let focus = if read_plan.outline {
        None
    } else {
        read_plan.focus.clone().or_else(|| derive_read_focus(query))
    };
    let scoped = !sites.is_empty();
    let options = FetchOptions {
        extract: ExtractOptions {
            focus,
            outline: read_plan.outline,
            max_bytes: Some(read_plan.max_bytes),
            include_links: !read_plan.no_links,
            ..Default::default()
        },
        source: if scoped {
            SourceMode::Literal
        } else {
            SourceMode::Auto
        },
        no_cache: scoped,
        search_site: sites,
        ..Default::default()
    };
    let mut requests = Vec::with_capacity(hits.len());
    let mut snippets = Vec::with_capacity(hits.len());
    for hit in hits {
        match PublicFetchRequest::new(ctx, &hit.url, options.clone(), false) {
            Ok(request) => {
                requests.push(request);
                snippets.push(snippet_fallback(hit));
            }
            Err(
                PublicRequestError::InvalidUrl { .. }
                | PublicRequestError::Userinfo { .. }
                | PublicRequestError::PrivateHost { .. },
            ) => continue,
            Err(err) => return Err(err),
        }
    }
    let omitted = hits.len().saturating_sub(requests.len());
    Ok(PreparedSearchReadRequests {
        requests,
        snippets,
        omitted,
        max_bytes: read_plan.max_bytes,
    })
}

/// Result of running search planning before executing any read fetches, so MCP keeps its
/// wire-budget preflight and CLI keeps its output formatting.
pub enum PreparedSearchRead {
    Hits(SearchResponse),
    Read {
        response: SearchResponse,
        prepared: PreparedSearchReadRequests,
    },
}

/// Failure during search-and-read validation, search execution, or read request prep.
#[derive(Debug)]
pub enum SearchReadError {
    InvalidSite(&'static str),
    PublicRequest(PublicRequestError),
    Search(anyhow::Error),
}

impl From<PublicRequestError> for SearchReadError {
    fn from(error: PublicRequestError) -> Self {
        Self::PublicRequest(error)
    }
}

/// Validates public egress and site constraints (when reading), runs the search query,
/// and prepares public read requests with `history_parent_id` wired before execution.
pub async fn plan_search_and_read(
    ctx: &RuntimeContext,
    query: &str,
    options: &SearchOptions,
    read: Option<&SearchReadPlan>,
) -> std::result::Result<PreparedSearchRead, SearchReadError> {
    let sites = if read.is_some() {
        public_egress(ctx)?;
        resolve_search_read_sites(query, options.site.as_deref())
            .map_err(SearchReadError::InvalidSite)?
    } else {
        Vec::new()
    };
    let response = search(ctx, query, options)
        .await
        .map_err(SearchReadError::Search)?;
    let Some(read_plan) = read else {
        return Ok(PreparedSearchRead::Hits(response));
    };
    let mut prepared =
        prepare_search_read_requests(ctx, &response.results, query, sites, read_plan)?;
    prepared.set_history_parent_id(response.history_id.clone());
    Ok(PreparedSearchRead::Read { response, prepared })
}

/// Executes prepared search-and-read requests concurrently and attaches preserved
/// [`SearchSnippetFallback`] metadata to any failed fetch items.
pub async fn execute_search_read_requests(
    ctx: Arc<RuntimeContext>,
    prepared: PreparedSearchReadRequests,
) -> Vec<BatchItemResult> {
    if prepared.requests.is_empty() {
        return Vec::new();
    }
    let snippets = prepared.snippets;
    let mut results = fetch_public_batch(ctx, prepared.requests, 4, |_, _| {}).await;
    results.sort_by_key(|(index, _)| *index);
    results
        .into_iter()
        .map(|(index, mut item)| {
            if let BatchItemResult::Failure(fail) = &mut item {
                if let Some(snippet) = snippets.get(index) {
                    fail.search_snippet = Some(snippet.clone());
                }
            }
            item
        })
        .collect()
}

/// Preserve the distinction between acquisition, focus, and excerpt limits
/// for readers of plain search output. Offsets from ranked text are not
/// interchangeable with offsets in the original projection.
pub fn format_read_cues(
    row: &crate::fetch::BatchItemSuccess,
    source: SourceMode,
    no_links: bool,
) -> Vec<String> {
    use crate::extract::FocusOutcome;
    use crate::fetch::shell_quote;
    let mut cues = vec![format!(
        "Outcome: {} | Truncated: {}",
        row.content_outcome.as_str(),
        row.truncated
    )];
    if let Some(focus) = row.focus_outcome {
        let label = match focus {
            FocusOutcome::Ranked => "ranked",
            FocusOutcome::MissingLiteral => "missing_literal",
            FocusOutcome::NoMatch => "no_match",
        };
        cues.push(format!("Focus: {label}"));
    }
    if let Some(name) = row.focus_section.as_deref() {
        cues.push(format!("Section: {name}"));
    }
    if let Some(warning) = row.warning.as_deref() {
        cues.push(format!("Warning: {warning}"));
    }
    if row.truncated || row.focus_outcome.is_some() {
        let selection = match (&row.focus_section, row.focus_outcome, row.next_offset) {
            (Some(name), _, _) if !name.chars().any(char::is_control) => {
                format!("--section {}", shell_quote(name))
            }
            (_, None, Some(n)) if n > 0 => format!("--offset {n}"),
            _ => "--outline".into(),
        };
        let mode = match source {
            SourceMode::Literal => " --source literal",
            SourceMode::Negotiate => " --source negotiate",
            SourceMode::Auto => "",
        };
        let links = if no_links { " --no-links" } else { "" };
        cues.push(format!(
            "Next: pleb fetch {selection}{mode}{links} --expect-sha256 {} {}",
            row.acquired_sha256,
            shell_quote(&row.url)
        ));
    }
    cues
}
