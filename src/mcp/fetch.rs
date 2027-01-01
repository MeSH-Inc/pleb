use serde_json::{json, Value};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

use super::input::ExtractInputArguments;
use super::plan::FetchToolPlan;
use super::response::{fitting_item_count, set_omission, set_optional};
use super::{
    clamp_meta_field, counted_json_len, json_line_len, labeled_page, lean_document_metadata,
    serialized_pages_envelope_len, tool_error, tool_error_from_fetch_with_context_and_hint,
    tool_pages, tool_success, wire_url, RpcError, WireBudget, DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES,
    MAX_MCP_BATCH_RESPONSE_BYTES, MAX_MCP_DOCUMENT_OUTPUT_BYTES, MAX_MCP_INLINE_EXTRACT_BYTES,
    MAX_MCP_SINGLE_STRUCTURED_BYTES,
};
use crate::arguments::extract::ExtractPlan;
use crate::arguments::fetch::FetchPlan;
use crate::arguments::Surface;
use crate::context::RuntimeContext;
use crate::extract::{ExtractOptions, InDomRescue, OutputFormat, SliceOrigin};
use crate::fetch::{self, BatchItemFailure, BatchItemResult, ContentOutcome, PublicFetchRequest};
use crate::policy::ResourcePolicy;

struct DocCues<'a> {
    surface: Surface,
    metadata_only: bool,
    omit_resources: bool,
    offer_render: bool,
    status_line: String,
    strategy: &'a str,
    url_line: Option<&'a str>,
    representation_url: Option<&'a str>,
    staged_line: Option<String>,
    sections_cue: Option<String>,
    next_offset: Option<usize>,
    next_offset_hint: bool,
    extract_opts: &'a ExtractOptions,
    content: String,
}

struct DocHeader<'a> {
    title: Option<&'a str>,
    published_date: Option<&'a str>,
    author: Option<&'a str>,
    outcome: ContentOutcome,
    resources: &'a [crate::extract::ResourceDescriptor],
    ui_gates: &'a [crate::extract::UiGateDescriptor],
    find: Option<&'a crate::extract::FindResult>,
    structure: Option<&'a crate::extract::structure_view::StructureView>,
    warning: Option<&'a str>,
    fragment_matched: Option<&'a str>,
    slice_origin: SliceOrigin,
}

fn finish_doc_response(
    structured: bool,
    metadata: Value,
    cues: DocCues<'_>,
    header: DocHeader<'_>,
) -> Result<Value, RpcError> {
    if structured {
        let mut metadata = metadata;
        set_optional(&mut metadata, "next_offset", cues.next_offset);
        set_optional(&mut metadata, "sections_cue", cues.sections_cue);
        if let Some(u) = cues.url_line {
            set_optional(
                &mut metadata,
                "representation_note",
                fetch::format_representation_note_for_strategy(
                    cues.strategy,
                    u,
                    cues.representation_url,
                ),
            );
        }
        let bounded = bound_document_metadata(lean_document_metadata(metadata))?;
        let body = if cues.metadata_only {
            String::new()
        } else {
            cues.content
        };
        return Ok(tool_pages(&bounded, vec![body]));
    }
    let mut lines = Vec::new();
    if let Some(t) = header.title {
        lines.push(format!("Title: {t}"));
    }
    lines.extend(crate::extract::format_provenance_line(
        header.published_date,
        header.author,
    ));
    if let Some(u) = cues.url_line {
        lines.push(format!("URL: {u}"));
        lines.extend(fetch::format_representation_line_for_strategy(
            cues.strategy,
            u,
            cues.representation_url,
        ));
    }
    lines.push(cues.status_line);
    if header.outcome != ContentOutcome::Complete {
        lines.push(format!("Content-Outcome: {}", header.outcome.as_str()));
    }
    lines.extend(cues.sections_cue);
    let visible_res = if cues.omit_resources {
        &[][..]
    } else {
        header.resources
    };
    let rescue = InDomRescue::for_document(
        cues.extract_opts.format,
        cues.extract_opts.scope,
        cues.offer_render,
    );
    lines.extend(fetch::format_resource_cue(visible_res, cues.surface));
    lines.extend(crate::extract::format_ui_gates_cue(
        header.ui_gates,
        rescue,
        cues.surface,
    ));
    lines.extend(cues.staged_line);
    lines.extend(header.find.map(crate::extract::format_find_cue));
    lines.extend(header.structure.map(|view| view.cue(cues.surface)));
    if let Some(label) = header.fragment_matched {
        lines.push(format!(
            "Fragment: {}",
            crate::extract::format_fragment_cue(label, header.slice_origin, cues.surface)
        ));
    }
    if let Some(w) = header.warning {
        lines.push(format!("Warning: {w}"));
    }
    if let Some(n) = cues.next_offset {
        let tail = if cues.next_offset_hint {
            format!(" (pass offset={n} to pleb_fetch for continuation)")
        } else {
            String::new()
        };
        lines.push(format!("Next-Offset: {n}{tail}"));
    }
    let text = if cues.metadata_only {
        lines.join("\n")
    } else {
        format!("{}\n\n{}", lines.join("\n"), cues.content)
    };
    Ok(tool_success(text, None))
}

async fn call_fetch_batch(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    items: Vec<super::plan::BatchItemPlan>,
    format: OutputFormat,
) -> Result<Value, RpcError> {
    let requests = items
        .into_iter()
        .map(|mut item| {
            if ctx.config.mcp_profile == crate::context::McpProfile::Core {
                item.plan.options.extract.source_access = crate::extract::SourceAccess::ScopeOnly;
            }
            if item.plan.metadata_only {
                item.plan.options.suppress_fragment = true;
            }
            PublicFetchRequest::with_url_parameter(
                ctx,
                item.url.as_str(),
                &item.parameter,
                item.plan.options,
                item.plan.metadata_only,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    preflight_mcp_batch(budget, requests.iter().map(PublicFetchRequest::url))?;
    let ceilings: Vec<_> = requests
        .iter()
        .map(|r| {
            let ex = &r.options().extract;
            (
                r.max_bytes(),
                ex.focus.is_some() || ex.find.is_some() || ex.outline || !ex.sections.is_empty(),
            )
        })
        .collect();
    let mut results = fetch::fetch_public_batch(Arc::clone(ctx), requests, 4, |_, _| {}).await;
    results.sort_by_key(|(idx, _)| *idx);
    let ordered = results
        .into_iter()
        .map(|(idx, mut item)| {
            let (ceiling, projected) = ceilings[idx];
            match &mut item {
                BatchItemResult::Success(s) if projected => {
                    s.next_offset = None;
                    s.slice_origin = Default::default();
                }
                BatchItemResult::Failure(fail) => {
                    if let Some(reason) = fail.block_reason {
                        super::thrash::record_session_walled_host(ctx, &fail.url, reason);
                    }
                    if fail.kind == "timeout" {
                        if let Some(hint) =
                            super::thrash::record_session_timeout_host(ctx, &fail.url)
                        {
                            fail.error.push_str(" — ");
                            fail.error.push_str(&hint);
                        }
                    }
                }
                _ => {}
            }
            (item, ceiling)
        })
        .collect();
    format_mcp_batch_output(budget, ordered, format == OutputFormat::Markdown)
}

pub(super) async fn call_fetch(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    plan: FetchToolPlan,
) -> Result<Value, RpcError> {
    let (url, plan) = match plan {
        FetchToolPlan::Document { url, plan } => (url, *plan),
        FetchToolPlan::Batch { items, format } => {
            return call_fetch_batch(ctx, budget, items, format).await
        }
    };
    let FetchPlan {
        options: mut opts,
        metadata_only,
        passive_attach,
    } = plan;
    let url = url.map(|u| u.to_string());
    opts.extract.max_bytes = document_max_bytes(
        opts.extract.max_bytes,
        opts.extract.focus.is_some() || opts.extract.find.is_some(),
        opts.extract.outline || !opts.extract.sections.is_empty(),
    );
    if ctx.config.mcp_profile == crate::context::McpProfile::Core {
        opts.extract.source_access = crate::extract::SourceAccess::ScopeOnly;
    }
    if metadata_only {
        opts.suppress_fragment = true;
    }
    let (target, opts) = if ctx.config.mcp_public_only {
        if passive_attach {
            return Err(RpcError::invalid_params(
                "no_navigate passive CDP attach is disallowed under pleb mcp --public-only",
            ));
        }
        let pub_req =
            PublicFetchRequest::new(ctx, url.as_deref().expect("validated"), opts, metadata_only)?;
        (
            fetch::FetchTarget::Navigate(pub_req.url().to_string()),
            pub_req.options().clone(),
        )
    } else if passive_attach {
        (
            fetch::FetchTarget::AttachCdp {
                expected_origin: url,
            },
            opts,
        )
    } else {
        (fetch::FetchTarget::Navigate(url.expect("validated")), opts)
    };
    let err_ctx = if passive_attach {
        fetch::ErrorAdviceContext::McpAttachCdp
    } else {
        fetch::ErrorAdviceContext::McpFetch {
            public_only: ctx.config.mcp_public_only,
        }
    };
    let walled_url = match &target {
        fetch::FetchTarget::Navigate(u) => Some(u.clone()),
        fetch::FetchTarget::AttachCdp { .. } => None,
    };
    let res = match fetch::fetch_target(ctx, target, &opts).await {
        Ok(res) => res,
        Err(err) => {
            let target_url = err.error_url().or(walled_url.as_deref());
            if let (Some(raw_url), Some(reason)) = (target_url, err.block_reason()) {
                super::thrash::record_session_walled_host(ctx, raw_url, reason);
            }
            let timeout_hint = (err.kind() == "timeout")
                .then(|| {
                    target_url.and_then(|u| super::thrash::record_session_timeout_host(ctx, u))
                })
                .flatten();
            return Ok(tool_error_from_fetch_with_context_and_hint(
                budget.structured,
                &err,
                err_ctx,
                timeout_hint,
            ));
        }
    };
    let next_offset = visible_offset(res.next_offset, res.slice_origin, metadata_only);
    let sections_cue = opts.extract.sections_cue(
        res.pre_slice_sections.as_ref(),
        &res.content,
        Surface::McpFetch,
    );
    let metadata = if budget.structured {
        let mut m =
            serde_json::to_value(fetch::FetchMetadataOutput::from(&res)).expect("serializable");
        m["cached"] = json!(res.cached);
        m
    } else {
        Value::Null
    };
    let cached = if res.cached { " | Cached: true" } else { "" };
    let offer_render = !res.is_browser_rendered();
    let staged_line = fetch::format_staged_resources_line(&res.resources);
    let status_line = format!(
        "Status: {} | Strategy: {}{cached} | Bytes: {} | Time: {}ms",
        res.status_code, res.strategy, res.content_bytes, res.timing_ms
    );
    let cues = DocCues {
        surface: Surface::McpFetch,
        metadata_only,
        omit_resources: opts.resources != ResourcePolicy::None || !opts.stage_resources.is_empty(),
        offer_render,
        status_line,
        strategy: &res.strategy,
        url_line: Some(&res.final_url),
        representation_url: res.representation_url.as_deref(),
        staged_line,
        sections_cue,
        next_offset,
        next_offset_hint: true,
        extract_opts: &opts.extract,
        content: res.content,
    };
    finish_doc_response(
        budget.structured,
        metadata,
        cues,
        DocHeader {
            title: res.title.as_deref(),
            published_date: res.published_date.as_deref(),
            author: res.author.as_deref(),
            outcome: res.content_outcome,
            resources: &res.resources,
            ui_gates: &res.ui_gates,
            find: res.find_result.as_ref(),
            structure: res.structure.as_ref(),
            warning: res.warning.as_deref(),
            fragment_matched: res.fragment_matched.as_deref(),
            slice_origin: res.slice_origin,
        },
    )
}

const DISCOVERY_FIELDS: [(&str, &str); 2] = [
    ("resources", "omitted_resources"),
    ("ui_gates", "omitted_ui_gates"),
];

struct ItemDiscoveries {
    embedded: bool,
    entries: [Vec<Value>; 2],
    prefix_bytes: [Vec<usize>; 2],
    total: usize,
}

impl ItemDiscoveries {
    fn from_arrays(entries: [Vec<Value>; 2], embedded: bool) -> Self {
        let total = entries.iter().map(Vec::len).sum();
        let prefix_bytes = std::array::from_fn(|idx| {
            let mut prefix = Vec::with_capacity(entries[idx].len() + 1);
            prefix.push(0);
            let mut running = 0usize;
            for (i, entry) in entries[idx].iter().enumerate() {
                running = running
                    .saturating_add(counted_json_len(entry, embedded))
                    .saturating_add(usize::from(i > 0));
                prefix.push(running);
            }
            prefix
        });
        Self {
            embedded,
            entries,
            prefix_bytes,
            total,
        }
    }

    fn extract(object: &mut Value) -> Self {
        let map = object.as_object_mut().expect("JSON object");
        let entries = std::array::from_fn(|idx| {
            let (field, omission) = DISCOVERY_FIELDS[idx];
            map.remove(omission);
            match map.remove(field) {
                Some(Value::Array(arr)) => arr,
                _ => Vec::new(),
            }
        });
        Self::from_arrays(entries, false)
    }

    fn delta_bytes(&self, remaining: &mut usize) -> (usize, bool) {
        let (mut delta, mut any_omitted) = (0usize, false);
        let esc = usize::from(self.embedded) * 2;
        for (idx, &(field, omission)) in DISCOVERY_FIELDS.iter().enumerate() {
            let retained = self.entries[idx].len().min(*remaining);
            let omitted = self.entries[idx].len() - retained;
            *remaining -= retained;
            if retained > 0 {
                delta =
                    delta.saturating_add(6 + esc + field.len() + self.prefix_bytes[idx][retained]);
            }
            if omitted > 0 {
                any_omitted = true;
                delta = delta.saturating_add(5 + esc + omission.len() + omitted.ilog10() as usize);
            }
        }
        (delta, any_omitted)
    }

    fn apply_owned(self, object: &mut Value, remaining: &mut usize) -> bool {
        let mut any_omitted = false;
        for (mut entries, &(field, omission)) in
            self.entries.into_iter().zip(DISCOVERY_FIELDS.iter())
        {
            let retained = entries.len().min(*remaining);
            let omitted = entries.len() - retained;
            entries.truncate(retained);
            *remaining -= retained;
            if entries.is_empty() {
                object.as_object_mut().expect("JSON object").remove(field);
            } else {
                object[field] = Value::Array(entries);
            }
            set_omission(object, omission, omitted);
            any_omitted |= omitted > 0;
        }
        any_omitted
    }
}

fn batch_discovery_delta(
    discoveries: &[Option<ItemDiscoveries>],
    mut remaining: usize,
) -> (usize, bool) {
    discoveries
        .iter()
        .flatten()
        .fold((0usize, false), |(d, o), e| {
            let (ed, eo) = e.delta_bytes(&mut remaining);
            (d.saturating_add(ed), o || eo)
        })
}

fn value_array(value: Value) -> Vec<Value> {
    match value {
        Value::Array(arr) => arr,
        _ => Vec::new(),
    }
}

fn trim_document_headers(metadata: &mut Value) {
    let map = metadata.as_object_mut().expect("JSON object");
    let mut omitted = [
        "representation_url",
        "representation_note",
        "author",
        "published_date",
        "warning",
        "fragment_matched",
        "omitted_fields",
        "sections",
        "sections_cue",
        "title",
        "content_type",
    ]
    .into_iter()
    .filter(|f| map.remove(*f).is_some())
    .count();
    if !map.contains_key("status_code") {
        omitted += usize::from(map.remove("url").is_some());
    }
    set_omission(metadata, "omitted_headers", omitted);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FindTrim {
    Full,
    DropMatchSections,
    DropMatches,
}

fn trim_find_result_value(metadata: &mut Value, trim: FindTrim) -> bool {
    let Some(find) = metadata
        .get_mut("find_result")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    match trim {
        FindTrim::Full => false,
        FindTrim::DropMatchSections => find
            .get_mut("matches")
            .and_then(Value::as_array_mut)
            .is_some_and(|ms| {
                ms.iter_mut().fold(false, |c, e| {
                    c | e
                        .as_object_mut()
                        .is_some_and(|o| o.remove("section").is_some())
                })
            }),
        FindTrim::DropMatches => find.remove("matches").is_some(),
    }
}

pub(super) fn bound_document_metadata(mut metadata: Value) -> Result<Value, RpcError> {
    let too_large =
        || RpcError::invalid_params("mandatory document metadata exceeds the 64 KiB MCP limit");
    let discoveries = ItemDiscoveries::extract(&mut metadata);
    let base_len = counted_json_len(&metadata, false);
    let fits = |o: &Value| json_line_len(o) - 1 <= MAX_MCP_SINGLE_STRUCTURED_BYTES;
    let apply = |mut m: Value, count: usize, d: ItemDiscoveries| {
        let (delta, _) = d.delta_bytes(&mut { count });
        d.apply_owned(&mut m, &mut { count });
        debug_assert_eq!(json_line_len(&m) - 1, base_len + delta);
        fits(&m).then_some(m).ok_or_else(too_large)
    };
    if base_len.saturating_add(discoveries.delta_bytes(&mut { usize::MAX }).0)
        <= MAX_MCP_SINGLE_STRUCTURED_BYTES
    {
        return apply(metadata, usize::MAX, discoveries);
    }
    if base_len.saturating_add(discoveries.delta_bytes(&mut { 0 }).0)
        <= MAX_MCP_SINGLE_STRUCTURED_BYTES
    {
        let best = fitting_item_count(discoveries.total, |mut count| {
            base_len.saturating_add(discoveries.delta_bytes(&mut count).0)
                <= MAX_MCP_SINGLE_STRUCTURED_BYTES
        });
        return apply(metadata, best, discoveries);
    }
    discoveries.apply_owned(&mut metadata, &mut { 0 });
    trim_document_headers(&mut metadata);
    for trim in [FindTrim::DropMatchSections, FindTrim::DropMatches] {
        if fits(&metadata) {
            break;
        }
        trim_find_result_value(&mut metadata, trim);
    }
    fits(&metadata).then_some(metadata).ok_or_else(too_large)
}

fn visible_offset(
    next_offset: Option<usize>,
    origin: SliceOrigin,
    metadata_only: bool,
) -> Option<usize> {
    next_offset.filter(|_| !metadata_only && origin.source_bytes > 0)
}

pub(super) struct BodyCut {
    pub(super) text: String,
    pub(super) source_end: usize,
    pub(super) shortened: bool,
    pub(super) next_offset: Option<usize>,
}

pub(super) fn cut_body(
    raw: &str,
    byte_cap: usize,
    item_max_bytes: Option<usize>,
    origin: SliceOrigin,
    next_offset: Option<usize>,
    markdown: bool,
    notice: &str,
) -> BodyCut {
    let ceiling = item_max_bytes.unwrap_or(usize::MAX);
    let source_limit = origin.displayed_source_limit();
    let clamp = |n: usize| {
        if origin.source_bytes > 0 {
            n.min(source_limit)
        } else {
            n
        }
    };
    let end = if byte_cap < raw.len() {
        clamp(byte_cap.min(ceiling))
    } else {
        raw.len().min(ceiling)
    };
    let mut source_end = crate::extract::floor_char_boundary(raw, end);
    let closure = loop {
        let c = if markdown {
            crate::extract::markdown::fence_closure(&raw[..source_end])
        } else {
            String::new()
        };
        if c.len() <= ceiling - source_end {
            break c;
        }
        source_end =
            crate::extract::floor_char_boundary(raw, clamp(ceiling.saturating_sub(c.len())));
    };
    let shortened = source_end < raw.len();
    let next_offset = if shortened {
        let next = origin.source_offset_for_displayed(source_end);
        (next > origin.start_offset && (origin.total_bytes == 0 || next < origin.total_bytes))
            .then_some(next)
    } else {
        visible_offset(next_offset, origin, false)
    };
    let mut text = raw[..source_end].to_owned();
    text.push_str(&closure);
    if shortened && source_end > 0 && notice.len() <= ceiling - text.len() {
        text.push_str(notice);
    }
    BodyCut {
        text,
        source_end,
        shortened,
        next_offset,
    }
}

pub(super) fn cut_feed_body(
    raw: &str,
    ends: &[crate::extract::FeedBoundary],
    byte_cap: usize,
    item_max_bytes: Option<usize>,
    origin: SliceOrigin,
    next_offset: Option<usize>,
) -> BodyCut {
    let byte_cap = byte_cap.min(item_max_bytes.unwrap_or(usize::MAX));
    if raw.len() <= byte_cap {
        return BodyCut {
            text: raw.to_owned(),
            source_end: raw.len(),
            shortened: false,
            next_offset: visible_offset(next_offset, origin, false),
        };
    }
    let (source_end, boundary_next_offset) = fetch::select_feed_boundary(raw, ends, byte_cap);
    BodyCut {
        text: raw[..source_end].to_owned(),
        source_end,
        shortened: true,
        next_offset: visible_offset(boundary_next_offset, origin, false),
    }
}

pub(super) fn preflight_mcp_batch<'a>(
    budget: WireBudget<'_>,
    urls: impl Iterator<Item = &'a str>,
) -> Result<(), RpcError> {
    let urls: Vec<&str> = urls.collect();
    let total = urls.len();
    let sha = "0".repeat(64);
    let result = if budget.structured {
        let items: Vec<Value> = urls
            .into_iter()
            .map(|url| json!({
                "url": url, "ok": true, "status_code": 200, "strategy": "network",
                "content_outcome": ContentOutcome::Complete, "acquired_sha256": &sha, "truncated": true,
            }))
            .collect();
        tool_pages(
            &json!({ "truncated": total > 0, "items": items }),
            Vec::new(),
        )
    } else {
        let mut text = format!("Batch Results: {total} URL(s)");
        for (i, url) in urls.into_iter().enumerate() {
            let _ = write!(
                text,
                "\n\n---\n## [{}/{total}] {}\nStatus: 200 | Strategy: network | Bytes: 0 | Time: 0ms | Truncated: true",
                i + 1,
                wire_url(url)
            );
        }
        tool_success(text, None)
    };
    budget.require_fit(result).map(|_| ())
}

enum BatchReply {
    Pages(Value, Vec<String>),
    Text(String),
}

impl BatchReply {
    fn into_result(self) -> Value {
        match self {
            Self::Pages(metadata, pages) => tool_pages(&metadata, pages),
            Self::Text(text) => tool_success(text, None),
        }
    }

    fn wire_len(&self, budget: WireBudget<'_>) -> usize {
        match self {
            Self::Pages(m, pages) => {
                serialized_pages_envelope_len(budget.id, &m.to_string(), pages)
            }
            Self::Text(text) => super::serialized_tool_ok_envelope_len(budget.id, text),
        }
    }
}

pub(super) fn format_mcp_batch_output(
    budget: WireBudget<'_>,
    items: Vec<(BatchItemResult, Option<usize>)>,
    markdown: bool,
) -> Result<Value, RpcError> {
    format_mcp_batch_with_envelope(budget, items, markdown, None)
}

pub(super) fn format_mcp_batch_with_envelope(
    budget: WireBudget<'_>,
    mut items: Vec<(BatchItemResult, Option<usize>)>,
    markdown: bool,
    extra_envelope: Option<&serde_json::Map<String, Value>>,
) -> Result<Value, RpcError> {
    loop {
        let result = fit_mcp_batch_output(budget, &items, markdown, false, extra_envelope);
        if result.is_ok() {
            return result;
        }
        let Some((_, item)) = items
            .iter_mut()
            .filter_map(|(item, _)| match item {
                BatchItemResult::Success(s) if s.final_url.len() > s.url.len() => {
                    Some((s.final_url.len() - s.url.len(), item))
                }
                _ => None,
            })
            .max_by_key(|(growth, _)| *growth)
        else {
            return result;
        };
        let BatchItemResult::Success(s) = item else {
            unreachable!()
        };
        *item = BatchItemResult::Failure(BatchItemFailure {
            url: fetch::failure_url(&s.url),
            ok: false,
            kind: crate::surface::CliRuntimeErrorKind::WireLimit
                .as_str()
                .into(),
            exit_code: 1,
            error: "final redirect URL exceeded MCP wire envelope budget".into(),
            block_reason: None,
            saved_file: None,
            search_snippet: None,
        });
    }
}

pub(super) fn fit_mcp_batch_output(
    budget: WireBudget<'_>,
    items: &[(BatchItemResult, Option<usize>)],
    markdown: bool,
    minimum_only: bool,
    extra_envelope: Option<&serde_json::Map<String, Value>>,
) -> Result<Value, RpcError> {
    let total = items.len();
    let bodies: Vec<_> = items
        .iter()
        .map(|(i, _)| match i {
            BatchItemResult::Success(s) => s.content.as_deref(),
            BatchItemResult::Failure(_) => None,
        })
        .collect();
    let (metadata, item_discoveries): (Vec<_>, Vec<_>) = if budget.structured {
        items
            .iter()
            .map(|(item, _)| match item {
                BatchItemResult::Success(s) => {
                    let mut m = json!(s);
                    let map = m.as_object_mut().expect("JSON object");
                    map.retain(|k, v| match k.as_str() {
                        "content" | "timing_ms" | "content_bytes" | "resources" | "ui_gates"
                        | "sections" => false,
                        "title" | "content_type" => !v.is_null(),
                        "final_url" => v.as_str() != Some(s.url.as_str()),
                        "escalated" => *v == Value::Bool(true),
                        _ => true,
                    });
                    if let Some(note) = fetch::format_representation_note_for_strategy(
                        &s.strategy,
                        &s.final_url,
                        s.representation_url.as_deref(),
                    ) {
                        map.insert("representation_note".into(), json!(note));
                    }
                    (
                        m,
                        Some(ItemDiscoveries::from_arrays(
                            [
                                value_array(json!(s.resources)),
                                value_array(json!(s.ui_gates)),
                            ],
                            true,
                        )),
                    )
                }
                BatchItemResult::Failure(f) => (json!(f), None),
            })
            .unzip()
    } else {
        (Vec::new(), Vec::new())
    };
    let find_cues: Vec<_> = if budget.structured {
        Vec::new()
    } else {
        items
            .iter()
            .map(|(item, _)| match item {
                BatchItemResult::Success(s) => s.find_result.as_ref().map(|find| {
                    let uncut = crate::extract::format_find_cue(find);
                    let cut = if find.expanded {
                        let mut c = find.clone();
                        c.expanded = false;
                        crate::extract::format_find_cue(&c)
                    } else {
                        uncut.clone()
                    };
                    (uncut, cut)
                }),
                BatchItemResult::Failure(_) => None,
            })
            .collect()
    };
    let discoveries: usize = item_discoveries.iter().flatten().map(|e| e.total).sum();

    let assemble = |cap: usize, force_truncated: bool, headers: bool, find_trim: FindTrim| {
        let mut text = if budget.structured {
            String::new()
        } else {
            format!("Batch Results: {total} URL(s)")
        };
        let (mut pages, mut retained, mut truncated) = (
            Vec::new(),
            Vec::with_capacity(metadata.len()),
            force_truncated,
        );
        for (idx, ((item, item_max), body)) in items.iter().zip(&bodies).enumerate() {
            let ordinal = idx + 1;
            let mut machine = metadata.get(idx).cloned();
            match item {
                BatchItemResult::Success(s) => {
                    let cut = body.map(|raw| match s.feed_ends.as_deref() {
                        Some(ends) => {
                            cut_feed_body(raw, ends, cap, *item_max, s.slice_origin, s.next_offset)
                        }
                        None => cut_body(
                            raw,
                            cap,
                            *item_max,
                            s.slice_origin,
                            s.next_offset,
                            markdown,
                            "\n\n[... truncated for batch wire limit]",
                        ),
                    });
                    let (bytes, next_offset, shortened) = (
                        cut.as_ref().map_or(s.content_bytes, |c| c.text.len()),
                        cut.as_ref().and_then(|c| c.next_offset),
                        cut.as_ref().is_some_and(|c| c.shortened),
                    );
                    let item_truncated = s.truncated || shortened;
                    truncated |= item_truncated;
                    if let Some(m) = &mut machine {
                        m["truncated"] = json!(item_truncated);
                        set_optional(m, "next_offset", next_offset);
                        if shortened {
                            if let Some(f) = m.get_mut("find_result").and_then(Value::as_object_mut)
                            {
                                f.insert("expanded".into(), json!(false));
                            }
                        }
                        if !s.sections.is_empty() {
                            let mut secs = s.sections.clone();
                            if let Some(c) = cut.as_ref().filter(|c| c.shortened) {
                                for sec in &mut secs {
                                    sec.retain_prefix(c.source_end);
                                }
                            }
                            m["sections"] = json!(secs);
                        }
                        if !headers {
                            trim_document_headers(m);
                        }
                        let trimmed_find = trim_find_result_value(m, find_trim);
                        truncated |= m.get("omitted_headers").is_some() || trimmed_find;
                        if let Some(c) = cut {
                            pages.push(labeled_page(ordinal, total, &s.url, &c.text));
                        }
                    } else {
                        let _ =
                            write!(text, "\n\n---\n## [{ordinal}/{total}] {}", wire_url(&s.url));
                        if headers {
                            if let Some(t) = &s.title {
                                let _ = write!(text, "\nTitle: {}", clamp_meta_field(t, 200));
                            }
                            if let Some(p) = crate::extract::format_provenance_line(
                                s.published_date.as_deref(),
                                s.author.as_deref(),
                            ) {
                                let _ = write!(text, "\n{}", clamp_meta_field(&p, 200));
                            }
                            if s.final_url != s.url {
                                let _ = write!(text, "\nFinal-URL: {}", wire_url(&s.final_url));
                            }
                            if let Some(rep_line) = fetch::format_representation_line(
                                &s.final_url,
                                s.representation_url.as_deref(),
                            ) {
                                let _ = write!(text, "\n{rep_line}");
                            }
                            if let Some((u, c)) = &find_cues[idx] {
                                let _ = write!(text, "\n{}", if shortened { c } else { u });
                            }
                            if let Some(w) = &s.warning {
                                let _ = write!(text, "\nWarning: {}", clamp_meta_field(w, 240));
                            }
                        }
                        let cached = if s.cached { " | Cached: true" } else { "" };
                        let _ = write!(text, "\nStatus: {} | Strategy: {}{cached} | Bytes: {bytes} | Time: {}ms | Truncated: {item_truncated}", s.status_code, s.strategy, s.timing_ms);
                        if let Some(n) = next_offset {
                            let _ = write!(text, "\nNext-Offset: {n}");
                        }
                        if let Some(c) = cut.filter(|c| !c.text.is_empty()) {
                            let _ = write!(text, "\n\n{}", c.text);
                        }
                    }
                }
                BatchItemResult::Failure(f) => {
                    let error = clamp_meta_field(&f.error, if headers { 1024 } else { 240 });
                    if let Some(m) = &mut machine {
                        if !headers {
                            truncated |= error != f.error;
                            m["error"] = json!(error);
                            truncated |= m.as_object_mut().is_some_and(|o| {
                                o.remove("search_snippet").is_some()
                                    | o.remove("saved_file").is_some()
                            });
                        }
                    } else {
                        let reason = f
                            .block_reason
                            .map_or_else(String::new, |r| format!(", block_reason={r}"));
                        let _ = write!(
                            text,
                            "\n\n---\n## [{ordinal}/{total}] {}\nError: {error} (kind={}{reason}, exit_code={})",
                            wire_url(&f.url),
                            f.kind,
                            f.exit_code
                        );
                        if headers {
                            if let Some(sn) = &f.search_snippet {
                                let title =
                                    crate::extract::sanitize_untrusted_single_line(&sn.title, 200);
                                let body = crate::extract::sanitize_untrusted_single_line(
                                    &sn.snippet,
                                    400,
                                );
                                let _ = write!(
                                    text,
                                    "\nSearch-Title: {title}\nSearch-Snippet (provider-indexed, unverified): {body}"
                                );
                                for extra in sn.extra_snippets.iter().take(2) {
                                    let cleaned =
                                        crate::extract::sanitize_untrusted_single_line(extra, 300);
                                    if !cleaned.is_empty() {
                                        let _ = write!(
                                            text,
                                            "\nSearch-Extra-Snippet (provider-indexed, unverified): {cleaned}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(m) = machine {
                retained.push(m);
            }
        }
        if budget.structured {
            let mut env = json!({ "truncated": truncated, "items": retained });
            if let Some(extra) = extra_envelope {
                env.as_object_mut()
                    .expect("JSON object")
                    .extend(extra.clone());
            }
            BatchReply::Pages(env, pages)
        } else {
            BatchReply::Text(text)
        }
    };
    let finalize = |mut reply: BatchReply,
                    base_len: Option<usize>,
                    mut disc_count: usize,
                    disc: Vec<Option<ItemDiscoveries>>| {
        let (expected_delta, _) = batch_discovery_delta(&disc, disc_count);
        if let BatchReply::Pages(env, _) = &mut reply {
            let mut any_omitted = false;
            if let Some(arr) = env["items"].as_array_mut() {
                for (m, d) in arr.iter_mut().zip(disc) {
                    if let Some(d) = d {
                        any_omitted |= d.apply_owned(m, &mut disc_count);
                    }
                }
            }
            if any_omitted {
                env["truncated"] = json!(true);
            }
        }
        let result = reply.into_result();
        if let Some(expected) = base_len {
            debug_assert_eq!(
                budget.response_len(&result),
                expected.saturating_add(expected_delta)
            );
        }
        budget.require_fit(result)
    };
    let max_body = bodies.iter().flatten().map(|r| r.len()).max().unwrap_or(0);
    let fit_body = |force_trunc: bool, headers: bool, trim: FindTrim, disc_delta: usize| {
        let cap = fitting_item_count(max_body, |c| {
            assemble(c, force_trunc, headers, trim)
                .wire_len(budget)
                .saturating_add(disc_delta)
                <= MAX_MCP_BATCH_RESPONSE_BYTES
        });
        let chosen = assemble(cap, force_trunc, headers, trim);
        let len = chosen.wire_len(budget);
        (chosen, len)
    };
    let (zero_delta, zero_omitted) = batch_discovery_delta(&item_discoveries, 0);
    if minimum_only {
        return finalize(
            assemble(0, zero_omitted, false, FindTrim::DropMatches),
            None,
            0,
            item_discoveries,
        );
    }
    let (full_delta, _) = batch_discovery_delta(&item_discoveries, discoveries);
    let full = assemble(max_body, false, true, FindTrim::Full);
    let full_len = full.wire_len(budget);
    if full_len.saturating_add(full_delta) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return finalize(full, Some(full_len), discoveries, item_discoveries);
    }
    let zero = assemble(0, false, true, FindTrim::Full);
    let zero_len = zero.wire_len(budget);
    if zero_len.saturating_add(full_delta) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        let (chosen, len) = fit_body(false, true, FindTrim::Full, full_delta);
        return finalize(chosen, Some(len), discoveries, item_discoveries);
    }
    let trunc_len = match &zero {
        BatchReply::Pages(env, _) if env["truncated"] != true => {
            assemble(0, true, true, FindTrim::Full).wire_len(budget)
        }
        _ => zero_len,
    };
    let base_for = |omitted: bool| if omitted { trunc_len } else { zero_len };
    if base_for(zero_omitted).saturating_add(zero_delta) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        let best = fitting_item_count(discoveries, |n| {
            let (d, o) = batch_discovery_delta(&item_discoveries, n);
            base_for(o).saturating_add(d) <= MAX_MCP_BATCH_RESPONSE_BYTES
        });
        let (_, omitted) = batch_discovery_delta(&item_discoveries, best);
        let base = if omitted {
            assemble(0, true, true, FindTrim::Full)
        } else {
            zero
        };
        return finalize(base, Some(base_for(omitted)), best, item_discoveries);
    }
    for trim in [
        FindTrim::Full,
        FindTrim::DropMatchSections,
        FindTrim::DropMatches,
    ] {
        let base = assemble(0, zero_omitted, false, trim);
        let len = base.wire_len(budget);
        if len.saturating_add(zero_delta) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            let (chosen, clen) = if max_body > 0 {
                fit_body(zero_omitted, false, trim, zero_delta)
            } else {
                (base, len)
            };
            return finalize(chosen, Some(clen), 0, item_discoveries);
        }
        if trim == FindTrim::DropMatches {
            return finalize(base, Some(len), 0, item_discoveries);
        }
    }
    unreachable!()
}

fn load_extract_source(
    state_dir: &Path,
    input: ExtractInputArguments,
    explicit_ct: Option<String>,
    url_path: &str,
) -> Result<(Option<String>, Vec<u8>, String), RpcError> {
    if let Some(text) = input.content {
        if text.len() > MAX_MCP_INLINE_EXTRACT_BYTES {
            return Err(RpcError::invalid_params(format!(
                "'content' exceeded {MAX_MCP_INLINE_EXTRACT_BYTES} byte inline limit; stage large inputs and pass 'artifact_path'"
            )));
        }
        let bytes = text.as_bytes();
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let trimmed = body
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map_or(&[][..], |i| &body[i..]);
        let textual = !trimmed.starts_with(b"%PDF-")
            && (crate::extract::has_positive_html_prefix(bytes, explicit_ct.as_deref())
                || explicit_ct
                    .as_deref()
                    .and_then(|r| crate::extract::extract_mime(Some(r)))
                    .is_some_and(|m| {
                        !matches!(m.as_str(), "application/pdf" | "application/x-pdf")
                    })
                || trimmed.starts_with(b"{")
                || trimmed.starts_with(b"["));
        if !textual && crate::artifacts::has_pdf_magic(bytes) {
            return Err(RpcError::invalid_params(
                "binary PDFs cannot be passed as inline 'content'; pass a staged 'artifact_path'",
            ));
        }
        let ct = explicit_ct.unwrap_or_else(|| {
            fetch::infer_offline_content_type_for_bytes(None, url_path, bytes).to_string()
        });
        return Ok((Some(text), Vec::new(), ct));
    }
    let raw_ref = input.artifact_path.expect("checked XOR above");
    let (basename, ext) = resolve_confined_artifact_basename(state_dir, raw_ref.as_str())?;
    let (bytes, ct) = read_confined_artifact_bytes_and_type(
        state_dir,
        &basename,
        ext.as_deref(),
        explicit_ct.as_deref(),
        url_path,
    )?;
    Ok((None, bytes, ct))
}

async fn record_extract_stats(
    ctx: &RuntimeContext,
    ok: bool,
    pdf: bool,
    error_kind: Option<&str>,
    raw_bytes: u64,
    output_bytes: u64,
    timing_ms: u64,
) {
    crate::context::record_stats_async(
        ctx,
        crate::stats::StatsEvent::Extract {
            surface: crate::surface::CallerSurface::Mcp,
            ok,
            pdf,
            error_kind: error_kind.map(str::to_string),
            raw_bytes,
            output_bytes,
            timing_ms,
        },
    )
    .await;
}

pub(super) async fn call_extract(
    ctx: &Arc<RuntimeContext>,
    structured: bool,
    input: ExtractInputArguments,
    plan: ExtractPlan,
    cancel: super::session::CancelToken,
    slot_permit: Arc<super::session::SlotPermit>,
) -> Result<Value, RpcError> {
    let start = Instant::now();
    let (parsed_url, explicit_ct, metadata_only) = (
        plan.base_url(),
        plan.content_type.clone(),
        plan.metadata_only,
    );
    let mut extract_opts = plan.options;
    extract_opts.max_bytes = document_max_bytes(
        extract_opts.max_bytes,
        extract_opts.focus.is_some() || extract_opts.find.is_some(),
        extract_opts.outline || !extract_opts.sections.is_empty(),
    );
    let (state_dir, url_job, opts_job, manifest, cancel_job, slot_job) = (
        ctx.config.state_dir.clone(),
        parsed_url.clone(),
        extract_opts.clone(),
        plan.resource_manifest,
        cancel.clone(),
        Arc::clone(&slot_permit),
    );
    let canceled = || RpcError {
        code: -32800,
        message: "request canceled".into(),
    };
    // Do not hold an execution slot while waiting on artifact storage.
    // The outer call lease follows both phases, including detached workers.
    let source_path = parsed_url.path().to_owned();
    let source_cancel = cancel.clone();
    let (utf8, bytes, initial_ct) = ctx
        .spawn_blocking_tracked(move || {
            let _slot = slot_job;
            if source_cancel.is_canceled() {
                return Err(canceled());
            }
            load_extract_source(&state_dir, input, explicit_ct, &source_path)
        })
        .await
        .map_err(|_| RpcError {
            code: -32603,
            message: "offline input worker unavailable".into(),
        })??;
    let cpu_error = |error: std::io::Error| {
        if error.kind() == std::io::ErrorKind::Interrupted {
            canceled()
        } else {
            RpcError {
                code: -32603,
                message: "offline projection worker unavailable".into(),
            }
        }
    };
    let permit = crate::work::admit_cpu().await.map_err(cpu_error)?;
    let (raw_byte_len, input_is_pdf, ready_or_pdf) = permit
        .run(move || {
            let _slot = slot_permit;
            if cancel_job.is_canceled() {
                return Err(canceled());
            }
            let src_bytes = utf8.as_deref().map_or(bytes.as_slice(), str::as_bytes);
            let raw_len = src_bytes.len() as u64;
            let prepared = fetch::PreparedOfflineInput::prepare(
                src_bytes,
                &url_job,
                initial_ct,
                plan.expected_sha256.as_ref(),
            )
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            if cancel_job.is_canceled() {
                return Err(canceled());
            }
            let outcome = match utf8.as_deref() {
                Some(t) => fetch::try_extract_prepared_offline_utf8_sync(
                    t, &url_job, &prepared, &opts_job, manifest,
                ),
                None => fetch::try_extract_prepared_offline_bytes_sync(
                    &bytes, &url_job, &prepared, &opts_job, manifest,
                ),
            };
            Ok((
                raw_len,
                prepared.is_pdf,
                match outcome {
                    Some(r) => Ok(Box::new(r)),
                    None => Err((utf8.map_or(bytes, String::into_bytes), prepared)),
                },
            ))
        })
        .await
        .map_err(cpu_error)??;

    let offline_res = match ready_or_pdf {
        Ok(res) => *res,
        Err((bytes, prepared)) => {
            fetch::extract_prepared_offline_bytes(
                &bytes,
                &parsed_url,
                &prepared,
                &extract_opts,
                plan.resource_manifest,
                ctx.config.pdf_worker_executable.as_deref(),
            )
            .await
        }
    };
    let timing_ms = start.elapsed().as_millis() as u64;
    let offline = match offline_res {
        Ok(res) => res,
        Err(err) => {
            let (stats_kind, wire_kind, exit_code, message) = match err {
                fetch::OfflineExtractError::UnsupportedContent(e) => {
                    ("unsupported_content", "unsupported_content_type", 5, e)
                }
                fetch::OfflineExtractError::Extract(e) => (
                    if input_is_pdf {
                        "pdf_extract_error"
                    } else {
                        "extract_error"
                    },
                    "extract_error",
                    1,
                    e.to_string(),
                ),
            };
            record_extract_stats(
                ctx,
                false,
                input_is_pdf,
                Some(stats_kind),
                raw_byte_len,
                0,
                timing_ms,
            )
            .await;
            crate::stats::record_failure_async(ctx, |surface| {
                crate::stats::PendingFailure::from_extract_failure(
                    surface,
                    stats_kind,
                    plan.url.as_ref().map(url::Url::as_str),
                    &message,
                    timing_ms,
                )
            })
            .await;
            return Ok(tool_error(
                structured,
                json!({ "error": message, "kind": wire_kind, "exit_code": exit_code }),
            ));
        }
    };
    let fetch::OfflineExtractResult {
        document: doc,
        content_type,
        content_outcome,
        acquired_sha256,
    } = offline;
    record_extract_stats(
        ctx,
        true,
        input_is_pdf,
        None,
        raw_byte_len,
        doc.content.len() as u64,
        timing_ms,
    )
    .await;
    let next_offset = visible_offset(doc.next_offset, doc.slice_origin, metadata_only);
    let sections_cue = extract_opts.sections_cue(
        doc.pre_slice_sections.as_ref(),
        &doc.content,
        Surface::McpExtract,
    );
    let metadata = if structured {
        let mut m = json!({
            "content_type": content_type, "content_outcome": content_outcome,
            "acquired_sha256": acquired_sha256, "truncated": doc.truncated,
            "resources": doc.resources, "ui_gates": doc.ui_gates,
        });
        for (k, v) in [
            ("url", plan.url.as_ref().map(url::Url::as_str)),
            ("title", doc.title.as_deref()),
            ("author", doc.author.as_deref()),
            ("published_date", doc.published_date.as_deref()),
            ("warning", doc.warning.as_deref()),
            ("focus_section", doc.focus_section.as_deref()),
        ] {
            set_optional(&mut m, k, v);
        }
        set_optional(&mut m, "focus_outcome", doc.focus_outcome);
        set_optional(&mut m, "find_result", doc.find_result.as_ref());
        set_optional(&mut m, "structure", doc.structure_view.as_ref());
        if !doc.section_matches.is_empty() {
            m["sections"] = json!(doc.section_matches);
        }
        m
    } else {
        Value::Null
    };
    let status_line = format!(
        "Content-Type: {content_type} | Bytes: {} | SHA256: {acquired_sha256}",
        doc.content.len()
    );
    let cues = DocCues {
        surface: Surface::McpExtract,
        metadata_only,
        omit_resources: plan.resource_manifest,
        offer_render: false,
        status_line,
        strategy: "extract",
        url_line: None,
        representation_url: None,
        staged_line: None,
        sections_cue,
        next_offset,
        next_offset_hint: false,
        extract_opts: &extract_opts,
        content: doc.content,
    };
    finish_doc_response(
        structured,
        metadata,
        cues,
        DocHeader {
            title: doc.title.as_deref(),
            published_date: doc.published_date.as_deref(),
            author: doc.author.as_deref(),
            outcome: content_outcome,
            resources: &doc.resources,
            ui_gates: &doc.ui_gates,
            find: doc.find_result.as_ref(),
            structure: doc.structure_view.as_ref(),
            warning: doc.warning.as_deref(),
            fragment_matched: doc.fragment_matched.as_deref(),
            slice_origin: doc.slice_origin,
        },
    )
}

pub(super) fn document_max_bytes(
    requested: Option<usize>,
    bounded: bool,
    explicit: bool,
) -> Option<usize> {
    match requested {
        Some(b) => Some(b.min(MAX_MCP_DOCUMENT_OUTPUT_BYTES)),
        None if bounded => None,
        None if explicit => Some(MAX_MCP_DOCUMENT_OUTPUT_BYTES),
        None => Some(DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES),
    }
}

fn resolve_artifact_type_and_limit(
    prefix: &[u8],
    explicit_ct: Option<&str>,
    ext: Option<&str>,
    url_path: &str,
) -> (String, usize) {
    let explicit_mime = crate::extract::extract_mime(explicit_ct);
    let declared_html = matches!(
        explicit_mime.as_deref(),
        Some("text/html" | "application/xhtml+xml")
    );
    if declared_html || crate::extract::has_positive_html_prefix(prefix, explicit_ct) {
        let ct = if declared_html {
            explicit_ct
                .unwrap_or("text/html; charset=utf-8")
                .to_string()
        } else {
            crate::extract::html_content_type(explicit_ct)
        };
        return (ct, crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES);
    }
    let is_octet_or_none = matches!(
        explicit_mime.as_deref(),
        None | Some("application/octet-stream")
    );
    let pdf_path = ext == Some("pdf") || crate::extract::url_path_ends_with_pdf(url_path);
    if crate::artifacts::has_pdf_magic(prefix)
        && (matches!(
            explicit_mime.as_deref(),
            Some("application/pdf" | "application/x-pdf")
        ) || (is_octet_or_none && pdf_path))
    {
        return (
            "application/pdf".into(),
            crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES,
        );
    }
    let ct = explicit_ct.map_or_else(
        || fetch::infer_offline_content_type_for_bytes(ext, url_path, prefix).to_string(),
        str::to_string,
    );
    let eff = crate::extract::extract_mime(Some(&ct));
    let limit = if matches!(
        eff.as_deref(),
        Some("application/pdf" | "application/x-pdf")
    ) {
        crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES
    } else if crate::extract::data::detect_data_format(eff.as_deref()).is_some() {
        crate::extract::data::MAX_DATA_EXTRACT_BYTES
    } else {
        crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES
    };
    (ct, limit)
}

pub(super) fn resolve_confined_artifact_basename(
    state_dir: &Path,
    raw_ref: &str,
) -> Result<(String, Option<String>), RpcError> {
    let bad = RpcError::invalid_params;
    if raw_ref.contains('\0') {
        return Err(bad("'artifact_path' contains disallowed NUL byte"));
    }
    let path = Path::new(raw_ref);
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(bad(
            "'artifact_path' must not contain '.' or '..' path segments",
        ));
    }
    let artifacts_dir = state_dir.join("artifacts");
    let basename = if !raw_ref.contains('/') && !raw_ref.contains('\\') {
        raw_ref.to_string()
    } else {
        let parent = path.parent().ok_or_else(|| {
            bad("'artifact_path' must be a staged basename or path inside <state_dir>/artifacts")
        })?;
        let matches = parent == artifacts_dir
            || matches!((std::fs::canonicalize(parent), std::fs::canonicalize(&artifacts_dir)),
                        (Ok(given), Ok(actual)) if given == actual);
        if !matches {
            return Err(bad(
                "'artifact_path' must reside directly inside <state_dir>/artifacts",
            ));
        }
        path.file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\'))
            .map(str::to_string)
            .ok_or_else(|| bad("'artifact_path' missing valid staged filename"))?
    };
    if basename.is_empty() || basename == "." || basename == ".." {
        return Err(bad(
            "'artifact_path' must be a valid single-segment staged filename",
        ));
    }
    Ok((
        basename.clone(),
        Path::new(&basename)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase()),
    ))
}

fn read_confined_artifact_bytes_and_type(
    state_dir: &Path,
    basename: &str,
    ext: Option<&str>,
    explicit_ct: Option<&str>,
    url_path: &str,
) -> Result<(Vec<u8>, String), RpcError> {
    use std::os::unix::fs::MetadataExt;
    let bad = RpcError::invalid_params;
    let dir = crate::fs_private::AnchoredDir::open_readonly(state_dir)
        .and_then(|dir| match dir {
            Some(d) => d.open_child_dir_readonly("artifacts"),
            None => Ok(None),
        })
        .map_err(|_| bad("refusing to read from non-private artifacts directory"))?
        .ok_or_else(|| bad("staged artifact directory is unavailable or invalid"))?;
    let mut file = dir.open_file_read(basename).ok().flatten().ok_or_else(|| {
        bad("staged artifact not found or disallowed (symlinks/outside paths rejected)")
    })?;
    let fm = file
        .metadata()
        .map_err(|_| bad("failed to inspect staged artifact"))?;
    if !fm.is_file()
        || !crate::anchored_file::owned_by_current_user(&fm)
        || fm.nlink() != 1
        || (fm.mode() & 0o177) != 0
    {
        return Err(bad("staged artifact failed confinement checks (must be owner-only non-executable regular file with nlink=1 and 0600/0400 mode)"));
    }
    let mut buf = Vec::new();
    (&mut file)
        .take(crate::extract::HTML_PREFIX_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|e| RpcError::invalid_params(format!("failed reading staged artifact: {e}")))?;
    let (ct, limit) = resolve_artifact_type_and_limit(&buf, explicit_ct, ext, url_path);
    file.take((limit.saturating_sub(buf.len()) as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| RpcError::invalid_params(format!("failed reading staged artifact: {e}")))?;
    if buf.len() > limit {
        return Err(RpcError::invalid_params(format!(
            "staged artifact exceeded {limit} byte extraction limit"
        )));
    }
    Ok((buf, ct))
}

#[cfg(test)]
mod tests {
    use super::super::wire_tests::split_pages;
    use super::*;
    use crate::extract::{FindMatch, FindResult};
    use crate::fetch::BatchItemSuccess;

    fn sample_find_batch_item(content: String, expanded: bool) -> BatchItemResult {
        BatchItemResult::Success(Box::new(BatchItemSuccess {
            url: "https://example.org/docs".into(),
            ok: true,
            final_url: "https://example.org/docs".into(),
            representation_url: None,
            status_code: 200,
            content_type: Some("text/html; charset=utf-8".into()),
            title: Some("Docs".into()),
            author: None,
            published_date: None,
            strategy: "network".into(),
            content_outcome: ContentOutcome::Complete,
            acquired_sha256: "a".repeat(64),
            escalated: false,
            cached: false,
            truncated: false,
            next_offset: None,
            feed_ends: None,
            slice_origin: Default::default(),
            timing_ms: 5,
            content_bytes: content.len(),
            warning: None,
            fragment_matched: None,
            omitted_fields: Vec::new(),
            focus_outcome: None,
            focus_section: None,
            find_result: Some(FindResult {
                digest: Some("a".repeat(64)),
                checked_scope: "clean".into(),
                complete: true,
                certified_absent: false,
                total_matches: 1,
                expanded,
                matches: vec![FindMatch {
                    section: Some("Overview".into()),
                    snippet: "exact needle hit".into(),
                }],
                terms: Vec::new(),
            }),
            content: Some(content),
            resources: Vec::new(),
            sections: Vec::new(),
            ui_gates: Vec::new(),
        }))
    }

    #[test]
    fn mcp_batch_serializes_find_result_cue_and_clears_expanded_on_wire_cut() {
        let req_id = json!(1);
        let budget = WireBudget {
            id: &req_id,
            structured: true,
        };

        let uncut = format_mcp_batch_output(
            budget,
            vec![(
                sample_find_batch_item("Full expanded body with exact needle hit.".into(), true),
                None,
            )],
            true,
        )
        .unwrap();
        let (metadata, blocks) = split_pages(&uncut);
        assert_eq!(
            blocks,
            ["[1/1] https://example.org/docs\n\nFull expanded body with exact needle hit."]
        );
        let item_find = &metadata["items"][0]["find_result"];
        assert_eq!(item_find["total_matches"], 1);
        assert_eq!(item_find["expanded"], true);
        assert_eq!(item_find["complete"], true);

        let cut = format_mcp_batch_output(
            budget,
            vec![(sample_find_batch_item("x".repeat(4096), true), Some(64))],
            true,
        )
        .unwrap();
        let (metadata, _) = split_pages(&cut);
        assert_eq!(metadata["items"][0]["find_result"]["expanded"], false);
        assert_eq!(metadata["items"][0]["truncated"], true);

        // Legacy protocol keeps prose headers including the Find cue.
        let legacy_budget = WireBudget {
            id: &req_id,
            structured: false,
        };
        let legacy_uncut = format_mcp_batch_output(
            legacy_budget,
            vec![(
                sample_find_batch_item("Full expanded body with exact needle hit.".into(), true),
                None,
            )],
            true,
        )
        .unwrap();
        let text = legacy_uncut["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Find: 1 match (expanded)"),
            "expected expanded Find cue in legacy MCP batch text: {text}"
        );
        let legacy_cut = format_mcp_batch_output(
            legacy_budget,
            vec![(sample_find_batch_item("x".repeat(4096), true), Some(64))],
            true,
        )
        .unwrap();
        let cut_text = legacy_cut["content"][0]["text"].as_str().unwrap();
        assert!(
            cut_text.contains("\nFind: 1 match\n") && !cut_text.contains("(expanded)"),
            "expected non-expanded Find cue after wire cut: {cut_text}"
        );
    }

    #[test]
    fn mcp_batch_feed_clipping_aligns_on_feed_ends_and_preserves_projection_suppression() {
        use crate::extract::{extract_document, ExtractOptions};

        let items_xml: String = (1..=800)
            .map(|i| {
                format!(
                    "<item><title>Entry {i:03}</title><link>https://feeds.example.org/post/{i}</link><description>{}</description></item>",
                    format!("Unique sentence for entry {i:03}. ").repeat(12)
                )
            })
            .collect();
        let rss = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel><title>Engineering Feed</title>{items_xml}</channel></rss>"#
        );
        let url = url::Url::parse("https://feeds.example.org/rss.xml").unwrap();
        let doc = extract_document(
            &rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions {
                max_entries: Some(800),
                ..Default::default()
            },
        )
        .unwrap();
        let ends = doc
            .feed_ends
            .clone()
            .expect("RSS feed should populate feed_ends");
        assert!(
            doc.content.len() > super::super::MAX_MCP_BATCH_RESPONSE_BYTES,
            "test RSS ({} B) must exceed batch wire budget",
            doc.content.len()
        );

        let make_item = |projected: bool| {
            BatchItemResult::Success(Box::new(BatchItemSuccess {
                url: url.to_string(),
                ok: true,
                final_url: url.to_string(),
                representation_url: None,
                status_code: 200,
                content_type: Some("application/rss+xml".into()),
                title: doc.title.clone(),
                author: None,
                published_date: None,
                strategy: "network".into(),
                content_outcome: ContentOutcome::Complete,
                acquired_sha256: "b".repeat(64),
                escalated: false,
                cached: false,
                truncated: doc.truncated,
                next_offset: if projected { None } else { doc.next_offset },
                feed_ends: Some(ends.clone()),
                slice_origin: if projected {
                    Default::default()
                } else {
                    doc.slice_origin
                },
                timing_ms: 4,
                content_bytes: doc.content.len(),
                warning: None,
                omitted_fields: Vec::new(),
                fragment_matched: None,
                focus_outcome: None,
                focus_section: None,
                find_result: None,
                content: Some(doc.content.clone()),
                resources: Vec::new(),
                sections: Vec::new(),
                ui_gates: Vec::new(),
            }))
        };

        let req_id = json!(7);
        let budget = WireBudget {
            id: &req_id,
            structured: true,
        };
        let out = format_mcp_batch_output(budget, vec![(make_item(false), None)], true).unwrap();
        let (metadata, blocks) = split_pages(&out);
        let item = &metadata["items"][0];
        assert_eq!(item["truncated"], true);
        let (_, text) = blocks[0].split_once("\n\n").unwrap();
        let kept_bytes = text.len();
        assert!(kept_bytes > 0 && kept_bytes < doc.content.len());
        let matched_boundary = ends
            .iter()
            .find(|b| b.end == kept_bytes)
            .expect("MCP batch feed cut must align exactly on a feed_ends boundary");
        assert_eq!(
            item["next_offset"].as_u64().map(|n| n as usize),
            matched_boundary.next_offset
        );
        assert_eq!(text, &doc.content[..kept_bytes]);
        assert!(!text.contains("[... truncated for batch wire limit]"));

        // Projected feed item suppresses next_offset even when aligned on feed_ends.
        let projected_out =
            format_mcp_batch_output(budget, vec![(make_item(true), None)], true).unwrap();
        let (metadata, blocks) = split_pages(&projected_out);
        assert!(metadata["items"][0].get("next_offset").is_none());
        let proj_kept = blocks[0].split_once("\n\n").unwrap().1.len();
        assert!(ends.iter().any(|b| b.end == proj_kept));
    }

    #[test]
    fn oversized_find_result_matches_trim_progressively_in_single_and_batch_mcp() {
        let big_heading = format!("Heading {}", "H".repeat(70_000));
        let digest = "c".repeat(64);
        let find_with_huge_section = FindResult {
            digest: Some(digest.clone()),
            checked_scope: "clean".into(),
            complete: true,
            certified_absent: false,
            total_matches: 1,
            expanded: true,
            matches: vec![FindMatch {
                section: Some(big_heading.clone()),
                snippet: "needle hit in huge section".into(),
            }],
            terms: Vec::new(),
        };

        // 1. Single-document metadata fitting drops optional matches[].section first and keeps snippet + mandatory provenance.
        let single_meta = json!({
            "url": "https://example.org/huge-heading",
            "final_url": "https://example.org/huge-heading",
            "status_code": 200,
            "content_type": "text/html; charset=utf-8",
            "title": "Huge Heading Page",
            "strategy": "network",
            "content_outcome": "complete",
            "acquired_sha256": digest,
            "cached": false,
            "escalated": false,
            "truncated": false,
            "timing_ms": 5,
            "content_bytes": 120,
            "resources": [],
            "ui_gates": [],
            "find_result": find_with_huge_section,
        });
        let bounded = bound_document_metadata(single_meta)
            .expect("70 KB find_result.matches[].section must trim cleanly instead of failing");
        let bounded_find = &bounded["find_result"];
        assert_eq!(bounded_find["digest"], digest);
        assert_eq!(bounded_find["checked_scope"], "clean");
        assert_eq!(bounded_find["complete"], true);
        assert_eq!(bounded_find["certified_absent"], false);
        assert_eq!(bounded_find["total_matches"], 1);
        assert_eq!(bounded_find["expanded"], true);
        assert!(bounded_find["matches"][0].get("section").is_none());
        assert_eq!(
            bounded_find["matches"][0]["snippet"],
            "needle hit in huge section"
        );

        // 2. When snippets themselves blow 64 KiB, optional `matches` is dropped while mandatory fields remain.
        let mut huge_snippets = Vec::new();
        for i in 0..400 {
            huge_snippets.push(FindMatch {
                section: None,
                snippet: format!("match-{i}: {}", "s".repeat(220)),
            });
        }
        let find_with_huge_matches = FindResult {
            digest: Some(digest.clone()),
            checked_scope: "clean".into(),
            complete: true,
            certified_absent: false,
            total_matches: 400,
            expanded: false,
            matches: huge_snippets,
            terms: Vec::new(),
        };
        let single_huge_matches = json!({
            "url": "https://example.org/many-matches",
            "final_url": "https://example.org/many-matches",
            "status_code": 200,
            "content_type": "text/html; charset=utf-8",
            "title": "Many Matches",
            "strategy": "network",
            "content_outcome": "complete",
            "acquired_sha256": digest,
            "cached": false,
            "escalated": false,
            "truncated": false,
            "timing_ms": 5,
            "content_bytes": 120,
            "resources": [],
            "ui_gates": [],
            "find_result": find_with_huge_matches,
        });
        let bounded_no_matches = bound_document_metadata(single_huge_matches).expect(
            "oversized find_result.matches must drop matches while keeping mandatory fields",
        );
        assert!(bounded_no_matches["find_result"].get("matches").is_none());
        assert_eq!(bounded_no_matches["find_result"]["digest"], digest);
        assert_eq!(bounded_no_matches["find_result"]["total_matches"], 400);

        // 3. Batch MCP fitting also trims optional matches[].section cleanly when exceeding the 256 KiB batch wire budget.
        let batch_items: Vec<_> = (0..4)
            .map(|_| {
                let BatchItemResult::Success(mut batch_item) =
                    sample_find_batch_item("needle hit in huge section".into(), true)
                else {
                    unreachable!()
                };
                batch_item.find_result = Some(FindResult {
                    digest: Some(digest.clone()),
                    checked_scope: "clean".into(),
                    complete: true,
                    certified_absent: false,
                    total_matches: 1,
                    expanded: true,
                    matches: vec![FindMatch {
                        section: Some(big_heading.clone()),
                        snippet: "needle hit in huge section".into(),
                    }],
                    terms: Vec::new(),
                });
                (BatchItemResult::Success(batch_item), None)
            })
            .collect();
        let req_id = json!(9);
        let budget = WireBudget {
            id: &req_id,
            structured: true,
        };
        let batch_out = format_mcp_batch_output(budget, batch_items, true)
            .expect("batch MCP with >256 KiB of find_result.matches[].section must trim cleanly");
        let (metadata, blocks) = split_pages(&batch_out);
        let batch_find = &metadata["items"][0]["find_result"];
        assert_eq!(batch_find["digest"], digest);
        assert_eq!(batch_find["total_matches"], 1);
        assert!(batch_find["matches"][0].get("section").is_none());
        assert_eq!(
            batch_find["matches"][0]["snippet"],
            "needle hit in huge section"
        );
        // After dropping oversized sections frees wire budget, batch body content is delivered.
        assert_eq!(blocks.len(), 4);
        assert!(blocks[0].ends_with("\n\nneedle hit in huge section"));
    }

    #[tokio::test]
    async fn inline_mcp_extract_does_not_double_decode_utf8_as_windows_1252() {
        use crate::arguments::ValidationContext;
        use crate::context::{ensure_private_dir, RuntimeConfig};
        use crate::mcp::plan::{plan_tool_call, ToolCall};
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SEQ: AtomicUsize = AtomicUsize::new(9200);
        std::env::set_var("PLEB_NO_HOME_CEF", "1");
        std::env::set_var("PLEB_NO_KEYCHAIN", "1");
        let state_dir = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_private_dir(&state_dir).unwrap();
        let ctx = Arc::new(
            RuntimeContext::new(RuntimeConfig {
                state_dir: state_dir.clone(),
                no_web_bot_auth: true,
                use_daemon: false,
                ..Default::default()
            })
            .unwrap(),
        );

        let args = json!({
            "content_type": "text/html",
            "content": "<html><head><meta charset=\"windows-1252\"></head><body><main><p>Café</p></main></body></html>",
            "find": "Café"
        })
        .as_object()
        .unwrap()
        .clone();
        let ToolCall::Extract { input, plan } =
            plan_tool_call("pleb_extract", &args, &ValidationContext::default()).unwrap()
        else {
            unreachable!()
        };
        let result = call_extract(
            &ctx,
            true,
            input,
            *plan,
            crate::mcp::CancelToken::new(),
            crate::mcp::SlotPermit::for_test().await,
        )
        .await
        .unwrap();
        let (metadata, blocks) = split_pages(&result);
        let text = blocks[0];
        assert!(
            text.contains("Café") && !text.contains("CafÃ©"),
            "inline UTF-8 MCP content must not be double-decoded: {text}"
        );
        let find = &metadata["find_result"];
        assert_eq!(find["total_matches"], 1);
        assert_eq!(find["certified_absent"], false);

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn large_discovery_arrays_fit_single_and_batch_metadata_without_repeated_cloning() {
        use crate::extract::{ResourceDescriptor, ResourceKind, ResourceSalience};

        let make_resources = |count: usize, prefix: &str| -> Vec<ResourceDescriptor> {
            (0..count)
                .map(|i| ResourceDescriptor {
                    identifier: format!("{prefix}{i}"),
                    kind: ResourceKind::Image,
                    url: format!("https://cdn.example.org/assets/{prefix}/diagram-{i:04}.png"),
                    salience: ResourceSalience::High,
                    mime_hint: Some("image/png".into()),
                    section_heading: Some(format!("Section {i}")),
                    label: Some(format!("Architecture diagram #{i}")),
                    dimensions: Some((1280, 720)),
                    staged_path: None,
                    byte_count: None,
                    content_type: None,
                    acquired_sha256: None,
                })
                .collect()
        };

        // 1. Single-document metadata fitting with 2,400 resource descriptors.
        let single_resources = make_resources(2_400, "r");
        let digest = "a".repeat(64);
        let single_meta = json!({
            "url": "https://example.org/gallery",
            "final_url": "https://example.org/gallery",
            "status_code": 200,
            "content_type": "text/html; charset=utf-8",
            "title": "Large Resource Gallery",
            "strategy": "network",
            "content_outcome": "complete",
            "acquired_sha256": digest,
            "cached": false,
            "escalated": false,
            "truncated": false,
            "timing_ms": 12,
            "content_bytes": 512,
            "resources": single_resources,
            "ui_gates": [],
        });
        let single_bounded = bound_document_metadata(single_meta)
            .expect("single metadata with 2,400 resources must fit cleanly");
        let single_wire = json_line_len(&single_bounded) - 1;
        assert!(single_wire <= MAX_MCP_SINGLE_STRUCTURED_BYTES);
        let retained_single = single_bounded["resources"].as_array().unwrap().len();
        let omitted_single = single_bounded["omitted_resources"].as_u64().unwrap() as usize;
        assert!(retained_single > 0 && retained_single < 2_400);
        assert_eq!(retained_single + omitted_single, 2_400);
        assert!(single_bounded.get("omitted_ui_gates").is_none());
        // Verify optimality: adding one more resource would exceed 64 KiB.
        let mut plus_one = single_bounded.clone();
        plus_one["resources"]
            .as_array_mut()
            .unwrap()
            .push(json!(&single_resources[retained_single]));
        set_omission(&mut plus_one, "omitted_resources", omitted_single - 1);
        assert!(json_line_len(&plus_one) - 1 > MAX_MCP_SINGLE_STRUCTURED_BYTES);

        // 2. Batch metadata fitting with 2,400 total resource descriptors across 2 items.
        let batch_items: Vec<_> = (0..2)
            .map(|idx| {
                let BatchItemResult::Success(mut item) =
                    sample_find_batch_item("Short body".into(), false)
                else {
                    unreachable!()
                };
                item.find_result = None;
                item.url = format!("https://example.org/gallery-{idx}");
                item.final_url = item.url.clone();
                item.resources = make_resources(1_200, if idx == 0 { "a" } else { "b" });
                (BatchItemResult::Success(item), None)
            })
            .collect();
        let req_id = json!(42);
        let budget = WireBudget {
            id: &req_id,
            structured: true,
        };
        let batch_out = format_mcp_batch_output(budget, batch_items, true)
            .expect("batch with 2,400 resources must fit cleanly");
        assert!(budget.fits(&batch_out));
        let (metadata, _) = split_pages(&batch_out);
        assert_eq!(metadata["truncated"], true);
        let items_arr = metadata["items"].as_array().unwrap();
        let mut total_retained = 0usize;
        let mut total_omitted = 0usize;
        for entry in items_arr {
            let kept = entry
                .get("resources")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if kept == 0 {
                assert!(entry.get("resources").is_none());
            }
            let dropped = entry
                .get("omitted_resources")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            assert_eq!(kept + dropped, 1_200);
            total_retained += kept;
            total_omitted += dropped;
        }
        assert!(total_retained > 0 && total_retained < 2_400);
        assert_eq!(total_retained + total_omitted, 2_400);
        // The fit counts metadata as escaped text, so it fills the wire budget to within one
        // descriptor instead of overshooting it or stopping early.
        let slack = super::super::MAX_MCP_BATCH_RESPONSE_BYTES - budget.response_len(&batch_out);
        assert!(slack < 400, "{slack} bytes unused");
    }

    #[test]
    fn document_max_bytes_guards_unprojected_reads_while_preserving_explicit_ceilings() {
        assert_eq!(
            document_max_bytes(None, false, false),
            Some(DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES)
        );
        assert_eq!(document_max_bytes(None, true, false), None);
        assert_eq!(
            document_max_bytes(None, false, true),
            Some(MAX_MCP_DOCUMENT_OUTPUT_BYTES)
        );
        assert_eq!(document_max_bytes(Some(60_000), false, false), Some(60_000));
        assert_eq!(
            document_max_bytes(Some(10_000_000), false, false),
            Some(MAX_MCP_DOCUMENT_OUTPUT_BYTES)
        );
    }

    #[test]
    fn cut_body_preserves_continuation_across_rewritten_closing_fences() {
        use crate::extract::apply_projection_or_slice;

        for (source, offset, expected_tail) in [
            (
                "> ~~~\n> line1\n> line2\n> ~~~\n0123456789ABCDEF\n",
                6,
                "\n0123456789ABCDEF\n",
            ),
            (
                "> ~~~\n> line1\n> line2\n\n0123456789ABCDEF\n",
                6,
                "\n0123456789ABCDEF\n",
            ),
        ] {
            let first = apply_projection_or_slice(
                source,
                &ExtractOptions {
                    offset,
                    ..Default::default()
                },
            );
            let rw = first
                .slice_origin
                .interior_rewrite
                .expect("expected interior closing-fence rewrite");
            let p = first.slice_origin.prefix_bytes;

            // Before closer.
            let before = cut_body(
                &first.content,
                p + 4,
                None,
                first.slice_origin,
                first.next_offset,
                true,
                "",
            );
            assert!(before.shortened);
            assert_eq!(before.next_offset, Some(offset + 4));

            // Within rewritten closer: resumes at closing fence line without duplicating body.
            let within = cut_body(
                &first.content,
                p + rw.orig_body_len + 2,
                None,
                first.slice_origin,
                first.next_offset,
                true,
                "",
            );
            assert!(within.shortened);
            assert_eq!(within.next_offset, Some(offset + rw.orig_body_len));

            // After rewritten closer (5 bytes into tail): resumed bytes match exact remaining tail.
            let after = cut_body(
                &first.content,
                p + rw.rw_tail_rel + 5,
                None,
                first.slice_origin,
                first.next_offset,
                true,
                "",
            );
            assert!(after.shortened);
            let next = after.next_offset.expect("next_offset after closer");
            let resumed = apply_projection_or_slice(
                source,
                &ExtractOptions {
                    offset: next,
                    ..Default::default()
                },
            );
            assert_eq!(resumed.content, &expected_tail[5..]);
        }
    }

    #[test]
    fn mcp_batch_unstructured_surfaces_canonical_and_representation_url() {
        let req_id = json!(7);
        let budget = WireBudget {
            id: &req_id,
            structured: false,
        };
        let make_item = |rep: Option<&str>| {
            BatchItemResult::Success(Box::new(BatchItemSuccess {
                url: "https://example.org/old-guide".into(),
                ok: true,
                final_url: "https://example.org/guide".into(),
                representation_url: rep.map(str::to_string),
                status_code: 200,
                content_type: Some("text/markdown; charset=utf-8".into()),
                title: Some("Guide".into()),
                author: None,
                published_date: None,
                strategy: "markdown_mirror".into(),
                content_outcome: ContentOutcome::Complete,
                acquired_sha256: "b".repeat(64),
                escalated: false,
                cached: false,
                truncated: false,
                next_offset: None,
                feed_ends: None,
                slice_origin: Default::default(),
                timing_ms: 4,
                content_bytes: 12,
                warning: None,
                omitted_fields: Vec::new(),
                fragment_matched: None,
                focus_outcome: None,
                focus_section: None,
                find_result: None,
                content: Some("Mirror body.".into()),
                resources: Vec::new(),
                sections: Vec::new(),
                ui_gates: Vec::new(),
            }))
        };
        let mirrored = format_mcp_batch_output(
            budget,
            vec![(make_item(Some("https://example.org/guide.md")), None)],
            true,
        )
        .unwrap();
        let text = mirrored["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Final-URL: https://example.org/guide\nRepresentation: https://example.org/guide.md (cite canonical URL)"),
            "{text}"
        );

        let same = format_mcp_batch_output(
            budget,
            vec![(make_item(Some("https://example.org/guide")), None)],
            true,
        )
        .unwrap();
        let same_text = same["content"][0]["text"].as_str().unwrap();
        assert!(!same_text.contains("Representation:"), "{same_text}");

        // Structured batch output (used by both pleb_fetch requests[] and pleb_search read_bytes)
        // emits representation_note only when representation_url differs from final_url.
        let sbudget = WireBudget {
            id: &req_id,
            structured: true,
        };
        let smirrored = format_mcp_batch_output(
            sbudget,
            vec![
                (make_item(Some("https://example.org/guide.md")), None),
                (make_item(Some("https://example.org/guide")), None),
            ],
            true,
        )
        .unwrap();
        let meta: Value =
            serde_json::from_str(smirrored["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            meta["items"][0]["representation_note"],
            "Mirror of https://example.org/guide; fetch and cite canonical URL, not representation_url."
        );
        assert!(meta["items"][1].get("representation_note").is_none());
    }
}
