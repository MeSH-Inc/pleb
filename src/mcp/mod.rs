mod evidence;
mod explore;
mod fetch;
mod plan;
mod session;
mod upgrade;
#[cfg(test)]
mod wire_tests;

#[cfg(test)]
pub(crate) use evidence::fit_structured_evidence_read_for_test;
pub(crate) use plan::EvidenceActionContract;
pub use plan::{
    plan_tool_call, plan_tool_call_for_profile, BatchItemPlan, CrawlToolArguments,
    EvidenceActionKind, EvidenceToolArguments, ExtractInputArguments, ExtractToolArguments,
    FetchTargetArguments, FetchToolArguments, FetchToolPlan, MapToolArguments, SearchToolArguments,
    ToolCall, ToolCallError,
};

use session::CommitBoundary;
pub use session::{serve_io, serve_stdio};

use evidence::{
    call_evidence, evidence_tool_error, fit_response_prefix, invalid_evidence_arguments,
};
use explore::{call_crawl, call_map, call_search};
use fetch::{call_extract, call_fetch};

use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::arguments::ValidationContext;
use crate::context::{McpProfile, RuntimeContext};
use crate::fetch::{FetchError, PublicRequestError};
use crate::schema::mcp_tool_definitions_for_profile;
use crate::search;

const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MCP_BATCH_RESPONSE_BYTES: usize = 256 * 1024;
/// Content byte budget of a public batch item without `max_bytes`.
pub(super) const DEFAULT_MCP_BATCH_ITEM_BYTES: usize = 12_000;
/// Content bytes a public batch delivers across all items.
pub(super) const MAX_MCP_BATCH_CONTENT_BYTES: usize = 120_000;
/// Items a public batch (`urls` or `requests`) accepts.
pub const MAX_MCP_BATCH_URLS: usize = 10;
/// Bytes of inline `pleb_extract` `content`.
pub const MAX_MCP_INLINE_EXTRACT_BYTES: usize = 1_572_864;
pub const MAX_MCP_DOCUMENT_OUTPUT_BYTES: usize = 256 * 1024;
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub const MAX_MCP_SINGLE_STRUCTURED_BYTES: usize = 64 * 1024;
const DEFAULT_PROTOCOL: &str = "2025-11-25";

fn emits_structured_content(negotiated: Option<&str>) -> bool {
    matches!(negotiated, Some("2025-11-25" | "2025-06-18"))
}

#[derive(Debug)]
pub(super) struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    pub(super) fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: msg.into(),
        }
    }

    fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("method not found: {method}"),
        }
    }
}

impl From<PublicRequestError> for RpcError {
    fn from(error: PublicRequestError) -> Self {
        Self::invalid_params(error.to_string())
    }
}

fn fit_diagnostic(mut message: String, envelope: impl Fn(&str) -> Value) -> Value {
    let full = envelope(&message);
    if json_line_len(&full) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return full;
    }

    let mut low = 0;
    let mut high = message.len().min(MAX_MCP_BATCH_RESPONSE_BYTES) + 1;
    while high - low > 1 {
        let mid = (low + high) / 2;
        let cut = crate::extract::floor_char_boundary(&message, mid);
        if json_line_len(&envelope(&format!("{}…", &message[..cut])))
            <= MAX_MCP_BATCH_RESPONSE_BYTES
        {
            low = mid;
        } else {
            high = mid;
        }
    }
    message.truncate(crate::extract::floor_char_boundary(&message, low));
    message.push('…');
    envelope(&message)
}

fn result_envelope(id: &Value, result: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

async fn write_json_result<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    result: Value,
) -> Result<()> {
    let envelope = |result: &Value| result_envelope(&id, result);
    let mut response = envelope(&result);
    if result["isError"] == true && json_line_len(&response) > MAX_MCP_BATCH_RESPONSE_BYTES {
        let structured = result.get("structuredContent").is_some();
        let payload: Value = match result.get("structuredContent") {
            Some(value) => value.clone(),
            None => serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or(""))?,
        };
        if let Some(message) = payload["error"].as_str().map(str::to_owned) {
            response = fit_diagnostic(message, |diagnostic| {
                let mut payload = payload.clone();
                payload["error"] = json!(diagnostic);
                envelope(&tool_error(structured, payload))
            });
        }
    }
    write_json_line(writer, &response).await
}

async fn write_json_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    code: i64,
    message: impl Into<String>,
) -> Result<()> {
    let response = fit_diagnostic(message.into(), |message| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        })
    });
    write_json_line(writer, &response).await
}

async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, payload: &Value) -> Result<()> {
    let mut encoded = serde_json::to_string(payload)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

fn protocol_request(
    ctx: &RuntimeContext,
    method: &str,
    params: Option<&Value>,
    negotiated_protocol: &mut Option<&'static str>,
) -> std::result::Result<Value, RpcError> {
    match method {
        "initialize" => {
            let params = params
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::invalid_params("initialize requires object params"))?;
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|version| !version.trim().is_empty())
                .ok_or_else(|| {
                    RpcError::invalid_params("protocolVersion must be a non-empty string")
                })?;
            if !params.get("capabilities").is_some_and(Value::is_object) {
                return Err(RpcError::invalid_params("capabilities must be an object"));
            }
            let client = params
                .get("clientInfo")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::invalid_params("clientInfo must be an object"))?;
            let client_name = client
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    RpcError::invalid_params("clientInfo.name must be a non-empty string")
                })?;
            if !client.get("version").is_some_and(Value::is_string) {
                return Err(RpcError::invalid_params(
                    "clientInfo.version must be a string",
                ));
            }
            ctx.set_mcp_client_name(client_name.to_string());
            let negotiated = SUPPORTED_PROTOCOLS
                .iter()
                .copied()
                .find(|version| *version == requested)
                .unwrap_or(DEFAULT_PROTOCOL);
            *negotiated_protocol = Some(negotiated);
            let instructions = match ctx.config.mcp_profile {
                McpProfile::Full => concat!(
                    "Use pleb_fetch locally for blocked or empty pages. ",
                    "For batches use requests[] with public URLs and per-item options. Omit top-level url and urls. ",
                    "Use focus for ranked passages and find for literals. Trust absence only when certified_absent is true. ",
                    "If pleb_status reports search_onboarding.state pending, follow next once. Never ask for API keys in chat. ",
                    "Before pleb_evidence run pleb evidence init <col> --mcp-access read-only (read-write for capture/delete). ",
                    "Read cite:<col>/<id>#<locator>[@start..end].",
                ),
                McpProfile::Core => "pleb fetches web pages locally via Chrome's network stack (Cronet) and offscreen Chromium (CEF). Use pleb_fetch with focus, find, or outline then sections + expected_sha256; use pleb_search for web queries and pleb_status for diagnostics. First session: if pleb_status reports search_onboarding.state pending, follow its next field once; never ask for an API key in chat.",
            };
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {
                        "listChanged": true
                    }
                },
                "serverInfo": {
                    "name": "pleb",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": format!("{instructions} Page reads return metadata JSON first, then page text. In a batch, block [n/total] is entry n of items or pages.")
            }))
        }
        "tools/list" => {
            Ok(json!({ "tools": mcp_tool_definitions_for_profile(ctx.config.mcp_profile) }))
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

fn plan_request(
    ctx: &RuntimeContext,
    params: Option<&Value>,
) -> std::result::Result<ToolCall, RpcError> {
    let params_obj = params
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::invalid_params("tools/call requires an object params"))?;
    let name = params_obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("missing tool name"))?;
    let empty_args = serde_json::Map::new();
    let args = match params_obj.get("arguments") {
        None => &empty_args,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err(RpcError::invalid_params(
                "tool arguments must be a JSON object",
            ))
        }
    };
    plan::plan_tool_call_for_profile(
        ctx.config.mcp_profile,
        name,
        args,
        &ValidationContext::new(&ctx.config),
    )
    .map_err(|error| RpcError::invalid_params(error.to_string()))
}

async fn call_tool(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    call: ToolCall,
    commit_boundary: CommitBoundary,
) -> std::result::Result<Value, RpcError> {
    match call {
        ToolCall::Fetch(plan) => call_fetch(ctx, budget, plan).await,
        ToolCall::Extract { input, plan } => {
            call_extract(ctx, budget.structured, input, plan).await
        }
        ToolCall::Search(plan) => {
            if plan.read.is_some() && !budget.structured {
                return Err(RpcError::invalid_params(
                    "read_bytes and outline require a structured MCP protocol (2025-06-18 or newer)",
                ));
            }
            call_search(ctx, budget, plan).await
        }
        ToolCall::Crawl(plan) => call_crawl(ctx, budget, plan).await,
        ToolCall::Map(plan) => call_map(ctx, budget, plan).await,
        ToolCall::Status => match build_mcp_status(ctx).await {
            Ok(status) => format_mcp_status(budget, status),
            Err(err) => Ok(tool_error(
                budget.structured,
                json!({
                    "error": format!("{err:#}"),
                    "kind": "status_error",
                    "exit_code": 1,
                }),
            )),
        },
        ToolCall::Evidence(arguments) => {
            Ok(call_evidence(ctx, budget, *arguments, commit_boundary)
                .await
                .unwrap_or_else(|error| evidence_tool_error(budget, &error)))
        }
    }
}

pub(super) fn clamp_meta_field(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars + 4));
    for (idx, ch) in raw.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        if matches!(ch, '\n' | '\r') {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) fn wire_url(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
}

pub(super) fn json_line_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len() + 1)
}

pub(super) fn serialized_tool_ok_envelope_len(req_id: &Value, text: &str) -> usize {
    json_line_len(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": tool_ok(text.to_string()),
    }))
}

#[derive(Clone, Copy)]
pub(super) struct WireBudget<'a> {
    pub(super) id: &'a Value,
    pub(super) structured: bool,
}

impl WireBudget<'_> {
    pub(super) fn success(self, text: String, metadata: impl FnOnce() -> Value) -> Value {
        tool_success(text, self.structured.then(metadata))
    }

    pub(super) fn response_len(self, result: &Value) -> usize {
        fetch::serialized_envelope_len(self.id, result)
    }

    pub(super) fn fits(self, result: &Value) -> bool {
        self.response_len(result) <= MAX_MCP_BATCH_RESPONSE_BYTES
    }

    pub(super) fn fitting(self, result: Value) -> Option<Value> {
        self.fits(&result).then_some(result)
    }

    pub(super) fn require_fit(self, result: Value) -> Result<Value, RpcError> {
        if self.fits(&result) {
            Ok(result)
        } else {
            Err(RpcError::invalid_params(
                "mandatory response fields exceed the 256 KiB MCP wire limit",
            ))
        }
    }

    pub(super) fn fit_prefix(self, maximum: usize, candidate: impl Fn(usize) -> Value) -> Value {
        fit_response_prefix(maximum, &candidate, |result| self.fits(result))
            .unwrap_or_else(|| candidate(0))
    }
}

fn format_mcp_status(budget: WireBudget<'_>, status: Value) -> Result<Value, RpcError> {
    if !budget.structured {
        let text = serde_json::to_string_pretty(&status).expect("status is serializable");
        if let Some(pretty) = budget.fitting(budget.success(text, || status.clone())) {
            return Ok(pretty);
        }
    }
    let configured_providers = status["search_providers"]
        .as_object()
        .map(|providers| {
            providers
                .iter()
                .filter(|(_, provider)| provider["configured"] == true)
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let daemon = if status["daemon"]["running"] == true {
        format!("running (pid {})", status["daemon"]["pid"])
    } else {
        "stopped".to_owned()
    };
    let evidence_part = status["evidence_collections"]
        .as_array()
        .filter(|list| !list.is_empty())
        .map(|list| format!(" | Evidence: {} exposed", list.len()))
        .unwrap_or_default();
    let summary = format!(
        "Cronet enabled: {} | CEF: {} | CDP configured: {} | Search providers: {}{evidence_part} | Daemon: {daemon}",
        status["cronet_enabled"],
        status["cef_renderer"]["status"]
            .as_str()
            .unwrap_or_default(),
        status["cdp_renderer"]["configured"],
        if configured_providers.is_empty() {
            "none (duckduckgo fallback)"
        } else {
            configured_providers.as_str()
        },
    );
    budget.require_fit(budget.success(summary, || status))
}

async fn build_mcp_status(ctx: &RuntimeContext) -> Result<Value> {
    let state_dir = &ctx.config.state_dir;
    let credentials = crate::auth::resolve_all_provider_results(state_dir)?;
    let search_providers = search::search_provider_statuses_from_results(state_dir, &credentials)?;
    let agent_identity =
        crate::auth::agent_identity_status_from_results(&credentials, ctx.config.no_web_bot_auth);
    let search_onboarding = search::search_onboarding(state_dir, &search_providers);
    let cef_renderer = ctx.config.probe_cef_renderer().to_status();

    let cdp_url = ctx
        .configured_cdp_url()
        .map(|u| crate::transport::cdp::sanitize_cdp_url_for_display(&u));
    let evidence_collections = crate::evidence::list_exposed_collections_readonly(state_dir);
    let mut payload = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build_id": crate::daemon::BUILD_ID,
        "cronet_enabled": cfg!(feature = "cronet"),
        "cef_renderer": cef_renderer,
        "cdp_renderer": {
            "configured": cdp_url.is_some(),
            "url": cdp_url,
            "prefer_cdp": ctx.config.prefer_cdp,
        },
        "daemon": crate::daemon::daemon_status_json(state_dir).await,
        "state_dir": state_dir.display().to_string(),
        "page_cache": crate::policy::page_cache::page_cache_stats(state_dir),
        "search_providers": search_providers,
        "search_onboarding": search_onboarding,
        "agent_identity": agent_identity,
    });
    if !evidence_collections.is_empty() {
        payload["evidence_collections"] = json!(evidence_collections);
    }
    Ok(payload)
}

pub(super) fn tool_ok(text: String) -> Value {
    tool_success(text, None)
}

pub(super) fn tool_success(text: String, structured: Option<Value>) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    });
    if let Some(structured) = structured {
        result["structuredContent"] = structured;
    }
    result
}

pub(super) fn tool_structured_only(structured: Value) -> Value {
    json!({
        "content": [],
        "isError": false,
        "structuredContent": structured,
    })
}

/// Result that carries page text: metadata JSON in the first block, then one block per page.
///
/// It never sets `structuredContent`. The MCP specification treats `content` as a copy of
/// `structuredContent`, so Claude Code and Codex show the model only the latter when both are
/// present, and page text kept in `content` would be lost.
pub(super) fn tool_pages(metadata: &Value, pages: Vec<String>) -> Value {
    let content: Vec<Value> = std::iter::once(metadata.to_string())
        .chain(pages.into_iter().filter(|page| !page.is_empty()))
        .map(|text| json!({ "type": "text", "text": text }))
        .collect();
    json!({
        "content": content,
        "isError": false,
    })
}

/// Page block of a multi-page result. The label ties it to entry `ordinal` of the metadata
/// list, because clients may join blocks without a separator. An empty page has no block.
pub(super) fn labeled_page(ordinal: usize, total: usize, url: &str, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    format!(
        "[{ordinal}/{total}] {}\n\n{text}",
        clamp_meta_field(url, 200)
    )
}

pub(super) fn lean_document_metadata(mut metadata: Value) -> Value {
    let fields = metadata.as_object_mut().expect("document metadata");
    if fields.get("url").is_some() && fields.get("url") == fields.get("final_url") {
        fields.remove("final_url");
    }
    fields.retain(|key, value| match key.as_str() {
        "content_bytes" | "timing_ms" => false,
        "title" | "content_type" => !value.is_null(),
        "cached" | "escalated" => *value == Value::Bool(true),
        "resources" | "ui_gates" => !value.as_array().is_some_and(Vec::is_empty),
        _ => true,
    });
    metadata
}

pub(super) fn tool_error(structured: bool, mut payload: Value) -> Value {
    if structured {
        payload.as_object_mut().unwrap().remove("exit_code");
        let hint = payload["hint"].as_str().map_or_else(
            || crate::fetch::recovery_hint(payload["kind"].as_str().unwrap_or_default()),
            |hint| hint,
        );
        let hint = hint.to_owned();
        payload["hint"] = json!(hint);
        let text = format!(
            "{}: {} {hint}",
            payload["kind"].as_str().unwrap_or("error"),
            payload["error"].as_str().unwrap_or_default()
        );
        return json!({"content":[{"type":"text","text":text}],"isError":true,"structuredContent":payload});
    }
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

pub(super) fn tool_error_from_fetch(structured: bool, err: &FetchError) -> Value {
    let mut payload = json!({
        "error": err.to_string(),
        "kind": err.kind(),
        "exit_code": err.exit_code(),
    });
    if let Some(reason) = err.block_reason() {
        payload["block_reason"] = json!(reason);
    }
    if let Some(hint) = crate::fetch::fetch_error_hint(err) {
        payload["hint"] = json!(hint);
    }
    tool_error(structured, payload)
}
