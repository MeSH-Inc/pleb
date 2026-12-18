//! Structured-only projection. A body and its evidence are atomic: cutting one
//! could invalidate a citation or a peer's byte range in a different body.
use serde_json::{json, Value};

use super::{tool_success, RpcError, WireBudget, MAX_MCP_BATCH_RESPONSE_BYTES};
use crate::{crawl, fetch::BatchItemResult};

fn project(mut metadata: Value) -> Value {
    let fields = metadata.as_object_mut().expect("document metadata");
    if fields.get("url") == fields.get("final_url") {
        fields.remove("final_url");
    }
    fields.retain(|key, value| match key.as_str() {
        "content_bytes" | "timing_ms" | "strategy" => false,
        "title" | "content_type" => !value.is_null(),
        "cached" | "escalated" => value == true,
        "resources" | "ui_gates" => !value.as_array().is_some_and(Vec::is_empty),
        _ => true,
    });
    metadata
}

pub(super) fn document(
    metadata: Value,
    body: String,
    cue: Option<String>,
) -> Result<Value, RpcError> {
    let mut meta = project(metadata);
    meta["compact"] = json!(true);
    if let Some(cue) = cue {
        meta["sections_cue"] = json!(cue);
    }
    // Include the cue before fitting optional resource lists. The shared
    // fitter restores empty discovery arrays, so prune those again afterward.
    let bounded = super::fetch::bound_document_metadata(meta)?;
    Ok(tool_success(body, Some(project(bounded))))
}

pub(super) fn batch(ordered: Vec<(BatchItemResult, Option<usize>)>) -> Value {
    let mut truncated = false;
    let (content, items): (Vec<_>, Vec<_>) = ordered
        .into_iter()
        .map(|(mut item, _)| {
            let body = match &mut item {
                BatchItemResult::Success(row) => {
                    truncated |= row.truncated;
                    if row.slice_origin.source_bytes == 0 || row.content.is_none() {
                        row.next_offset = None;
                    }
                    row.content.take().unwrap_or_default()
                }
                BatchItemResult::Failure(_) => String::new(),
            };
            (json!({"type":"text", "text":body}), project(json!(item)))
        })
        .unzip();
    json!({"content":content, "isError":false,
        "structuredContent":{"compact":true,"truncated":truncated,"items":items}})
}

pub(super) fn crawl(result: crawl::CrawlResult, seed: &str) -> Value {
    let mut truncated = result.stop_reason != crawl::TraversalStopReason::FrontierExhausted
        || result.omitted_document_leaves != 0;
    let (content, pages): (Vec<_>, Vec<_>) = result
        .pages
        .into_iter()
        .map(|mut page| {
            truncated |= page.truncated;
            let body = std::mem::take(&mut page.content);
            if page.slice_origin.source_bytes == 0 {
                page.next_offset = None;
            }
            let mut meta = project(json!(page));
            let fields = meta.as_object_mut().unwrap();
            fields.remove("content");
            fields.remove("content_type");
            (json!({"type":"text","text":body}), meta)
        })
        .unzip();
    let mut meta = json!({
        "compact":true, "seed_url":seed,"pages":pages,"pages_attempted":result.pages_attempted,
        "stop_reason":result.stop_reason,"truncated":truncated,
        "document_leaves":result.document_leaves,"failed_pages":result.failed_pages,
    });
    if let Some(tie) = result.focus_tie {
        meta["focus_tie"] = json!(tie);
    }
    if let Some(hint) = result.path_filter_hint {
        meta["path_filter_hint"] = json!(hint);
    }
    if result.scope != crate::extract::ExtractionScope::Clean {
        meta["scope"] = json!(result.scope);
    }
    if let Some(origin) = result.seed_final_origin {
        if !url::Url::parse(seed).is_ok_and(|url| url.origin().ascii_serialization() == origin) {
            meta["seed_final_origin"] = json!(origin);
        }
    }
    if result.omitted_document_leaves > 0 {
        meta["traversal_omitted_leaves"] = json!(result.omitted_document_leaves);
    }
    json!({"content":content,"isError":false,"structuredContent":meta})
}

fn failure(required: Option<usize>) -> Value {
    let payload = match required {
        Some(count) => json!({"kind":"token_budget","required_tokens":count,
            "error":"Reply exceeds available tokens.","hint":"Raise max_tokens or narrow the request."}),
        None => json!({"kind":"wire_limit","error":"Reply exceeds 256 KiB.",
            "hint":"Request fewer pages or smaller passages."}),
    };
    json!({"content":[],"isError":true,"structuredContent":payload})
}

fn wire(budget: WireBudget<'_>, result: &Value) -> String {
    let mut line = super::result_envelope(budget.id, result).to_string();
    line.push('\n');
    line
}

// Each ordinary token covers at least one byte. Skip the tokenizer entirely
// when even this upper bound fits, including on cold starts.
async fn excess(line: String, limit: usize) -> Result<Option<usize>, RpcError> {
    if line.len() <= limit {
        return Ok(None);
    }
    let n = tokio::task::spawn_blocking(move || {
        tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&line)
            .len()
    })
    .await
    .map_err(|_| RpcError {
        code: -32603,
        message: "token counting failed".into(),
    })?;
    Ok((n > limit).then_some(n))
}

pub(super) async fn preflight(
    budget: WireBudget<'_>,
    limit: Option<usize>,
) -> Result<(), RpcError> {
    if !budget.structured {
        return Err(RpcError::invalid_params(
            "compact requires a structured MCP protocol (2025-06-18 or newer)",
        ));
    }
    if let Some(limit) = limit {
        // The longest possible count is bounded by the byte limit. Check the
        // request id before any acquisition, even if the result will be an error.
        if excess(
            wire(budget, &failure(Some(MAX_MCP_BATCH_RESPONSE_BYTES))),
            limit,
        )
        .await?
        .is_some()
        {
            return Err(RpcError::invalid_params(
                "request id leaves too little room for a budget error",
            ));
        }
    }
    Ok(())
}

pub(super) async fn fit(
    budget: WireBudget<'_>,
    result: Value,
    limit: Option<usize>,
) -> Result<Value, RpcError> {
    let bytes = budget.response_len(&result);
    if bytes > MAX_MCP_BATCH_RESPONSE_BYTES {
        return Ok(failure(None));
    }
    if let Some(limit) = limit.filter(|&limit| bytes > limit) {
        if let Some(required) = excess(wire(budget, &result), limit).await? {
            return Ok(failure(Some(required)));
        }
    }
    Ok(result)
}
