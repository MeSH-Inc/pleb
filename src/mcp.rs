use anyhow::Result;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::Read;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::arguments::evidence::{CollectionByteLimit, EvidenceSearchLimit};
use crate::arguments::extract::{ExtractArguments, ExtractPlan};
use crate::arguments::fetch::{
    public_batch_exclusions, BatchItemArguments, FetchArguments, FetchPlan,
};
use crate::arguments::search::{SearchArguments, SearchPlan};
use crate::arguments::traversal::{CrawlArguments, CrawlPlan, MapArguments, MapPlan};
use crate::arguments::{
    is_absent, parse_group, reject_unknown_keys, remove_absent, ArgumentError, ByteCount,
    ByteOffset, HttpUrl, NonblankString, Parameter, Sha256Digest, Surface, ValidationContext,
};
use crate::context::RuntimeContext;
use crate::crawl::{self, PublicCrawlRequest, PublicMapRequest};
use crate::evidence::diff::{diff_evidence_with_access, DiffReference, DiffTarget};
use crate::evidence::ops::{self, CaptureOutput, DeleteOutput, ReadOutput};
use crate::evidence::search::search_evidence_collection_with_access;
use crate::evidence::{CitationHandle, CollectionName, EvidenceError, McpAccess, SnapshotId};
use crate::extract::OutputFormat;
use crate::fetch::{
    self, BatchItemFailure, BatchItemResult, BatchItemSuccess, ContentOutcome, FetchError,
    FetchOptions, PublicFetchRequest, PublicRequestError,
};
use crate::policy::{RenderMode, ResourcePolicy};
use crate::schema::{mcp_input_property_keys, mcp_tool_definitions, SchemaOperation};
use crate::search;
use crate::transport::cef;

const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MCP_BATCH_RESPONSE_BYTES: usize = 256 * 1024;
/// Content byte budget of a public batch item without `max_bytes`.
const DEFAULT_MCP_BATCH_ITEM_BYTES: usize = 12_000;
/// Content bytes a public batch delivers across all items.
const MAX_MCP_BATCH_CONTENT_BYTES: usize = 120_000;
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

enum McpLine {
    Eof,
    Line(String),
    Oversized,
    InvalidUtf8,
}

async fn read_mcp_line_recoverable<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<McpLine> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if oversized {
                return Ok(McpLine::Oversized);
            }
            if buf.is_empty() {
                return Ok(McpLine::Eof);
            }
            break;
        }
        if let Some(nl_pos) = chunk.iter().position(|&b| b == b'\n') {
            if !oversized && buf.len() + nl_pos <= max_bytes {
                buf.extend_from_slice(&chunk[..nl_pos]);
            } else {
                oversized = true;
            }
            reader.consume(nl_pos + 1);
            if oversized {
                return Ok(McpLine::Oversized);
            }
            break;
        }
        let consumed = chunk.len();
        if !oversized && buf.len() + consumed <= max_bytes {
            buf.extend_from_slice(chunk);
        } else {
            oversized = true;
            buf.clear();
        }
        reader.consume(consumed);
    }

    while buf.last() == Some(&b'\r') {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(line) => Ok(McpLine::Line(line)),
        Err(_) => Ok(McpLine::InvalidUtf8),
    }
}

pub async fn serve_stdio(ctx: Arc<RuntimeContext>) -> Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve_io(ctx, stdin, stdout).await
}

pub async fn serve_io<R, W>(ctx: Arc<RuntimeContext>, mut reader: R, mut writer: W) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Initialize validation tables before handling any request. The descriptor
    // cache uses the same typed schemas when discovery is requested.
    mcp_input_property_keys(SchemaOperation::Fetch);
    public_batch_exclusions();
    BatchItemArguments::override_names();
    let mut negotiated_protocol = None;
    loop {
        let line = match read_mcp_line_recoverable(&mut reader, MAX_MCP_LINE_BYTES).await? {
            McpLine::Eof => break,
            McpLine::Oversized => {
                write_json_error(
                    &mut writer,
                    Value::Null,
                    -32600,
                    format!("invalid request: message exceeded {MAX_MCP_LINE_BYTES} byte limit"),
                )
                .await?;
                continue;
            }
            McpLine::InvalidUtf8 => {
                write_json_error(
                    &mut writer,
                    Value::Null,
                    -32700,
                    "parse error: input line is not valid UTF-8",
                )
                .await?;
                continue;
            }
            McpLine::Line(line) => line,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_json_error(
                    &mut writer,
                    Value::Null,
                    -32700,
                    format!("parse error: {err}"),
                )
                .await?;
                continue;
            }
        };

        let Some(obj) = req.as_object() else {
            write_json_error(
                &mut writer,
                Value::Null,
                -32600,
                "invalid request: expected JSON object",
            )
            .await?;
            continue;
        };

        const MAX_MCP_ID_BYTES: usize = 1024;
        let id = obj.get("id").cloned();
        if let Some(ref req_id) = id {
            let id_len = serde_json::to_string(req_id).map_or(usize::MAX, |s| s.len());
            if id_len > MAX_MCP_ID_BYTES {
                write_json_error(
                    &mut writer,
                    Value::Null,
                    -32600,
                    format!("invalid request: 'id' exceeds {MAX_MCP_ID_BYTES} byte limit"),
                )
                .await?;
                continue;
            }
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            if let Some(req_id) = id {
                write_json_error(
                    &mut writer,
                    req_id,
                    -32600,
                    "invalid request: missing string method",
                )
                .await?;
            }
            continue;
        };

        if id.is_none() || method.starts_with("notifications/") {
            continue;
        }
        let req_id = id.expect("checked id.is_some()");
        let params = obj.get("params");

        match dispatch_method(&ctx, &req_id, method, params, &mut negotiated_protocol).await {
            Ok(result) => write_json_result(&mut writer, req_id, result).await?,
            Err(rpc_err) => {
                write_json_error(&mut writer, req_id, rpc_err.code, rpc_err.message).await?;
            }
        }
    }

    Ok(())
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn invalid_params(msg: impl Into<String>) -> Self {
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

async fn write_json_result<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    result: Value,
) -> Result<()> {
    let envelope = |result: &Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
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

async fn dispatch_method(
    ctx: &Arc<RuntimeContext>,
    req_id: &Value,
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
            if !client
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
            {
                return Err(RpcError::invalid_params(
                    "clientInfo.name must be a non-empty string",
                ));
            }
            if !client.get("version").is_some_and(Value::is_string) {
                return Err(RpcError::invalid_params(
                    "clientInfo.version must be a string",
                ));
            }
            let negotiated = SUPPORTED_PROTOCOLS
                .iter()
                .copied()
                .find(|version| *version == requested)
                .unwrap_or(DEFAULT_PROTOCOL);
            *negotiated_protocol = Some(negotiated);
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "pleb",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": "pleb fetches web pages locally via Chrome's network stack (Cronet) and offscreen Chromium (CEF) to resolve datacenter-IP and bot-User-Agent 403 blocks cleanly. Use pleb_fetch whenever a remote fetch is blocked or returns an empty JS shell. For batch pleb_fetch use requests[] with a public url and optional overrides per item, without top-level url or urls. Use pleb_extract offline, pleb_search for queries, pleb_map for URLs, pleb_crawl for pages and pleb_status for diagnostics. Before pleb_evidence run pleb evidence init <col> --mcp-access read-only or read-write (required for capture/delete). Read cite:<col>/<id>#<locator>[@start..end]."
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tool_definitions() })),
        "tools/call" => {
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
            call_tool(
                ctx,
                WireBudget {
                    id: req_id,
                    structured: emits_structured_content(*negotiated_protocol),
                },
                name,
                args,
            )
            .await
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

async fn call_tool(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    name: &str,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let call = plan_tool_call(name, args, &ValidationContext::new(&ctx.config))
        .map_err(|error| RpcError::invalid_params(error.to_string()))?;
    match call {
        ToolCall::Fetch(plan) => call_fetch(ctx, budget, plan).await,
        ToolCall::Extract { input, plan } => {
            call_extract(ctx, budget.structured, input, plan).await
        }
        ToolCall::Search(plan) => call_search(ctx, budget, plan).await,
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
        ToolCall::Evidence(arguments) => Ok(call_evidence(ctx, budget, *arguments)
            .await
            .unwrap_or_else(|error| evidence_tool_error(budget, &error))),
    }
}

/// A `tools/call` whose arguments passed parsing and every argument rule.
pub enum ToolCall {
    Fetch(FetchToolPlan),
    Extract {
        input: ExtractInputArguments,
        plan: ExtractPlan,
    },
    Search(SearchPlan),
    Crawl(CrawlPlan),
    Map(MapPlan),
    Status,
    Evidence(Box<EvidenceToolArguments>),
}

/// Why a `tools/call` was rejected before any work started; answered with `-32602`.
#[derive(Debug)]
pub enum ToolCallError {
    UnknownTool(String),
    Arguments {
        surface: Surface,
        error: ArgumentError,
    },
    /// `pleb_evidence` arguments rejected by its action contract, with the rendered message.
    Evidence(String),
}

impl std::fmt::Display for ToolCallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownTool(name) => write!(formatter, "unknown tool: {name}"),
            Self::Arguments { surface, error } => formatter.write_str(&error.render(*surface)),
            Self::Evidence(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ToolCallError {}

/// Parses and validates the arguments of tool `name` without touching the runtime: unknown
/// keys, value types, target and batch shape, and the operation's shared rules.
pub fn plan_tool_call(
    name: &str,
    arguments: &serde_json::Map<String, Value>,
    context: &ValidationContext,
) -> std::result::Result<ToolCall, ToolCallError> {
    use SchemaOperation::*;
    let (operation, surface) = match name {
        "pleb_fetch" => (Fetch, Surface::McpFetch),
        "pleb_extract" => (Extract, Surface::McpExtract),
        "pleb_search" => (Search, Surface::McpSearch),
        "pleb_crawl" => (Crawl, Surface::McpCrawl),
        "pleb_map" => (Map, Surface::McpMap),
        "pleb_status" => (Status, Surface::McpStatus),
        "pleb_evidence" => {
            reject_unknown_keys(arguments, mcp_input_property_keys(Evidence))
                .map_err(invalid_evidence_arguments)?;
            EvidenceActionContract::validate_arguments(arguments)?;
            let mut normalized = arguments.clone();
            remove_absent(&mut normalized);
            let evidence: EvidenceToolArguments =
                parse_group(&normalized).map_err(invalid_evidence_arguments)?;
            evidence.validate_diff_operands()?;
            return Ok(ToolCall::Evidence(Box::new(evidence)));
        }
        _ => return Err(ToolCallError::UnknownTool(name.to_owned())),
    };
    let mut arguments = arguments.clone();
    remove_absent(&mut arguments);
    let arguments = &arguments;
    let plan = || {
        reject_unknown_keys(arguments, mcp_input_property_keys(operation))?;
        Ok(match operation {
            Fetch => ToolCall::Fetch(FetchToolArguments::validate(arguments, context)?),
            Extract => {
                let input: ExtractInputArguments = parse_group(arguments)?;
                let plan = ExtractArguments::from_map(arguments)?.validate()?;
                if input.content.is_some() == input.artifact_path.is_some() {
                    return Err(ArgumentError::rule(
                        "provide exactly one of {0} or {1}",
                        [
                            Parameter::named("content"),
                            Parameter::named("artifact_path"),
                        ],
                    ));
                }
                ToolCall::Extract { input, plan }
            }
            Search => ToolCall::Search(parse_group::<SearchArguments>(arguments)?.plan()),
            Crawl => ToolCall::Crawl(parse_group::<CrawlArguments>(arguments)?.plan()),
            Map => ToolCall::Map(parse_group::<MapArguments>(arguments)?.plan()),
            Status => ToolCall::Status,
            All | Evidence => unreachable!("evidence is planned before the shared rules"),
        })
    };
    plan().map_err(|error| ToolCallError::Arguments { surface, error })
}

/// Fetch URL(s).
///
/// Pass exactly one of `url`, `urls` or `requests`; `url` may be omitted with `no_navigate`.
#[derive(JsonSchema)]
pub struct FetchToolArguments {
    #[schemars(flatten)]
    pub target: FetchTargetArguments,
    #[schemars(flatten)]
    pub fetch: FetchArguments,
}

/// Extract offline.
///
/// Pass exactly one of `content` or `artifact_path`.
#[derive(JsonSchema)]
pub struct ExtractToolArguments {
    #[schemars(flatten)]
    pub input: ExtractInputArguments,
    #[schemars(flatten)]
    pub extract: ExtractArguments,
}

/// Web search.
#[derive(JsonSchema)]
pub struct SearchToolArguments {
    #[schemars(flatten)]
    pub search: SearchArguments,
}

/// Crawl same-origin pages.
#[derive(JsonSchema)]
pub struct CrawlToolArguments {
    #[schemars(flatten)]
    pub crawl: CrawlArguments,
}

/// Map site URLs.
#[derive(JsonSchema)]
pub struct MapToolArguments {
    #[schemars(flatten)]
    pub map: MapArguments,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceActionKind {
    Capture,
    Outline,
    Read,
    Search,
    Diff,
    List,
    Delete,
}

/// Manage evidence.
///
/// Collections grant MCP read or write access. Capture acquires a fresh public
/// representation, while all other actions operate on local snapshots.
#[derive(Deserialize, JsonSchema)]
pub struct EvidenceToolArguments {
    /// Action.
    action: EvidenceActionKind,
    /// Needs --mcp-access.
    collection: Option<CollectionName>,
    /// URL.
    url: Option<HttpUrl>,
    /// SHA-256.
    ///
    /// SHA-256 of the acquired source bytes for capture.
    expected_sha256: Option<Sha256Digest>,
    /// Quota.
    ///
    /// Verify the existing collection byte limit.
    max_collection_bytes: Option<CollectionByteLimit>,
    /// cite:col/id#locator[@start..end]
    citation: Option<CitationHandle>,
    /// Local passages.
    query: Option<NonblankString>,
    /// Limit.
    ///
    /// Maximum matching passages or outline units (default 8).
    #[serde(default)]
    limit: EvidenceSearchLimit,
    /// cite: or col/id.
    ///
    /// Left diff operand; both operands must be citations or both must be collection/snapshot IDs.
    left: Option<DiffReference>,
    /// Like left.
    ///
    /// Right diff operand; both operands must be citations or both must be collection/snapshot IDs.
    right: Option<DiffReference>,
    /// Snapshot.
    ///
    /// Snapshot ID (`ev_<16-hex>`).
    snapshot_id: Option<SnapshotId>,
    /// Offset.
    ///
    /// Start byte offset within the cited passage or unit offset for outline.
    #[serde(default)]
    offset: ByteOffset,
    /// Cap.
    ///
    /// Maximum bytes for the passage, each search snippet, or the combined line diff.
    max_bytes: Option<ByteCount>,
    /// Verify.
    ///
    /// Also verify the original acquired source blob against `acquired_sha256`.
    #[serde(default)]
    verify_blob: bool,
    /// Re-extract.
    ///
    /// Project both verified raw blobs again using the current extractor without mutating disk.
    #[serde(default)]
    reextract: bool,
}

pub(crate) struct EvidenceActionContract {
    pub action: EvidenceActionKind,
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
}

impl EvidenceActionContract {
    pub const CASES: [Self; 8] = {
        use EvidenceActionKind::*;
        [
            Self {
                action: Capture,
                required: &["collection", "url"],
                optional: &["expected_sha256", "max_collection_bytes"],
            },
            Self {
                action: Read,
                required: &["citation"],
                optional: &["offset", "max_bytes", "verify_blob"],
            },
            Self {
                action: Search,
                required: &["collection", "query"],
                optional: &["limit", "max_bytes"],
            },
            Self {
                action: Diff,
                required: &["left", "right"],
                optional: &["reextract", "max_bytes"],
            },
            Self {
                action: Diff,
                required: &["collection", "url"],
                optional: &["reextract", "max_bytes"],
            },
            Self {
                action: Outline,
                required: &["collection", "snapshot_id"],
                optional: &["offset", "limit"],
            },
            Self {
                action: List,
                required: &[],
                optional: &["collection"],
            },
            Self {
                action: Delete,
                required: &["collection", "snapshot_id"],
                optional: &[],
            },
        ]
    };
    pub fn allows(&self, key: &str) -> bool {
        key == "action" || self.required.contains(&key) || self.optional.contains(&key)
    }

    pub fn allows_disabled_flag(&self, key: &str) -> bool {
        self.action == EvidenceActionKind::Capture && matches!(key, "verify_blob" | "reextract")
    }

    pub fn is_diff_pair(&self) -> bool {
        self.action == EvidenceActionKind::Diff && self.required.contains(&"left")
    }
    fn validate_arguments(arguments: &serde_json::Map<String, Value>) -> Result<(), ToolCallError> {
        #[derive(Deserialize)]
        struct ActionArgument {
            action: EvidenceActionKind,
        }

        let ActionArgument { action } =
            parse_group(arguments).map_err(invalid_evidence_arguments)?;
        if Self::CASES.iter().any(|contract| {
            contract.action == action
                && contract
                    .required
                    .iter()
                    .all(|&key| arguments.get(key).is_some_and(|value| !is_absent(value)))
                && arguments.iter().all(|(key, value)| {
                    contract.allows(key) || (contract.allows_disabled_flag(key) && value == false)
                })
        }) {
            Ok(())
        } else {
            Err(ToolCallError::Evidence(
                "missing or forbidden arguments for evidence action".to_owned(),
            ))
        }
    }
}

impl EvidenceToolArguments {
    fn validate_diff_operands(&self) -> Result<(), ToolCallError> {
        if let (Some(left), Some(right)) = (&self.left, &self.right) {
            if matches!(left, DiffReference::Citation(_))
                != matches!(right, DiffReference::Citation(_))
            {
                return Err(ToolCallError::Evidence(
                    "diff requires two citations or two snapshot references".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Target parameters of MCP `pleb_fetch`; exactly one is given unless `no_navigate` is set.
#[derive(Deserialize, JsonSchema, Default)]
#[serde(default)]
pub struct FetchTargetArguments {
    /// HTTP(S) URL.
    pub url: Option<HttpUrl>,
    /// Public URL batch.
    #[schemars(length(min = 1, max = MAX_MCP_BATCH_URLS))]
    pub urls: Vec<HttpUrl>,
    /// Per-URL public batch.
    #[schemars(with = "Vec<BatchItemArguments>", length(min = 1, max = MAX_MCP_BATCH_URLS))]
    pub requests: Vec<Value>,
}

/// Content byte budget of one of `item_count` public batch items.
fn batch_item_max_bytes(requested: Option<usize>, item_count: usize) -> usize {
    requested
        .unwrap_or(DEFAULT_MCP_BATCH_ITEM_BYTES)
        .min(MAX_MCP_BATCH_CONTENT_BYTES / item_count)
}

const _: () = assert!(MAX_MCP_BATCH_URLS == 10, "update the batch-size message");

/// Validated `pleb_fetch` arguments; URL authority is checked when the requests are built.
#[derive(Clone, Debug)]
pub enum FetchToolPlan {
    /// One navigated document, or the configured CDP tab read in place.
    Document {
        url: Option<HttpUrl>,
        plan: Box<FetchPlan>,
    },
    /// A public batch from `urls` or `requests`, each item with its content budget applied.
    Batch {
        items: Vec<BatchItemPlan>,
        format: OutputFormat,
    },
}

/// One item of a public batch.
#[derive(Clone, Debug)]
pub struct BatchItemPlan {
    pub url: HttpUrl,
    /// The parameter that named the URL, as `urls[2]` or `requests[2].url`.
    pub parameter: String,
    pub plan: FetchPlan,
}

impl FetchToolArguments {
    /// Applies the target and public-batch rules of `pleb_fetch` and the shared fetch rules.
    pub fn validate(
        arguments: &serde_json::Map<String, Value>,
        context: &ValidationContext,
    ) -> std::result::Result<FetchToolPlan, ArgumentError> {
        let target: FetchTargetArguments = parse_group(arguments)?;
        let shared = FetchArguments::from_map(arguments)?;
        let named = Parameter::named;
        let batch_parameter = match (target.urls.is_empty(), target.requests.is_empty()) {
            (true, true) => None,
            (false, true) => Some("urls"),
            (true, false) => Some("requests"),
            (false, false) => {
                return Err(ArgumentError::rule(
                    "{0} and {1} are mutually exclusive",
                    [named("urls"), named("requests")],
                ))
            }
        };
        let Some(batch_parameter) = batch_parameter else {
            if target.url.is_none() && !shared.document.no_navigate {
                return Err(ArgumentError::rule(
                    "missing required parameter {0}, {1}, or {2}",
                    [named("url"), named("urls"), named("requests")],
                ));
            }
            return Ok(FetchToolPlan::Document {
                url: target.url,
                plan: Box::new(shared.validate(context)?),
            });
        };
        if target.url.is_some() {
            return Err(ArgumentError::rule(
                "{0} and {1} are mutually exclusive",
                [named("url"), named(batch_parameter)],
            ));
        }
        if shared.document.no_navigate {
            return Err(ArgumentError::rule(
                "{0} cannot be combined with {1}",
                [named(batch_parameter), named("no_navigate")],
            ));
        }
        let item_count = target.urls.len().max(target.requests.len());
        if item_count > MAX_MCP_BATCH_URLS {
            return Err(ArgumentError::rule(
                "{0} accepts at most 10 items",
                [named(batch_parameter)],
            ));
        }
        if let Some(key) = public_batch_exclusions()
            .iter()
            .find(|key| arguments.contains_key(key.as_str()))
        {
            return Err(ArgumentError::rule(
                "public batches forbid {0}",
                [Parameter::named(key)],
            ));
        }
        let budgeted = |mut plan: FetchPlan| {
            check_public_options(&plan.options)?;
            plan.options.extract.max_bytes = Some(batch_item_max_bytes(
                plan.options.extract.max_bytes,
                item_count,
            ));
            Ok(plan)
        };
        let format = shared.document.format;
        let items = if target.requests.is_empty() {
            if arguments.contains_key("expected_sha256") {
                return Err(ArgumentError::rule(
                    "{0} cannot be combined with {1}; use {2} for per-item digests",
                    [named("expected_sha256"), named("urls"), named("requests")],
                ));
            }
            let plan = budgeted(shared.validate(context)?)?;
            target
                .urls
                .into_iter()
                .enumerate()
                .map(|(index, url)| BatchItemPlan {
                    url,
                    parameter: format!("urls[{index}]"),
                    plan: plan.clone(),
                })
                .collect()
        } else {
            // A shared offset would slice items whose own selection forbids it.
            if let Some(key) = BatchItemArguments::override_names()
                .iter()
                .map(String::as_str)
                .chain(["offset"])
                .find(|key| arguments.contains_key(*key))
            {
                return Err(ArgumentError::rule(
                    "{0} cannot be combined with top-level {1}",
                    [named("requests"), Parameter::named(key)],
                ));
            }
            target
                .requests
                .into_iter()
                .enumerate()
                .map(|(index, item)| {
                    let item = BatchItemArguments::from_value(index, item)?;
                    let plan = item
                        .fetch_arguments(&shared)
                        .validate(context)
                        .and_then(budgeted)
                        .map_err(|error| error.within(&format!("requests[{index}]")))?;
                    Ok(BatchItemPlan {
                        url: item.target.url,
                        parameter: format!("requests[{index}].url"),
                        plan,
                    })
                })
                .collect::<std::result::Result<_, ArgumentError>>()?
        };
        Ok(FetchToolPlan::Batch { items, format })
    }
}

/// Options a public batch item permits beyond the shared fetch rules: network-only
/// acquisition of a text format with at most a resource manifest.
fn check_public_options(options: &FetchOptions) -> std::result::Result<(), ArgumentError> {
    if options.extract.format == OutputFormat::Axtree {
        return Err(ArgumentError::rule(
            "public batches forbid {0}",
            [Parameter::set_to("format", "axtree")],
        ));
    }
    if matches!(options.render, RenderMode::Cef | RenderMode::Cdp) {
        return Err(ArgumentError::rule(
            "public batches require {0} or {1}",
            [
                Parameter::set_to("render", "auto"),
                Parameter::set_to("render", "cronet"),
            ],
        ));
    }
    if !matches!(
        options.resources,
        ResourcePolicy::None | ResourcePolicy::Manifest
    ) {
        return Err(ArgumentError::rule(
            "public batches permit only {0} or {1}",
            [
                Parameter::set_to("resources", "none"),
                Parameter::set_to("resources", "manifest"),
            ],
        ));
    }
    Ok(())
}

async fn call_fetch(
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
                        extract.focus.is_some() || extract.outline || !extract.sections.is_empty(),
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
    let tools = opts.tools;
    let has_stage_request = !opts.stage_resources.is_empty();
    let url = url.map(|url| url.to_string());

    opts.extract.max_bytes =
        document_max_bytes(opts.extract.max_bytes, opts.extract.focus.is_some());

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
        Ok(res) => {
            let next_offset = visible_offset(res.next_offset, res.slice_origin, metadata_only);
            let bounded = if budget.structured {
                let mut metadata = serde_json::to_value(fetch::FetchMetadataOutput::from(&res))
                    .expect("fetch metadata is serializable");
                metadata["cached"] = json!(res.cached);
                set_optional(&mut metadata, "next_offset", next_offset);
                Some(bound_document_metadata(metadata)?)
            } else {
                None
            };
            let mut lines = Vec::new();
            if let Some(title) = bounded
                .as_ref()
                .map_or(res.title.as_deref(), |metadata| metadata["title"].as_str())
            {
                lines.push(format!("Title: {title}"));
            }
            let published_date = bounded
                .as_ref()
                .map_or(res.published_date.as_deref(), |metadata| {
                    metadata["published_date"].as_str()
                });
            let author = bounded.as_ref().map_or(res.author.as_deref(), |metadata| {
                metadata["author"].as_str()
            });
            if let Some(provenance) = crate::extract::format_provenance_line(published_date, author)
            {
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
            if let Some(cue) = opts.extract.sections_cue(
                res.pre_slice_sections.as_ref(),
                &res.content,
                Surface::McpFetch,
            ) {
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
                if tools == crate::policy::ToolPolicy::None {
                    &res.tools
                } else {
                    &[]
                },
                &res.ui_gates,
                Surface::McpFetch,
            );
            if let Some(staged) = fetch::format_staged_resources_line(&res.resources) {
                lines.push(staged);
            }
            if let Some(warning) = bounded.as_ref().map_or(res.warning.as_deref(), |metadata| {
                metadata["warning"].as_str()
            }) {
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
            Ok(tool_success(text, bounded))
        }
        Err(err) => Ok(tool_error_from_fetch(budget.structured, &err)),
    }
}

fn append_discovery_cues(
    lines: &mut Vec<String>,
    in_dom_rescue: crate::extract::InDomRescue,
    resources: &[crate::extract::ResourceDescriptor],
    tools: &[crate::extract::WebMcpToolDescriptor],
    ui_gates: &[crate::extract::UiGateDescriptor],
    surface: Surface,
) {
    lines.extend(
        [
            fetch::format_resource_cue(resources, surface),
            crate::extract::format_webmcp_cue(tools, surface),
            crate::extract::format_ui_gates_cue(ui_gates, in_dom_rescue, surface),
        ]
        .into_iter()
        .flatten(),
    );
}

fn clamp_meta_field(raw: &str, max_chars: usize) -> String {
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

fn wire_url(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
}

fn json_line_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len() + 1)
}

fn serialized_tool_ok_envelope_len(req_id: &Value, text: &str) -> usize {
    json_line_len(&json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": tool_ok(text.to_string()),
    }))
}

#[derive(Clone, Copy)]
struct WireBudget<'a> {
    id: &'a Value,
    structured: bool,
}

impl WireBudget<'_> {
    fn success(self, text: String, metadata: impl FnOnce() -> Value) -> Value {
        tool_success(text, self.structured.then(metadata))
    }

    fn response_len(self, result: &Value) -> usize {
        json_line_len(&json!({"jsonrpc": "2.0", "id": self.id, "result": result}))
    }

    fn fits(self, result: &Value) -> bool {
        self.response_len(result) <= MAX_MCP_BATCH_RESPONSE_BYTES
    }

    fn fitting(self, result: Value) -> Option<Value> {
        self.fits(&result).then_some(result)
    }

    fn require_fit(self, result: Value) -> Result<Value, RpcError> {
        if self.fits(&result) {
            Ok(result)
        } else {
            Err(RpcError::invalid_params(
                "mandatory response fields exceed the 256 KiB MCP wire limit",
            ))
        }
    }

    fn fit_prefix(self, maximum: usize, candidate: impl Fn(usize) -> Value) -> Value {
        fit_response_prefix(maximum, &candidate, |result| self.fits(result))
            .unwrap_or_else(|| candidate(0))
    }
}

const DISCOVERY_FIELDS: [(&str, &str); 3] = [
    ("resources", "omitted_resources"),
    ("tools", "omitted_tools"),
    ("ui_gates", "omitted_ui_gates"),
];

fn set_optional(object: &mut Value, key: &str, value: Option<impl serde::Serialize>) {
    if let Some(value) = value {
        object[key] = json!(value);
    } else {
        object.as_object_mut().expect("JSON object").remove(key);
    }
}

fn set_omission(object: &mut Value, key: &str, count: usize) {
    set_optional(object, key, (count > 0).then_some(count));
}

fn discovery_count(object: &Value) -> usize {
    DISCOVERY_FIELDS
        .iter()
        .map(|(field, _)| object[field].as_array().map_or(0, Vec::len))
        .sum()
}

fn retain_discovery(object: &mut Value, remaining: &mut usize) {
    for (field, omission) in DISCOVERY_FIELDS {
        if object.get(field).is_none() {
            object[field] = json!([]);
        }
        let entries = object[field].as_array_mut().expect("discovery array");
        let retained = entries.len().min(*remaining);
        let omitted = entries.len() - retained;
        entries.truncate(retained);
        *remaining -= retained;
        set_omission(object, omission, omitted);
    }
}

fn trim_document_headers(metadata: &mut Value) {
    let mut omitted = 0;
    for field in [
        "representation_url",
        "author",
        "published_date",
        "warning",
        "sections",
    ] {
        omitted += usize::from(metadata.as_object_mut().unwrap().remove(field).is_some());
    }
    if metadata.get("final_url").is_none() {
        omitted += usize::from(metadata.as_object_mut().unwrap().remove("url").is_some());
    }
    for field in ["title", "content_type"] {
        // Extract always requires its MIME string.
        if !metadata[field].is_null() && (field == "title" || metadata.get("final_url").is_some()) {
            metadata[field] = Value::Null;
            omitted += 1;
        }
    }
    set_omission(metadata, "omitted_headers", omitted);
}

fn bound_document_metadata(mut metadata: Value) -> Result<Value, RpcError> {
    let mut remaining = usize::MAX;
    retain_discovery(&mut metadata, &mut remaining);
    let fits = |object: &Value| json_line_len(object) - 1 <= MAX_MCP_SINGLE_STRUCTURED_BYTES;
    if fits(&metadata) {
        return Ok(metadata);
    }
    let with_discovery = |mut count| {
        let mut candidate = metadata.clone();
        retain_discovery(&mut candidate, &mut count);
        candidate
    };
    let empty = with_discovery(0);
    if fits(&empty) {
        return Ok(with_discovery(fitting_item_count(
            discovery_count(&metadata),
            |count| fits(&with_discovery(count)),
        )));
    }
    metadata = empty;
    trim_document_headers(&mut metadata);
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

struct BodyCut {
    text: String,
    source_end: usize,
    shortened: bool,
    next_offset: Option<usize>,
}

fn cut_body(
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

fn preflight_mcp_batch<'a>(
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
                    content: None,
                    resources: Vec::new(),
                    sections: Vec::new(),
                    tools: Vec::new(),
                    ui_gates: Vec::new(),
                })),
                None,
            )
        })
        .collect();
    fit_mcp_batch_output(budget, &items, false, true).map(|_| ())
}

fn format_mcp_batch_output(
    budget: WireBudget<'_>,
    mut items: Vec<(BatchItemResult, Option<usize>)>,
    markdown: bool,
) -> Result<Value, RpcError> {
    loop {
        let result = fit_mcp_batch_output(budget, &items, markdown, false);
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
            kind: "wire_limit".into(),
            exit_code: 1,
            error: "final redirect URL exceeded MCP wire envelope budget".into(),
            block_reason: None,
        });
    }
}

fn fit_mcp_batch_output(
    budget: WireBudget<'_>,
    items: &[(BatchItemResult, Option<usize>)],
    markdown: bool,
    minimum_only: bool,
) -> Result<Value, RpcError> {
    let total = items.len();
    let bodies: Vec<_> = items
        .iter()
        .map(|(item, _)| match item {
            BatchItemResult::Success(item) => item.content.as_deref(),
            BatchItemResult::Failure(_) => None,
        })
        .collect();
    let metadata: Vec<_> = if budget.structured {
        items.iter().enumerate().map(|(index, (item, _))| match item {
            BatchItemResult::Success(item) => {
                let mut metadata = json!({
                    "index": index, "url": item.url, "ok": true,
                    "final_url": item.final_url, "status_code": item.status_code,
                    "content_type": item.content_type, "title": item.title, "strategy": item.strategy,
                    "content_outcome": item.content_outcome, "acquired_sha256": item.acquired_sha256,
                    "cached": item.cached, "escalated": item.escalated, "timing_ms": item.timing_ms,
                    "resources": item.resources, "tools": item.tools, "ui_gates": item.ui_gates,
                });
                set_optional(&mut metadata, "representation_url", item.representation_url.as_ref());
                set_optional(&mut metadata, "author", item.author.as_ref());
                set_optional(&mut metadata, "published_date", item.published_date.as_ref());
                set_optional(&mut metadata, "warning", item.warning.as_ref());
                metadata
            }
            BatchItemResult::Failure(item) => {
                let mut metadata = json!(item);
                metadata["index"] = json!(index);
                metadata
            }
        }).collect()
    } else {
        Vec::new()
    };
    let discoveries = metadata.iter().map(discovery_count).sum::<usize>();
    let succeeded = items
        .iter()
        .filter(|(item, _)| matches!(item, BatchItemResult::Success(_)))
        .count();
    let assemble = |cap: usize, mut discoveries: usize, headers: bool| {
        use std::fmt::Write as _;
        let mut text = format!("Batch Results: {total} URL(s)");
        let mut retained = Vec::with_capacity(metadata.len());
        let mut truncated = false;
        for (index, ((item, item_max_bytes), body)) in items.iter().zip(&bodies).enumerate() {
            let ordinal = index + 1;
            let mut machine = metadata.get(index).cloned();
            match item {
                BatchItemResult::Success(item) => {
                    let cut = body.map(|raw| {
                        cut_body(
                            raw,
                            cap,
                            *item_max_bytes,
                            item.slice_origin,
                            item.next_offset,
                            markdown,
                            "\n\n[... truncated for batch wire limit]",
                        )
                    });
                    let bytes = cut
                        .as_ref()
                        .map_or(item.content_bytes, |cut| cut.text.len());
                    let next_offset = cut.as_ref().and_then(|cut| cut.next_offset);
                    let item_truncated =
                        item.truncated || cut.as_ref().is_some_and(|cut| cut.shortened);
                    truncated |= item_truncated;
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
                        if let Some(warning) = &item.warning {
                            let _ = write!(text, "\nWarning: {}", clamp_meta_field(warning, 240));
                        }
                    }
                    let cached = if item.cached { " | Cached: true" } else { "" };
                    let _ = write!(text, "\nStatus: {} | Strategy: {}{cached} | Bytes: {bytes} | Time: {}ms | Truncated: {item_truncated}", item.status_code, item.strategy, item.timing_ms);
                    if let Some(machine) = &mut machine {
                        machine["content_bytes"] = json!(bytes);
                        machine["truncated"] = json!(item_truncated);
                        set_optional(machine, "next_offset", next_offset);
                        if !item.sections.is_empty() {
                            let mut sections = item.sections.clone();
                            if let Some(cut) = cut.as_ref().filter(|cut| cut.shortened) {
                                for section in &mut sections {
                                    section.retain_prefix(cut.source_end);
                                }
                            }
                            machine["sections"] = json!(sections);
                        }
                        retain_discovery(machine, &mut discoveries);
                        if !headers {
                            trim_document_headers(machine);
                        }
                        truncated |= DISCOVERY_FIELDS
                            .iter()
                            .any(|(_, key)| machine.get(key).is_some())
                            || machine.get("omitted_headers").is_some();
                        let _ = write!(
                            text,
                            "\nResources: {} | Tools: {} | UI-Gates: {}",
                            item.resources.len(),
                            item.tools.len(),
                            item.ui_gates.len()
                        );
                    }
                    if let Some(next_offset) = next_offset {
                        let _ = write!(text, "\nNext-Offset: {next_offset}");
                    }
                    if let Some(cut) = cut.filter(|cut| !cut.text.is_empty()) {
                        let _ = write!(text, "\n\n{}", cut.text);
                    }
                }
                BatchItemResult::Failure(item) => {
                    let error = clamp_meta_field(&item.error, if headers { 1024 } else { 240 });
                    let _ = write!(
                        text,
                        "\n\n---\n## [{ordinal}/{total}] {}\nError: {} (kind={}, exit_code={})",
                        wire_url(&item.url),
                        error,
                        item.kind,
                        item.exit_code
                    );
                    if !headers {
                        if let Some(machine) = &mut machine {
                            truncated |= error != item.error;
                            machine["error"] = json!(error);
                        }
                    }
                }
            }
            if let Some(machine) = machine {
                retained.push(machine);
            }
        }
        budget.success(text, || json!({
            "mode": "batch", "count": total, "succeeded": succeeded, "failed": total - succeeded,
            "truncated": truncated, "items": retained,
        }))
    };
    if minimum_only {
        return budget.require_fit(assemble(0, 0, false));
    }
    let maximum = bodies
        .iter()
        .flatten()
        .map(|raw| raw.len())
        .max()
        .unwrap_or(0);
    if let Some(full) = budget.fitting(assemble(maximum, discoveries, true)) {
        return Ok(full);
    }
    if budget.fits(&assemble(0, discoveries, true)) {
        return Ok(budget.fit_prefix(maximum, |cap| assemble(cap, discoveries, true)));
    }
    if budget.fits(&assemble(0, 0, true)) {
        return Ok(budget.fit_prefix(discoveries, |count| assemble(0, count, true)));
    }
    budget.require_fit(assemble(0, 0, false))
}

/// Input parameters of MCP `pleb_extract`; exactly one is given.
#[derive(Deserialize, JsonSchema, Default)]
#[serde(default)]
pub struct ExtractInputArguments {
    /// Inline text, at most 1.5 MiB.
    pub content: Option<String>,
    /// File in `<state_dir>/artifacts`.
    pub artifact_path: Option<NonblankString>,
}

async fn call_extract(
    ctx: &Arc<RuntimeContext>,
    structured: bool,
    input: ExtractInputArguments,
    plan: ExtractPlan,
) -> std::result::Result<Value, RpcError> {
    let start = Instant::now();
    let parsed_url = plan.base_url();
    let explicit_ct = plan.content_type.clone();
    let metadata_only = plan.metadata_only;
    let mut extract_opts = plan.options;
    extract_opts.max_bytes =
        document_max_bytes(extract_opts.max_bytes, extract_opts.focus.is_some());
    let inline_content = input.content.as_deref();

    let (raw_bytes, initial_content_type) = if let Some(text) = inline_content {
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
            fetch::infer_offline_content_type(None, parsed_url.path()).to_string()
        });
        (Cow::Borrowed(bytes), ct)
    } else {
        let raw_ref = input.artifact_path.expect("checked XOR above");
        let (basename, ext) =
            resolve_confined_artifact_basename(&ctx.config.state_dir, raw_ref.as_str())?;
        let (bytes, ct) = read_confined_artifact_bytes_and_type(
            &ctx.config.state_dir,
            &basename,
            ext.as_deref(),
            explicit_ct.as_deref(),
            parsed_url.path(),
        )?;
        (Cow::Owned(bytes), ct)
    };

    let offline = match fetch::extract_offline_bytes(
        &raw_bytes,
        &parsed_url,
        initial_content_type,
        &extract_opts,
        plan.resource_manifest,
        plan.tool_manifest,
        ctx.config.pdf_worker_executable.as_deref(),
    )
    .await
    {
        Ok(res) => res,
        Err(fetch::OfflineExtractError::UnsupportedContent(error)) => {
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

    let next_offset = visible_offset(doc.next_offset, doc.slice_origin, metadata_only);
    let bounded = if structured {
        let mut metadata = json!({
            "content_type": content_type, "title": doc.title,
            "content_outcome": content_outcome, "acquired_sha256": acquired_sha256,
            "truncated": doc.truncated, "timing_ms": start.elapsed().as_millis() as u64,
            "content_bytes": doc.content.len(), "resources": doc.resources,
            "tools": doc.tools, "ui_gates": doc.ui_gates,
        });
        set_optional(&mut metadata, "next_offset", next_offset);
        set_optional(
            &mut metadata,
            "url",
            plan.url.as_ref().map(url::Url::as_str),
        );
        set_optional(&mut metadata, "author", doc.author.as_ref());
        set_optional(&mut metadata, "published_date", doc.published_date.as_ref());
        set_optional(&mut metadata, "warning", doc.warning.as_ref());
        if !doc.section_matches.is_empty() {
            metadata["sections"] = json!(doc.section_matches);
        }
        Some(bound_document_metadata(metadata)?)
    } else {
        None
    };
    let mut lines = Vec::new();
    if let Some(title) = bounded
        .as_ref()
        .map_or(doc.title.as_deref(), |metadata| metadata["title"].as_str())
    {
        lines.push(format!("Title: {title}"));
    }
    let published_date = bounded
        .as_ref()
        .map_or(doc.published_date.as_deref(), |metadata| {
            metadata["published_date"].as_str()
        });
    let author = bounded.as_ref().map_or(doc.author.as_deref(), |metadata| {
        metadata["author"].as_str()
    });
    if let Some(provenance) = crate::extract::format_provenance_line(published_date, author) {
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
    if let Some(cue) = extract_opts.sections_cue(
        doc.pre_slice_sections.as_ref(),
        &doc.content,
        Surface::McpExtract,
    ) {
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
        if plan.tool_manifest { &[] } else { &doc.tools },
        &doc.ui_gates,
        Surface::McpExtract,
    );
    if let Some(warning) = bounded.as_ref().map_or(doc.warning.as_deref(), |metadata| {
        metadata["warning"].as_str()
    }) {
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
    Ok(tool_success(text, bounded))
}

/// Resolves the content byte budget of one MCP document (`pleb_fetch` single URL or
/// `pleb_extract`): explicit values are capped at the document budget, `focus` keeps its
/// own default projection budget, and every other request gets the full document budget.
fn document_max_bytes(requested: Option<usize>, has_focus: bool) -> Option<usize> {
    match requested {
        Some(bytes) => Some(bytes.min(MAX_MCP_DOCUMENT_OUTPUT_BYTES)),
        None if has_focus => None,
        None => Some(MAX_MCP_DOCUMENT_OUTPUT_BYTES),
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

    let inferred = fetch::infer_offline_content_type(ext, url_path);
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

    let effective_ct = if let Some(ct) = explicit_ct {
        ct.to_string()
    } else {
        inferred.to_string()
    };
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

fn resolve_confined_artifact_basename(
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

#[cfg(unix)]
fn read_confined_artifact_bytes_and_type(
    state_dir: &Path,
    basename: &str,
    ext: Option<&str>,
    explicit_ct: Option<&str>,
    url_path: &str,
) -> std::result::Result<(Vec<u8>, String), RpcError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }

    let artifacts_dir = state_dir.join("artifacts");
    let c_dir = CString::new(artifacts_dir.as_os_str().as_bytes())
        .map_err(|_| RpcError::invalid_params("invalid artifacts directory path"))?;
    let c_name = CString::new(basename.as_bytes())
        .map_err(|_| RpcError::invalid_params("invalid artifact basename"))?;

    let dir_fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        return Err(RpcError::invalid_params(
            "staged artifact directory is unavailable or invalid",
        ));
    }
    let _dir_guard = FdGuard(dir_fd);

    let current_uid = unsafe { libc::geteuid() };
    let mut dir_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd, &mut dir_stat) } != 0 {
        return Err(RpcError::invalid_params(
            "failed to inspect artifacts directory",
        ));
    }
    if (dir_stat.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || dir_stat.st_uid != current_uid
        || (dir_stat.st_mode & 0o077) != 0
    {
        return Err(RpcError::invalid_params(
            "refusing to read from non-private artifacts directory",
        ));
    }

    let file_fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        return Err(RpcError::invalid_params(
            "staged artifact not found or disallowed (symlinks/outside paths rejected)",
        ));
    }
    // Wrap immediately in File so the FD is always closed on any error return.
    let mut file = unsafe { std::fs::File::from_raw_fd(file_fd) };

    let mut file_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file_fd, &mut file_stat) } != 0 {
        return Err(RpcError::invalid_params(
            "failed to inspect staged artifact",
        ));
    }
    if (file_stat.st_mode & libc::S_IFMT) != libc::S_IFREG
        || file_stat.st_uid != current_uid
        || file_stat.st_nlink != 1
        || (file_stat.st_mode & 0o177) != 0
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

#[cfg(not(unix))]
fn read_confined_artifact_bytes_and_type(
    state_dir: &Path,
    basename: &str,
    ext: Option<&str>,
    explicit_ct: Option<&str>,
    url_path: &str,
) -> std::result::Result<(Vec<u8>, String), RpcError> {
    let target = state_dir.join("artifacts").join(basename);
    let meta = std::fs::symlink_metadata(&target)
        .map_err(|_| RpcError::invalid_params("staged artifact not found"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "staged artifact must be a regular file",
        ));
    }
    let mut file = std::fs::File::open(&target)
        .map_err(|e| RpcError::invalid_params(format!("failed opening staged artifact: {e}")))?;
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

async fn call_search(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    plan: SearchPlan,
) -> std::result::Result<Value, RpcError> {
    let SearchPlan {
        query,
        options: opts,
        urls_only,
    } = plan;
    let limit = opts.limit.as_usize();
    match search::search(ctx, &query, &opts).await {
        Ok(response) => format_mcp_search(budget, response, urls_only, limit),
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

fn format_mcp_search(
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
    let summary = format!(
        "Cronet enabled: {} | CEF: {} | CDP configured: {} | Search providers: {} | Daemon: {daemon}",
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

fn format_mcp_crawl_output(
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
        if let Some(hint) = &result.path_filter_hint {
            let _ = write!(text, "\n{}", clamp_meta_field(hint, 512));
        }
        let mut retained = Vec::new();
        let mut truncated = result.stop_reason != crawl::TraversalStopReason::FrontierExhausted
            || pages < total
            || leaves < total_leaves
            || failures < total_failures
            || result.omitted_document_leaves > 0;
        for (index, (page, cut)) in result.pages[..pages].iter().zip(cuts).enumerate() {
            let bytes = cut.text.len();
            truncated |= cut.shortened || page.truncated;
            let url = wire_url(&page.url);
            let ordinal = index + 1;
            let _ = write!(text, "\n\n---\n## [{ordinal}/{total}] {url}");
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

fn format_structured_map(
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

fn format_mcp_map_output(req_id: &Value, result: &crawl::MapResult, host: &str) -> String {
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

fn fitting_item_count(maximum: usize, mut fits: impl FnMut(usize) -> bool) -> usize {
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

async fn call_crawl(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    CrawlPlan { url, options }: CrawlPlan,
) -> std::result::Result<Value, RpcError> {
    let request = PublicCrawlRequest::new(ctx, &url, options)?;
    let url = request.url().to_owned();
    match crawl::crawl_public(ctx, request).await {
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

async fn call_map(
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

fn invalid_evidence_arguments(error: ArgumentError) -> ToolCallError {
    let message = match error {
        ArgumentError::Invalid { path, message } if path.is_empty() => {
            format!("invalid arguments for pleb_evidence: {message}")
        }
        ArgumentError::Invalid { path, message } => format!("invalid '{path}': {message}"),
        ArgumentError::Unknown { name } => format!("unknown argument '{name}' for pleb_evidence"),
        _ => {
            unreachable!("typed evidence argument parsing emits only invalid or unknown arguments")
        }
    };
    ToolCallError::Evidence(clamp_meta_field(&message, 8192))
}

async fn call_evidence(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    args: EvidenceToolArguments,
) -> Result<Value, EvidenceError> {
    use EvidenceActionKind::*;
    let state_dir = &ctx.config.state_dir;
    let max_bytes = args.max_bytes.map(ByteCount::as_usize);
    let read_access = McpAccess::ReadOnly;
    let mut metadata = match args.action {
        Capture => {
            let collection = args.collection.expect("validated collection");
            let url = args.url.expect("validated URL");
            let preflight = |record: &crate::evidence::SnapshotRecord| {
                let receipt = CaptureOutput::receipt(record);
                let mut metadata = evidence_metadata(Capture, &receipt);
                set_omission(&mut metadata, "omitted_units", receipt.unit_count);
                preflight_evidence_receipt(budget, &metadata)
            };
            let receipt = ops::capture_mcp_snapshot(
                ctx,
                &collection,
                url.as_str(),
                args.expected_sha256,
                args.max_collection_bytes.map(CollectionByteLimit::get),
                &preflight,
            )
            .await?;
            evidence_metadata(Capture, &receipt)
        }
        Read => {
            let state_dir = state_dir.to_path_buf();
            let citation = args.citation.expect("validated citation");
            let offset = args.offset.as_usize();
            let verify_blob = args.verify_blob;
            let output = tokio::task::spawn_blocking(move || {
                ops::read_evidence_citation_with_access(
                    &state_dir,
                    &citation,
                    offset,
                    max_bytes,
                    verify_blob,
                    read_access,
                )
            })
            .await
            .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            return fit_evidence_read(budget, output);
        }
        Search => {
            let state_dir = state_dir.to_path_buf();
            let collection = args.collection.expect("validated collection");
            let query = args.query.expect("validated query");
            let limit = args.limit.as_usize();
            let output = tokio::task::spawn_blocking(move || {
                search_evidence_collection_with_access(
                    &state_dir,
                    &collection,
                    query.as_str(),
                    limit,
                    max_bytes,
                    read_access,
                )
            })
            .await
            .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            evidence_metadata(Search, &output)
        }
        Diff => {
            let target = match args.left {
                Some(left) => DiffTarget::Pair {
                    left,
                    right: args.right.expect("validated right reference"),
                },
                None => DiffTarget::LatestForUrl {
                    collection: args.collection.expect("validated collection"),
                    url: args.url.expect("validated URL").to_string(),
                },
            };
            let output = diff_evidence_with_access(
                state_dir,
                ctx.config.pdf_worker_executable.as_deref(),
                target,
                args.reextract,
                max_bytes,
                read_access,
            )
            .await?;
            evidence_metadata(Diff, &output)
        }
        Outline => {
            let state_dir = state_dir.to_path_buf();
            let output = tokio::task::spawn_blocking(move || {
                ops::outline_with_access(
                    &state_dir,
                    args.collection.expect("validated collection"),
                    args.snapshot_id.expect("validated snapshot"),
                    args.offset.as_usize(),
                    args.limit.as_usize(),
                    read_access,
                )
            })
            .await
            .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            evidence_metadata(Outline, &output)
        }
        List => {
            let state_dir = state_dir.to_path_buf();
            let collection = args.collection;
            let output = tokio::task::spawn_blocking(move || {
                ops::list_evidence_with_access(&state_dir, collection.as_ref(), read_access)
            })
            .await
            .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            evidence_metadata(List, &output)
        }
        Delete => {
            let receipt = DeleteOutput {
                collection: args.collection.expect("validated collection"),
                deleted_snapshot_id: args.snapshot_id,
                deleted_all: false,
                remaining_snapshots: usize::MAX,
                total_bytes: u64::MAX,
            };
            preflight_evidence_receipt(budget, &evidence_metadata(Delete, &receipt))?;
            let state_dir = state_dir.to_path_buf();
            let collection = receipt.collection;
            let snapshot_id = receipt.deleted_snapshot_id.expect("validated snapshot ID");
            let output = tokio::task::spawn_blocking(move || {
                ops::delete_mcp_snapshot(&state_dir, &collection, snapshot_id)
            })
            .await
            .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            return Ok(evidence_success(
                budget,
                &evidence_metadata(Delete, &output),
            ));
        }
    };

    let (fields, omitted): (&[&str], _) = match args.action {
        Capture | Outline => (&["units"], "omitted_units"),
        Search => (&["matches"], "omitted_matches"),
        List if metadata.get("collections").is_some() => (&["collections"], "omitted_collections"),
        List => (&["snapshots"], "omitted_snapshots"),
        Diff if metadata.get("line_diff").is_some() => {
            return fit_evidence_line_diff(budget, &mut metadata)
        }
        Diff => (
            &[
                "changed_units",
                "added_units",
                "removed_units",
                "ambiguous_units",
            ],
            "omitted_units",
        ),
        Read | Delete => unreachable!("action already fitted"),
    };
    fit_evidence_prefix(budget, metadata, fields, omitted)
}

fn evidence_metadata(action: EvidenceActionKind, output: &impl Serialize) -> Value {
    let mut metadata = serde_json::to_value(output).expect("serializable evidence output");
    metadata["action"] = json!(action);
    metadata
}

fn evidence_success(budget: WireBudget<'_>, metadata: &Value) -> Value {
    evidence_summary(budget, metadata, &[])
}

fn evidence_summary(budget: WireBudget<'_>, metadata: &Value, original: &[(&str, usize)]) -> Value {
    const LIMIT: usize = 8192;
    const NOTICE: usize = 96;
    if !budget.structured {
        return tool_ok(metadata.to_string());
    }
    use std::fmt::Write as _;
    let rows = |key: &str| {
        metadata[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    fn field<'a>(row: &'a Value, key: &str) -> &'a str {
        row[key].as_str().unwrap_or_default()
    }
    let count = |key: &str| {
        original
            .iter()
            .find(|(name, _)| *name == key)
            .map_or_else(|| rows(key).len(), |(_, n)| *n)
    };
    let mut text = String::new();
    let mut row_ends = Vec::new();
    let mut total = 0;
    let mut kind = "units";
    let mut truncated = false;
    match field(metadata, "action") {
        "search" => {
            kind = "matches";
            total = count("matches")
                .max(metadata["total_matches"].as_u64().unwrap_or_default() as usize);
            writeln!(text, "{total} matches").unwrap();
            for (i, hit) in rows("matches").iter().take(20).enumerate() {
                let citation = hit["citation"]
                    .as_str()
                    .unwrap_or_else(|| field(hit, "snippet_citation"));
                let snippet = hit["snippet_citation"]
                    .as_str()
                    .filter(|s| *s != citation)
                    .map(|s| format!(" (snippet {s})"))
                    .unwrap_or_default();
                writeln!(
                    text,
                    "[{}] {citation}{snippet} ({:.160}) — {:.512}",
                    i + 1,
                    field(hit, "heading"),
                    field(hit, "snippet")
                )
                .unwrap();
                row_ends.push(text.len());
            }
        }
        "outline" => {
            total = count("units");
            writeln!(
                text,
                "{}/{} ({} units, offset {})",
                field(metadata, "collection"),
                field(metadata, "snapshot_id"),
                metadata["unit_count"],
                metadata["offset"]
            )
            .unwrap();
            for unit in rows("units").iter().take(40) {
                writeln!(
                    text,
                    "{} {:.200}",
                    field(unit, "citation"),
                    field(unit, "heading")
                )
                .unwrap();
                row_ends.push(text.len());
            }
        }
        "capture" => {
            writeln!(
                text,
                "Citation: {} ({} units, sha256={:.12}...)",
                field(metadata, "citation"),
                metadata["unit_count"],
                field(metadata, "acquired_sha256")
            )
            .unwrap();
            total =
                count("units").max(metadata["unit_count"].as_u64().unwrap_or_default() as usize);
            if rows("units").iter().any(|u| u["locator"] == "doc") {
                row_ends.push(text.len());
            }
            for unit in rows("units")
                .iter()
                .filter(|u| u["locator"] != "doc")
                .take(12)
            {
                writeln!(
                    text,
                    "#{} {:.200}",
                    field(unit, "locator"),
                    field(unit, "heading")
                )
                .unwrap();
                row_ends.push(text.len());
            }
        }
        "list" => {
            let snapshots = metadata.get("snapshots").is_some();
            let key = if snapshots {
                "snapshots"
            } else {
                "collections"
            };
            kind = key;
            total = count(key);
            writeln!(text, "{total} {key}").unwrap();
            for item in rows(key).iter().take(40) {
                if snapshots {
                    writeln!(
                        text,
                        "{} | {} bytes",
                        field(item, "citation"),
                        item["bytes_on_disk"]
                    )
                    .unwrap();
                } else {
                    writeln!(
                        text,
                        "{} | {} snapshots | {} bytes",
                        field(item, "collection"),
                        item["snapshot_count"],
                        item["total_bytes"]
                    )
                    .unwrap();
                }
                row_ends.push(text.len());
            }
        }
        "diff" => {
            writeln!(
                text,
                "{} → {}",
                field(metadata, "left_citation"),
                field(metadata, "right_citation")
            )
            .unwrap();
            if metadata["line_diff_skipped"] == "edit_work"
                || rows("changed_units")
                    .iter()
                    .any(|u| u["line_diff_skipped"] == "edit_work")
            {
                writeln!(
                    text,
                    "Comparison work limit reached. Diff two smaller citation ranges."
                )
                .unwrap();
            }
            if let Some(diff) = metadata["line_diff"].as_str() {
                truncated = metadata["line_diff_truncated"] == true || diff.len() > LIMIT;
                writeln!(
                    text,
                    "Passage changed: {}\n{diff:.8192}",
                    metadata["passage_changed"]
                )
                .unwrap();
            } else {
                for (label, key) in [
                    ("Changed", "changed_units"),
                    ("Added", "added_units"),
                    ("Removed", "removed_units"),
                    ("Ambiguous", "ambiguous_units"),
                ] {
                    total += count(key);
                    writeln!(text, "{label}: {}", count(key)).unwrap();
                }
                for unit in rows("changed_units").iter().take(12).map(|u| &u["right"]) {
                    writeln!(
                        text,
                        "{} {:.200}",
                        field(unit, "citation"),
                        field(unit, "heading")
                    )
                    .unwrap();
                    row_ends.push(text.len());
                }
            }
        }
        "delete" => write!(
            text,
            "Deleted {}/{} ({} snapshots remaining, {} bytes)",
            field(metadata, "collection"),
            field(metadata, "deleted_snapshot_id"),
            metadata["remaining_snapshots"],
            metadata["total_bytes"]
        )
        .unwrap(),
        _ => unreachable!("reads use a separate renderer"),
    }
    if text.len() > LIMIT || row_ends.len() < total || truncated {
        let cap = LIMIT - NOTICE;
        let shown = row_ends.partition_point(|&end| end <= cap);
        if shown < total {
            let end = if shown > 0 {
                row_ends[shown - 1]
            } else {
                text.len().min(cap)
            };
            text.truncate(text.floor_char_boundary(end));
            writeln!(text, "... (showing {shown} of {total} {kind})").unwrap();
        } else {
            text.truncate(text.floor_char_boundary(cap));
            text.push_str("\n... (truncated)\n");
        }
    }
    tool_success(text, Some(metadata.clone()))
}

fn fits_evidence(budget: WireBudget<'_>, result: &Value) -> bool {
    budget.response_len(result) < MAX_MCP_BATCH_RESPONSE_BYTES
        && result.get("structuredContent").is_none_or(|metadata| {
            !matches!(metadata["action"].as_str(), Some("capture" | "read"))
                || json_line_len(metadata) - 1 <= MAX_MCP_SINGLE_STRUCTURED_BYTES
        })
}

fn evidence_wire_error() -> EvidenceError {
    EvidenceError::BudgetExceeded("mandatory evidence response exceeds the MCP wire budget".into())
}

fn preflight_evidence_receipt(
    budget: WireBudget<'_>,
    metadata: &Value,
) -> Result<(), EvidenceError> {
    fits_evidence(budget, &evidence_success(budget, metadata))
        .then_some(())
        .ok_or_else(evidence_wire_error)
}

fn fit_evidence_prefix(
    budget: WireBudget<'_>,
    mut metadata: Value,
    fields: &[&str],
    omitted: &str,
) -> Result<Value, EvidenceError> {
    let mut lists: Vec<Vec<Value>> = fields
        .iter()
        .map(|&field| match std::mem::take(&mut metadata[field]) {
            Value::Array(items) => items,
            _ => unreachable!("evidence collection field contains an array"),
        })
        .collect();
    let original: Vec<_> = fields
        .iter()
        .copied()
        .zip(lists.iter().map(Vec::len))
        .collect();
    let render = |value: &Value| evidence_summary(budget, value, &original);
    let total = lists.iter().map(Vec::len).sum::<usize>();
    if metadata["action"] == "search" && metadata["match_outcome"] == "matched" {
        let Some(first) = lists[0].first_mut() else {
            return Err(evidence_wire_error());
        };
        let mut candidate = metadata.clone();
        set_omission(&mut candidate, omitted, total - 1);
        candidate["matches"] = json!([first]);
        if !fits_evidence(budget, &render(&candidate)) {
            first["snippet"] = json!("");
            first["snippet_citation"] = Value::Null;
            first["heading"] = json!("");
            first["heading_path"] = json!([]);
            candidate["matches"] = json!([first]);
            if !fits_evidence(budget, &render(&candidate)) {
                return Err(evidence_wire_error());
            }
        }
    }
    // Bound the initial candidate by the raw array item sizes. JSON escaping in
    // legacy text and the surrounding envelope can only reduce the final prefix.
    let byte_limit = if budget.structured && metadata["action"] == "capture" {
        MAX_MCP_SINGLE_STRUCTURED_BYTES
    } else {
        MAX_MCP_BATCH_RESPONSE_BYTES
    };
    let mut item_bytes = 0;
    let maximum = lists
        .iter()
        .flatten()
        .take_while(|item| {
            item_bytes += json_line_len(item) - 1;
            item_bytes < byte_limit
        })
        .count();
    let minimum =
        usize::from(metadata["action"] == "search" && metadata["match_outcome"] == "matched");
    let diff_truncated = metadata["truncated"] == true;
    let mut candidate = |prefix: usize| {
        let count = prefix + minimum;
        if metadata["action"] == "diff" {
            metadata["truncated"] = json!(diff_truncated || count < total);
        }
        let mut remaining = count;
        for (&field, items) in fields.iter().zip(&lists) {
            let retained = remaining.min(items.len());
            metadata[field] = json!(items[..retained]);
            remaining -= retained;
        }
        set_omission(&mut metadata, omitted, total - count);
        render(&metadata)
    };
    fit_evidence(budget, maximum.saturating_sub(minimum), &mut candidate)
}

fn fit_evidence_line_diff(
    budget: WireBudget<'_>,
    metadata: &mut Value,
) -> Result<Value, EvidenceError> {
    let line_diff = match std::mem::take(&mut metadata["line_diff"]) {
        Value::String(text) => text,
        _ => unreachable!("passage diff contains line diff text"),
    };
    let truncated = metadata["line_diff_truncated"] == true;
    let overall = metadata["truncated"] == true;
    fit_evidence(budget, line_diff.len(), |count| {
        let end = crate::extract::floor_char_boundary(&line_diff, count);
        metadata["line_diff"] = json!(&line_diff[..end]);
        metadata["line_diff_truncated"] = json!(truncated || end < line_diff.len());
        metadata["truncated"] = json!(overall || truncated || end < line_diff.len());
        set_omission(metadata, "omitted_line_diff_bytes", line_diff.len() - end);
        evidence_success(budget, metadata)
    })
}

fn fit_evidence_read(budget: WireBudget<'_>, mut read: ReadOutput) -> Result<Value, EvidenceError> {
    let body = std::mem::take(&mut read.content);
    let mut metadata = evidence_metadata(EvidenceActionKind::Read, &read);
    metadata
        .as_object_mut()
        .expect("read metadata object")
        .remove("content");
    if budget.structured && json_line_len(&metadata) - 1 > MAX_MCP_SINGLE_STRUCTURED_BYTES - 128 {
        // Provenance is available in the stored record. Keep mandatory citation,
        // verification, pagination and digest fields within the read wire cap.
        for field in [
            "title",
            "warning",
            "content_type",
            "requested_url",
            "final_url",
            "representation_url",
        ] {
            let value = &mut metadata["provenance"][field];
            if value.as_str().is_some_and(|text| text.len() > 1_024) {
                *value = Value::Null;
            }
        }
        if json_line_len(&metadata) - 1 > MAX_MCP_SINGLE_STRUCTURED_BYTES - 128 {
            metadata["heading"] = json!("");
            metadata["heading_path"] = json!([]);
            metadata["alignment_key"] = json!("");
        }
    }
    let integrity = serde_json::to_string(&read.integrity).expect("serializable integrity report");
    fit_evidence(budget, body.len(), |count| {
        let end = crate::extract::floor_char_boundary(&body, count);
        let truncated = read.truncated || end < body.len();
        let next_offset = (truncated && end != 0).then_some(read.offset + end);
        metadata["returned_bytes"] = json!(end);
        metadata["truncated"] = json!(truncated);
        set_optional(&mut metadata, "next_offset", next_offset);
        let continuation = match next_offset {
            Some(next) => format!("\nNext offset: {next}"),
            None if truncated => "\nIncrease max_bytes to read the next character.".into(),
            None => String::new(),
        };
        let text = format!(
            "Citation: {}\nIntegrity: {integrity}\nReturned bytes: {end}\nTruncated: {truncated}{continuation}\n\n{}",
            read.citation, &body[..end],
        );
        budget.success(text, || metadata.clone())
    })
}

#[cfg(test)]
pub(crate) fn fit_structured_evidence_read_for_test(
    read: ReadOutput,
) -> Result<Value, EvidenceError> {
    fit_evidence_read(
        WireBudget {
            id: &json!(1),
            structured: true,
        },
        read,
    )
}

fn fit_evidence(
    budget: WireBudget<'_>,
    maximum: usize,
    mut candidate: impl FnMut(usize) -> Value,
) -> Result<Value, EvidenceError> {
    // No response can carry more unescaped content bytes than its entire wire limit.
    fit_response_prefix(
        maximum.min(MAX_MCP_BATCH_RESPONSE_BYTES),
        &mut candidate,
        |result| fits_evidence(budget, result),
    )
    .ok_or_else(evidence_wire_error)
}

fn fit_response_prefix(
    maximum: usize,
    mut candidate: impl FnMut(usize) -> Value,
    fits: impl Fn(&Value) -> bool,
) -> Option<Value> {
    let full = candidate(maximum);
    if fits(&full) {
        return Some(full);
    }
    let empty = candidate(0);
    if !fits(&empty) {
        return None;
    }
    let count = fitting_item_count(maximum, |count| fits(&candidate(count)));
    Some(if count == 0 { empty } else { candidate(count) })
}

fn evidence_tool_error(budget: WireBudget<'_>, error: &EvidenceError) -> Value {
    let mut payload = json!({
        "kind": error.kind(),
        "exit_code": error.exit_code(),
    });
    if let EvidenceError::Fetch(error) = error {
        set_optional(&mut payload, "block_reason", error.block_reason());
    }
    let message = error.to_string();
    // The canonical envelope and request ID are bounded. Only the diagnostic varies.
    let mut candidate = |count| {
        let end = crate::extract::floor_char_boundary(&message, count);
        payload["error"] = json!(if end == message.len() {
            message.clone()
        } else {
            format!("{}…", &message[..end])
        });
        tool_error(budget.structured, payload.clone())
    };
    fit_evidence(budget, message.len(), &mut candidate).expect("bounded evidence error envelope")
}

async fn build_mcp_status(ctx: &RuntimeContext) -> Result<Value> {
    let state_dir = &ctx.config.state_dir;
    let credentials = crate::auth::resolve_all_provider_results(state_dir)?;
    let search_providers = search::search_provider_statuses_from_results(state_dir, &credentials)?;
    let agent_identity =
        crate::auth::agent_identity_status_from_results(&credentials, ctx.config.no_web_bot_auth);
    let cef_renderer = cef::probe_renderer_with_override(
        &ctx.config.state_dir,
        ctx.config.cef_renderer_executable.as_deref(),
    )
    .to_status();

    let cdp_url = ctx
        .configured_cdp_url()
        .map(|u| crate::transport::cdp::sanitize_cdp_url_for_display(&u));
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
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
        "agent_identity": agent_identity,
    }))
}

fn tool_ok(text: String) -> Value {
    tool_success(text, None)
}

fn tool_success(text: String, structured: Option<Value>) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    });
    if let Some(structured) = structured {
        result["structuredContent"] = structured;
    }
    result
}

fn tool_error(structured: bool, mut payload: Value) -> Value {
    if structured {
        payload.as_object_mut().unwrap().remove("exit_code");
        let hint = crate::fetch::recovery_hint(payload["kind"].as_str().unwrap_or_default());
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

fn tool_error_from_fetch(structured: bool, err: &FetchError) -> Value {
    let mut payload = json!({
        "error": err.to_string(),
        "kind": err.kind(),
        "exit_code": err.exit_code(),
    });
    if let Some(reason) = err.block_reason() {
        payload["block_reason"] = json!(reason);
    }
    tool_error(structured, payload)
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::extract::{ExtractionScope, SliceOrigin};

    #[test]
    fn status_summary_reports_the_structured_daemon_pid() {
        let status = json!({"daemon":{"running":true,"pid":123}});
        let result = format_mcp_status(
            WireBudget {
                id: &json!(1),
                structured: true,
            },
            status,
        )
        .unwrap();
        assert_eq!(result["structuredContent"]["daemon"]["pid"], 123);
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("| Daemon: running (pid 123)"));
    }

    fn batch_item(url: &str, body: &str, metadata_only: bool) -> BatchItemResult {
        BatchItemResult::from_result(
            url,
            Ok(fetch::FetchOutput {
                url: url.into(),
                final_url: url.into(),
                status_code: 200,
                content_type: Some("text/markdown".into()),
                title: None,
                author: None,
                published_date: None,
                strategy: "cronet".into(),
                content_bytes: body.len(),
                content: body.into(),
                content_outcome: ContentOutcome::Complete,
                acquired_sha256: fetch::sha256_hex(body.as_bytes()),
                escalated: false,
                cached: false,
                truncated: false,
                next_offset: None,
                slice_origin: SliceOrigin {
                    source_bytes: body.len(),
                    ..Default::default()
                },
                timing_ms: 1,
                warning: None,
                representation_url: None,
                feed_ends: None,
                pre_slice_sections: None,
                resources: Vec::new(),
                sections: Vec::new(),
                tools: Vec::new(),
                ui_gates: Vec::new(),
            }),
            metadata_only,
        )
    }

    #[test]
    fn batch_preflight_accounts_for_each_copy_of_the_url() {
        let id = json!(4);
        let budget = WireBudget {
            id: &id,
            structured: true,
        };
        let urls: Vec<_> = (0..MAX_MCP_BATCH_URLS)
            .map(|index| format!("https://example.com/{index}/{}", "x".repeat(8700)))
            .collect();
        assert!(budget.fits(&budget.success(urls.join("\n"), || json!({"items": urls}))));
        let error = preflight_mcp_batch(budget, urls.iter().map(String::as_str)).unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(preflight_mcp_batch(budget, urls[..9].iter().map(String::as_str)).is_ok());
    }

    #[tokio::test]
    async fn batch_redirect_overflow_preserves_sibling_success() {
        let id = json!(5);
        let budget = WireBudget {
            id: &id,
            structured: true,
        };
        let first_url = "https://example.com/redirect";
        let second_url = "https://example.com/second";
        preflight_mcp_batch(budget, [first_url, second_url].into_iter()).unwrap();
        let mut first = batch_item(first_url, "Redirected body", false);
        let BatchItemResult::Success(success) = &mut first else {
            panic!("expected success")
        };
        success.final_url = format!("{first_url}/{}", "a".repeat(MAX_MCP_BATCH_RESPONSE_BYTES));
        let mut second = batch_item(second_url, "Sibling body", false);
        let BatchItemResult::Success(success) = &mut second else {
            panic!("expected success")
        };
        success.final_url = format!("{second_url}/redirected");
        let result = emitted_result(
            &id,
            format_mcp_batch_output(budget, vec![(first, None), (second, None)], true),
        )
        .await;
        let metadata = &result["structuredContent"];
        assert_eq!(metadata["succeeded"], 1);
        assert_eq!(metadata["failed"], 1);
        assert_eq!(
            metadata["items"][0],
            json!({
                "index": 0, "url": first_url, "ok": false, "kind": "wire_limit", "exit_code": 1,
                "error": "final redirect URL exceeded MCP wire envelope budget",
            })
        );
        assert_eq!(metadata["items"][1]["ok"], true);
        assert_eq!(metadata["items"][1]["url"], second_url);
        assert_eq!(
            metadata["items"][1]["final_url"],
            format!("{second_url}/redirected")
        );
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Sibling body"));
    }

    #[tokio::test]
    async fn batch_body_ceiling_includes_notice_and_markdown_closure() {
        let id = json!(6);
        let budget = WireBudget {
            id: &id,
            structured: true,
        };
        let url = "https://example.com/body";
        for (raw, ceiling, expected, next_offset) in [
            ("abcdefgh", 3, "abc", 3),
            ("```\nééabcd", 12, "```\néé\n```", 8),
        ] {
            let items = vec![(batch_item(url, raw, false), Some(ceiling))];
            let result = emitted_result(&id, format_mcp_batch_output(budget, items, true)).await;
            let (_, body) = result["content"][0]["text"]
                .as_str()
                .unwrap()
                .rsplit_once("\n\n")
                .unwrap();
            assert_eq!(body, expected);
            assert!(body.len() <= ceiling);
            let item = &result["structuredContent"]["items"][0];
            assert_eq!(item["content_bytes"], expected.len());
            assert_eq!(item["truncated"], true);
            assert_eq!(item["next_offset"], next_offset);
        }
    }

    #[tokio::test]
    async fn metadata_only_batch_preserves_projected_sections() {
        let id = json!(7);
        let budget = WireBudget {
            id: &id,
            structured: true,
        };
        let url = "https://example.com/sections";
        let body = "## A\n\nSelected.\n\n## B\n\nAlso selected.";
        let mut item = batch_item(url, body, true);
        let BatchItemResult::Success(success) = &mut item else {
            panic!("expected success")
        };
        let (first, second) = body.split_once("\n\n## B").unwrap();
        let second_start = first.len() + 2;
        success.sections = [
            ("A", 0..first.len()),
            (
                "B",
                second_start..second_start + "## B".len() + second.len(),
            ),
        ]
        .into_iter()
        .map(|(selector, range)| crate::extract::SectionMatch {
            selector: selector.into(),
            matched: true,
            content_bytes: range.len(),
            truncated: false,
            delivered_ranges: std::iter::once(range).collect(),
            warning: None,
        })
        .collect();
        success.next_offset = Some(body.len());
        let sections = json!(success.sections);
        let result = emitted_result(
            &id,
            format_mcp_batch_output(budget, vec![(item, None)], true),
        )
        .await;
        let item = &result["structuredContent"]["items"][0];
        assert_eq!(item["content_bytes"], body.len());
        assert_eq!(item["sections"], sections);
        assert!(item.get("next_offset").is_none());
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(&format!(" | Bytes: {} | ", body.len())));
        assert!(!text.contains("Next-Offset:"));
        assert!(!text.contains("Selected."));
    }

    async fn emitted_result(id: &Value, result: Result<Value, RpcError>) -> Value {
        let result = result.unwrap_or_else(|error| panic!("{}", error.message));
        let mut line = Vec::new();
        write_json_result(&mut line, id.clone(), result)
            .await
            .unwrap();
        assert_eq!(line.last(), Some(&b'\n'));
        assert!(line.len() <= MAX_MCP_BATCH_RESPONSE_BYTES);
        let response: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(response["id"], *id);
        response["result"].clone()
    }

    #[tokio::test]
    async fn negotiated_batch_crawl_and_map_fit_escaped_wire_lines() {
        let id = json!(r#""\id"#.repeat(160));
        let budget = WireBudget {
            id: &id,
            structured: true,
        };
        let seed = "https://example.com/start";
        let body = "\"\\🚀🚀🚀\n".repeat(6000);
        let origin = SliceOrigin {
            source_bytes: body.len(),
            ..Default::default()
        };
        let urls: Vec<_> = (0..5000)
            .map(|index| format!("https://example.com/{index}/{}", "segment".repeat(30)))
            .collect();
        let digest = fetch::sha256_hex(body.as_bytes());
        let items = urls[..10]
            .iter()
            .map(|url| (batch_item(url, &body, false), None))
            .collect();
        let batch = emitted_result(&id, format_mcp_batch_output(budget, items, true)).await;
        let text = batch["content"][0]["text"].as_str().unwrap();
        let items = batch["structuredContent"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 10);
        assert_eq!(batch["structuredContent"]["truncated"], true);
        for (chapter, item) in text.split("\n\n---\n").skip(1).zip(items) {
            let (header, rendered) = chapter.split_once("\n\n").unwrap();
            let offset = item["next_offset"].as_u64().unwrap() as usize;
            assert!(header.contains(&format!("Next-Offset: {offset}")));
            assert!(rendered.starts_with(&body[..offset]));
            assert_eq!(item["content_bytes"], rendered.len());
        }

        let pages = urls[..35]
            .iter()
            .map(|url| crawl::CrawlPage {
                url: url.clone(),
                requested_url: None,
                representation_url: None,
                alias_urls: Vec::new(),
                content_type: None,
                title: None,
                content: body.clone(),
                content_bytes: body.len(),
                depth: 1,
                status_code: 200,
                strategy: "cronet".into(),
                content_outcome: ContentOutcome::Complete,
                cached: false,
                truncated: false,
                next_offset: None,
                slice_origin: origin,
                acquired_sha256: digest.clone(),
                warning: None,
            })
            .collect();
        let crawl = crawl::CrawlResult {
            path_filter_hint: None,
            seed_final_origin: Some("https://canonical.example.com".to_owned()),
            pages,
            scope: ExtractionScope::Clean,
            failed_pages: Vec::new(),
            document_leaves: Vec::new(),
            omitted_document_leaves: 0,
            urls_discovered: 35,
            pages_attempted: 35,
            sitemaps_fetched: 0,
            output_bytes: body.len() * 35,
            remaining_frontier: 0,
            stop_reason: crawl::TraversalStopReason::FrontierExhausted,
            timing_ms: 1,
        };
        let crawl = emitted_result(&id, format_mcp_crawl_output(budget, &crawl, seed)).await;
        let text = crawl["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            crawl["structuredContent"]["seed_final_origin"],
            "https://canonical.example.com"
        );
        let pages = crawl["structuredContent"]["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 35);
        for (chapter, page) in text.split("\n\n---\n").skip(1).zip(pages) {
            let (_, rendered) = chapter.split_once("\n\n").unwrap();
            assert_eq!(page["content_bytes"], rendered.len());
            assert!(page.get("content").is_none());
        }

        let map = crawl::MapResult {
            prefix_counts: vec![crawl::PrefixCount {
                prefix: "/docs/".into(),
                count: 5200,
            }],
            path_filter_hint: None,
            urls,
            timing_ms: 1,
            from_sitemap: 5000,
            pages_attempted: 1,
            sitemaps_fetched: 1,
            sitemap_total_matching: Some(5200),
            sitemap_incomplete: true,
            failed_pages: Vec::new(),
            document_leaves: Vec::new(),
            omitted_document_leaves: 0,
            seed_final_origin: None,
            stop_reason: crawl::TraversalStopReason::ResultLimitReached,
        };
        let response = emitted_result(&id, format_structured_map(budget, &map, seed)).await;
        let text = response["content"][0]["text"].as_str().unwrap();
        let machine = &response["structuredContent"];
        assert!(text.contains("5000 of at least 5200 matching sitemap URLs"));
        assert_eq!(machine["sitemap_incomplete"], true);
        assert_eq!(machine["prefix_counts"][0]["count"], 5200);
        let urls = machine["urls"].as_array().unwrap();
        assert!(!urls.is_empty() && urls.len() < 5000);
        assert_eq!(machine["wire_omitted_urls"], 5000 - urls.len());
        let mut huge = map.clone();
        huge.urls.truncate(1);
        huge.prefix_counts[0].prefix = "界".repeat(100_000);
        let fitted = emitted_result(&id, format_structured_map(budget, &huge, seed)).await;
        assert!(fitted["structuredContent"].get("prefix_counts").is_none());
        assert_eq!(fitted["structuredContent"]["urls"][0], huge.urls[0]);
        assert!(!fitted["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Top prefixes"));
        for (retained, url) in urls.iter().zip(&map.urls) {
            assert_eq!(retained, url);
            assert!(!text.contains(url));
        }
    }
    #[tokio::test]
    async fn evidence_read_fits_exact_utf8_and_continues_from_the_reported_offset() {
        use crate::evidence::{ops::Provenance, IntegrityReport, OriginKind, UnitKind};

        let id = json!("\"\\\t".repeat(160));
        let body = "é🚀\"\\\n\0".repeat(70_000);
        let offset = 17;
        for structured in [true, false] {
            let budget = WireBudget {
                id: &id,
                structured,
            };
            let read = ReadOutput {
                citation: "cite:audit/ev_0123456789abcdef#doc".into(),
                collection: "audit".parse().unwrap(),
                snapshot_id: "ev_0123456789abcdef".parse().unwrap(),
                locator: "doc".into(),
                unit_kind: UnitKind::Document,
                heading: String::new(),
                heading_path: Vec::new(),
                alignment_key: "doc".into(),
                byte_start: 0,
                byte_end: offset + body.len(),
                cited_bytes: offset + body.len(),
                slice_sha256: "a".repeat(64),
                offset,
                returned_bytes: body.len(),
                truncated: false,
                next_offset: None,
                content: body.clone(),
                provenance: Provenance {
                    origin_kind: OriginKind::PublicHttp,
                    requested_url: None,
                    final_url: None,
                    representation_url: None,
                    status_code: Some(200),
                    content_type: Some("text/markdown".into()),
                    title: None,
                    strategy: "cronet".into(),
                    acquired_sha256: "b".repeat(64),
                    projected_sha256: "c".repeat(64),
                    unit_index_sha256: "d".repeat(64),
                    extractor_version: "pleb".into(),
                    captured_at_unix: 0,
                    warning: None,
                },
                integrity: IntegrityReport {
                    record_verified: true,
                    projection_verified: true,
                    unit_verified: true,
                    blob_verified: Some(true),
                },
            };
            let result = fit_evidence_read(budget, read).unwrap();
            assert!(budget.response_len(&result) < 262_144);
            let result = emitted_result(&id, Ok(result)).await;
            let (header, passage) = result["content"][0]["text"]
                .as_str()
                .unwrap()
                .split_once("\n\n")
                .unwrap();
            assert!(!passage.is_empty() && passage.len() < body.len());
            assert!(body.is_char_boundary(passage.len()));
            assert_eq!(passage, &body[..passage.len()]);
            assert!(header.contains(&format!("Returned bytes: {}", passage.len())));
            assert!(header.contains(&format!("Next offset: {}", offset + passage.len())));
            if structured {
                let metadata = &result["structuredContent"];
                assert!(serde_json::to_vec(metadata).unwrap().len() <= 65_536);
                assert!(metadata.get("content").is_none());
                assert_eq!(metadata["offset"], offset);
                assert_eq!(metadata["returned_bytes"], passage.len());
                assert_eq!(metadata["next_offset"], offset + passage.len());
                assert_eq!(metadata["truncated"], true);
            } else {
                assert!(result.get("structuredContent").is_none());
            }
        }
    }

    #[tokio::test]
    async fn evidence_collections_and_diffs_fit_wire_with_accurate_omissions() {
        let id = json!("\"\\\t".repeat(160));
        let large = "\"\\🚀\n".repeat(4000);
        let items = (0..18)
            .map(|index| json!({"index": index, "value": large}))
            .collect::<Vec<_>>();
        for structured in [true, false] {
            let budget = WireBudget {
                id: &id,
                structured,
            };
            for (action, fields, omission) in [
                ("capture", &["units"][..], "omitted_units"),
                ("search", &["matches"][..], "omitted_matches"),
                ("list", &["collections"][..], "omitted_collections"),
                ("list", &["snapshots"][..], "omitted_snapshots"),
                (
                    "diff",
                    &[
                        "changed_units",
                        "added_units",
                        "removed_units",
                        "ambiguous_units",
                    ][..],
                    "omitted_units",
                ),
            ] {
                let mut full = json!({"action": action});
                for &field in fields {
                    full[field] = json!(items);
                }
                assert!(!fits_evidence(budget, &evidence_success(budget, &full)));
                let result = fit_evidence_prefix(budget, full, fields, omission).unwrap();
                assert!(budget.response_len(&result) < 262_144);
                let result = emitted_result(&id, Ok(result)).await;
                let metadata: Value = if structured {
                    let metadata = result["structuredContent"].clone();
                    if action == "diff" {
                        let text = result["content"][0]["text"].as_str().unwrap();
                        assert!(text.contains("Added: 18") && text.contains("of 72 units"));
                    }
                    if action == "capture" {
                        assert!(serde_json::to_vec(&metadata).unwrap().len() <= 65_536);
                    }
                    metadata
                } else {
                    assert!(result.get("structuredContent").is_none());
                    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
                };
                let mut retained = 0;
                for &field in fields {
                    let prefix = metadata[field].as_array().unwrap();
                    assert_eq!(prefix, &items[..prefix.len()]);
                    if retained % items.len() != 0 {
                        assert!(prefix.is_empty());
                    }
                    retained += prefix.len();
                }
                let total = fields.len() * items.len();
                assert!(retained > 0 && retained < total, "{action}");
                assert_eq!(metadata[omission], total - retained);
                if action == "diff" {
                    assert_eq!(metadata["truncated"], true);
                }
            }
        }
        let budget = WireBudget {
            id: &id,
            structured: true,
        };
        let full_diff = large.repeat(14);
        let mut metadata =
            json!({"action": "diff", "line_diff": full_diff, "line_diff_truncated": false});
        let result = fit_evidence_line_diff(budget, &mut metadata).unwrap();
        assert!(budget.response_len(&result) < 262_144);
        let result = emitted_result(&id, Ok(result)).await;
        let metadata = &result["structuredContent"];
        let diff = metadata["line_diff"].as_str().unwrap();
        assert!(!diff.is_empty() && diff.len() < full_diff.len());
        assert!(full_diff.starts_with(diff));
        assert_eq!(metadata["line_diff_truncated"], true);
        assert_eq!(metadata["truncated"], true);
        assert_eq!(
            metadata["omitted_line_diff_bytes"],
            full_diff.len() - diff.len()
        );
    }

    #[test]
    fn evidence_text_reports_capped_and_byte_limited_rows() {
        let budget = WireBudget {
            id: &json!(1),
            structured: true,
        };
        for (meta, notice) in [
            (
                json!({"action":"search","matches":vec![json!({});21]}),
                "showing 20 of 21 matches",
            ),
            (
                json!({"action":"list","collections":vec![json!({});41]}),
                "showing 40 of 41 collections",
            ),
            (
                json!({"action":"capture","units":vec![json!({});13]}),
                "showing 12 of 13 units",
            ),
            (
                json!({"action":"search","matches":vec![json!({"snippet":"猫".repeat(512)});20]}),
                "showing 5 of 20 matches",
            ),
            (
                json!({"action":"diff","line_diff":"猫".repeat(4000)}),
                "(truncated)",
            ),
        ] {
            let result = evidence_success(budget, &meta);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.len() <= 8192 && text.contains(notice), "{notice}");
        }
    }

    #[test]
    fn structured_evidence_has_bounded_readable_text() {
        let budget = WireBudget {
            id: &json!(1),
            structured: true,
        };
        for (meta, expected) in [
            (
                json!({"action":"capture","citation":"cite:c/id#doc","unit_count":2,"acquired_sha256":"0123456789abcdef","units":[{"locator":"sec:0","heading":"Intro"}]}),
                "#sec:0 Intro",
            ),
            (
                json!({"action":"search","total_matches":20,"matches":vec![json!({"snippet_citation":"cite:c/id#doc@0..3","heading":"Intro","snippet":"猫".repeat(800)});20]}),
                "cite:c/id#doc@0..3 (Intro) — 猫",
            ),
            (
                json!({"action":"list","collections":[{"collection":"papers","snapshot_count":3,"total_bytes":25}]}),
                "papers | 3 snapshots | 25 bytes",
            ),
            (
                json!({"action":"list","snapshots":[{"citation":"cite:c/id#doc","bytes_on_disk":42}]}),
                "cite:c/id#doc | 42 bytes",
            ),
            (
                json!({"action":"diff","changed_units":[{"right":{"citation":"cite:c/id#doc","heading":"Updated"}}]}),
                "cite:c/id#doc Updated",
            ),
            (
                json!({"action":"search","matches":[{"citation":"cite:c/id#sec:1","snippet_citation":"cite:c/id#sec:1@2..4"}]}),
                "cite:c/id#sec:1 (snippet cite:c/id#sec:1@2..4)",
            ),
            (json!({"action":"diff","line_diff":"+ added"}), "+ added"),
            (
                json!({"action":"delete","collection":"c","deleted_snapshot_id":"id","remaining_snapshots":1,"total_bytes":4}),
                "Deleted c/id",
            ),
        ] {
            let result = evidence_success(budget, &meta);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.len() <= 8192 && text.contains(expected), "{text}");
            assert_eq!(result["structuredContent"], meta);
        }
    }

    #[test]
    fn evidence_search_keeps_a_citation_when_the_first_hit_needs_trimming() {
        for protocol in ["2025-06-18", "2025-03-26"] {
            let structured = emits_structured_content(Some(protocol));
            let budget = WireBudget {
                id: &json!(1),
                structured,
            };
            let citation = "cite:audit/ev_0123456789abcdef#sec:0";
            let snippet_citation = format!("{citation}@10..15");
            let mut metadata = json!({
                "action": "search",
                "collection": "audit",
                "query": "guide",
                "match_outcome": "matched",
                "searched_snapshots": 1,
                "searched_units": 1,
                "total_matches": 1,
                "matches": [{
                    "citation": citation, "snapshot_id": "ev_0123456789abcdef",
                    "locator": "sec:0", "url": null, "representation_url": null,
                    "acquired_sha256": "0".repeat(64), "heading": "Manual",
                    "heading_path": ["Manual"], "score": 0.5, "snippet": "Guide",
                    "snippet_citation": snippet_citation, "unit_bytes": 50
                }],
            });
            let fit = |metadata| {
                let output =
                    fit_evidence_prefix(budget, metadata, &["matches"], "omitted_matches").unwrap();
                if structured {
                    output["structuredContent"].clone()
                } else {
                    serde_json::from_str(output["content"][0]["text"].as_str().unwrap()).unwrap()
                }
            };
            assert_eq!(fit(metadata.clone()), metadata);

            metadata["matches"][0]["heading"] = json!("\\".repeat(300_000));
            let fitted = fit(metadata.clone());
            assert_eq!(fitted["match_outcome"], "matched");
            assert_eq!(fitted["matches"].as_array().unwrap().len(), 1);
            let hit = &fitted["matches"][0];
            assert_eq!(hit["citation"], citation);
            assert_eq!(hit["snippet"], "");
            assert_eq!(hit.get("snippet_citation"), Some(&Value::Null));

            let mut oversized = metadata;
            oversized["matches"][0]["url"] = json!("a".repeat(300_000));
            assert!(matches!(
                fit_evidence_prefix(budget, oversized, &["matches"], "omitted_matches"),
                Err(EvidenceError::BudgetExceeded(_))
            ));
        }
    }

    #[tokio::test]
    async fn evidence_error_keeps_fetch_classification_and_fits_escaped_diagnostics() {
        let id = json!("\"\\\t".repeat(160));
        let budget = WireBudget {
            id: &id,
            structured: true,
        };
        let error = FetchError::Blocked {
            status: 403,
            url: "https://example.com".into(),
            reason: crate::policy::BlockReason::OriginForbidden,
            detail: "\"\\\n🚀".repeat(70_000),
        };
        let result = evidence_tool_error(budget, &error.into());
        assert!(budget.response_len(&result) < 262_144);
        let result = emitted_result(&id, Ok(result)).await;
        assert_eq!(result["isError"], true);
        let payload = &result["structuredContent"];
        assert_eq!(payload["kind"], "blocked");
        assert!(payload.get("exit_code").is_none() && payload["hint"].is_string());
        assert_eq!(payload["block_reason"], "origin_forbidden");
        assert_eq!(payload.as_object().unwrap().len(), 4);
    }
}
