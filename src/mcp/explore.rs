use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::fetch::{cut_body, cut_feed_body, format_mcp_batch_with_envelope};
use super::response::{
    fit_response_prefix_with_bounds, fitting_item_count, set_omission, set_optional,
};
use super::{
    clamp_meta_field, labeled_page, serialized_tool_ok_envelope_len, tool_error,
    tool_error_from_fetch_with_context, tool_ok, tool_pages, tool_structured_only, wire_url,
    RpcError, WireBudget, MAX_MCP_BATCH_RESPONSE_BYTES,
};
use crate::arguments::search::SearchPlan;
use crate::arguments::traversal::{CrawlPlan, MapPlan};
use crate::context::RuntimeContext;
use crate::crawl::{self, PublicCrawlRequest, PublicMapRequest};
use crate::fetch::{ContentOutcome, ErrorAdviceContext, FetchError};
use crate::policy::BlockReason;
use crate::search;

const SESSION_THRASH_WARNING_THRESHOLD: usize = 5;
const SESSION_WALLED_HOSTS_CAP: usize = 256;

struct SessionThrashState {
    ctx: Weak<RuntimeContext>,
    by_host: HashMap<String, usize>,
    by_stem: HashMap<String, usize>,
    walled_hosts: HashMap<String, (BlockReason, u64)>,
    walled_seq: u64,
}

fn session_thrash_registry() -> &'static Mutex<Vec<SessionThrashState>> {
    static REGISTRY: OnceLock<Mutex<Vec<SessionThrashState>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn normalize_thrash_host(raw: &str) -> Option<String> {
    let norm = search::normalize_site(raw)?;
    let host = norm.split('/').next().unwrap_or(&norm);
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).trim();
    (!host.is_empty()).then(|| host.to_owned())
}

fn normalize_thrash_hosts(query: &str, site: Option<&str>) -> BTreeSet<String> {
    let mut hosts = BTreeSet::new();
    if let Some(raw_site) = site {
        for entry in search::normalize_sites(raw_site) {
            if let Some(host) = normalize_thrash_host(&entry) {
                hosts.insert(host);
            }
        }
    }
    for entry in search::site_constraints(query, None) {
        if let Some(host) = normalize_thrash_host(&entry) {
            hosts.insert(host);
        }
    }
    hosts
}

fn normalize_thrash_stem(query: &str) -> Option<String> {
    let focused = search::derive_read_focus(query)?;
    let mut tokens: Vec<String> = focused
        .split_whitespace()
        .map(|tok| {
            tok.trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase()
        })
        .filter(|tok| !tok.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    tokens.sort();
    tokens.dedup();
    Some(tokens.join(" "))
}

fn session_thrash_entry_mut<'a>(
    guard: &'a mut Vec<SessionThrashState>,
    ctx: &Arc<RuntimeContext>,
) -> &'a mut SessionThrashState {
    let key = Arc::downgrade(ctx);
    // Drop entries for ended sessions before lookup so allocator address reuse cannot collide.
    guard.retain(|entry| entry.ctx.strong_count() > 0);
    if let Some(pos) = guard.iter().position(|entry| entry.ctx.ptr_eq(&key)) {
        &mut guard[pos]
    } else {
        guard.push(SessionThrashState {
            ctx: key,
            by_host: HashMap::new(),
            by_stem: HashMap::new(),
            walled_hosts: HashMap::new(),
            walled_seq: 0,
        });
        guard.last_mut().expect("just pushed")
    }
}

pub(super) fn record_session_walled_host(
    ctx: &Arc<RuntimeContext>,
    raw_url: &str,
    reason: BlockReason,
) {
    let Some(host) = url::Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().and_then(normalize_thrash_host))
    else {
        return;
    };
    let mut guard = session_thrash_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = session_thrash_entry_mut(&mut guard, ctx);
    entry.walled_seq = entry.walled_seq.wrapping_add(1);
    let seq = entry.walled_seq;
    if !entry.walled_hosts.contains_key(&host) && entry.walled_hosts.len() >= SESSION_WALLED_HOSTS_CAP
    {
        if let Some(oldest_key) = entry
            .walled_hosts
            .iter()
            .min_by_key(|(_, (_, s))| *s)
            .map(|(k, _)| k.clone())
        {
            entry.walled_hosts.remove(&oldest_key);
        }
    }
    entry.walled_hosts.insert(host, (reason, seq));
}

fn format_walled_thrash_warning(host: &str, count: usize, reason: BlockReason) -> String {
    match reason {
        BlockReason::RateLimited => format!(
            "Repeated uncached searches ({count}) for host '{host}' in this session; '{host}' returned rate_limited in this session—pause before querying this host or pass exclude_site."
        ),
        other => format!(
            "Repeated uncached searches ({count}) for host '{host}' in this session; '{host}' already returned {} in this session—stop searching this host or pass exclude_site.",
            other.as_str()
        ),
    }
}

fn record_session_search_thrash(
    ctx: &Arc<RuntimeContext>,
    query: &str,
    site: Option<&str>,
) -> Option<String> {
    let hosts = normalize_thrash_hosts(query, site);
    let stem = normalize_thrash_stem(query);
    if hosts.is_empty() && stem.is_none() {
        return None;
    }
    let mut guard = session_thrash_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = session_thrash_entry_mut(&mut guard, ctx);
    let host_counts: Vec<(String, usize)> = hosts
        .into_iter()
        .map(|host| {
            let count = entry.by_host.entry(host.clone()).or_insert(0);
            *count += 1;
            (host, *count)
        })
        .collect();
    let top_walled = host_counts
        .iter()
        .filter_map(|(host, hc)| {
            entry
                .walled_hosts
                .get(host)
                .map(|(reason, _)| (host.clone(), *hc, *reason))
        })
        .max_by_key(|(_, hc, _)| *hc);
    let top_host = host_counts.into_iter().max_by_key(|(_, count)| *count);
    let top_stem = stem.map(|stem| {
        let count = entry.by_stem.entry(stem.clone()).or_insert(0);
        *count += 1;
        (stem, *count)
    });
    match (top_host, top_stem) {
        (Some((host, hc)), Some((_, sc)))
            if hc >= SESSION_THRASH_WARNING_THRESHOLD && hc >= sc =>
        {
            if let Some((reason, _)) = entry.walled_hosts.get(&host).copied() {
                Some(format_walled_thrash_warning(&host, hc, reason))
            } else {
                Some(format!(
                    "Repeated uncached searches ({hc}) for host '{host}' in this session; try pleb_fetch with render:\"cef\", find, or outline instead of repeating searches."
                ))
            }
        }
        (_, Some((stem, sc))) if sc >= SESSION_THRASH_WARNING_THRESHOLD => {
            if let Some((walled_host, _, reason)) = top_walled {
                Some(format_walled_thrash_warning(&walled_host, sc, reason))
            } else {
                Some(format!(
                    "Repeated uncached searches ({sc}) for query stem '{stem}' in this session; try pleb_fetch with render:\"cef\", find, or outline instead of repeating searches."
                ))
            }
        }
        (Some((host, hc)), _) if hc >= SESSION_THRASH_WARNING_THRESHOLD => {
            if let Some((reason, _)) = entry.walled_hosts.get(&host).copied() {
                Some(format_walled_thrash_warning(&host, hc, reason))
            } else {
                Some(format!(
                    "Repeated uncached searches ({hc}) for host '{host}' in this session; try pleb_fetch with render:\"cef\", find, or outline instead of repeating searches."
                ))
            }
        }
        _ => None,
    }
}

pub(super) async fn call_search(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    plan: SearchPlan,
) -> std::result::Result<Value, RpcError> {
    use search::read::{plan_search_and_read, PreparedSearchRead, SearchReadError};
    let limit = plan.options.limit.as_usize();
    match plan_search_and_read(ctx, &plan.query, &plan.options, plan.read.as_ref()).await {
        Ok(PreparedSearchRead::Hits(mut response)) => {
            if !response.cached {
                response.warning =
                    record_session_search_thrash(ctx, &plan.query, plan.options.site.as_deref());
            }
            format_mcp_search(budget, response, plan.urls_only, limit)
        }
        Ok(PreparedSearchRead::Read {
            mut response,
            prepared,
        }) => {
            if !response.cached {
                response.warning =
                    record_session_search_thrash(ctx, &plan.query, plan.options.site.as_deref());
            }
            read_search_results(ctx, budget, response, prepared).await
        }
        Err(SearchReadError::InvalidSite(msg)) => Err(RpcError::invalid_params(msg)),
        Err(SearchReadError::PublicRequest(err)) => Err(err.into()),
        Err(SearchReadError::Search(err)) => {
            let mut payload = json!({
                "error": err.to_string(),
                "kind": "search_error",
                "exit_code": 1,
            });
            let state = ctx.config.state_dir.clone();
            let hint = ctx
                .spawn_blocking_tracked(move || search::zero_key_search_hint(&state))
                .await
                .ok()
                .flatten();
            set_optional(&mut payload, "hint", hint);
            Ok(tool_error(budget.structured, payload))
        }
    }
}

async fn read_search_results(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    response: search::SearchResponse,
    prepared: search::PreparedSearchReadRequests,
) -> Result<Value, RpcError> {
    use crate::fetch::BatchItemResult;
    let (omitted, bytes) = (prepared.omitted, prepared.max_bytes);
    let mut items = Vec::new();
    if !prepared.requests.is_empty() {
        super::fetch::preflight_mcp_batch(budget, prepared.urls())?;
        for mut item in search::execute_search_read_requests(Arc::clone(ctx), prepared).await {
            match &mut item {
                BatchItemResult::Success(row) => {
                    row.next_offset = None;
                    row.slice_origin = Default::default();
                }
                BatchItemResult::Failure(fail) => {
                    if let Some(reason) = fail.block_reason {
                        record_session_walled_host(ctx, &fail.url, reason);
                    }
                }
            }
            items.push((item, Some(bytes)));
        }
    }
    let mut extra = json!({ "provider": response.provider });
    set_optional(
        &mut extra,
        "providers_used",
        (!response.providers_used.is_empty()).then_some(&response.providers_used),
    );
    set_omission(&mut extra, "omitted_results", omitted);
    set_omission(
        &mut extra,
        "collapsed_duplicates",
        response.collapsed_duplicates,
    );
    set_omission(
        &mut extra,
        "site_dropped_results",
        response.site_dropped_results,
    );
    set_optional(
        &mut extra,
        "fallback_from",
        (!response.fallback_from.is_empty()).then_some(&response.fallback_from),
    );
    if response.cached {
        extra["cached"] = json!(true);
    }
    extra["estimated_credits"] = json!(response.estimated_credits.unwrap_or(0));
    set_optional(
        &mut extra,
        "surcharge_warning",
        response.surcharge_warning.as_deref(),
    );
    set_optional(&mut extra, "warning", response.warning.as_deref());
    format_mcp_batch_with_envelope(budget, items, true, extra.as_object())
}

pub(super) fn format_mcp_search(
    budget: WireBudget<'_>,
    mut response: search::SearchResponse,
    urls_only: bool,
    limit: usize,
) -> Result<Value, RpcError> {
    let results = std::mem::take(&mut response.results);
    let total = results.len();
    let base = budget.structured.then(|| {
        let mut metadata = json!(response);
        metadata.as_object_mut().unwrap().remove("results");
        metadata
    });
    let assemble = |count| {
        let retained = &results[..count];
        if let Some(base) = &base {
            let mut metadata = base.clone();
            if urls_only {
                metadata["urls"] = json!(retained.iter().map(|i| &i.url).collect::<Vec<_>>());
                set_omission(&mut metadata, "omitted_urls", total - count);
            } else {
                metadata["results"] = json!(retained);
                set_omission(&mut metadata, "omitted_results", total - count);
            }
            return tool_structured_only(metadata);
        }
        tool_ok(if urls_only {
            retained
                .iter()
                .map(|r| r.url.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            let status = search::format_search_status_line_with_count(&response, count, limit);
            format!("{status}\n\n{}", search::format_result_slice(retained))
        })
    };
    budget.require_fit(budget.fit_prefix(total, assemble))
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
    use std::fmt::Write as _;
    let omit = |out: &mut String, rem: usize, label: &str| {
        if rem > 0 {
            let _ = writeln!(
                out,
                "*... {rem} more {label} omitted for 256 KiB MCP wire limit*"
            );
        }
    };
    if !leaves.is_empty() {
        out.push_str(section_prefix);
        out.push_str("## Discovered Document Leaves\n");
        let shown = leaves.len().min(max_leaves);
        for leaf in &leaves[..shown] {
            let _ = write!(out, "- [{}] {}", leaf.kind.as_str(), wire_url(&leaf.url));
            if let Some(title) = &leaf.title {
                out.push_str(" — ");
                out.push_str(&clamp_meta_field(title, 120));
            }
            let _ = writeln!(out, "{leaf_follow_up}");
        }
        omit(out, leaves.len() - shown, "document leaves");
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
            let reason = fail
                .block_reason
                .map_or_else(String::new, |r| format!(", block_reason={r}"));
            let _ = writeln!(
                out,
                "- {} (kind={}{reason}, depth={}): {}",
                wire_url(&fail.url),
                fail.kind,
                fail.depth,
                clamp_meta_field(&fail.error, 200)
            );
        }
        omit(out, failures.len() - shown, "failed pages");
    }
}

fn fit_three_lists(
    len_a: usize,
    len_b: usize,
    len_c: usize,
    mut fits: impl FnMut(usize, usize, usize) -> bool,
) -> (usize, usize, usize) {
    let a = fitting_item_count(len_a, |n| fits(n, 0, 0));
    let b = fitting_item_count(len_b, |n| fits(a, n, 0));
    let c = fitting_item_count(len_c, |n| fits(a, b, n));
    (a, b, c)
}

pub(super) fn format_mcp_crawl_output(
    budget: WireBudget<'_>,
    result: &crawl::CrawlResult,
    seed: &str,
) -> Result<Value, RpcError> {
    use std::fmt::Write as _;
    let (total, total_leaves, total_failures) = (
        result.pages.len(),
        result.document_leaves.len(),
        result.failed_pages.len(),
    );
    let seed_origin = result
        .seed_final_origin
        .clone()
        .or_else(|| {
            result
                .pages
                .first()
                .and_then(|p| url::Url::parse(&p.url).ok())
                .map(|u| u.origin().ascii_serialization())
        })
        .filter(|origin| {
            !url::Url::parse(seed).is_ok_and(|u| u.origin().ascii_serialization() == *origin)
        });
    let host = crawl::url_host_or_raw(seed);
    let assemble = |cap, pages: usize, leaves, failures, headers| {
        let cuts: Vec<_> = result.pages[..pages]
            .iter()
            .map(|page| {
                if let Some(ends) = &page.feed_ends {
                    return cut_feed_body(
                        &page.content,
                        ends,
                        cap,
                        None,
                        page.slice_origin,
                        page.next_offset,
                    );
                }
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
        let limit = |page: &crawl::CrawlPage, cut: &super::fetch::BodyCut| {
            if cut.shortened && page.feed_ends.is_some() {
                cut.next_offset.is_none().then_some(crawl::FeedLimit::Wire)
            } else {
                page.feed_limit
            }
        };
        let mut truncated = result.stop_reason != crawl::TraversalStopReason::FrontierExhausted
            || pages < total
            || leaves < total_leaves
            || failures < total_failures
            || result.omitted_document_leaves > 0;
        if budget.structured {
            let mut bodies = Vec::with_capacity(pages);
            let mut retained = Vec::with_capacity(pages);
            for (page, cut) in result.pages[..pages].iter().zip(cuts) {
                let page_truncated = cut.shortened || page.truncated;
                truncated |= page_truncated;
                let mut entry = json!({
                    "url": page.url, "status_code": page.status_code, "depth": page.depth,
                    "strategy": page.strategy, "content_outcome": page.content_outcome,
                    "acquired_sha256": page.acquired_sha256, "truncated": page_truncated,
                });
                if page.cached {
                    entry["cached"] = json!(true);
                }
                set_optional(&mut entry, "next_offset", cut.next_offset);
                set_optional(&mut entry, "feed_limit", limit(page, &cut));
                set_optional(&mut entry, "focus_outcome", page.focus_outcome);
                set_optional(&mut entry, "focus_section", page.focus_section.as_ref());
                if headers {
                    set_optional(&mut entry, "requested_url", page.requested_url.as_ref());
                    set_optional(
                        &mut entry,
                        "representation_url",
                        page.representation_url.as_ref(),
                    );
                    set_optional(&mut entry, "title", page.title.as_ref());
                    set_optional(&mut entry, "warning", page.warning.as_ref());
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
                bodies.push(labeled_page(bodies.len() + 1, pages, &page.url, &cut.text));
            }
            let mut metadata = json!({
                "seed_url": seed, "stop_reason": result.stop_reason,
                "pages_attempted": result.pages_attempted, "truncated": truncated,
                "pages": retained, "document_leaves": &result.document_leaves[..leaves],
                "failed_pages": &result.failed_pages[..failures],
            });
            metadata["scope"] = json!(result.scope);
            set_optional(&mut metadata, "seed_final_origin", seed_origin.as_ref());
            set_optional(
                &mut metadata,
                "path_filter_hint",
                result
                    .path_filter_hint
                    .as_deref()
                    .map(|s| clamp_meta_field(s, 512)),
            );
            for (field, count) in [
                ("traversal_omitted_leaves", result.omitted_document_leaves),
                ("wire_omitted_pages", total - pages),
                ("wire_omitted_leaves", total_leaves - leaves),
                ("wire_omitted_failures", total_failures - failures),
            ] {
                set_omission(&mut metadata, field, count);
            }
            return tool_pages(&metadata, bodies);
        }
        let output_bytes: usize = cuts.iter().map(|c| c.text.len()).sum();
        let mut text = format!(
            "# Crawl Results: {}\nPages: {total} | Attempted: {} | Stop-Reason: {} | Output-Bytes: {output_bytes} | Time: {}ms",
            clamp_meta_field(&host, 200), result.pages_attempted, result.stop_reason.as_str(), result.timing_ms,
        );
        for (label, count) in [
            ("Document-Leaves-Omitted", result.omitted_document_leaves),
            ("Failed", total_failures),
            ("Document-Leaves", total_leaves),
            ("Remaining-Frontier", result.remaining_frontier),
        ] {
            if count > 0 {
                let _ = write!(text, " | {label}: {count}");
            }
        }
        if let Some(hint) = &result.path_filter_hint {
            let _ = write!(text, "\n{}", clamp_meta_field(hint, 512));
        }
        for (index, (page, cut)) in result.pages[..pages].iter().zip(&cuts).enumerate() {
            let url = wire_url(&page.url);
            let _ = write!(text, "\n\n---\n## [{}/{total}] {url}", index + 1);
            if headers {
                if let Some(title) = &page.title {
                    let _ = write!(text, "\nTitle: {}", clamp_meta_field(title, 200));
                }
                if let Some(rep) = &page.representation_url {
                    let _ = write!(text, "\nRepresentation-URL: {}", wire_url(rep));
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
                "\nStatus: {} | Strategy: {}{cached}{outcome} | Depth: {} | Bytes: {}",
                page.status_code,
                page.strategy,
                page.depth,
                cut.text.len()
            );
            if let Some(next_offset) = cut.next_offset {
                let extract = crawl::scope_setting(result.scope, " scope=");
                let _ = write!(text, "\nNext-Offset: {next_offset} (follow up with pleb_fetch url=\"{url}\" offset={next_offset}{extract} expected_sha256={})", page.acquired_sha256);
            } else if let Some(reason) = limit(page, cut) {
                let _ = write!(
                    text,
                    "\n{} Digest: {}",
                    reason.message(),
                    page.acquired_sha256
                );
            }
            if !cut.text.is_empty() {
                let _ = write!(text, "\n\n{}", cut.text);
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
        tool_ok(text)
    };
    let maximum = result
        .pages
        .iter()
        .map(|p| p.content.len())
        .max()
        .unwrap_or(0);
    if let Some(full) = budget.fitting(assemble(maximum, total, total_leaves, total_failures, true))
    {
        return Ok(full);
    }
    for headers in [true, false] {
        let empty = assemble(0, total, total_leaves, total_failures, headers);
        if budget.fits(&empty) {
            return Ok(fit_response_prefix_with_bounds(
                maximum,
                headers.then_some(false),
                Some(empty),
                |cap| assemble(cap, total, total_leaves, total_failures, headers),
                |r| budget.fits(r),
            )
            .expect("empty crawl candidate already fit"));
        }
    }
    let (pages, leaves, failures) =
        fit_three_lists(total, total_leaves, total_failures, |p, l, f| {
            budget.fits(&assemble(0, p, l, f, false))
        });
    budget.require_fit(assemble(0, pages, leaves, failures, false))
}

pub(super) fn format_structured_map(
    budget: WireBudget<'_>,
    result: &crawl::MapResult,
    seed: &str,
) -> Result<Value, RpcError> {
    let (total, total_leaves, total_failures) = (
        result.urls.len(),
        result.document_leaves.len(),
        result.failed_pages.len(),
    );
    let render = |urls, leaves, failures, prefixes: bool| {
        let mut metadata = json!({
            "seed_url": seed, "stop_reason": result.stop_reason, "total_urls": total,
            "pages_attempted": result.pages_attempted, "sitemaps_fetched": result.sitemaps_fetched,
            "from_sitemap": result.from_sitemap, "urls": &result.urls[..urls],
            "document_leaves": &result.document_leaves[..leaves], "failed_pages": &result.failed_pages[..failures],
            "truncated": result.stop_reason != crawl::TraversalStopReason::FrontierExhausted
                || urls < total || leaves < total_leaves || failures < total_failures || result.omitted_document_leaves > 0,
        });
        if result.sitemap_incomplete {
            metadata["sitemap_incomplete"] = json!(true);
        }
        if result.sitemap_cue_with_prefixes(prefixes).is_some() {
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
        for (field, count) in [
            ("wire_omitted_urls", total - urls),
            ("wire_omitted_leaves", total_leaves - leaves),
            ("wire_omitted_failures", total_failures - failures),
            ("traversal_omitted_leaves", result.omitted_document_leaves),
        ] {
            set_omission(&mut metadata, field, count);
        }
        tool_structured_only(metadata)
    };
    let prefixes = result.prefix_counts.is_empty() || budget.fits(&render(0, 0, 0, true));
    let assemble = |u, l, f| render(u, l, f, prefixes);
    if let Some(full) = budget.fitting(assemble(total, total_leaves, total_failures)) {
        return Ok(full);
    }
    let (urls, leaves, failures) =
        fit_three_lists(total, total_leaves, total_failures, |u, l, f| {
            budget.fits(&assemble(u, l, f))
        });
    budget.require_fit(assemble(urls, leaves, failures))
}

pub(super) fn format_mcp_map_output(
    req_id: &Value,
    result: &crawl::MapResult,
    host: &str,
) -> String {
    use std::fmt::Write as _;
    let mut summary = format!(
        "# Site Map: {}\nURLs: {} | From-Sitemap: {} | Attempted: {} | Sitemaps-Fetched: {} | Stop-Reason: {} | Time: {}ms",
        clamp_meta_field(host, 200), result.urls.len(), result.from_sitemap,
        result.pages_attempted, result.sitemaps_fetched, result.stop_reason.as_str(), result.timing_ms
    );
    if let Some(cue) = result.sitemap_cue() {
        let _ = write!(summary, "\n{cue}");
    }
    if let Some(ref origin) = result.seed_final_origin {
        let _ = write!(
            summary,
            "\nSeed-Final-Origin: {}",
            clamp_meta_field(origin, 256)
        );
    }
    for (label, count) in [
        ("Document-Leaves", result.document_leaves.len()),
        ("Document-Leaves-Omitted", result.omitted_document_leaves),
        ("Failed", result.failed_pages.len()),
    ] {
        if count > 0 {
            let _ = write!(summary, " | {label}: {count}");
        }
    }
    summary.push_str("\n\n");

    let assemble = |max_urls: usize, max_leaves: usize, max_failures: usize| {
        let mut out = summary.clone();
        let shown = result.urls.len().min(max_urls);
        for url in &result.urls[..shown] {
            let _ = writeln!(out, "- {}", wire_url(url));
        }
        if shown < result.urls.len() {
            let _ = writeln!(
                out,
                "*... {} more URLs omitted for 256 KiB MCP wire limit*",
                result.urls.len() - shown
            );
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
    let fits =
        |text: &str| serialized_tool_ok_envelope_len(req_id, text) <= MAX_MCP_BATCH_RESPONSE_BYTES;
    let full = assemble(
        result.urls.len(),
        result.document_leaves.len(),
        result.failed_pages.len(),
    );
    if fits(&full) {
        return full;
    }
    let (u, l, f) = fit_three_lists(
        result.urls.len(),
        result.document_leaves.len(),
        result.failed_pages.len(),
        |u, l, f| fits(&assemble(u, l, f)),
    );
    assemble(u, l, f)
}

fn traversal_tool_error(
    ctx: &Arc<RuntimeContext>,
    seed_url: &str,
    structured: bool,
    err: anyhow::Error,
    kind: &'static str,
) -> Value {
    match err.downcast::<FetchError>() {
        Ok(fetch_err) => {
            if let Some(reason) = fetch_err.block_reason() {
                record_session_walled_host(ctx, seed_url, reason);
            }
            tool_error_from_fetch_with_context(
                structured,
                &fetch_err,
                ErrorAdviceContext::McpTraversal,
            )
        }
        Err(other) => tool_error(
            structured,
            json!({ "error": other.to_string(), "kind": kind, "exit_code": 1 }),
        ),
    }
}

pub(super) async fn call_crawl(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    CrawlPlan { url, options }: CrawlPlan,
) -> std::result::Result<Value, RpcError> {
    let request = PublicCrawlRequest::new(ctx, &url, options)?;
    let url = request.url().to_owned();
    match crawl::crawl_public(ctx, request).await {
        Ok(result) => format_mcp_crawl_output(budget, &result, &url),
        Err(err) => Ok(traversal_tool_error(
            ctx,
            &url,
            budget.structured,
            err,
            "crawl_error",
        )),
    }
}

pub(super) async fn call_map(
    ctx: &Arc<RuntimeContext>,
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
        Err(err) => Ok(traversal_tool_error(
            ctx,
            &url,
            budget.structured,
            err,
            "map_error",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(dir: &std::path::Path) -> Arc<RuntimeContext> {
        Arc::new(
            RuntimeContext::new(crate::runtime::RuntimeConfig {
                state_dir: dir.to_path_buf(),
                use_daemon: false,
                no_web_bot_auth: true,
                cef_renderer_executable: Some(dir.join("disabled")),
                ..Default::default()
            })
            .unwrap(),
        )
    }

    #[test]
    fn thrash_normalization_merges_typed_and_inline_site_operators() {
        let hosts = normalize_thrash_hosts(
            "site:www.t-mobile.com/cell-phone-plans site:t-mobile.com Go5G Plus",
            Some("https://www.t-mobile.com/plans"),
        );
        assert_eq!(hosts.len(), 1);
        assert!(hosts.contains("t-mobile.com"));

        let s1 = normalize_thrash_stem("site:www.t-mobile.com Go5G Plus 3 lines");
        let s2 = normalize_thrash_stem("3 lines, plus Go5G!");
        assert_eq!(s1, s2);
        assert_eq!(normalize_thrash_stem("site:t-mobile.com"), None);
    }

    #[test]
    fn thrash_warning_fires_after_five_uncached_searches_and_isolates_sessions() {
        let dir = crate::test_state::TempStateDir::new();
        let ctx_a = test_ctx(dir.path());
        for i in 1..=4 {
            let w = record_session_search_thrash(
                &ctx_a,
                &format!("site:www.t-mobile.com/plan-{i} query-{i}"),
                None,
            );
            assert!(w.is_none(), "call {i} should not warn: {w:?}");
        }
        let w5 = record_session_search_thrash(&ctx_a, "final plan question", Some("t-mobile.com"))
            .expect("5th uncached call for same host must warn");
        assert!(w5.contains("t-mobile.com"), "{w5}");
        assert!(
            w5.contains("pleb_fetch") && w5.contains("render:\"cef\""),
            "{w5}"
        );

        // A distinct session starts with a fresh counter.
        let ctx_b = test_ctx(dir.path());
        for i in 1..=4 {
            assert!(
                record_session_search_thrash(&ctx_b, "Go5G Plus pricing", None).is_none(),
                "stem call {i}"
            );
        }
        let stem_warn = record_session_search_thrash(&ctx_b, "pricing, Go5G Plus!", None)
            .expect("5th uncached call for same stem must warn");
        assert!(
            stem_warn.contains("pleb_fetch") && stem_warn.contains("find"),
            "{stem_warn}"
        );
    }

    #[test]
    fn walled_host_suppresses_cef_thrash_advice_and_enforces_256_entry_cap() {
        let dir = crate::test_state::TempStateDir::new();
        let ctx = test_ctx(dir.path());

        // Permanent wall suppresses CEF retry suggestion on host thrash.
        record_session_walled_host(
            &ctx,
            "https://www.walled.example/pricing",
            BlockReason::CloudflareChallenge,
        );
        for i in 1..=4 {
            assert!(record_session_search_thrash(
                &ctx,
                &format!("site:walled.example/p{i} pricing-{i}"),
                None
            )
            .is_none());
        }
        let warn = record_session_search_thrash(&ctx, "pricing tiers", Some("walled.example"))
            .expect("5th search on walled host warns");
        assert!(warn.contains("cloudflare_challenge"), "{warn}");
        assert!(warn.contains("exclude_site"), "{warn}");
        assert!(
            !warn.contains("render:\"cef\""),
            "must never advise CEF on an already-walled host: {warn}"
        );

        // Stem thrash targeting a walled host also suppresses CEF retry advice.
        let ctx_stem = test_ctx(dir.path());
        record_session_walled_host(
            &ctx_stem,
            "https://limited.example/api",
            BlockReason::RateLimited,
        );
        for _ in 1..=4 {
            assert!(record_session_search_thrash(&ctx_stem, "rate limit docs", None).is_none());
        }
        let stem_warn =
            record_session_search_thrash(&ctx_stem, "rate limit docs", Some("limited.example"))
                .expect("5th stem search touching rate-limited host warns");
        assert!(stem_warn.contains("rate_limited"), "{stem_warn}");
        assert!(stem_warn.contains("pause before querying"), "{stem_warn}");
        assert!(!stem_warn.contains("render:\"cef\""), "{stem_warn}");

        // Capacity bound: inserting 260 distinct walled hosts evicts the oldest so len <= 256.
        let ctx_cap = test_ctx(dir.path());
        for i in 0..260 {
            record_session_walled_host(
                &ctx_cap,
                &format!("https://host-{i}.example/page"),
                BlockReason::BotChallenge,
            );
        }
        let guard = session_thrash_registry().lock().unwrap();
        let key = Arc::downgrade(&ctx_cap);
        let state = guard.iter().find(|e| e.ctx.ptr_eq(&key)).unwrap();
        assert_eq!(state.walled_hosts.len(), SESSION_WALLED_HOSTS_CAP);
        assert!(!state.walled_hosts.contains_key("host-0.example"));
        assert!(!state.walled_hosts.contains_key("host-3.example"));
        assert!(state.walled_hosts.contains_key("host-4.example"));
        assert!(state.walled_hosts.contains_key("host-259.example"));
    }
}
