use serde_json::{json, Value};
use std::io::Read;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

use super::explore::fitting_item_count;
use super::plan::{ExtractInputArguments, FetchToolPlan};
use super::{
    clamp_meta_field, counted_json_len, json_line_len, labeled_page, lean_document_metadata,
    serialized_envelope_len_ref, tool_error, tool_error_from_fetch, tool_pages, tool_success,
    wire_url, RpcError, WireBudget, DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES,
    MAX_MCP_BATCH_RESPONSE_BYTES, MAX_MCP_DOCUMENT_OUTPUT_BYTES, MAX_MCP_INLINE_EXTRACT_BYTES,
    MAX_MCP_SINGLE_STRUCTURED_BYTES,
};
use crate::arguments::extract::ExtractPlan;
use crate::arguments::fetch::FetchPlan;
use crate::arguments::Surface;
use crate::context::RuntimeContext;
use crate::extract::OutputFormat;
use crate::fetch::{
    self, BatchItemFailure, BatchItemResult, BatchItemSuccess, ContentOutcome, PublicFetchRequest,
};
use crate::policy::ResourcePolicy;

pub(super) async fn call_fetch(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    plan: FetchToolPlan,
) -> std::result::Result<Value, RpcError> {
    let (url, plan) = match plan {
        FetchToolPlan::Document { url, plan } => (url, *plan),
        FetchToolPlan::Batch { items, format } => {
            let requests = items
                .into_iter()
                .map(|item| {
                    PublicFetchRequest::with_url_parameter(
                        ctx,
                        item.url.as_str(),
                        &item.parameter,
                        item.plan.options,
                        item.plan.metadata_only,
                    )
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            preflight_mcp_batch(budget, requests.iter().map(PublicFetchRequest::url))?;

            let ceilings: Vec<_> = requests
                .iter()
                .map(|request| {
                    let extract = &request.options().extract;
                    (
                        request.max_bytes(),
                        extract.focus.is_some()
                            || extract.find.is_some()
                            || extract.outline
                            || !extract.sections.is_empty(),
                    )
                })
                .collect();
            let mut results =
                fetch::fetch_public_batch(Arc::clone(ctx), requests, 4, |_, _| {}).await;
            results.sort_by_key(|(idx, _)| *idx);
            let ordered = results
                .into_iter()
                .map(|(index, mut item)| {
                    let (ceiling, projected) = ceilings[index];
                    if projected {
                        if let BatchItemResult::Success(success) = &mut item {
                            success.next_offset = None;
                            success.slice_origin = Default::default();
                        }
                    }
                    (item, ceiling)
                })
                .collect();
            return format_mcp_batch_output(budget, ordered, format == OutputFormat::Markdown);
        }
    };
    let FetchPlan {
        options: mut opts,
        metadata_only,
        passive_attach,
    } = plan;
    let resources = opts.resources;
    let has_stage_request = !opts.stage_resources.is_empty();
    let url = url.map(|url| url.to_string());

    opts.extract.max_bytes = document_max_bytes(
        opts.extract.max_bytes,
        opts.extract.focus.is_some() || opts.extract.find.is_some(),
        opts.extract.outline || !opts.extract.sections.is_empty(),
    );

    let (target, opts) = if ctx.config.mcp_public_only {
        if passive_attach {
            return Err(RpcError::invalid_params(
                "no_navigate passive CDP attach is disallowed under pleb mcp --public-only",
            ));
        }
        let public = PublicFetchRequest::new(
            ctx,
            url.as_deref().expect("validated above"),
            opts,
            metadata_only,
        )?;
        let target_url = public.url().to_string();
        let public_opts = public.options().clone();
        (fetch::FetchTarget::Navigate(target_url), public_opts)
    } else if passive_attach {
        (
            fetch::FetchTarget::AttachCdp {
                expected_origin: url,
            },
            opts,
        )
    } else {
        (
            fetch::FetchTarget::Navigate(url.expect("validated above")),
            opts,
        )
    };

    match fetch::fetch_target(ctx, target, &opts).await {
        Ok(mut res) => {
            if ctx.config.mcp_profile == crate::context::McpProfile::Core {
                if let Some(ref find) = res.find_result {
                    if let (Some(before), Some(after)) = (
                        find.absence_message_with_raw_hint(true),
                        find.absence_message_with_raw_hint(false),
                    ) {
                        if before != after {
                            if let Some(rest) = res.content.strip_prefix(before.as_str()) {
                                res.content = format!("{after}{rest}");
                                res.content_bytes = res.content.len();
                            } else if before.starts_with(res.content.as_str()) {
                                let cut =
                                    after.floor_char_boundary(res.content.len().min(after.len()));
                                res.content = after[..cut].to_string();
                                res.content_bytes = res.content.len();
                            }
                        }
                    }
                }
            }
            let next_offset = visible_offset(res.next_offset, res.slice_origin, metadata_only);
            let sections_cue = opts.extract.sections_cue(
                res.pre_slice_sections.as_ref(),
                &res.content,
                Surface::McpFetch,
            );
            if budget.structured {
                let mut metadata = serde_json::to_value(fetch::FetchMetadataOutput::from(&res))
                    .expect("fetch metadata is serializable");
                metadata["cached"] = json!(res.cached);
                set_optional(&mut metadata, "next_offset", next_offset);
                if let Some(cue) = sections_cue {
                    metadata["sections_cue"] = json!(cue);
                }
                let bounded = bound_document_metadata(lean_document_metadata(metadata))?;
                let body = if metadata_only {
                    String::new()
                } else {
                    res.content
                };
                return Ok(tool_pages(&bounded, vec![body]));
            }
            let mut lines = Vec::new();
            if let Some(title) = res.title.as_deref() {
                lines.push(format!("Title: {title}"));
            }
            if let Some(provenance) = crate::extract::format_provenance_line(
                res.published_date.as_deref(),
                res.author.as_deref(),
            ) {
                lines.push(provenance);
            }
            lines.push(format!("URL: {}", res.final_url));
            let cached_part = if res.cached { " | Cached: true" } else { "" };
            lines.push(format!(
                "Status: {} | Strategy: {}{} | Bytes: {} | Time: {}ms",
                res.status_code, res.strategy, cached_part, res.content_bytes, res.timing_ms
            ));
            if res.content_outcome != ContentOutcome::Complete {
                lines.push(format!("Content-Outcome: {}", res.content_outcome.as_str()));
            }
            if let Some(cue) = sections_cue {
                lines.push(cue);
            }
            append_discovery_cues(
                &mut lines,
                crate::extract::InDomRescue::for_document(
                    opts.extract.format,
                    opts.extract.scope,
                    !res.is_browser_rendered(),
                ),
                if resources == ResourcePolicy::None && !has_stage_request {
                    &res.resources
                } else {
                    &[]
                },
                &res.ui_gates,
                Surface::McpFetch,
            );
            if let Some(staged) = fetch::format_staged_resources_line(&res.resources) {
                lines.push(staged);
            }
            if let Some(ref find) = res.find_result {
                lines.push(crate::extract::format_find_cue(find));
            }
            if let Some(warning) = res.warning.as_deref() {
                lines.push(format!("Warning: {warning}"));
            }
            if let Some(next_offset) = next_offset {
                lines.push(format!(
                    "Next-Offset: {next_offset} (pass offset={next_offset} to pleb_fetch for continuation)"
                ));
            }
            let text = if metadata_only {
                lines.join("\n")
            } else {
                format!("{}\n\n{}", lines.join("\n"), res.content)
            };
            Ok(tool_success(text, None))
        }
        Err(err) => Ok(tool_error_from_fetch(budget.structured, &err)),
    }
}

fn append_discovery_cues(
    lines: &mut Vec<String>,
    in_dom_rescue: crate::extract::InDomRescue,
    resources: &[crate::extract::ResourceDescriptor],
    ui_gates: &[crate::extract::UiGateDescriptor],
    surface: Surface,
) {
    lines.extend(
        [
            fetch::format_resource_cue(resources, surface),
            crate::extract::format_ui_gates_cue(ui_gates, in_dom_rescue, surface),
        ]
        .into_iter()
        .flatten(),
    );
}

const DISCOVERY_FIELDS: [(&str, &str); 2] = [
    ("resources", "omitted_resources"),
    ("ui_gates", "omitted_ui_gates"),
];

pub(super) fn set_optional(object: &mut Value, key: &str, value: Option<impl serde::Serialize>) {
    if let Some(value) = value {
        object[key] = json!(value);
    } else {
        object.as_object_mut().expect("JSON object").remove(key);
    }
}

pub(super) fn set_omission(object: &mut Value, key: &str, count: usize) {
    set_optional(object, key, (count > 0).then_some(count));
}

fn serialized_json_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    counted_json_len(value, false)
}

fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// Discovery arrays (`resources`, `ui_gates`) separated from fixed metadata
/// fields along with precomputed compact-JSON byte prefix lengths so binary-search
/// fitting never clones multi-thousand-entry arrays on probe iterations.
/// `embedded` measures them inside the metadata text block of a page result.
struct ItemDiscoveries {
    embedded: bool,
    entries: [Vec<Value>; DISCOVERY_FIELDS.len()],
    prefix_bytes: [Vec<usize>; DISCOVERY_FIELDS.len()],
    total: usize,
}

impl ItemDiscoveries {
    fn from_arrays(entries: [Vec<Value>; DISCOVERY_FIELDS.len()], embedded: bool) -> Self {
        let total = entries.iter().map(Vec::len).sum();
        let prefix_bytes = std::array::from_fn(|idx| {
            let mut prefix = Vec::with_capacity(entries[idx].len() + 1);
            prefix.push(0);
            let mut running = 0usize;
            for (i, entry) in entries[idx].iter().enumerate() {
                let len = counted_json_len(entry, embedded);
                running = running
                    .saturating_add(len)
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
        let mut delta = 0usize;
        let mut any_omitted = false;
        let key_escapes = if self.embedded { 2 } else { 0 };
        for (idx, &(field, omission)) in DISCOVERY_FIELDS.iter().enumerate() {
            let len = self.entries[idx].len();
            let retained = len.min(*remaining);
            let omitted = len - retained;
            *remaining -= retained;
            if retained > 0 {
                // Compact JSON key-value added to a non-empty object: `,"<field>":[<items>]`
                delta = delta.saturating_add(
                    6 + key_escapes + field.len() + self.prefix_bytes[idx][retained],
                );
            }
            if omitted > 0 {
                any_omitted = true;
                // Compact JSON key-value added to a non-empty object: `,"<omission>":<digits>`
                delta = delta
                    .saturating_add(4 + key_escapes + omission.len() + decimal_digits(omitted));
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
    let mut total_delta = 0usize;
    let mut any_omitted = false;
    for entry in discoveries.iter().flatten() {
        let (delta, omitted) = entry.delta_bytes(&mut remaining);
        total_delta = total_delta.saturating_add(delta);
        any_omitted |= omitted;
    }
    (total_delta, any_omitted)
}

fn value_array(value: Value) -> Vec<Value> {
    match value {
        Value::Array(arr) => arr,
        _ => Vec::new(),
    }
}

fn trim_document_headers(metadata: &mut Value) {
    let mut omitted = 0;
    let map = metadata.as_object_mut().expect("JSON object");
    for field in [
        "representation_url",
        "author",
        "published_date",
        "warning",
        "sections",
        "sections_cue",
        "title",
        "content_type",
    ] {
        omitted += usize::from(map.remove(field).is_some());
    }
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
        FindTrim::DropMatchSections => {
            let mut changed = false;
            if let Some(matches) = find.get_mut("matches").and_then(Value::as_array_mut) {
                for entry in matches {
                    if let Some(obj) = entry.as_object_mut() {
                        changed |= obj.remove("section").is_some();
                    }
                }
            }
            changed
        }
        FindTrim::DropMatches => find.remove("matches").is_some(),
    }
}

pub(super) fn bound_document_metadata(mut metadata: Value) -> Result<Value, RpcError> {
    let discoveries = ItemDiscoveries::extract(&mut metadata);
    let base_len = serialized_json_len(&metadata);
    let fits = |object: &Value| json_line_len(object) - 1 <= MAX_MCP_SINGLE_STRUCTURED_BYTES;

    let (full_delta, _) = discoveries.delta_bytes(&mut { usize::MAX });
    if base_len.saturating_add(full_delta) <= MAX_MCP_SINGLE_STRUCTURED_BYTES {
        let mut remaining = usize::MAX;
        discoveries.apply_owned(&mut metadata, &mut remaining);
        debug_assert_eq!(json_line_len(&metadata) - 1, base_len + full_delta);
        if fits(&metadata) {
            return Ok(metadata);
        }
        return Err(RpcError::invalid_params(
            "mandatory document metadata exceeds the 64 KiB MCP limit",
        ));
    }

    let (zero_delta, _) = discoveries.delta_bytes(&mut { 0 });
    if base_len.saturating_add(zero_delta) <= MAX_MCP_SINGLE_STRUCTURED_BYTES {
        let best = fitting_item_count(discoveries.total, |mut count| {
            let (delta, _) = discoveries.delta_bytes(&mut count);
            base_len.saturating_add(delta) <= MAX_MCP_SINGLE_STRUCTURED_BYTES
        });
        let (expected_delta, _) = discoveries.delta_bytes(&mut { best });
        let mut remaining = best;
        discoveries.apply_owned(&mut metadata, &mut remaining);
        debug_assert_eq!(json_line_len(&metadata) - 1, base_len + expected_delta);
        if fits(&metadata) {
            return Ok(metadata);
        }
        return Err(RpcError::invalid_params(
            "mandatory document metadata exceeds the 64 KiB MCP limit",
        ));
    }

    let mut remaining = 0;
    discoveries.apply_owned(&mut metadata, &mut remaining);
    trim_document_headers(&mut metadata);
    if !fits(&metadata) {
        trim_find_result_value(&mut metadata, FindTrim::DropMatchSections);
    }
    if !fits(&metadata) {
        trim_find_result_value(&mut metadata, FindTrim::DropMatches);
    }
    if fits(&metadata) {
        Ok(metadata)
    } else {
        Err(RpcError::invalid_params(
            "mandatory document metadata exceeds the 64 KiB MCP limit",
        ))
    }
}

fn visible_offset(
    next_offset: Option<usize>,
    origin: crate::extract::SliceOrigin,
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
    origin: crate::extract::SliceOrigin,
    next_offset: Option<usize>,
    markdown: bool,
    notice: &str,
) -> BodyCut {
    let ceiling = item_max_bytes.unwrap_or(usize::MAX);
    let byte_cap = byte_cap.min(ceiling);
    let source_limit = origin.prefix_bytes.saturating_add(origin.source_bytes);
    let end = if byte_cap < raw.len() && origin.source_bytes > 0 {
        byte_cap.min(source_limit)
    } else {
        byte_cap.min(raw.len())
    };
    let mut source_end = crate::extract::floor_char_boundary(raw, end);
    let closure = loop {
        let closure = if markdown {
            crate::extract::markdown::fence_closure(&raw[..source_end])
        } else {
            String::new()
        };
        if closure.len() <= ceiling - source_end {
            break closure;
        }
        // Reserve the closure before retrying, since cutting the prefix can change the fence.
        let end = ceiling.saturating_sub(closure.len());
        let end = if origin.source_bytes > 0 {
            end.min(source_limit)
        } else {
            end
        };
        source_end = crate::extract::floor_char_boundary(raw, end);
    };
    let shortened = source_end < raw.len();
    let progress = source_end
        .saturating_sub(origin.prefix_bytes)
        .min(origin.source_bytes);
    let next_offset = if shortened {
        (progress > 0).then(|| origin.start_offset.saturating_add(progress))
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

fn cut_feed_body(
    raw: &str,
    ends: &[crate::extract::FeedBoundary],
    byte_cap: usize,
    item_max_bytes: Option<usize>,
    origin: crate::extract::SliceOrigin,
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
    // Serialize the same mandatory fields as a bodyless response. A success carries
    // the identity in the text header, requested URL, and final URL.
    let items: Vec<_> = urls
        .map(|url| {
            (
                BatchItemResult::Success(Box::new(BatchItemSuccess {
                    url: url.into(),
                    ok: true,
                    final_url: url.into(),
                    representation_url: None,
                    status_code: 200,
                    content_type: None,
                    title: None,
                    author: None,
                    published_date: None,
                    strategy: "network".into(),
                    content_outcome: ContentOutcome::Complete,
                    acquired_sha256: "0".repeat(64),
                    escalated: false,
                    cached: false,
                    truncated: true,
                    next_offset: None,
                    feed_ends: None,
                    slice_origin: Default::default(),
                    timing_ms: 0,
                    content_bytes: 0,
                    warning: None,
                    focus_outcome: None,
                    focus_section: None,
                    find_result: None,
                    content: None,
                    resources: Vec::new(),
                    sections: Vec::new(),
                    ui_gates: Vec::new(),
                })),
                None,
            )
        })
        .collect();
    fit_mcp_batch_output(budget, &items, false, true, None).map(|_| ())
}

/// Batch reply before serialization, so fitting can still add discovery arrays to the metadata.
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
            Self::Pages(metadata, pages) => {
                struct PagesContentRef<'a> {
                    metadata: String,
                    pages: &'a [String],
                }
                impl serde::Serialize for PagesContentRef<'_> {
                    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                        use serde::ser::SerializeSeq;
                        #[derive(serde::Serialize)]
                        struct Block<'a> {
                            #[serde(rename = "type")]
                            kind: &'static str,
                            text: &'a str,
                        }
                        let mut seq = s.serialize_seq(None)?;
                        seq.serialize_element(&Block {
                            kind: "text",
                            text: &self.metadata,
                        })?;
                        for page in self.pages.iter().filter(|p| !p.is_empty()) {
                            seq.serialize_element(&Block {
                                kind: "text",
                                text: page,
                            })?;
                        }
                        seq.end()
                    }
                }
                #[derive(serde::Serialize)]
                struct PagesResultRef<'a> {
                    content: PagesContentRef<'a>,
                    #[serde(rename = "isError")]
                    is_error: bool,
                }
                serialized_envelope_len_ref(
                    budget.id,
                    &PagesResultRef {
                        content: PagesContentRef {
                            metadata: metadata.to_string(),
                            pages,
                        },
                        is_error: false,
                    },
                )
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
        let redirect = items
            .iter_mut()
            .filter_map(|(item, _)| match item {
                BatchItemResult::Success(success)
                    if success.final_url.len() > success.url.len() =>
                {
                    Some((success.final_url.len() - success.url.len(), item))
                }
                _ => None,
            })
            .max_by_key(|(growth, _)| *growth);
        let Some((_, item)) = redirect else {
            return result;
        };
        let BatchItemResult::Success(success) = item else {
            unreachable!()
        };
        *item = BatchItemResult::Failure(BatchItemFailure {
            url: fetch::failure_url(&success.url),
            ok: false,
            kind: crate::surface::CliRuntimeErrorKind::WireLimit
                .as_str()
                .into(),
            exit_code: 1,
            error: "final redirect URL exceeded MCP wire envelope budget".into(),
            block_reason: None,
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
        .map(|(item, _)| match item {
            BatchItemResult::Success(item) => item.content.as_deref(),
            BatchItemResult::Failure(_) => None,
        })
        .collect();
    let (metadata, item_discoveries): (Vec<_>, Vec<_>) = if budget.structured {
        items
            .iter()
            .map(|(item, _)| match item {
                BatchItemResult::Success(item) => {
                    let mut metadata = json!({
                        "url": item.url, "ok": true,
                        "status_code": item.status_code, "strategy": item.strategy,
                        "content_outcome": item.content_outcome, "acquired_sha256": item.acquired_sha256,
                    });
                    if item.final_url != item.url {
                        metadata["final_url"] = json!(item.final_url);
                    }
                    set_optional(&mut metadata, "content_type", item.content_type.as_ref());
                    set_optional(&mut metadata, "title", item.title.as_ref());
                    if item.cached {
                        metadata["cached"] = json!(true);
                    }
                    if item.escalated {
                        metadata["escalated"] = json!(true);
                    }
                    set_optional(
                        &mut metadata,
                        "representation_url",
                        item.representation_url.as_ref(),
                    );
                    set_optional(&mut metadata, "author", item.author.as_ref());
                    set_optional(
                        &mut metadata,
                        "published_date",
                        item.published_date.as_ref(),
                    );
                    set_optional(&mut metadata, "warning", item.warning.as_ref());
                    set_optional(&mut metadata, "focus_outcome", item.focus_outcome);
                    set_optional(&mut metadata, "focus_section", item.focus_section.as_ref());
                    set_optional(&mut metadata, "find_result", item.find_result.as_ref());
                    let discoveries = ItemDiscoveries::from_arrays(
                        [
                            value_array(json!(item.resources)),
                            value_array(json!(item.ui_gates)),
                        ],
                        true,
                    );
                    (metadata, Some(discoveries))
                }
                BatchItemResult::Failure(item) => (json!(item), None),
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
                BatchItemResult::Success(item) => item.find_result.as_ref().map(|find| {
                    let uncut = crate::extract::format_find_cue(find);
                    let cut = if find.expanded {
                        crate::extract::format_find_cue(&crate::extract::FindResult {
                            digest: None,
                            checked_scope: find.checked_scope.clone(),
                            complete: find.complete,
                            certified_absent: find.certified_absent,
                            total_matches: find.total_matches,
                            expanded: false,
                            matches: Vec::new(),
                            terms: find.terms.clone(),
                        })
                    } else {
                        uncut.clone()
                    };
                    (uncut, cut)
                }),
                BatchItemResult::Failure(_) => None,
            })
            .collect()
    };
    let discoveries = item_discoveries
        .iter()
        .flatten()
        .map(|entry| entry.total)
        .sum::<usize>();
    let assemble_base = |cap: usize, force_truncated: bool, headers: bool, find_trim: FindTrim| {
        use std::fmt::Write as _;
        let mut text = if budget.structured {
            String::new()
        } else {
            format!("Batch Results: {total} URL(s)")
        };
        let mut pages = Vec::new();
        let mut retained = Vec::with_capacity(metadata.len());
        let mut truncated = force_truncated;
        for (index, ((item, item_max_bytes), body)) in items.iter().zip(&bodies).enumerate() {
            let ordinal = index + 1;
            let mut machine = metadata.get(index).cloned();
            match item {
                BatchItemResult::Success(item) => {
                    let cut = body.map(|raw| {
                        if let Some(ends) = item.feed_ends.as_deref() {
                            cut_feed_body(
                                raw,
                                ends,
                                cap,
                                *item_max_bytes,
                                item.slice_origin,
                                item.next_offset,
                            )
                        } else {
                            cut_body(
                                raw,
                                cap,
                                *item_max_bytes,
                                item.slice_origin,
                                item.next_offset,
                                markdown,
                                "\n\n[... truncated for batch wire limit]",
                            )
                        }
                    });
                    let bytes = cut
                        .as_ref()
                        .map_or(item.content_bytes, |cut| cut.text.len());
                    let next_offset = cut.as_ref().and_then(|cut| cut.next_offset);
                    let shortened = cut.as_ref().is_some_and(|cut| cut.shortened);
                    let item_truncated = item.truncated || shortened;
                    truncated |= item_truncated;
                    if budget.structured {
                        if let Some(machine) = &mut machine {
                            machine["truncated"] = json!(item_truncated);
                            set_optional(machine, "next_offset", next_offset);
                            if shortened {
                                if let Some(find) = machine
                                    .get_mut("find_result")
                                    .and_then(Value::as_object_mut)
                                {
                                    find.insert("expanded".into(), json!(false));
                                }
                            }
                            if !item.sections.is_empty() {
                                let mut sections = item.sections.clone();
                                if let Some(cut) = cut.as_ref().filter(|cut| cut.shortened) {
                                    for section in &mut sections {
                                        section.retain_prefix(cut.source_end);
                                    }
                                }
                                machine["sections"] = json!(sections);
                            }
                            if !headers {
                                trim_document_headers(machine);
                            }
                            let trimmed_find = trim_find_result_value(machine, find_trim);
                            truncated |= machine.get("omitted_headers").is_some() || trimmed_find;
                        }
                        if let Some(cut) = cut {
                            pages.push(labeled_page(ordinal, total, &item.url, &cut.text));
                        }
                    } else {
                        let _ = write!(
                            text,
                            "\n\n---\n## [{ordinal}/{total}] {}",
                            wire_url(&item.url)
                        );
                        if headers {
                            if let Some(title) = &item.title {
                                let _ = write!(text, "\nTitle: {}", clamp_meta_field(title, 200));
                            }
                            if let Some(provenance) = crate::extract::format_provenance_line(
                                item.published_date.as_deref(),
                                item.author.as_deref(),
                            ) {
                                let _ = write!(text, "\n{}", clamp_meta_field(&provenance, 200));
                            }
                            if item.final_url != item.url {
                                let _ = write!(text, "\nFinal-URL: {}", wire_url(&item.final_url));
                            }
                            if let Some((uncut, cut)) = &find_cues[index] {
                                let cue = if shortened { cut } else { uncut };
                                let _ = write!(text, "\n{cue}");
                            }
                            if let Some(warning) = &item.warning {
                                let _ =
                                    write!(text, "\nWarning: {}", clamp_meta_field(warning, 240));
                            }
                        }
                        let cached = if item.cached { " | Cached: true" } else { "" };
                        let _ = write!(text, "\nStatus: {} | Strategy: {}{cached} | Bytes: {bytes} | Time: {}ms | Truncated: {item_truncated}", item.status_code, item.strategy, item.timing_ms);
                        if let Some(next_offset) = next_offset {
                            let _ = write!(text, "\nNext-Offset: {next_offset}");
                        }
                        if let Some(cut) = cut.filter(|cut| !cut.text.is_empty()) {
                            let _ = write!(text, "\n\n{}", cut.text);
                        }
                    }
                }
                BatchItemResult::Failure(item) => {
                    let error = clamp_meta_field(&item.error, if headers { 1024 } else { 240 });
                    if budget.structured {
                        if !headers {
                            if let Some(machine) = &mut machine {
                                truncated |= error != item.error;
                                machine["error"] = json!(error);
                                if machine
                                    .as_object_mut()
                                    .is_some_and(|map| map.remove("search_snippet").is_some())
                                {
                                    truncated = true;
                                }
                            }
                        }
                    } else {
                        let _ = write!(
                            text,
                            "\n\n---\n## [{ordinal}/{total}] {}\nError: {} (kind={}, exit_code={})",
                            wire_url(&item.url),
                            error,
                            item.kind,
                            item.exit_code
                        );
                        if headers {
                            if let Some(snippet) = &item.search_snippet {
                                let _ = write!(
                                    text,
                                    "\nSearch-Title: {}\nSearch-Snippet: {}",
                                    clamp_meta_field(&snippet.title, 200),
                                    clamp_meta_field(&snippet.snippet, 400)
                                );
                            }
                        }
                    }
                }
            }
            if let Some(machine) = machine {
                retained.push(machine);
            }
        }
        if budget.structured {
            let mut envelope = json!({
                "truncated": truncated,
                "items": retained,
            });
            if let Some(extra) = extra_envelope {
                let map = envelope.as_object_mut().expect("JSON object");
                for (k, v) in extra {
                    map.insert(k.clone(), v.clone());
                }
            }
            BatchReply::Pages(envelope, pages)
        } else {
            BatchReply::Text(text)
        }
    };
    let apply_discoveries = |mut reply: BatchReply,
                             mut remaining: usize,
                             item_discoveries: Vec<Option<ItemDiscoveries>>|
     -> Value {
        if let BatchReply::Pages(envelope, _) = &mut reply {
            let mut any_omitted = false;
            if let Some(items_arr) = envelope["items"].as_array_mut() {
                for (machine, disc) in items_arr.iter_mut().zip(item_discoveries) {
                    if let Some(disc) = disc {
                        any_omitted |= disc.apply_owned(machine, &mut remaining);
                    }
                }
            }
            if any_omitted {
                envelope["truncated"] = json!(true);
            }
        }
        reply.into_result()
    };
    let finalize = |base: BatchReply,
                    expected_base_len: Option<usize>,
                    disc_count: usize,
                    item_discoveries: Vec<Option<ItemDiscoveries>>| {
        let (expected_delta, _) = batch_discovery_delta(&item_discoveries, disc_count);
        let result = apply_discoveries(base, disc_count, item_discoveries);
        if let Some(base_len) = expected_base_len {
            debug_assert_eq!(
                budget.response_len(&result),
                base_len.saturating_add(expected_delta)
            );
        }
        budget.require_fit(result)
    };
    if minimum_only {
        let (_, zero_omitted) = batch_discovery_delta(&item_discoveries, 0);
        let base = assemble_base(0, zero_omitted, false, FindTrim::DropMatches);
        return finalize(base, None, 0, item_discoveries);
    }
    let maximum = bodies
        .iter()
        .flatten()
        .map(|raw| raw.len())
        .max()
        .unwrap_or(0);
    let (full_disc_delta, _) = batch_discovery_delta(&item_discoveries, discoveries);
    let full_base = assemble_base(maximum, false, true, FindTrim::Full);
    let full_base_len = full_base.wire_len(budget);
    if full_base_len.saturating_add(full_disc_delta) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return finalize(
            full_base,
            Some(full_base_len),
            discoveries,
            item_discoveries,
        );
    }
    let zero_body_base = assemble_base(0, false, true, FindTrim::Full);
    let zero_body_len = zero_body_base.wire_len(budget);
    if zero_body_len.saturating_add(full_disc_delta) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        let best_cap = fitting_item_count(maximum, |cap| {
            let candidate = assemble_base(cap, false, true, FindTrim::Full);
            candidate.wire_len(budget).saturating_add(full_disc_delta)
                <= MAX_MCP_BATCH_RESPONSE_BYTES
        });
        let base = assemble_base(best_cap, false, true, FindTrim::Full);
        let base_len = base.wire_len(budget);
        return finalize(base, Some(base_len), discoveries, item_discoveries);
    }
    let zero_body_trunc_len = match &zero_body_base {
        BatchReply::Pages(envelope, _) if envelope["truncated"] != true => {
            assemble_base(0, true, true, FindTrim::Full).wire_len(budget)
        }
        _ => zero_body_len,
    };
    let (zero_disc_delta, zero_any_omitted) = batch_discovery_delta(&item_discoveries, 0);
    let zero_body_base_for = |any_omitted: bool| {
        if any_omitted {
            zero_body_trunc_len
        } else {
            zero_body_len
        }
    };
    if zero_body_base_for(zero_any_omitted).saturating_add(zero_disc_delta)
        <= MAX_MCP_BATCH_RESPONSE_BYTES
    {
        let best_count = fitting_item_count(discoveries, |count| {
            let (delta, any_omitted) = batch_discovery_delta(&item_discoveries, count);
            zero_body_base_for(any_omitted).saturating_add(delta) <= MAX_MCP_BATCH_RESPONSE_BYTES
        });
        let (_, any_omitted) = batch_discovery_delta(&item_discoveries, best_count);
        let base = if any_omitted {
            assemble_base(0, true, true, FindTrim::Full)
        } else {
            zero_body_base
        };
        let base_len = zero_body_base_for(any_omitted);
        return finalize(base, Some(base_len), best_count, item_discoveries);
    }
    for find_trim in [
        FindTrim::Full,
        FindTrim::DropMatchSections,
        FindTrim::DropMatches,
    ] {
        let base = assemble_base(0, zero_any_omitted, false, find_trim);
        let base_len = base.wire_len(budget);
        if base_len.saturating_add(zero_disc_delta) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            if maximum > 0 {
                let best_cap = fitting_item_count(maximum, |cap| {
                    let candidate = assemble_base(cap, zero_any_omitted, false, find_trim);
                    candidate.wire_len(budget).saturating_add(zero_disc_delta)
                        <= MAX_MCP_BATCH_RESPONSE_BYTES
                });
                let chosen = assemble_base(best_cap, zero_any_omitted, false, find_trim);
                let chosen_len = chosen.wire_len(budget);
                return finalize(chosen, Some(chosen_len), 0, item_discoveries);
            }
            return finalize(base, Some(base_len), 0, item_discoveries);
        }
        if find_trim == FindTrim::DropMatches {
            return finalize(base, Some(base_len), 0, item_discoveries);
        }
    }
    unreachable!()
}

pub(super) async fn call_extract(
    ctx: &Arc<RuntimeContext>,
    structured: bool,
    input: ExtractInputArguments,
    plan: ExtractPlan,
    cancel: super::session::CancelToken,
    slot_permit: Arc<super::session::SlotPermit>,
) -> std::result::Result<Value, RpcError> {
    let start = Instant::now();
    let parsed_url = plan.base_url();
    let explicit_ct = plan.content_type.clone();
    let metadata_only = plan.metadata_only;
    let mut extract_opts = plan.options;
    extract_opts.max_bytes = document_max_bytes(
        extract_opts.max_bytes,
        extract_opts.focus.is_some() || extract_opts.find.is_some(),
        extract_opts.outline || !extract_opts.sections.is_empty(),
    );
    enum PreparedExtractJob {
        Ready {
            outcome:
                Box<std::result::Result<fetch::OfflineExtractResult, fetch::OfflineExtractError>>,
            raw_byte_len: u64,
            input_is_pdf: bool,
        },
        NeedsPdfWorker {
            bytes: Vec<u8>,
            prepared: fetch::PreparedOfflineInput,
            raw_byte_len: u64,
            input_is_pdf: bool,
        },
    }

    let state_dir = ctx.config.state_dir.clone();
    let parsed_url_for_job = parsed_url.clone();
    let opts_for_job = extract_opts.clone();
    let resource_manifest = plan.resource_manifest;
    let cancel_for_job = cancel.clone();
    let slot_for_job = Arc::clone(&slot_permit);
    let canceled_err = || RpcError {
        code: -32800,
        message: "request canceled".to_string(),
    };
    let job = ctx
        .spawn_blocking_tracked(move || -> std::result::Result<PreparedExtractJob, RpcError> {
            // Retain the MCP concurrency slot until the blocking extraction exits
            // so canceling `pleb_extract` cannot oversubscribe the blocking pool.
            let _slot_guard = slot_for_job;
            if cancel_for_job.is_canceled() {
                return Err(canceled_err());
            }
        enum OwnedSource {
            Utf8(String),
            Bytes(Vec<u8>),
        }

        let (source, initial_content_type) = if let Some(text) = input.content {
            if text.len() > MAX_MCP_INLINE_EXTRACT_BYTES {
                return Err(RpcError::invalid_params(format!(
                    "'content' exceeded {MAX_MCP_INLINE_EXTRACT_BYTES} byte inline limit; stage large inputs and pass 'artifact_path'"
                )));
            }
            let bytes = text.as_bytes();
            let without_bom = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let trimmed_inline = without_bom
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .map(|i| &without_bom[i..])
                .unwrap_or(&[]);
            let starts_with_pdf = trimmed_inline.starts_with(b"%PDF-");
            let is_textual_with_embedded_marker = !starts_with_pdf
                && (crate::extract::has_positive_html_prefix(bytes, explicit_ct.as_deref())
                    || explicit_ct
                        .as_deref()
                        .and_then(|raw| crate::extract::extract_mime(Some(raw)))
                        .is_some_and(|m| {
                            !matches!(m.as_str(), "application/pdf" | "application/x-pdf")
                        })
                    || trimmed_inline.starts_with(b"{")
                    || trimmed_inline.starts_with(b"["));
            if !is_textual_with_embedded_marker && crate::artifacts::has_pdf_magic(bytes) {
                return Err(RpcError::invalid_params(
                    "binary PDFs cannot be passed as inline 'content'; pass a staged 'artifact_path'",
                ));
            }
            let ct = explicit_ct.unwrap_or_else(|| {
                fetch::infer_offline_content_type_for_bytes(None, parsed_url_for_job.path(), bytes)
                    .to_string()
            });
            (OwnedSource::Utf8(text), ct)
        } else {
            let raw_ref = input.artifact_path.expect("checked XOR above");
            let (basename, ext) =
                resolve_confined_artifact_basename(&state_dir, raw_ref.as_str())?;
            let (bytes, ct) = read_confined_artifact_bytes_and_type(
                &state_dir,
                &basename,
                ext.as_deref(),
                explicit_ct.as_deref(),
                parsed_url_for_job.path(),
            )?;
            (OwnedSource::Bytes(bytes), ct)
        };

        if cancel_for_job.is_canceled() {
            return Err(canceled_err());
        }

        let raw_byte_len = match &source {
            OwnedSource::Utf8(text) => text.len() as u64,
            OwnedSource::Bytes(raw_bytes) => raw_bytes.len() as u64,
        };
        let input_is_pdf = initial_content_type.to_ascii_lowercase().contains("pdf");

        match source {
            OwnedSource::Utf8(text) => {
                let prepared = fetch::PreparedOfflineInput::prepare(
                    text.as_bytes(),
                    &parsed_url_for_job,
                    initial_content_type,
                    None,
                )
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
                if cancel_for_job.is_canceled() {
                    return Err(canceled_err());
                }
                if let Some(outcome) = fetch::try_extract_prepared_offline_utf8_sync(
                    &text,
                    &parsed_url_for_job,
                    &prepared,
                    &opts_for_job,
                    resource_manifest,
                ) {
                    Ok(PreparedExtractJob::Ready {
                        outcome: Box::new(outcome),
                        raw_byte_len,
                        input_is_pdf,
                    })
                } else {
                    Ok(PreparedExtractJob::NeedsPdfWorker {
                        bytes: text.into_bytes(),
                        prepared,
                        raw_byte_len,
                        input_is_pdf,
                    })
                }
            }
            OwnedSource::Bytes(bytes) => {
                let prepared = fetch::PreparedOfflineInput::prepare(
                    &bytes,
                    &parsed_url_for_job,
                    initial_content_type,
                    None,
                )
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
                if cancel_for_job.is_canceled() {
                    return Err(canceled_err());
                }
                if let Some(outcome) = fetch::try_extract_prepared_offline_bytes_sync(
                    &bytes,
                    &parsed_url_for_job,
                    &prepared,
                    &opts_for_job,
                    resource_manifest,
                ) {
                    Ok(PreparedExtractJob::Ready {
                        outcome: Box::new(outcome),
                        raw_byte_len,
                        input_is_pdf,
                    })
                } else {
                    Ok(PreparedExtractJob::NeedsPdfWorker {
                        bytes,
                        prepared,
                        raw_byte_len,
                        input_is_pdf,
                    })
                }
            }
        }
    })
    .await
    .map_err(|err| RpcError {
        code: -32603,
        message: format!("offline extract task failed: {err}"),
    })??;

    let (offline_res, raw_byte_len, input_is_pdf) = match job {
        PreparedExtractJob::Ready {
            outcome,
            raw_byte_len,
            input_is_pdf,
        } => (*outcome, raw_byte_len, input_is_pdf),
        PreparedExtractJob::NeedsPdfWorker {
            bytes,
            prepared,
            raw_byte_len,
            input_is_pdf,
        } => {
            let outcome = fetch::extract_prepared_offline_bytes(
                &bytes,
                &parsed_url,
                &prepared,
                &extract_opts,
                plan.resource_manifest,
                ctx.config.pdf_worker_executable.as_deref(),
            )
            .await;
            (outcome, raw_byte_len, input_is_pdf)
        }
    };

    let offline = match offline_res {
        Ok(res) => res,
        Err(fetch::OfflineExtractError::UnsupportedContent(error)) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            let kind = "unsupported_content";
            crate::context::record_stats_async(
                ctx,
                crate::stats::StatsEvent::Extract {
                    surface: crate::surface::CallerSurface::Mcp,
                    ok: false,
                    pdf: input_is_pdf,
                    error_kind: Some(kind.to_string()),
                    raw_bytes: raw_byte_len,
                    output_bytes: 0,
                    timing_ms,
                },
            )
            .await;
            crate::context::record_extract_failure_async(
                ctx,
                kind,
                plan.url.as_ref().map(url::Url::as_str),
                &error,
                timing_ms,
            )
            .await;
            return Ok(tool_error(
                structured,
                json!({
                    "error": error,
                    "kind": "unsupported_content_type",
                    "exit_code": 5,
                }),
            ));
        }
        Err(fetch::OfflineExtractError::Extract(err)) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            let kind = if input_is_pdf {
                "pdf_extract_error"
            } else {
                "extract_error"
            };
            crate::context::record_stats_async(
                ctx,
                crate::stats::StatsEvent::Extract {
                    surface: crate::surface::CallerSurface::Mcp,
                    ok: false,
                    pdf: input_is_pdf,
                    error_kind: Some(kind.to_string()),
                    raw_bytes: raw_byte_len,
                    output_bytes: 0,
                    timing_ms,
                },
            )
            .await;
            crate::context::record_extract_failure_async(
                ctx,
                kind,
                plan.url.as_ref().map(url::Url::as_str),
                &err.to_string(),
                timing_ms,
            )
            .await;
            return Ok(tool_error(
                structured,
                json!({
                    "error": err.to_string(),
                    "kind": "extract_error",
                    "exit_code": 1,
                }),
            ));
        }
    };
    let fetch::OfflineExtractResult {
        document: doc,
        content_type,
        content_outcome,
        acquired_sha256,
    } = offline;
    crate::context::record_stats_async(
        ctx,
        crate::stats::StatsEvent::Extract {
            surface: crate::surface::CallerSurface::Mcp,
            ok: true,
            pdf: input_is_pdf || content_type.to_ascii_lowercase().contains("pdf"),
            error_kind: None,
            raw_bytes: raw_byte_len,
            output_bytes: doc.content.len() as u64,
            timing_ms: start.elapsed().as_millis() as u64,
        },
    )
    .await;

    let next_offset = visible_offset(doc.next_offset, doc.slice_origin, metadata_only);
    let sections_cue = extract_opts.sections_cue(
        doc.pre_slice_sections.as_ref(),
        &doc.content,
        Surface::McpExtract,
    );
    if structured {
        let mut metadata = json!({
            "content_type": content_type,
            "content_outcome": content_outcome, "acquired_sha256": acquired_sha256,
            "truncated": doc.truncated, "resources": doc.resources,
            "ui_gates": doc.ui_gates,
        });
        set_optional(&mut metadata, "title", doc.title.as_ref());
        set_optional(&mut metadata, "next_offset", next_offset);
        set_optional(
            &mut metadata,
            "url",
            plan.url.as_ref().map(url::Url::as_str),
        );
        set_optional(&mut metadata, "author", doc.author.as_ref());
        set_optional(&mut metadata, "published_date", doc.published_date.as_ref());
        set_optional(&mut metadata, "warning", doc.warning.as_ref());
        set_optional(&mut metadata, "focus_outcome", doc.focus_outcome);
        set_optional(&mut metadata, "focus_section", doc.focus_section.as_ref());
        set_optional(&mut metadata, "find_result", doc.find_result.as_ref());
        if !doc.section_matches.is_empty() {
            metadata["sections"] = json!(doc.section_matches);
        }
        if let Some(cue) = sections_cue {
            metadata["sections_cue"] = json!(cue);
        }
        let bounded = bound_document_metadata(lean_document_metadata(metadata))?;
        let body = if metadata_only {
            String::new()
        } else {
            doc.content
        };
        return Ok(tool_pages(&bounded, vec![body]));
    }
    let mut lines = Vec::new();
    if let Some(title) = doc.title.as_deref() {
        lines.push(format!("Title: {title}"));
    }
    if let Some(provenance) =
        crate::extract::format_provenance_line(doc.published_date.as_deref(), doc.author.as_deref())
    {
        lines.push(provenance);
    }
    lines.push(format!(
        "Content-Type: {} | Bytes: {} | SHA256: {}",
        content_type,
        doc.content.len(),
        acquired_sha256
    ));
    if content_outcome != ContentOutcome::Complete {
        lines.push(format!("Content-Outcome: {}", content_outcome.as_str()));
    }
    if let Some(cue) = sections_cue {
        lines.push(cue);
    }
    append_discovery_cues(
        &mut lines,
        crate::extract::InDomRescue::for_document(extract_opts.format, extract_opts.scope, false),
        if plan.resource_manifest {
            &[]
        } else {
            &doc.resources
        },
        &doc.ui_gates,
        Surface::McpExtract,
    );
    if let Some(ref find) = doc.find_result {
        lines.push(crate::extract::format_find_cue(find));
    }
    if let Some(warning) = doc.warning.as_deref() {
        lines.push(format!("Warning: {warning}"));
    }
    if let Some(next_offset) = next_offset {
        lines.push(format!("Next-Offset: {next_offset}"));
    }
    let text = if metadata_only {
        lines.join("\n")
    } else {
        format!("{}\n\n{}", lines.join("\n"), doc.content)
    };
    Ok(tool_success(text, None))
}

/// Resolves the content byte budget of one MCP document (`pleb_fetch` single URL or
/// `pleb_extract`): explicit `max_bytes` values are capped at `MAX_MCP_DOCUMENT_OUTPUT_BYTES`
/// (256 KiB), `focus` and `find` keep their own bounded projection budgets, explicit `outline`
/// or `sections` selections allow up to 256 KiB, and unprojected requests default to
/// `DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES` (24 KiB) with `next_offset` and `sections_cue`.
pub(super) fn document_max_bytes(
    requested: Option<usize>,
    has_bounded_projection: bool,
    has_explicit_projection: bool,
) -> Option<usize> {
    match requested {
        Some(bytes) => Some(bytes.min(MAX_MCP_DOCUMENT_OUTPUT_BYTES)),
        None if has_bounded_projection => None,
        None if has_explicit_projection => Some(MAX_MCP_DOCUMENT_OUTPUT_BYTES),
        None => Some(DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES),
    }
}

fn resolve_artifact_type_and_limit(
    prefix: &[u8],
    explicit_ct: Option<&str>,
    ext: Option<&str>,
    url_path: &str,
) -> (String, usize) {
    // Derive ONE canonical representation type from the bounded prefix, explicit MIME,
    // basename extension, and URL path so read budget and extraction always agree (§5.1).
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
    let pdf_candidate_path = ext == Some("pdf") || crate::extract::url_path_ends_with_pdf(url_path);
    let is_verified_pdf = crate::artifacts::has_pdf_magic(prefix)
        && (matches!(
            explicit_mime.as_deref(),
            Some("application/pdf" | "application/x-pdf")
        ) || (is_octet_or_none && pdf_candidate_path));

    if is_verified_pdf {
        return (
            "application/pdf".to_string(),
            crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES,
        );
    }

    let effective_ct = explicit_ct.map_or_else(
        || fetch::infer_offline_content_type_for_bytes(ext, url_path, prefix).to_string(),
        str::to_string,
    );
    let eff_mime = crate::extract::extract_mime(Some(&effective_ct));
    let limit = if matches!(
        eff_mime.as_deref(),
        Some("application/pdf" | "application/x-pdf")
    ) {
        crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES
    } else if crate::extract::data::detect_data_format(eff_mime.as_deref()).is_some() {
        crate::extract::data::MAX_DATA_EXTRACT_BYTES
    } else {
        crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES
    };
    (effective_ct, limit)
}

pub(super) fn resolve_confined_artifact_basename(
    state_dir: &Path,
    raw_ref: &str,
) -> std::result::Result<(String, Option<String>), RpcError> {
    if raw_ref.contains('\0') {
        return Err(RpcError::invalid_params(
            "'artifact_path' contains disallowed NUL byte",
        ));
    }
    let path = Path::new(raw_ref);
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(RpcError::invalid_params(
            "'artifact_path' must not contain '.' or '..' path segments",
        ));
    }

    let artifacts_dir = state_dir.join("artifacts");
    let basename = if !raw_ref.contains('/') && !raw_ref.contains('\\') {
        raw_ref.to_string()
    } else {
        let Some(parent) = path.parent() else {
            return Err(RpcError::invalid_params(
                "'artifact_path' must be a staged basename or path inside <state_dir>/artifacts",
            ));
        };
        let parent_matches = parent == artifacts_dir
            || (std::fs::canonicalize(parent).ok() == std::fs::canonicalize(&artifacts_dir).ok()
                && artifacts_dir.exists());
        if !parent_matches {
            return Err(RpcError::invalid_params(
                "'artifact_path' must reside directly inside <state_dir>/artifacts",
            ));
        }
        path.file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\'))
            .map(str::to_string)
            .ok_or_else(|| {
                RpcError::invalid_params("'artifact_path' missing valid staged filename")
            })?
    };

    if basename.is_empty() || basename == "." || basename == ".." {
        return Err(RpcError::invalid_params(
            "'artifact_path' must be a valid single-segment staged filename",
        ));
    }
    let ext = Path::new(&basename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    Ok((basename, ext))
}

fn read_confined_artifact_bytes_and_type(
    state_dir: &Path,
    basename: &str,
    ext: Option<&str>,
    explicit_ct: Option<&str>,
    url_path: &str,
) -> std::result::Result<(Vec<u8>, String), RpcError> {
    use std::ffi::CString;
    use std::os::unix::fs::MetadataExt;

    let artifacts_dir = state_dir.join("artifacts");
    let c_name = CString::new(basename.as_bytes())
        .map_err(|_| RpcError::invalid_params("invalid artifact basename"))?;

    let dir = crate::anchored_file::open_directory(&artifacts_dir).map_err(|_| {
        RpcError::invalid_params("staged artifact directory is unavailable or invalid")
    })?;
    let dir_meta = dir
        .metadata()
        .map_err(|_| RpcError::invalid_params("failed to inspect artifacts directory"))?;
    if !dir_meta.is_dir()
        || !crate::anchored_file::owned_by_current_user(&dir_meta)
        || (dir_meta.mode() & 0o077) != 0
    {
        return Err(RpcError::invalid_params(
            "refusing to read from non-private artifacts directory",
        ));
    }

    let mut file = crate::anchored_file::open_at(
        &dir,
        &c_name,
        libc::O_RDONLY | crate::anchored_file::PRIVATE_FILE_FLAGS,
        0,
    )
    .map_err(|_| {
        RpcError::invalid_params(
            "staged artifact not found or disallowed (symlinks/outside paths rejected)",
        )
    })?;
    let file_meta = file
        .metadata()
        .map_err(|_| RpcError::invalid_params("failed to inspect staged artifact"))?;
    if !file_meta.is_file()
        || !crate::anchored_file::owned_by_current_user(&file_meta)
        || file_meta.nlink() != 1
        || (file_meta.mode() & 0o177) != 0
    {
        return Err(RpcError::invalid_params(
            "staged artifact failed confinement checks (must be owner-only non-executable regular file with nlink=1 and 0600/0400 mode)",
        ));
    }

    // Read a bounded prefix from the verified FD to determine exact type & limit once.
    let mut buf = Vec::new();
    (&mut file)
        .take(crate::extract::HTML_PREFIX_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|e| RpcError::invalid_params(format!("failed reading staged artifact: {e}")))?;
    let (effective_ct, limit) = resolve_artifact_type_and_limit(&buf, explicit_ct, ext, url_path);
    let remaining_limit = limit.saturating_sub(buf.len());
    file.take((remaining_limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| RpcError::invalid_params(format!("failed reading staged artifact: {e}")))?;
    if buf.len() > limit {
        return Err(RpcError::invalid_params(format!(
            "staged artifact exceeded {limit} byte extraction limit"
        )));
    }
    Ok((buf, effective_ct))
}

#[cfg(test)]
mod tests {
    use super::super::wire_tests::split_pages;
    use super::*;
    use crate::extract::{FindMatch, FindResult};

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
            plan,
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
}
