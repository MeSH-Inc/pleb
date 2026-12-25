use std::sync::Arc;

use crate::extract::ExtractOptions;
use crate::fetch::{
    fetch_public_batch, BatchItemResult, FetchOptions, PublicFetchRequest, PublicRequestError,
    SearchSnippetFallback,
};
use crate::policy::SourceMode;
use crate::runtime::RuntimeContext;

use super::{derive_read_focus, SearchResult};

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
