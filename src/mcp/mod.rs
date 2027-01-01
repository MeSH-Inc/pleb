mod catalog;
mod evidence;
mod explore;
mod fetch;
mod input;
mod plan;
mod response;
mod session;
mod thrash;
mod upgrade;
#[cfg(test)]
mod wire_tests;

pub(crate) use catalog::{typed_input, ToolOperation};
#[cfg(test)]
pub(crate) use evidence::fit_structured_evidence_read_for_test;
pub use input::{
    CrawlToolArguments, EvidenceActionKind, EvidenceToolArguments, ExtractInputArguments,
    ExtractToolArguments, FetchTargetArguments, FetchToolArguments, MapToolArguments,
    SearchToolArguments,
};
pub(crate) use plan::EvidenceActionContract;
pub use plan::{
    plan_tool_call, plan_tool_call_for_profile, BatchItemPlan, FetchToolPlan, ToolCall,
    ToolCallError,
};

pub use session::{serve_io, serve_stdio};
use session::{CancelToken, CommitBoundary, SlotPermit};

use evidence::{call_evidence, evidence_tool_error};
use explore::{call_crawl, call_map, call_search};
use fetch::{call_extract, call_fetch};
use response::{fit_response_prefix, set_optional};

use anyhow::Result;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::arguments::ValidationContext;
use crate::context::{probe_runtime_status, McpProfile, RuntimeContext};
use crate::fetch::{FetchError, PublicRequestError};
use catalog::mcp_tool_definitions_for_session;

const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MCP_BATCH_RESPONSE_BYTES: usize = 256 * 1024;
pub(super) const DEFAULT_MCP_BATCH_ITEM_BYTES: usize = 12_000;
pub(super) const MAX_MCP_BATCH_CONTENT_BYTES: usize = 120_000;
pub const MAX_MCP_BATCH_URLS: usize = 10;
pub const MAX_MCP_INLINE_EXTRACT_BYTES: usize = 1_572_864;
pub const DEFAULT_MCP_DOCUMENT_OUTPUT_BYTES: usize = 24 * 1024;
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

#[derive(serde::Serialize)]
struct ResultEnvelopeRef<'a, R: serde::Serialize + ?Sized> {
    jsonrpc: &'static str,
    id: &'a Value,
    result: &'a R,
}

#[derive(serde::Serialize)]
struct ErrorEnvelopeRef<'a> {
    jsonrpc: &'static str,
    id: &'a Value,
    error: ErrorBodyRef<'a>,
}

#[derive(serde::Serialize)]
struct ErrorBodyRef<'a> {
    code: i64,
    message: &'a str,
}

#[derive(serde::Serialize)]
pub(super) struct TextBlockRef<'a> {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) text: &'a str,
}

#[derive(serde::Serialize)]
pub(super) struct StructuredResultRef<'a, M: serde::Serialize + ?Sized> {
    pub(super) content: [TextBlockRef<'a>; 1],
    #[serde(rename = "isError")]
    pub(super) is_error: bool,
    #[serde(rename = "structuredContent")]
    pub(super) structured_content: &'a M,
}

pub(super) struct PagesContentRef<'a, P: AsRef<str>> {
    pub(super) metadata: &'a str,
    pub(super) pages: &'a [P],
}

impl<P: AsRef<str>> serde::Serialize for PagesContentRef<'_, P> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(None)?;
        seq.serialize_element(&TextBlockRef {
            kind: "text",
            text: self.metadata,
        })?;
        for page in self.pages {
            let text = page.as_ref();
            if !text.is_empty() {
                seq.serialize_element(&TextBlockRef { kind: "text", text })?;
            }
        }
        seq.end()
    }
}

#[derive(serde::Serialize)]
#[serde(bound(serialize = "P: AsRef<str>"))]
pub(super) struct PagesResultRef<'a, P: AsRef<str>> {
    pub(super) content: PagesContentRef<'a, P>,
    #[serde(rename = "isError")]
    pub(super) is_error: bool,
}

pub(super) fn serialized_pages_envelope_len<P: AsRef<str>>(
    id: &Value,
    metadata: &str,
    pages: &[P],
) -> usize {
    serialized_envelope_len_ref(
        id,
        &PagesResultRef {
            content: PagesContentRef { metadata, pages },
            is_error: false,
        },
    )
}

#[derive(serde::Serialize)]
struct ToolOkRef<'a> {
    content: [TextBlockRef<'a>; 1],
    #[serde(rename = "isError")]
    is_error: bool,
}

struct JsonLineCounter {
    bytes: usize,
    embedded: bool,
}

impl std::io::Write for JsonLineCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let escapes = if self.embedded {
            buf.iter().filter(|b| matches!(b, b'"' | b'\\')).count()
        } else {
            0
        };
        self.bytes = self.bytes.saturating_add(buf.len() + escapes);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn counted_json_len<T: serde::Serialize + ?Sized>(value: &T, embedded: bool) -> usize {
    let mut counter = JsonLineCounter { bytes: 0, embedded };
    serde_json::to_writer(&mut counter, value).map_or(usize::MAX, |()| counter.bytes)
}

pub(super) fn serialized_envelope_len_ref<R: serde::Serialize + ?Sized>(
    id: &Value,
    result: &R,
) -> usize {
    counted_json_len(
        &ResultEnvelopeRef {
            jsonrpc: "2.0",
            id,
            result,
        },
        false,
    )
    .saturating_add(1)
}

fn fit_diagnostic_ref(mut message: String, len_of: impl Fn(&str) -> usize) -> String {
    if len_of(&message) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return message;
    }
    let (mut low, mut high) = (0, message.len().min(MAX_MCP_BATCH_RESPONSE_BYTES) + 1);
    while high - low > 1 {
        let mid = (low + high) / 2;
        let cut = crate::extract::floor_char_boundary(&message, mid);
        let mut candidate = String::with_capacity(cut + "…".len());
        candidate.push_str(&message[..cut]);
        candidate.push('…');
        if len_of(&candidate) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            low = mid;
        } else {
            high = mid;
        }
    }
    message.truncate(crate::extract::floor_char_boundary(&message, low));
    message.push('…');
    message
}

async fn write_serialized_line<W: AsyncWrite + Unpin, T: serde::Serialize + ?Sized>(
    writer: &mut W,
    payload: &T,
) -> Result<()> {
    let mut encoded = serde_json::to_vec(payload)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_json_result<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    result: Value,
) -> Result<()> {
    let full = ResultEnvelopeRef {
        jsonrpc: "2.0",
        id: &id,
        result: &result,
    };
    if result["isError"] == true
        && counted_json_len(&full, false).saturating_add(1) > MAX_MCP_BATCH_RESPONSE_BYTES
    {
        let structured = result.get("structuredContent").is_some();
        let mut payload: Value = match result.get("structuredContent") {
            Some(value) => value.clone(),
            None => serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or(""))?,
        };
        if let Some(message) = payload["error"].as_str().map(str::to_owned) {
            let fitted_msg = fit_diagnostic_ref(message, |diagnostic| {
                let mut candidate = payload.clone();
                candidate["error"] = json!(diagnostic);
                serialized_envelope_len_ref(&id, &tool_error(structured, candidate))
            });
            payload["error"] = json!(fitted_msg);
            let fitted_result = tool_error(structured, payload);
            return write_serialized_line(
                writer,
                &ResultEnvelopeRef {
                    jsonrpc: "2.0",
                    id: &id,
                    result: &fitted_result,
                },
            )
            .await;
        }
    }
    write_serialized_line(writer, &full).await
}

async fn write_json_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    code: i64,
    message: impl Into<String>,
) -> Result<()> {
    let fitted = fit_diagnostic_ref(message.into(), |msg| {
        counted_json_len(
            &ErrorEnvelopeRef {
                jsonrpc: "2.0",
                id: &id,
                error: ErrorBodyRef { code, message: msg },
            },
            false,
        )
        .saturating_add(1)
    });
    write_serialized_line(
        writer,
        &ErrorEnvelopeRef {
            jsonrpc: "2.0",
            id: &id,
            error: ErrorBodyRef {
                code,
                message: &fitted,
            },
        },
    )
    .await
}

async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, payload: &Value) -> Result<()> {
    write_serialized_line(writer, payload).await
}

fn require_nonempty_str<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    err: &str,
) -> Result<&'a str, RpcError> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params(err))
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
            let requested = require_nonempty_str(
                params,
                "protocolVersion",
                "protocolVersion must be a non-empty string",
            )?;
            if !params.get("capabilities").is_some_and(Value::is_object) {
                return Err(RpcError::invalid_params("capabilities must be an object"));
            }
            let client = params
                .get("clientInfo")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::invalid_params("clientInfo must be an object"))?;
            let client_name =
                require_nonempty_str(client, "name", "clientInfo.name must be a non-empty string")?;
            if !client.get("version").is_some_and(Value::is_string) {
                return Err(RpcError::invalid_params(
                    "clientInfo.version must be a string",
                ));
            }
            ctx.set_mcp_client_name(client_name.to_string());
            let negotiated = SUPPORTED_PROTOCOLS
                .iter()
                .copied()
                .find(|v| *v == requested)
                .unwrap_or(DEFAULT_PROTOCOL);
            *negotiated_protocol = Some(negotiated);
            let onboarding_pending =
                crate::search::zero_key_search_hint(&ctx.config.state_dir).is_some();
            let instructions = match (
                ctx.config.mcp_profile,
                onboarding_pending,
                ctx.config.mcp_public_only,
            ) {
                (McpProfile::Full, true, false) => concat!(
                    "Use pleb_fetch locally for blocked or empty pages. ",
                    "For batches use requests[] with public URLs and per-item options. Omit top-level url and urls. ",
                    "Use focus for ranked passages, find for literals, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. ",
                    "Trust absence only when certified_absent is true. Use render:\"cef\" for JS (cdp needs --cdp-url/PLEB_CDP_URL). Cite final_url/url, not representation_url. ",
                    "If pleb_status reports search_onboarding.state pending, follow next once. Never ask for API keys in chat. ",
                    "Before pleb_evidence run pleb evidence init <col> --mcp-access read-only (read-write for capture/delete). ",
                    "Read cite:<col>/<id>#<locator>[@start..end].",
                ),
                (McpProfile::Full, false, false) => concat!(
                    "Use pleb_fetch locally for blocked or empty pages. ",
                    "For batches use requests[] with public URLs and per-item options. Omit top-level url and urls. ",
                    "Use focus for ranked passages, find for literals, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. ",
                    "Trust absence only when certified_absent is true. Use render:\"cef\" for JS (cdp needs --cdp-url/PLEB_CDP_URL). Cite final_url/url, not representation_url. ",
                    "Never ask for API keys in chat. Call pleb_status only for diagnostics. ",
                    "Before pleb_evidence run pleb evidence init <col> --mcp-access read-only (read-write for capture/delete). ",
                    "Read cite:<col>/<id>#<locator>[@start..end].",
                ),
                (McpProfile::Full, true, true) => concat!(
                    "Use pleb_fetch locally for blocked or empty pages. ",
                    "For batches use requests[] with public URLs and per-item options. Omit top-level url and urls. ",
                    "Use focus for ranked passages, find for literals, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. ",
                    "Trust absence only when certified_absent is true. Browser rendering (cef/cdp) is disabled in --public-only mode. Cite final_url/url, not representation_url. ",
                    "If pleb_status reports search_onboarding.state pending, follow next once. Never ask for API keys in chat. ",
                    "Before pleb_evidence run pleb evidence init <col> --mcp-access read-only (read-write for capture/delete). ",
                    "Read cite:<col>/<id>#<locator>[@start..end].",
                ),
                (McpProfile::Full, false, true) => concat!(
                    "Use pleb_fetch locally for blocked or empty pages. ",
                    "For batches use requests[] with public URLs and per-item options. Omit top-level url and urls. ",
                    "Use focus for ranked passages, find for literals, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. ",
                    "Trust absence only when certified_absent is true. Browser rendering (cef/cdp) is disabled in --public-only mode. Cite final_url/url, not representation_url. ",
                    "Never ask for API keys in chat. Call pleb_status only for diagnostics. ",
                    "Before pleb_evidence run pleb evidence init <col> --mcp-access read-only (read-write for capture/delete). ",
                    "Read cite:<col>/<id>#<locator>[@start..end].",
                ),
                (McpProfile::Core, true, false) => "pleb fetches web pages locally via Chrome's network stack (Cronet) and offscreen Chromium (CEF). Use pleb_fetch (url, or urls[] to batch <=10 public non-JS URLs) with focus, find, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. Use render:\"cef\" for JS (cdp needs --cdp-url/PLEB_CDP_URL). Cite final_url/url, not representation_url. Use pleb_search for web queries and pleb_status for diagnostics. First session: if pleb_status reports search_onboarding.state pending, follow its next field once; never ask for an API key in chat.",
                (McpProfile::Core, false, false) => "pleb fetches web pages locally via Chrome's network stack (Cronet) and offscreen Chromium (CEF). Use pleb_fetch (url, or urls[] to batch <=10 public non-JS URLs) with focus, find, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. Use render:\"cef\" for JS (cdp needs --cdp-url/PLEB_CDP_URL). Cite final_url/url, not representation_url. Use pleb_search for web queries. Call pleb_status only for diagnostics; never ask for an API key in chat.",
                (McpProfile::Core, true, true) => "pleb fetches web pages locally via Chrome's network stack (Cronet). Use pleb_fetch (url, or urls[] to batch <=10 public non-JS URLs) with focus, find, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. Browser rendering (cef/cdp) is disabled in --public-only mode. Cite final_url/url, not representation_url. Use pleb_search for web queries and pleb_status for diagnostics. First session: if pleb_status reports search_onboarding.state pending, follow its next field once; never ask for an API key in chat.",
                (McpProfile::Core, false, true) => "pleb fetches web pages locally via Chrome's network stack (Cronet). Use pleb_fetch (url, or urls[] to batch <=10 public non-JS URLs) with focus, find, or outline (+find) then sections; pass expected_sha256 on follow-ups for local reuse. Browser rendering (cef/cdp) is disabled in --public-only mode. Cite final_url/url, not representation_url. Use pleb_search for web queries. Call pleb_status only for diagnostics; never ask for an API key in chat.",
            };
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": { "name": "pleb", "version": env!("CARGO_PKG_VERSION") },
                "instructions": format!("{instructions} Page reads return metadata JSON first, then page text. In a batch, block [n/total] is entry n of items or pages.")
            }))
        }
        "tools/list" => Ok(json!({
            "tools": mcp_tool_definitions_for_session(
                ctx.config.mcp_profile,
                ctx.config.cdp_url.is_some(),
            )
        })),
        other => Err(RpcError::method_not_found(other)),
    }
}

fn plan_request(
    ctx: &RuntimeContext,
    params: Option<Value>,
) -> std::result::Result<ToolCall, RpcError> {
    let Some(Value::Object(mut params_obj)) = params else {
        return Err(RpcError::invalid_params(
            "tools/call requires an object params",
        ));
    };
    let name = require_nonempty_str(&params_obj, "name", "missing tool name")?.to_owned();
    let args = match params_obj.remove("arguments") {
        None => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err(RpcError::invalid_params(
                "tool arguments must be a JSON object",
            ))
        }
    };
    plan::plan_tool_call_owned_for_profile(
        ctx.config.mcp_profile,
        &name,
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
    cancel: CancelToken,
    slot_permit: Arc<SlotPermit>,
) -> std::result::Result<Value, RpcError> {
    match call {
        ToolCall::Fetch(plan) => call_fetch(ctx, budget, plan).await,
        ToolCall::Extract { input, plan } => {
            call_extract(ctx, budget.structured, input, *plan, cancel, slot_permit).await
        }
        ToolCall::Search(plan) => {
            if plan.read.is_some() && !budget.structured {
                return Err(RpcError::invalid_params(
                    "read_bytes, focus and outline require a structured MCP protocol (2025-06-18 or newer)",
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
                json!({ "error": format!("{err:#}"), "kind": "status_error", "exit_code": 1 }),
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
        out.push(if matches!(ch, '\n' | '\r') { ' ' } else { ch });
    }
    out
}

pub(super) fn wire_url(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
}

pub(super) fn json_line_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    counted_json_len(value, false).saturating_add(1)
}

pub(super) fn serialized_tool_ok_envelope_len(req_id: &Value, text: &str) -> usize {
    serialized_envelope_len_ref(
        req_id,
        &ToolOkRef {
            content: [TextBlockRef { kind: "text", text }],
            is_error: false,
        },
    )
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
        serialized_envelope_len_ref(self.id, result)
    }

    pub(super) fn fits(self, result: &Value) -> bool {
        self.response_len(result) <= MAX_MCP_BATCH_RESPONSE_BYTES
    }

    pub(super) fn fitting(self, result: Value) -> Option<Value> {
        self.fits(&result).then_some(result)
    }

    pub(super) fn require_fit(self, result: Value) -> Result<Value, RpcError> {
        self.fitting(result).ok_or_else(|| {
            RpcError::invalid_params("mandatory response fields exceed the 256 KiB MCP wire limit")
        })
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
                .filter(|(_, p)| p["configured"] == true)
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
        "Cronet enabled: {} | CEF: {} | PDF worker: {} | CDP configured: {} | Search providers: {}{evidence_part} | Daemon: {daemon}",
        status["cronet_enabled"],
        status["cef_renderer"]["status"].as_str().unwrap_or_default(),
        status["pdf_sandbox"]["worker_status"].as_str().unwrap_or("unknown"),
        status["cdp_renderer"]["configured"],
        if configured_providers.is_empty() {
            "none (duckduckgo fallback)"
        } else {
            &configured_providers
        },
    );
    budget.require_fit(budget.success(summary, || status))
}

fn mcp_client_hint(
    client_name: Option<&str>,
    profile: McpProfile,
    has_exposed_evidence: bool,
) -> Option<&'static str> {
    let name = client_name?.trim().to_ascii_lowercase();
    if name.contains("claude") {
        Some(match profile {
            McpProfile::Full => "Claude Code defers MCP tools behind ToolSearch; run `pleb setup --target claude` for WebFetch/WebSearch hooks, `--allow-read-tools` to pre-allow read-only pleb_* tools (never pleb_evidence), or `--profile core` for a compact 3-tool catalog.",
            McpProfile::Core => "Claude Code defers MCP tools behind ToolSearch; run `pleb setup --target claude --profile core --allow-read-tools` to pre-allow all 3 read-only core tools.",
        })
    } else if name.contains("codex") {
        Some(match (profile, has_exposed_evidence) {
            (McpProfile::Full, true) => "Read-only pleb_* tools (including pleb_fetch) advertise readOnlyHint=true for Codex; for non-interactive pleb_evidence calls add `[mcp_servers.pleb.tools.pleb_evidence]` `approval_mode = \"approve\"` in config.toml (avoid blanket server approval), or use `--profile core` when evidence is unneeded.",
            (McpProfile::Full, false) => "All read-only pleb_* tools (including pleb_fetch) advertise readOnlyHint=true for Codex; use `--profile core` for a compact 3-tool catalog (<4 KiB) without pleb_evidence.",
            (McpProfile::Core, _) => "Running `--profile core`: all 3 exposed tools (pleb_fetch, pleb_search, pleb_status) advertise readOnlyHint=true for Codex.",
        })
    } else if name.contains("antigravity") || name == "agy" {
        Some("Antigravity supports `pleb setup --target antigravity` (MCP, skill, and search_web hook) and opt-in `--allow-read-tools` for narrow `mcp(pleb/pleb_*)` allow rules (never pleb_evidence).")
    } else if name.contains("cursor") && profile == McpProfile::Full {
        Some("All read-only pleb_* tools advertise readOnlyHint=true; pass `pleb setup --target cursor --profile core` for a compact 3-tool catalog.")
    } else {
        None
    }
}

async fn build_mcp_status(ctx: &RuntimeContext) -> Result<Value> {
    let config = ctx.config.clone();
    let state_dir = config.state_dir.clone();
    let profile = config.mcp_profile;
    let client_name = ctx.mcp_client_name();
    let cdp_url = ctx
        .configured_cdp_url()
        .map(|u| crate::transport::cdp::sanitize_cdp_url_for_display(&u));
    let prefer_cdp = ctx.config.prefer_cdp;
    let probe_task = ctx.spawn_blocking_tracked(move || probe_runtime_status(&config));
    let (daemon_status, pdf_sandbox) = tokio::join!(
        crate::daemon::daemon_status_json(&state_dir),
        crate::extract::pdf::measure_pdf_worker_sandbox(
            ctx.config.pdf_worker_executable.as_deref()
        ),
    );
    let probe = probe_task
        .await
        .map_err(|err| anyhow::anyhow!("status probe task failed: {err}"))??;

    let mut payload = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build_id": crate::daemon::BUILD_ID,
        "cronet_enabled": cfg!(feature = "cronet"),
        "cef_renderer": probe.cef_probe.to_status(),
        "pdf_sandbox": pdf_sandbox,
        "cdp_renderer": { "configured": cdp_url.is_some(), "url": cdp_url, "prefer_cdp": prefer_cdp },
        "daemon": daemon_status,
        "state_dir": state_dir.display().to_string(),
        "page_cache": probe.page_cache,
        "search_providers": probe.search_providers,
        "search_onboarding": probe.search_onboarding,
        "agent_identity": probe.agent_identity,
    });
    let has_exposed_evidence = !probe.evidence_collections.is_empty();
    if !probe.docs_index_cache.is_empty() {
        payload["docs_index_cache"] = json!(probe.docs_index_cache);
    }
    if has_exposed_evidence {
        payload["evidence_collections"] = json!(probe.evidence_collections);
    }
    if let Some(hint) = mcp_client_hint(client_name.as_deref(), profile, has_exposed_evidence) {
        payload["client_hint"] = json!(hint);
    }
    Ok(payload)
}

pub(super) fn tool_ok(text: String) -> Value {
    tool_success(text, None)
}

pub(super) fn tool_success(text: String, structured: Option<Value>) -> Value {
    let mut result = json!({ "content": [{ "type": "text", "text": text }], "isError": false });
    if let Some(structured) = structured {
        result["structuredContent"] = structured;
    }
    result
}

pub(super) fn tool_structured_only(structured: Value) -> Value {
    json!({ "content": [], "isError": false, "structuredContent": structured })
}

/// Never sets `structuredContent` alongside page text blocks (MCP clients hide `content` when both exist).
pub(super) fn tool_pages(metadata: &Value, pages: Vec<String>) -> Value {
    let content: Vec<Value> = std::iter::once(metadata.to_string())
        .chain(pages.into_iter().filter(|page| !page.is_empty()))
        .map(|text| json!({ "type": "text", "text": text }))
        .collect();
    json!({ "content": content, "isError": false })
}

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
        let hint = payload["hint"]
            .as_str()
            .map_or_else(
                || crate::fetch::recovery_hint(payload["kind"].as_str().unwrap_or_default()),
                |h| h,
            )
            .to_owned();
        payload["hint"] = json!(hint);
        let text = format!(
            "{}: {} {hint}",
            payload["kind"].as_str().unwrap_or("error"),
            payload["error"].as_str().unwrap_or_default()
        );
        return json!({
            "content": [{ "type": "text", "text": text }],
            "isError": true,
            "structuredContent": payload
        });
    }
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

pub(super) fn tool_error_from_fetch_with_context(
    structured: bool,
    err: &FetchError,
    ctx: crate::fetch::ErrorAdviceContext,
) -> Value {
    tool_error_from_fetch_with_context_and_hint(structured, err, ctx, None)
}

pub(super) fn tool_error_from_fetch_with_context_and_hint(
    structured: bool,
    err: &FetchError,
    ctx: crate::fetch::ErrorAdviceContext,
    override_hint: Option<String>,
) -> Value {
    let mut payload = json!({
        "error": err.to_string(),
        "kind": err.kind(),
        "exit_code": err.exit_code(),
    });
    set_optional(&mut payload, "block_reason", err.block_reason());
    set_optional(&mut payload, "saved_file", err.saved_file());
    set_optional(
        &mut payload,
        "hint",
        override_hint
            .or_else(|| crate::fetch::fetch_error_hint_for_context(err, ctx).map(str::to_owned)),
    );
    tool_error(structured, payload)
}

#[cfg(test)]
pub(super) fn tool_error_from_fetch(structured: bool, err: &FetchError) -> Value {
    tool_error_from_fetch_with_context(
        structured,
        err,
        crate::fetch::ErrorAdviceContext::McpFetch { public_only: false },
    )
}
