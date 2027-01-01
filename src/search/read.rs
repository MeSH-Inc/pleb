use std::collections::HashMap;
use std::sync::Arc;
use tokio::task::JoinSet;

use crate::extract::{parse_url_fragment, ExtractOptions, FragmentParse};
use crate::fetch::{
    fetch_document, fetch_public_shared_projections, public_egress, BatchItemResult, FetchOptions,
    PublicFetchRequest, PublicRequestError, SearchSnippetFallback, SharedProjectionRequest,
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
    /// Per-hit derived-query focus fallback when a validated URL `#anchor` misses.
    pub fallback_focuses: Vec<Option<String>>,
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
    let explicit_focus = (!read_plan.outline)
        .then(|| read_plan.focus.clone())
        .flatten();
    let derived_focus = if read_plan.outline || explicit_focus.is_some() {
        None
    } else {
        derive_read_focus(query)
    };
    let scoped = !sites.is_empty();
    let base_options = FetchOptions {
        extract: ExtractOptions {
            focus: explicit_focus.clone().or_else(|| derived_focus.clone()),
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
        save_unsupported: true,
        ..Default::default()
    };
    let mut requests = Vec::with_capacity(hits.len());
    let mut snippets = Vec::with_capacity(hits.len());
    let mut fallback_focuses = Vec::with_capacity(hits.len());
    for hit in hits {
        let mut hit_options = base_options.clone();
        let mut fallback_focus = None;
        if !read_plan.outline && explicit_focus.is_none() {
            if let Ok(parsed) = url::Url::parse(&hit.url) {
                if let FragmentParse::Valid(target) = parse_url_fragment(parsed.fragment()) {
                    hit_options.extract.focus = None;
                    hit_options.extract.fragment = Some(target);
                    fallback_focus = derived_focus.clone();
                }
            }
        }
        match PublicFetchRequest::new(ctx, &hit.url, hit_options, false) {
            Ok(request) => {
                requests.push(request);
                snippets.push(snippet_fallback(hit));
                fallback_focuses.push(fallback_focus);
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
        fallback_focuses,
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

#[derive(Hash, PartialEq, Eq)]
struct ReadGroupKey {
    destination: String,
    source: SourceMode,
    no_cache: bool,
    search_site: Vec<String>,
    public_only: bool,
}

struct ReadGroup {
    base_request: PublicFetchRequest,
    members: Vec<(usize, SharedProjectionRequest)>,
}

/// Executes prepared search-and-read requests concurrently, grouping compatible multi-anchor
/// hits by fragment-free acquisition identity (`read_destination`) so each underlying page is
/// acquired once per search-and-read operation (`docs/89` §4.4), and attaches preserved
/// [`SearchSnippetFallback`] metadata to any failed fetch items.
pub async fn execute_search_read_requests(
    ctx: Arc<RuntimeContext>,
    prepared: PreparedSearchReadRequests,
) -> Vec<BatchItemResult> {
    if prepared.requests.is_empty() {
        return Vec::new();
    }
    let snippets = prepared.snippets;
    let total = prepared.requests.len();
    let batch_group_id = crate::history::mint_group_id(crate::history::now_epoch_ms());

    // Group compatible hits by fragment-free destination while preserving original indices.
    let mut group_slots: HashMap<ReadGroupKey, usize> = HashMap::new();
    let mut groups: Vec<ReadGroup> = Vec::new();
    for (idx, (req, fallback_focus)) in prepared
        .requests
        .into_iter()
        .zip(prepared.fallback_focuses)
        .enumerate()
    {
        let opts = req.options();
        let key = ReadGroupKey {
            destination: crate::policy::read_destination(req.url()).to_owned(),
            source: opts.source,
            no_cache: opts.no_cache,
            search_site: opts.search_site.clone(),
            public_only: opts.public_only,
        };
        let member = SharedProjectionRequest {
            url: req.url().to_owned(),
            extract: opts.extract.clone(),
            fallback_focus,
            metadata_only: req.metadata_only(),
        };
        if let Some(&slot) = group_slots.get(&key) {
            groups[slot].members.push((idx, member));
        } else {
            let slot = groups.len();
            group_slots.insert(key, slot);
            groups.push(ReadGroup {
                base_request: req,
                members: vec![(idx, member)],
            });
        }
    }

    const CONCURRENCY: usize = 4;
    let mut iter = groups.into_iter();
    let mut workers: JoinSet<Vec<(usize, BatchItemResult)>> = JoinSet::new();
    let mut results: Vec<(usize, BatchItemResult)> = Vec::with_capacity(total);

    let spawn_group = |workers: &mut JoinSet<Vec<(usize, BatchItemResult)>>,
                       ctx: Arc<RuntimeContext>,
                       group: ReadGroup,
                       batch_group_id: String| {
        workers.spawn(crate::work::inherit(async move {
            let ReadGroup {
                base_request,
                members,
            } = group;
            if members.len() == 1 && members[0].1.fallback_focus.is_none() {
                let (idx, member) = members.into_iter().next().unwrap();
                let mut opts = base_request.options().clone();
                if opts.history_group_id.is_none() {
                    opts.history_group_id = Some(batch_group_id);
                }
                opts.history_batch_index = Some(idx);
                let res = fetch_document(ctx.as_ref(), &member.url, &opts).await;
                return vec![(
                    idx,
                    BatchItemResult::from_result(&member.url, res, member.metadata_only),
                )];
            }
            let projections: Vec<SharedProjectionRequest> =
                members.iter().map(|(_, m)| m.clone()).collect();
            match fetch_public_shared_projections(&ctx, &base_request, &projections).await {
                Ok(outputs) => members
                    .into_iter()
                    .zip(outputs)
                    .map(|((idx, member), out)| {
                        (
                            idx,
                            BatchItemResult::from_result(
                                &member.url,
                                Ok(out),
                                member.metadata_only,
                            ),
                        )
                    })
                    .collect(),
                Err(err) => {
                    let msg = err.to_string();
                    let kind = err.kind().to_string();
                    let block_reason = err.block_reason();
                    let exit_code = err.exit_code().clamp(1, 255) as u8;
                    let saved_file = err.saved_file().cloned().map(Box::new);
                    members
                        .into_iter()
                        .map(|(idx, member)| {
                            (
                                idx,
                                BatchItemResult::Failure(crate::fetch::BatchItemFailure {
                                    url: crate::fetch::failure_url(&member.url),
                                    ok: false,
                                    error: msg.clone(),
                                    kind: kind.clone(),
                                    block_reason,
                                    exit_code,
                                    saved_file: saved_file.clone(),
                                    search_snippet: None,
                                }),
                            )
                        })
                        .collect()
                }
            }
        }));
    };

    for _ in 0..CONCURRENCY {
        let Some(group) = iter.next() else { break };
        spawn_group(
            &mut workers,
            Arc::clone(&ctx),
            group,
            batch_group_id.clone(),
        );
    }
    while let Some(joined) = workers.join_next().await {
        if let Ok(mut items) = joined {
            results.append(&mut items);
        }
        if let Some(group) = iter.next() {
            spawn_group(
                &mut workers,
                Arc::clone(&ctx),
                group,
                batch_group_id.clone(),
            );
        }
    }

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
    if let Some(label) = row.fragment_matched.as_deref() {
        cues.push(format!("Fragment: #{label}"));
    }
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
