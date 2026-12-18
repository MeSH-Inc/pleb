use serde_json::{json, Value};
use std::sync::Arc;

use super::fetch::{cut_body, set_omission, set_optional};
use super::{
    clamp_meta_field, serialized_tool_ok_envelope_len, tool_error, tool_error_from_fetch, tool_ok,
    tool_success, wire_url, RpcError, WireBudget, MAX_MCP_BATCH_RESPONSE_BYTES,
};
use crate::arguments::search::SearchPlan;
use crate::arguments::traversal::{CrawlPlan, MapPlan};
use crate::context::RuntimeContext;
use crate::crawl::{self, PublicCrawlRequest, PublicMapRequest};
use crate::fetch::{ContentOutcome, FetchError};
use crate::search;

pub(super) async fn call_search(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    plan: SearchPlan,
    read_bytes: Option<usize>,
) -> std::result::Result<Value, RpcError> {
    let SearchPlan {
        query,
        options: mut opts,
        urls_only,
    } = plan;
    let limit = opts.limit.as_usize();
    let site = search::site_constraint(&query, opts.site.as_deref());
    if read_bytes.is_some() {
        crate::fetch::public_egress(ctx)?;
        let inline = query
            .split_whitespace()
            .filter(|token| {
                token
                    .get(..5)
                    .is_some_and(|s| s.eq_ignore_ascii_case("site:"))
            })
            .count();
        if inline + usize::from(opts.site.is_some()) > 1
            || ((inline > 0 || opts.site.is_some()) && site.is_none())
        {
            return Err(RpcError::invalid_params(
                "read_bytes needs a single unambiguous site constraint",
            ));
        }
        opts.read_results = true;
    }
    match search::search(ctx, &query, &opts).await {
        Ok(response) => match read_bytes {
            Some(bytes) => read_search_results(ctx, budget, response, query, site, bytes).await,
            None => format_mcp_search(budget, response, urls_only, limit),
        },
        Err(err) => Ok(tool_error(
            budget.structured,
            json!({
                "error": err.to_string(),
                "kind": "search_error",
                "exit_code": 1,
            }),
        )),
    }
}

// Fetch the bounded candidate set together. Ranking alone cannot rule
// out an equally relevant peer, a cross-reference or a stale edition.
async fn read_search_results(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    response: search::SearchResponse,
    query: String,
    site: Option<String>,
    bytes: usize,
) -> Result<Value, RpcError> {
    use crate::fetch::{self, BatchItemResult, FetchOptions, PublicFetchRequest};
    let options = FetchOptions {
        extract: crate::extract::ExtractOptions {
            focus: Some(query),
            max_bytes: Some(bytes),
            ..Default::default()
        },
        // Do not substitute a mirror for a publisher. An old cached redirect
        // was not checked against this request's site constraint.
        source: crate::policy::SourceMode::Literal,
        no_cache: site.is_some(),
        search_site: site,
        ..Default::default()
    };
    let mut requests = Vec::new();
    for hit in &response.results {
        match PublicFetchRequest::new(ctx, &hit.url, options.clone(), false) {
            Ok(request) => requests.push(request),
            Err(
                fetch::PublicRequestError::InvalidUrl { .. }
                | fetch::PublicRequestError::Userinfo { .. }
                | fetch::PublicRequestError::PrivateHost { .. },
            ) => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let omitted = response.results.len() - requests.len();
    let mut items = Vec::new();
    if !requests.is_empty() {
        super::fetch::preflight_mcp_batch(budget, requests.iter().map(PublicFetchRequest::url))?;
        let mut results = fetch::fetch_public_batch(Arc::clone(ctx), requests, 4, |_, _| {}).await;
        results.sort_by_key(|(index, _)| *index);
        for (_, mut item) in results {
            if let BatchItemResult::Success(row) = &mut item {
                row.next_offset = None;
                row.slice_origin = Default::default();
            }
            items.push((item, Some(bytes)));
        }
    }
    let mut result = super::compact::batch(items);
    let meta = &mut result["structuredContent"];
    meta["provider"] = json!(response.provider);
    if !response.providers_used.is_empty() {
        meta["providers_used"] = json!(response.providers_used);
    }
    set_omission(meta, "omitted_results", omitted);
    set_omission(meta, "collapsed_duplicates", response.collapsed_duplicates);
    Ok(result)
}

pub(super) fn format_mcp_search(
    budget: WireBudget<'_>,
    mut response: search::SearchResponse,
    urls_only: bool,
    limit: usize,
) -> Result<Value, RpcError> {
    let results = std::mem::take(&mut response.results);
    let total = results.len();
    let mut base = json!(response);
    base.as_object_mut().unwrap().remove("results");
    let assemble = |count, summary| {
        let retained: &[search::SearchResult] = &results[..count];
        let mut view = response.clone();
        let text = if urls_only {
            retained
                .iter()
                .map(|result| result.url.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else if summary {
            format!("Search: {} | Retained: {count}/{total}", response.provider)
        } else {
            view.results = retained.to_vec();
            let status = search::format_search_status_line(&view, limit);
            format!("{status}\n\n{}", search::format_results(&view))
        };
        budget.success(text, || {
            let mut metadata = base.clone();
            if urls_only {
                metadata["urls"] = json!(retained.iter().map(|item| &item.url).collect::<Vec<_>>());
                set_omission(&mut metadata, "omitted_urls", total - count);
            } else {
                metadata["results"] = json!(retained);
                set_omission(&mut metadata, "omitted_results", total - count);
            }
            metadata
        })
    };
    if let Some(full) = budget.fitting(assemble(total, false)) {
        return Ok(full);
    }
    let summary = budget.structured && !urls_only;
    budget.require_fit(budget.fit_prefix(total, |count| assemble(count, summary)))
}

fn append_mcp_traversal_sections(
    out: &mut String,
    leaves: &[crawl::DiscoveredDocumentLeaf],
    failures: &[crawl::CrawlFailure],
    max_leaves: usize,
    max_failures: usize,
    section_prefix: &str,
    leaf_follow_up: &str,
) {
    if !leaves.is_empty() {
        out.push_str(section_prefix);
        out.push_str("## Discovered Document Leaves\n");
        let shown = leaves.len().min(max_leaves);
        for leaf in &leaves[..shown] {
            out.push_str(&format!(
                "- [{}] {}",
                leaf.kind.as_str(),
                wire_url(&leaf.url)
            ));
            if let Some(title) = &leaf.title {
                out.push_str(" — ");
                out.push_str(&clamp_meta_field(title, 120));
            }
            out.push_str(leaf_follow_up);
            out.push('\n');
        }
        if shown < leaves.len() {
            out.push_str(&format!(
                "*... {} more document leaves omitted for 256 KiB MCP wire limit*\n",
                leaves.len() - shown
            ));
        }
    }
    if !failures.is_empty() {
        out.push_str(if leaves.is_empty() {
            section_prefix
        } else {
            "\n"
        });
        out.push_str("## Failed Pages\n");
        let shown = failures.len().min(max_failures);
        for fail in &failures[..shown] {
            out.push_str(&format!(
                "- {} (kind={}, depth={}): {}\n",
                wire_url(&fail.url),
                fail.kind,
                fail.depth,
                clamp_meta_field(&fail.error, 200)
            ));
        }
        if shown < failures.len() {
            out.push_str(&format!(
                "*... {} more failed pages omitted for 256 KiB MCP wire limit*\n",
                failures.len() - shown
            ));
        }
    }
}

pub(super) fn format_mcp_crawl_output(
    budget: WireBudget<'_>,
    result: &crawl::CrawlResult,
    seed: &str,
) -> Result<Value, RpcError> {
    use std::fmt::Write as _;
    let total = result.pages.len();
    let total_leaves = result.document_leaves.len();
    let total_failures = result.failed_pages.len();
    let seed_origin = result.seed_final_origin.clone().or_else(|| {
        result
            .pages
            .first()
            .and_then(|page| url::Url::parse(&page.url).ok())
            .map(|url| url.origin().ascii_serialization())
    });
    let host = crawl::url_host_or_raw(seed);
    let assemble = |cap, pages: usize, leaves, failures, headers| {
        let cuts: Vec<_> = result.pages[..pages]
            .iter()
            .map(|page| {
                cut_body(
                    &page.content,
                    cap,
                    None,
                    page.slice_origin,
                    page.next_offset,
                    true,
                    "\n\n[... truncated for 256 KiB MCP wire limit]",
                )
            })
            .collect();
        let output_bytes: usize = cuts.iter().map(|cut| cut.text.len()).sum();
        let mut text = format!(
            "# Crawl Results: {}\nPages: {total} | Attempted: {} | Stop-Reason: {} | Output-Bytes: {} | Time: {}ms",
            clamp_meta_field(&host, 200), result.pages_attempted, result.stop_reason.as_str(),
            output_bytes, result.timing_ms,
        );
        if result.omitted_document_leaves > 0 {
            let _ = write!(
                text,
                " | Document-Leaves-Omitted: {}",
                result.omitted_document_leaves
            );
        }
        if total_failures > 0 {
            let _ = write!(text, " | Failed: {total_failures}");
        }
        if total_leaves > 0 {
            let _ = write!(text, " | Document-Leaves: {total_leaves}");
        }
        if result.remaining_frontier > 0 {
            let _ = write!(text, " | Remaining-Frontier: {}", result.remaining_frontier);
        }
        if let Some(tie) = result.focus_tie {
            let _ = write!(text, "\n{}", tie.cue());
        }
        if let Some(hint) = &result.path_filter_hint {
            let _ = write!(text, "\n{}", clamp_meta_field(hint, 512));
        }
        let mut retained = Vec::new();
        let mut truncated = result.stop_reason != crawl::TraversalStopReason::FrontierExhausted
            || pages < total
            || leaves < total_leaves
            || failures < total_failures
            || result.omitted_document_leaves > 0;
        for (index, (page, cut)) in result.pages[..pages].iter().zip(&cuts).enumerate() {
            let bytes = cut.text.len();
            truncated |= cut.shortened || page.truncated;
            let url = wire_url(&page.url);
            let ordinal = index + 1;
            let conflict = page.claim_conflict.filter(|flag| {
                !cut.shortened
                    && cuts
                        .get(flag.peer_index)
                        .is_some_and(|peer| !peer.shortened)
            });
            let _ = write!(text, "\n\n---\n## [{ordinal}/{total}] {url}");
            if let Some(flag) = conflict {
                let _ = write!(text, "\n{}", flag.cue());
            }
            if headers {
                if let Some(title) = &page.title {
                    let _ = write!(text, "\nTitle: {}", clamp_meta_field(title, 200));
                }
                if let Some(representation) = &page.representation_url {
                    let _ = write!(text, "\nRepresentation-URL: {}", wire_url(representation));
                }
                if !page.alias_urls.is_empty() {
                    let _ = write!(text, "\nAliases: {}", page.alias_urls.join(", "));
                }
                if let Some(warning) = &page.warning {
                    let _ = write!(text, "\nWarning: {}", clamp_meta_field(warning, 240));
                }
            }
            let cached = if page.cached { " | Cached: true" } else { "" };
            let outcome = if page.content_outcome == ContentOutcome::Complete {
                String::new()
            } else {
                format!(" | Outcome: {}", page.content_outcome.as_str())
            };
            let _ = write!(
                text,
                "\nStatus: {} | Strategy: {}{cached}{outcome} | Depth: {} | Bytes: {bytes}",
                page.status_code, page.strategy, page.depth
            );
            if let Some(next_offset) = cut.next_offset {
                let extract = crawl::scope_setting(result.scope, " scope=");
                let _ = write!(text, "\nNext-Offset: {next_offset} (follow up with pleb_fetch url=\"{url}\" offset={next_offset}{extract})");
            }
            if !cut.text.is_empty() {
                let _ = write!(text, "\n\n{}", cut.text);
            }
            if budget.structured {
                let mut entry = json!({
                    "url": page.url, "status_code": page.status_code, "depth": page.depth,
                    "content_bytes": bytes, "acquired_sha256": page.acquired_sha256,
                });
                set_optional(&mut entry, "focus_outcome", page.focus_outcome);
                set_optional(&mut entry, "claim_conflict", conflict);
                set_optional(&mut entry, "focus_section", page.focus_section.as_ref());
                if !cut.shortened {
                    set_optional(&mut entry, "focus_support", page.focus_support.as_ref());
                }
                if headers {
                    set_optional(&mut entry, "requested_url", page.requested_url.as_ref());
                    set_optional(&mut entry, "title", page.title.as_ref());
                    set_optional(
                        &mut entry,
                        "alias_urls",
                        (!page.alias_urls.is_empty()).then_some(&page.alias_urls),
                    );
                } else {
                    let omitted = usize::from(page.requested_url.is_some())
                        + usize::from(page.representation_url.is_some())
                        + page.alias_urls.len();
                    set_omission(&mut entry, "omitted_urls", omitted);
                }
                retained.push(entry);
            }
        }
        if pages < total {
            let _ = write!(
                text,
                "\n\n*... {} more pages omitted for 256 KiB MCP wire limit*",
                total - pages
            );
        }
        if total_leaves > 0 || total_failures > 0 {
            append_mcp_traversal_sections(
                &mut text,
                &result.document_leaves,
                &result.failed_pages,
                leaves,
                failures,
                "\n\n",
                " (follow up with pleb_fetch)",
            );
            text.truncate(text.trim_end().len());
        }
        budget.success(text, || {
            let mut metadata = json!({
                "seed_url": seed, "stop_reason": result.stop_reason, "pages_fetched": total,
                "pages_attempted": result.pages_attempted, "truncated": truncated, "pages": retained,
                "document_leaves": &result.document_leaves[..leaves], "failed_pages": &result.failed_pages[..failures],
            });
            set_optional(&mut metadata, "focus_tie", result.focus_tie);
            set_optional(&mut metadata, "seed_final_origin", seed_origin.as_ref());
            set_optional(&mut metadata,"path_filter_hint",result.path_filter_hint.as_deref().map(|s|clamp_meta_field(s,512)));
            set_omission(&mut metadata, "traversal_omitted_leaves", result.omitted_document_leaves);
            set_omission(&mut metadata, "wire_omitted_pages", total - pages);
            set_omission(&mut metadata, "wire_omitted_leaves", total_leaves - leaves);
            set_omission(&mut metadata, "wire_omitted_failures", total_failures - failures);
            metadata
        })
    };
    let maximum = result
        .pages
        .iter()
        .map(|page| page.content.len())
        .max()
        .unwrap_or(0);
    if let Some(full) = budget.fitting(assemble(maximum, total, total_leaves, total_failures, true))
    {
        return Ok(full);
    }
    for headers in [true, false] {
        if budget.fits(&assemble(0, total, total_leaves, total_failures, headers)) {
            return Ok(budget.fit_prefix(maximum, |cap| {
                assemble(cap, total, total_leaves, total_failures, headers)
            }));
        }
    }
    let pages = fitting_item_count(total, |count| budget.fits(&assemble(0, count, 0, 0, false)));
    let leaves = fitting_item_count(total_leaves, |count| {
        budget.fits(&assemble(0, pages, count, 0, false))
    });
    budget.require_fit(budget.fit_prefix(total_failures, |count| {
        assemble(0, pages, leaves, count, false)
    }))
}

pub(super) fn format_structured_map(
    budget: WireBudget<'_>,
    result: &crawl::MapResult,
    seed: &str,
) -> Result<Value, RpcError> {
    use std::fmt::Write as _;
    let total = result.urls.len();
    let total_leaves = result.document_leaves.len();
    let total_failures = result.failed_pages.len();
    let render = |urls, leaves, failures, prefixes: bool| {
        let mut text = format!(
            "# Site Map: {seed}\nURLs: {total} | From-Sitemap: {} | Attempted: {} | Sitemaps-Fetched: {} | Stop-Reason: {} | Document-Leaves: {total_leaves} | Failed: {total_failures}",
            result.from_sitemap, result.pages_attempted, result.sitemaps_fetched, result.stop_reason.as_str(),
        );
        let mut metadata = json!({
            "seed_url": seed, "stop_reason": result.stop_reason, "total_urls": total,
            "pages_attempted": result.pages_attempted, "sitemaps_fetched": result.sitemaps_fetched,
            "from_sitemap": result.from_sitemap, "urls": &result.urls[..urls],
            "document_leaves": &result.document_leaves[..leaves], "failed_pages": &result.failed_pages[..failures],
            "truncated": result.stop_reason != crawl::TraversalStopReason::FrontierExhausted
                || urls < total || leaves < total_leaves || failures < total_failures || result.omitted_document_leaves > 0,
        });
        if let Some(tie) = result.focus_tie {
            let _ = write!(text, "\n{}", tie.cue());
            metadata["focus_tie"] = json!(tie);
        }
        if result.sitemap_incomplete {
            metadata["sitemap_incomplete"] = json!(true);
        }
        if let Some(cue) = result.sitemap_cue_with_prefixes(prefixes) {
            text.push_str(&format!("\n{cue}"));
            set_optional(
                &mut metadata,
                "sitemap_total_matching",
                result.sitemap_total_matching,
            );
            set_optional(
                &mut metadata,
                "path_filter_hint",
                result.path_filter_hint.as_ref(),
            );
            if !prefixes {
                metadata["truncated"] = json!(true);
            }
            if prefixes && !result.prefix_counts.is_empty() {
                metadata["prefix_counts"] = json!(result.prefix_counts);
            }
        }
        set_optional(
            &mut metadata,
            "seed_final_origin",
            result.seed_final_origin.as_ref(),
        );
        for (label, field, count) in [
            ("URLs", "wire_omitted_urls", total - urls),
            (
                "document leaves",
                "wire_omitted_leaves",
                total_leaves - leaves,
            ),
            (
                "failed pages",
                "wire_omitted_failures",
                total_failures - failures,
            ),
        ] {
            if count > 0 {
                let _ = write!(text, "\n{count} {label} omitted for 256 KiB MCP wire limit");
                set_omission(&mut metadata, field, count);
            }
        }
        if result.omitted_document_leaves > 0 {
            let _ = write!(
                text,
                "\n{} document leaves omitted during traversal",
                result.omitted_document_leaves
            );
            set_omission(
                &mut metadata,
                "traversal_omitted_leaves",
                result.omitted_document_leaves,
            );
        }
        tool_success(text, Some(metadata))
    };
    // Omit the optional preview from both surfaces if even the empty list
    // cannot accommodate it.
    let prefixes = result.prefix_counts.is_empty() || budget.fits(&render(0, 0, 0, true));
    let assemble = |urls, leaves, failures| render(urls, leaves, failures, prefixes);
    if let Some(full) = budget.fitting(assemble(total, total_leaves, total_failures)) {
        return Ok(full);
    }
    let urls = fitting_item_count(total, |count| budget.fits(&assemble(count, 0, 0)));
    let leaves = fitting_item_count(total_leaves, |count| budget.fits(&assemble(urls, count, 0)));
    budget.require_fit(budget.fit_prefix(total_failures, |count| assemble(urls, leaves, count)))
}

pub(super) fn format_mcp_map_output(
    req_id: &Value,
    result: &crawl::MapResult,
    host: &str,
) -> String {
    let mut summary = format!(
        "# Site Map: {}\nURLs: {} | From-Sitemap: {} | Attempted: {} | Sitemaps-Fetched: {} | Stop-Reason: {} | Time: {}ms",
        clamp_meta_field(host, 200),
        result.urls.len(),
        result.from_sitemap,
        result.pages_attempted,
        result.sitemaps_fetched,
        result.stop_reason.as_str(),
        result.timing_ms
    );
    if let Some(tie) = result.focus_tie {
        summary.push_str(&format!("\n{}", tie.cue()));
    }
    if let Some(cue) = result.sitemap_cue() {
        summary.push_str(&format!("\n{cue}"));
    }
    if let Some(ref origin) = result.seed_final_origin {
        summary.push_str(&format!(
            "\nSeed-Final-Origin: {}",
            clamp_meta_field(origin, 256)
        ));
    }
    if !result.document_leaves.is_empty() {
        summary.push_str(&format!(
            " | Document-Leaves: {}",
            result.document_leaves.len()
        ));
    }
    if result.omitted_document_leaves > 0 {
        summary.push_str(&format!(
            " | Document-Leaves-Omitted: {}",
            result.omitted_document_leaves
        ));
    }
    if !result.failed_pages.is_empty() {
        summary.push_str(&format!(" | Failed: {}", result.failed_pages.len()));
    }
    summary.push_str("\n\n");

    let assemble = |max_urls: usize, max_leaves: usize, max_failures: usize| -> String {
        let mut out = summary.clone();
        let shown_urls = result.urls.len().min(max_urls);
        for url in &result.urls[..shown_urls] {
            out.push_str(&format!("- {}\n", wire_url(url)));
        }
        if shown_urls < result.urls.len() {
            out.push_str(&format!(
                "*... {} more URLs omitted for 256 KiB MCP wire limit*\n",
                result.urls.len() - shown_urls
            ));
        }
        append_mcp_traversal_sections(
            &mut out,
            &result.document_leaves,
            &result.failed_pages,
            max_leaves,
            max_failures,
            "\n",
            "",
        );
        out.trim_end().to_string()
    };

    let full = assemble(
        result.urls.len(),
        result.document_leaves.len(),
        result.failed_pages.len(),
    );
    if serialized_tool_ok_envelope_len(req_id, &full) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return full;
    }

    let fits =
        |text: &str| serialized_tool_ok_envelope_len(req_id, text) <= MAX_MCP_BATCH_RESPONSE_BYTES;
    let url_count = fitting_item_count(result.urls.len(), |count| fits(&assemble(count, 0, 0)));
    let leaf_count = fitting_item_count(result.document_leaves.len(), |count| {
        fits(&assemble(url_count, count, 0))
    });
    let failure_count = fitting_item_count(result.failed_pages.len(), |count| {
        fits(&assemble(url_count, leaf_count, count))
    });
    assemble(url_count, leaf_count, failure_count)
}

pub(super) fn fitting_item_count(maximum: usize, mut fits: impl FnMut(usize) -> bool) -> usize {
    let mut low = 0;
    let mut high = maximum + 1;
    while high - low > 1 {
        let mid = (low + high) / 2;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

pub(super) async fn call_crawl(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    CrawlPlan { url, options }: CrawlPlan,
    compact: bool,
) -> std::result::Result<Value, RpcError> {
    let request = PublicCrawlRequest::new(ctx, &url, options)?;
    let url = request.url().to_owned();
    match crawl::crawl_public(ctx, request).await {
        Ok(result) if compact => Ok(super::compact::crawl(result, &url)),
        Ok(result) => format_mcp_crawl_output(budget, &result, &url),
        Err(err) => match err.downcast::<FetchError>() {
            Ok(fetch_err) => Ok(tool_error_from_fetch(budget.structured, &fetch_err)),
            Err(other) => Ok(tool_error(
                budget.structured,
                json!({
                    "error": other.to_string(),
                    "kind": "crawl_error",
                    "exit_code": 1,
                }),
            )),
        },
    }
}

pub(super) async fn call_map(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    MapPlan { url, options }: MapPlan,
) -> std::result::Result<Value, RpcError> {
    let request = PublicMapRequest::new(ctx, &url, options)?;
    let url = request.url().to_owned();
    match crawl::map_public(ctx, request).await {
        Ok(result) if budget.structured => format_structured_map(budget, &result, &url),
        Ok(result) => {
            let host = crawl::url_host_or_raw(&url);
            budget.require_fit(tool_ok(format_mcp_map_output(budget.id, &result, &host)))
        }
        Err(err) => match err.downcast::<FetchError>() {
            Ok(fetch_err) => Ok(tool_error_from_fetch(budget.structured, &fetch_err)),
            Err(other) => Ok(tool_error(
                budget.structured,
                json!({
                    "error": other.to_string(),
                    "kind": "map_error",
                    "exit_code": 1,
                }),
            )),
        },
    }
}
