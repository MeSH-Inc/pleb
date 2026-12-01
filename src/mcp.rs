use anyhow::Result;
use clap::ValueEnum;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::context::RuntimeContext;
use crate::crawl::{self, CrawlOptions, MapOptions};
use crate::extract::{
    ExtractMode, ExtractOptions, OutputFormat, ResourceKind, Surface, MAX_SECTION_SELECTORS,
};
use crate::fetch::{
    self, BatchItemFailure, BatchItemResult, BatchItemSuccess, BatchRequest, ContentOutcome,
    FetchError, FetchOptions,
};
use crate::policy::{RenderMode, ResourcePolicy, SourceMode};
use crate::schema::{
    mcp_input_property_keys, mcp_input_schema, SchemaOperation, CRAWL_DEPTH_LIMIT,
    CRAWL_PAGE_LIMIT, MAP_URL_LIMIT, SEARCH_LIMIT, TRAVERSAL_ATTEMPT_LIMIT,
};
use crate::search::{self, Freshness, SearchMode, SearchOptions, SearchProvider};
use crate::transport::cef;
use crate::transport::reveal::{RevealPolicy, MAX_SCROLL_STEPS};

const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MCP_BATCH_URLS: usize = 10;
pub const MAX_MCP_BATCH_TOTAL_CHARS: usize = 120_000;
pub const MAX_MCP_BATCH_RESPONSE_BYTES: usize = 256 * 1024;
const DEFAULT_MCP_BATCH_MAX_CHARS_PER_URL: usize = 12_000;
pub const MAX_MCP_INLINE_EXTRACT_BYTES: usize = 1_572_864;
pub const MAX_MCP_DOCUMENT_OUTPUT_BYTES: usize = 256 * 1024;
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const MAX_MCP_SINGLE_STRUCTURED_BYTES: usize = 64 * 1024;
const DEFAULT_PROTOCOL: &str = "2025-06-18";

fn emits_structured_content(negotiated: Option<&str>) -> bool {
    negotiated == Some("2025-06-18")
}

enum McpLine {
    Eof,
    Line(String),
    Oversized,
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
    let line = String::from_utf8(buf)?;
    Ok(McpLine::Line(line))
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
        let payload: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or(""))?;
        if let Some(message) = payload["error"].as_str().map(str::to_owned) {
            response = fit_diagnostic(message, |diagnostic| {
                let mut payload = payload.clone();
                payload["error"] = json!(diagnostic);
                envelope(&tool_error(payload))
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
                "instructions": "pleb fetches web pages locally via Chrome's network stack (Cronet) and offscreen Chromium (CEF) to resolve datacenter-IP and bot-User-Agent 403 blocks cleanly. Use pleb_fetch whenever a remote fetch is blocked or returns an empty JS shell."
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let params_obj = params
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::invalid_params("tools/call requires an object params"))?;
            let name = params_obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| RpcError::invalid_params("missing tool name"))?;
            let args = match params_obj.get("arguments") {
                None => serde_json::Map::new(),
                Some(Value::Object(map)) => map.clone(),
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
                &args,
            )
            .await
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "pleb_fetch",
            "description": "Fetch URLs (single local/public, batch public).",
            "inputSchema": mcp_input_schema(SchemaOperation::Fetch)
        },
        {
            "name": "pleb_search",
            "description": "Search with DuckDuckGo fallback.",
            "inputSchema": mcp_input_schema(SchemaOperation::Search)
        },
        {
            "name": "pleb_crawl",
            "description": "Crawl same-origin pages.",
            "inputSchema": mcp_input_schema(SchemaOperation::Crawl)
        },
        {
            "name": "pleb_map",
            "description": "Discover sitemap and page URLs.",
            "inputSchema": mcp_input_schema(SchemaOperation::Map)
        },
        {
            "name": "pleb_extract",
            "description": "Extract inline text or staged PDFs offline.",
            "inputSchema": mcp_input_schema(SchemaOperation::Extract)
        },
        {
            "name": "pleb_status",
            "description": "Report renderer and cache status.",
            "inputSchema": mcp_input_schema(SchemaOperation::Status)
        }
    ])
}

async fn call_tool(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    name: &str,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    use SchemaOperation::*;
    let operation = match name {
        "pleb_fetch" => Fetch,
        "pleb_extract" => Extract,
        "pleb_search" => Search,
        "pleb_crawl" => Crawl,
        "pleb_map" => Map,
        "pleb_status" => Status,
        _ => return Err(RpcError::invalid_params(format!("unknown tool: {name}"))),
    };
    let allowed = mcp_input_property_keys(operation);
    if let Some(key) = args.keys().find(|key| !allowed.contains(*key)) {
        return Err(RpcError::invalid_params(format!(
            "unknown argument '{key}' for {name}"
        )));
    }
    match operation {
        Fetch => call_fetch(ctx, budget, args).await,
        Extract => call_extract(ctx, budget.structured, args).await,
        Search => call_search(ctx, budget, args).await,
        Crawl => call_crawl(ctx, budget, args).await,
        Map => call_map(ctx, budget, args).await,
        Status => format_mcp_status(budget, build_mcp_status(ctx)),
        All => unreachable!("all is a catalog selector"),
    }
}

pub(crate) const BATCH_ITEM_OPTIONS: &[&str] = &[
    "section",
    "sections",
    "outline",
    "focus",
    "max_bytes",
    "metadata_only",
    "expected_sha256",
    "resource_kinds",
];

pub(crate) const BATCH_FORBIDDEN_OPTIONS: &[&str] = &[
    "wait_for_selector",
    "reveal",
    "scroll",
    "stage_resources",
    "proxy",
];

pub(crate) const REQUESTS_EXCLUDED_OPTIONS: &[&str] = &["url", "urls", "no_navigate", "offset"];

async fn call_fetch(
    ctx: &Arc<RuntimeContext>,
    budget: WireBudget<'_>,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let batch_requests = args
        .get("requests")
        .map(|value| bounded_array(value, "requests", MAX_MCP_BATCH_URLS))
        .transpose()?;
    if batch_requests.is_some() {
        for key in REQUESTS_EXCLUDED_OPTIONS.iter().chain(BATCH_ITEM_OPTIONS) {
            if args.contains_key(*key) {
                return Err(RpcError::invalid_params(format!(
                    "'requests' cannot be combined with top-level '{key}'"
                )));
            }
        }
    }
    let no_navigate = opt_bool(args, "no_navigate")?.unwrap_or(false);
    let has_url = !matches!(args.get("url"), None | Some(Value::Null));
    let batch_urls = match args.get("urls") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            if has_url {
                return Err(RpcError::invalid_params(
                    "'url' and 'urls' are mutually exclusive",
                ));
            }
            if no_navigate {
                return Err(RpcError::invalid_params(
                    "'urls' cannot be combined with 'no_navigate'",
                ));
            }
            if items.is_empty() || items.len() > MAX_MCP_BATCH_URLS {
                return Err(RpcError::invalid_params(format!(
                    "'urls' must contain between 1 and {MAX_MCP_BATCH_URLS} URLs"
                )));
            }
            let mut validated = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let raw = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RpcError::invalid_params(format!(
                            "'urls[{idx}]' must be a non-empty http or https URL string"
                        ))
                    })?;
                validated.push(validate_public_seed(ctx, raw, &format!("urls[{idx}]"))?);
            }
            Some(validated)
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "parameter 'urls' must be an array of http/https URL strings",
            ));
        }
    };

    let is_batch = batch_urls.is_some() || batch_requests.is_some();
    let url = if is_batch {
        None
    } else {
        match args.get("url") {
            None | Some(Value::Null) => {
                if no_navigate {
                    None
                } else {
                    return Err(RpcError::invalid_params(
                        "missing required parameter 'url', 'urls', or 'requests'",
                    ));
                }
            }
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(RpcError::invalid_params(
                        "parameter 'url' must be a non-empty http or https URL",
                    ));
                }
                let parsed = fetch::parse_http_url(trimmed)
                    .map_err(|e| RpcError::invalid_params(e.to_string()))?;
                Some(parsed.to_string())
            }
            Some(_) => {
                return Err(RpcError::invalid_params("parameter 'url' must be a string"));
            }
        }
    };

    let format = parse_opt_enum::<OutputFormat>(args, "format")?.unwrap_or(OutputFormat::Markdown);
    if format == OutputFormat::Raw {
        return Err(RpcError::invalid_params(
            "format 'raw' is not supported over MCP; use markdown, html, text, or axtree",
        ));
    }
    let mode = parse_opt_enum::<ExtractMode>(args, "extract")?.unwrap_or(ExtractMode::Clean);
    let expand =
        parse_opt_enum::<crate::extract::ExpandPolicy>(args, "expand")?.unwrap_or_default();
    let reveal = parse_opt_enum::<RevealPolicy>(args, "reveal")?.unwrap_or_default();
    let scroll = opt_nonneg_usize(args, "scroll")?.unwrap_or(0);
    let render = parse_opt_enum::<RenderMode>(args, "render")?.unwrap_or(RenderMode::Auto);
    let source = parse_opt_enum::<SourceMode>(args, "source")?.unwrap_or(SourceMode::Auto);
    let resources = parse_opt_enum::<ResourcePolicy>(args, "resources")?.unwrap_or_default();
    let tools = parse_opt_enum::<crate::policy::ToolPolicy>(args, "tools")?.unwrap_or_default();
    let stage_resources = opt_string_list(args, "stage_resources")?;
    let max_chars_per_url = opt_positive_usize(args, "max_chars_per_url")?;
    let no_images = opt_bool(args, "no_images")?.unwrap_or(false);
    let no_links = opt_bool(args, "no_links")?.unwrap_or(false);
    let no_rewrite = opt_bool(args, "no_rewrite")?.unwrap_or(false);
    let no_cache = opt_bool(args, "no_cache")?.unwrap_or(false);
    let wait_for_selector = opt_nonempty_str(args, "wait_for_selector")?;
    let respect_robots = opt_bool(args, "respect_robots")?.unwrap_or(false);

    if scroll > MAX_SCROLL_STEPS {
        return Err(RpcError::invalid_params(format!(
            "'scroll' must be between 0 and {MAX_SCROLL_STEPS}"
        )));
    }
    let has_browser_actions = reveal != RevealPolicy::None || scroll > 0;
    if has_browser_actions && no_navigate {
        return Err(RpcError::invalid_params(
            "'no_navigate' is passive and cannot be combined with 'reveal' or 'scroll'",
        ));
    }
    if has_browser_actions && render == RenderMode::Cronet {
        return Err(RpcError::invalid_params(
            "'reveal' and 'scroll' require a browser renderer (render='cef', 'cdp', or 'auto')",
        ));
    }
    if expand != crate::extract::ExpandPolicy::None && format == OutputFormat::Axtree {
        return Err(RpcError::invalid_params(
            "'expand' cannot be combined with format 'axtree'",
        ));
    }
    let has_stage_request = !stage_resources.is_empty();
    let mut opts = FetchOptions {
        extract: ExtractOptions {
            format,
            mode,
            expand,
            include_images: !no_images,
            include_links: !no_links,
            ..Default::default()
        },
        render,
        reveal,
        scroll_steps: scroll,
        source,
        resources,
        tools,
        stage_resources,
        wait_for_selector,
        respect_robots,
        apply_rewrites: !no_rewrite,
        no_cache,
        ..Default::default()
    };
    let metadata_only = apply_fetch_projection(&mut opts, args)?;

    if is_batch {
        if ctx.config.proxy.is_some() {
            return Err(RpcError::invalid_params(
                "MCP public batch is unsupported when an explicit proxy is configured",
            ));
        }
        for key in BATCH_FORBIDDEN_OPTIONS {
            if args.contains_key(*key) {
                return Err(RpcError::invalid_params(format!(
                    "MCP public batch forbids '{key}'"
                )));
            }
        }
        if matches!(render, RenderMode::Cef | RenderMode::Cdp)
            || format == OutputFormat::Axtree
            || !matches!(resources, ResourcePolicy::None | ResourcePolicy::Manifest)
        {
            return Err(RpcError::invalid_params(
                "MCP public batch requires render='auto' or 'cronet', forbids format='axtree', and permits only resources='none' or 'manifest'",
            ));
        }
        opts.public_only = !ctx.config.allow_local_mcp_batch_for_tests;
        opts.render = RenderMode::Cronet;
        let requests = if let Some(items) = batch_requests {
            items
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    parse_batch_request(ctx, value, &opts).map_err(|error| {
                        RpcError::invalid_params(format!("requests[{index}]: {}", error.message))
                    })
                })
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            if args.contains_key("expected_sha256") {
                return Err(RpcError::invalid_params(
                    "'expected_sha256' cannot be combined with 'urls'; use 'requests' for per-item digests",
                ));
            }
            batch_urls
                .expect("batch URL list was validated")
                .into_iter()
                .map(|url| BatchRequest {
                    url,
                    fetch: opts.clone(),
                    metadata_only,
                })
                .collect()
        };

        let item_count = requests.len();
        preflight_mcp_batch(budget, requests.iter().map(|request| request.url.as_str()))?;

        let per_url_char_cap = max_chars_per_url
            .unwrap_or(DEFAULT_MCP_BATCH_MAX_CHARS_PER_URL)
            .min((MAX_MCP_BATCH_TOTAL_CHARS / item_count).max(1));

        let ceilings: Vec<_> = requests
            .iter()
            .map(|request| request.fetch.extract.max_bytes)
            .collect();
        let mut results =
            fetch::fetch_batch_requests(Arc::clone(ctx), requests, 4, |_, _| {}).await;
        results.sort_by_key(|(idx, _)| *idx);
        let ordered = results
            .into_iter()
            .map(|(index, item)| (item, ceilings[index]))
            .collect();
        return format_mcp_batch_output(
            budget,
            ordered,
            per_url_char_cap,
            format == OutputFormat::Markdown,
        );
    }

    if no_navigate {
        if render != RenderMode::Cdp {
            return Err(RpcError::invalid_params(
                "'no_navigate' requires render='cdp'",
            ));
        }
        if ctx.config.proxy.is_some() {
            return Err(RpcError::invalid_params(
                "'no_navigate' cannot be combined with --proxy",
            ));
        }
        let Some(cdp_raw) = ctx.configured_cdp_url() else {
            return Err(RpcError::invalid_params(
                "'no_navigate' requires PLEB_CDP_URL / --cdp-url pointing to ws://<loopback>/devtools/page/<id>",
            ));
        };
        if let Err(err) = crate::transport::cdp::validate_loopback_page_cdp_url(&cdp_raw) {
            return Err(RpcError::invalid_params(err.to_string()));
        }
        if source == SourceMode::Negotiate
            || respect_robots
            || !matches!(resources, ResourcePolicy::None | ResourcePolicy::Manifest)
            || has_stage_request
        {
            return Err(RpcError::invalid_params(
                "'no_navigate' forbids source='negotiate', respect_robots=true, stage_resources, and network resources policies",
            ));
        }
    }

    opts.extract.max_bytes =
        document_max_bytes(opts.extract.max_bytes, opts.extract.focus.is_some());

    let target = if no_navigate {
        fetch::FetchTarget::AttachCdp {
            expected_origin: url,
        }
    } else {
        fetch::FetchTarget::Navigate(url.expect("validated above"))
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
                &opts.extract,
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
        Err(err) => Ok(tool_error_from_fetch(&err)),
    }
}

fn parse_batch_request(
    ctx: &RuntimeContext,
    value: &Value,
    shared: &FetchOptions,
) -> std::result::Result<BatchRequest, RpcError> {
    let args = value
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("expected an object"))?;
    for (key, value) in args {
        if key != "url" && !BATCH_ITEM_OPTIONS.contains(&key.as_str()) {
            return Err(RpcError::invalid_params(format!(
                "unknown property '{key}'"
            )));
        }
        if value.is_null() {
            return Err(RpcError::invalid_params(format!("'{key}' cannot be null")));
        }
    }
    let url = validate_public_seed(ctx, &required_str(args, "url")?, "url")?;
    let mut fetch = shared.clone();
    let metadata_only = apply_fetch_projection(&mut fetch, args)?;
    Ok(BatchRequest {
        url,
        fetch,
        metadata_only,
    })
}

fn apply_fetch_projection(
    options: &mut FetchOptions,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<bool, RpcError> {
    let extract = &mut options.extract;
    extract.focus = opt_nonempty_str(args, "focus")?;
    extract.sections = parse_sections(args)?;
    extract.resource_kinds = parse_resource_kinds(args)?;
    extract.outline = opt_bool(args, "outline")?.unwrap_or(false);
    extract.offset = opt_nonneg_usize(args, "offset")?.unwrap_or(0);
    extract.max_bytes = opt_positive_usize(args, "max_bytes")?;
    validate_extract_projection_params(
        extract.format,
        extract.focus.is_some(),
        &extract.sections,
        extract.outline,
        extract.offset,
    )?;
    options.expected_sha256 = args
        .get("expected_sha256")
        .map(|value| {
            let raw = value
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("'expected_sha256' must be a string"))?;
            fetch::normalize_sha256_hex(raw).map_err(RpcError::invalid_params)
        })
        .transpose()?;
    Ok(opt_bool(args, "metadata_only")?.unwrap_or(false))
}

fn bounded_array<'a>(
    value: &'a Value,
    key: &str,
    max: usize,
) -> std::result::Result<&'a [Value], RpcError> {
    value
        .as_array()
        .filter(|items| (1..=max).contains(&items.len()))
        .map(Vec::as_slice)
        .ok_or_else(|| {
            RpcError::invalid_params(format!("'{key}' must be an array of 1 to {max} items"))
        })
}

fn section_selector(value: &Value) -> std::result::Result<String, RpcError> {
    value
        .as_str()
        .map(str::trim)
        .filter(|selector| !selector.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("section selectors must be nonblank strings"))
}

fn parse_sections(
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Vec<String>, RpcError> {
    match (args.get("section"), args.get("sections")) {
        (Some(_), Some(_)) => Err(RpcError::invalid_params(
            "'section' and 'sections' are mutually exclusive",
        )),
        (Some(value), None) => Ok(vec![section_selector(value)?]),
        (None, Some(value)) => bounded_array(value, "sections", MAX_SECTION_SELECTORS)?
            .iter()
            .map(section_selector)
            .collect(),
        (None, None) => Ok(Vec::new()),
    }
}

fn parse_resource_kinds(
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Vec<ResourceKind>, RpcError> {
    match args.get("resource_kinds") {
        None => Ok(Vec::new()),
        Some(value) => bounded_array(
            value,
            "resource_kinds",
            ResourceKind::value_variants().len(),
        )?
        .iter()
        .map(|item| {
            let kind = item.as_str().and_then(|name| {
                ResourceKind::value_variants()
                    .iter()
                    .copied()
                    .find(|kind| kind.as_str() == name)
            });
            kind.ok_or_else(|| RpcError::invalid_params("invalid 'resource_kinds' item"))
        })
        .collect(),
    }
}

fn append_discovery_cues(
    lines: &mut Vec<String>,
    options: &ExtractOptions,
    resources: &[crate::extract::ResourceDescriptor],
    tools: &[crate::extract::WebMcpToolDescriptor],
    ui_gates: &[crate::extract::UiGateDescriptor],
    surface: Surface,
) {
    let allow_expand = matches!(options.mode, ExtractMode::Clean | ExtractMode::Article)
        && matches!(options.format, OutputFormat::Markdown | OutputFormat::Text);
    lines.extend(
        [
            fetch::format_resource_cue(resources, surface),
            crate::extract::format_webmcp_cue(tools, surface),
            crate::extract::format_ui_gates_cue(ui_gates, allow_expand, surface),
        ]
        .into_iter()
        .flatten(),
    );
}

/// Return `(end_byte, char_truncated)` for the prefix of `s` up to `max_chars` Unicode scalars.
fn char_limit_byte_end(s: &str, max_chars: usize) -> (usize, bool) {
    for (idx, (byte_pos, _)) in s.char_indices().enumerate() {
        if idx == max_chars {
            return (byte_pos, true);
        }
    }
    (s.len(), false)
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

    fn fits(self, result: &Value) -> bool {
        json_line_len(&json!({"jsonrpc": "2.0", "id": self.id, "result": result}))
            <= MAX_MCP_BATCH_RESPONSE_BYTES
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
        candidate(fitting_item_count(maximum, |count| {
            self.fits(&candidate(count))
        }))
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
    for field in ["representation_url", "warning", "sections"] {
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
                    strategy: "network".into(),
                    content_outcome: ContentOutcome::Complete,
                    acquired_sha256: "0".repeat(64),
                    escalated: false,
                    cached: false,
                    truncated: true,
                    next_offset: None,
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
    fit_mcp_batch_output(budget, &items, 0, false, true).map(|_| ())
}

fn format_mcp_batch_output(
    budget: WireBudget<'_>,
    mut items: Vec<(BatchItemResult, Option<usize>)>,
    max_chars_per_url: usize,
    markdown: bool,
) -> Result<Value, RpcError> {
    loop {
        let result = fit_mcp_batch_output(budget, &items, max_chars_per_url, markdown, false);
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
            url: std::mem::take(&mut success.url),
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
    max_chars_per_url: usize,
    markdown: bool,
    minimum_only: bool,
) -> Result<Value, RpcError> {
    let total = items.len();
    let bodies: Vec<_> = items
        .iter()
        .map(|(item, _)| match item {
            BatchItemResult::Success(item) => item.content.as_deref().map(|raw| {
                let (end, truncated) = char_limit_byte_end(raw, max_chars_per_url);
                (raw, end, truncated)
            }),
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
    let char_notice = format!("\n\n[... truncated to {max_chars_per_url} chars]");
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
                    let cut = body.map(|(raw, end, char_truncated)| {
                        cut_body(
                            raw,
                            end.min(cap),
                            *item_max_bytes,
                            item.slice_origin,
                            item.next_offset,
                            markdown,
                            if char_truncated && end <= cap {
                                &char_notice
                            } else {
                                "\n\n[... truncated for batch wire limit]"
                            },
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
        .map(|(_, end, _)| *end)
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

async fn call_extract(
    ctx: &Arc<RuntimeContext>,
    structured: bool,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let inline_content = match args.get("content") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(RpcError::invalid_params("'content' must be a string"));
        }
    };
    let artifact_ref = opt_nonempty_str(args, "artifact_path")?;

    if inline_content.is_some() == artifact_ref.is_some() {
        return Err(RpcError::invalid_params(
            "provide exactly one of 'content' or 'artifact_path'",
        ));
    }

    let start = Instant::now();
    let url = opt_nonempty_str(args, "url")?;
    let parsed_url = fetch::offline_base_url(url.as_deref()).map_err(RpcError::invalid_params)?;

    let format = parse_opt_enum::<OutputFormat>(args, "format")?.unwrap_or(OutputFormat::Markdown);
    if matches!(format, OutputFormat::Raw | OutputFormat::Axtree) {
        return Err(RpcError::invalid_params(
            "pleb_extract supports only format 'markdown', 'text', or 'html'",
        ));
    }
    let mode = parse_opt_enum::<ExtractMode>(args, "extract")?.unwrap_or(ExtractMode::Clean);
    let expand =
        parse_opt_enum::<crate::extract::ExpandPolicy>(args, "expand")?.unwrap_or_default();
    let resources = parse_opt_enum::<ResourcePolicy>(args, "resources")?.unwrap_or_default();
    if !matches!(resources, ResourcePolicy::None | ResourcePolicy::Manifest) {
        return Err(RpcError::invalid_params(
            "pleb_extract supports only resources='none' or 'manifest'",
        ));
    }
    let tools = parse_opt_enum::<crate::policy::ToolPolicy>(args, "tools")?.unwrap_or_default();
    let focus = opt_nonempty_str(args, "focus")?;
    let sections = parse_sections(args)?;
    let resource_kinds = parse_resource_kinds(args)?;
    let outline = opt_bool(args, "outline")?.unwrap_or(false);
    let offset = opt_nonneg_usize(args, "offset")?.unwrap_or(0);
    let max_bytes = document_max_bytes(opt_positive_usize(args, "max_bytes")?, focus.is_some());
    let no_images = opt_bool(args, "no_images")?.unwrap_or(false);
    let no_links = opt_bool(args, "no_links")?.unwrap_or(false);
    let metadata_only = opt_bool(args, "metadata_only")?.unwrap_or(false);
    let explicit_ct = opt_nonempty_str(args, "content_type")?;

    validate_extract_projection_params(format, focus.is_some(), &sections, outline, offset)?;

    let (raw_bytes, initial_content_type): (Vec<u8>, String) = if let Some(text) = inline_content {
        if text.len() > MAX_MCP_INLINE_EXTRACT_BYTES {
            return Err(RpcError::invalid_params(format!(
                "'content' exceeded {MAX_MCP_INLINE_EXTRACT_BYTES} byte inline limit; stage large inputs and pass 'artifact_path'"
            )));
        }
        let bytes = text.into_bytes();
        let ct = explicit_ct.clone().unwrap_or_else(|| {
            fetch::infer_offline_content_type(None, parsed_url.path()).to_string()
        });
        let without_bom = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let trimmed_inline = without_bom
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|i| &without_bom[i..])
            .unwrap_or(&[]);
        let starts_with_pdf = trimmed_inline.starts_with(b"%PDF-");
        let is_textual_with_embedded_marker = !starts_with_pdf
            && (crate::extract::has_positive_html_prefix(&bytes)
                || explicit_ct
                    .as_deref()
                    .and_then(|raw| crate::extract::extract_mime(Some(raw)))
                    .is_some_and(|m| {
                        !matches!(m.as_str(), "application/pdf" | "application/x-pdf")
                    })
                || trimmed_inline.starts_with(b"{")
                || trimmed_inline.starts_with(b"["));
        if !is_textual_with_embedded_marker && crate::artifacts::has_pdf_magic(&bytes) {
            return Err(RpcError::invalid_params(
                "binary PDFs cannot be passed as inline 'content'; pass a staged 'artifact_path'",
            ));
        }
        (bytes, ct)
    } else {
        let raw_ref = artifact_ref.expect("checked XOR above");
        let (basename, ext) = resolve_confined_artifact_basename(&ctx.config.state_dir, &raw_ref)?;
        read_confined_artifact_bytes_and_type(
            &ctx.config.state_dir,
            &basename,
            ext.as_deref(),
            explicit_ct.as_deref(),
            parsed_url.path(),
        )?
    };
    let extract_opts = ExtractOptions {
        format,
        mode,
        expand,
        include_images: !no_images,
        include_links: !no_links,
        max_bytes,
        focus,
        sections,
        resource_kinds,
        outline,
        offset,
    };

    let offline = match fetch::extract_offline_bytes(
        &raw_bytes,
        &parsed_url,
        initial_content_type,
        &extract_opts,
        resources == ResourcePolicy::Manifest,
        tools == crate::policy::ToolPolicy::Manifest,
        ctx.config.pdf_worker_executable.as_deref(),
    )
    .await
    {
        Ok(res) => res,
        Err(fetch::OfflineExtractError::UnsupportedContent(error)) => {
            return Ok(tool_error(json!({
                "error": error,
                "kind": "unsupported_content_type",
                "exit_code": 5,
            })));
        }
        Err(fetch::OfflineExtractError::Extract(err)) => {
            return Ok(tool_error(json!({
                "error": err.to_string(),
                "kind": "extract_error",
                "exit_code": 1,
            })));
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
        set_optional(&mut metadata, "url", url);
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
        &extract_opts,
        if resources == ResourcePolicy::None {
            &doc.resources
        } else {
            &[]
        },
        if tools == crate::policy::ToolPolicy::None {
            &doc.tools
        } else {
            &[]
        },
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

fn validate_extract_projection_params(
    format: OutputFormat,
    has_focus: bool,
    sections: &[String],
    outline: bool,
    offset: usize,
) -> std::result::Result<(), RpcError> {
    crate::extract::validate_projection_options(format, has_focus, sections, outline, offset, false)
        .map_err(RpcError::invalid_params)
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
    if declared_html || crate::extract::has_positive_html_prefix(prefix) {
        let ct = if declared_html {
            explicit_ct
                .unwrap_or("text/html; charset=utf-8")
                .to_string()
        } else {
            "text/html; charset=utf-8".to_string()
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

    // Read a bounded 1024-byte prefix from the verified FD to determine exact type & limit once.
    let mut buf = Vec::new();
    (&mut file)
        .take(1024)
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
        .take(1024)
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
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let query = required_str(args, "query")?;
    let limit = opt_u32_range(args, "limit", 1, SEARCH_LIMIT)?.unwrap_or(8) as usize;
    let provider =
        parse_opt_enum::<SearchProvider>(args, "provider")?.unwrap_or(SearchProvider::Auto);
    let mode = parse_opt_enum::<SearchMode>(args, "mode")?.unwrap_or(SearchMode::Auto);
    let freshness = parse_opt_enum::<Freshness>(args, "freshness")?;
    let site = opt_nonempty_str(args, "site")?;
    let urls_only = opt_bool(args, "urls_only")?.unwrap_or(false);
    let extra_snippets = opt_bool(args, "extra_snippets")?.unwrap_or(false);

    let opts = SearchOptions {
        limit,
        provider,
        mode,
        freshness,
        site,
        extra_snippets,
    };
    match search::search(ctx, &query, &opts).await {
        Ok(response) => format_mcp_search(budget, response, urls_only, limit),
        Err(err) => Ok(tool_error(json!({
            "error": err.to_string(),
            "kind": "search_error",
            "exit_code": 1,
        }))),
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
    let text = serde_json::to_string_pretty(&status).expect("status is serializable");
    if let Some(pretty) = budget.fitting(budget.success(text, || status.clone())) {
        return Ok(pretty);
    }
    let summary = format!(
        "Cronet enabled: {} | CEF: {} | CDP configured: {}",
        status["cronet_enabled"],
        status["cef_renderer"]["status"]
            .as_str()
            .unwrap_or_default(),
        status["cdp_renderer"]["configured"],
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
                let extract = crawl::extract_mode_arg(result.extract_mode, " extract=");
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
    let assemble = |urls, leaves, failures| {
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

fn fitting_item_count(maximum: usize, fits: impl Fn(usize) -> bool) -> usize {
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

fn validate_public_seed(
    ctx: &RuntimeContext,
    raw: &str,
    parameter: &str,
) -> std::result::Result<String, RpcError> {
    let parsed = fetch::parse_http_url(raw)
        .map_err(|err| RpcError::invalid_params(format!("invalid '{parameter}': {err}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RpcError::invalid_params(format!(
            "'{parameter}' must not contain userinfo credentials"
        )));
    }
    if !ctx.config.allow_local_mcp_batch_for_tests
        && crate::policy::is_local_or_private_host(parsed.host_str().unwrap_or(""))
    {
        return Err(RpcError::invalid_params(format!(
            "'{parameter}' targets a local or private host, which is disallowed in MCP batch mode"
        )));
    }
    Ok(parsed.into())
}

async fn call_crawl(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let url = validate_public_seed(ctx, &required_str(args, "url")?, "url")?;
    let max_depth = opt_u32_range(args, "depth", 0, CRAWL_DEPTH_LIMIT)?.unwrap_or(2);
    let max_pages = opt_u32_range(args, "max_pages", 1, CRAWL_PAGE_LIMIT)?.unwrap_or(10);
    let extract_mode =
        parse_opt_enum::<ExtractMode>(args, "extract")?.unwrap_or(ExtractMode::Clean);
    let path_filter = opt_nonempty_str(args, "path_filter")?;
    let focus = opt_nonempty_str(args, "focus")?;
    let max_attempts = opt_u32_range(args, "max_attempts", 1, TRAVERSAL_ATTEMPT_LIMIT)?;
    let max_output_bytes = opt_positive_usize(args, "max_output_bytes")?;
    let no_cache = opt_bool(args, "no_cache")?.unwrap_or(false);
    let include_document_leaves = opt_bool(args, "include_leaves")?.unwrap_or(false);
    let respect_robots = opt_bool(args, "respect_robots")?.unwrap_or(true);

    let opts = CrawlOptions {
        max_depth,
        max_pages,
        format: OutputFormat::Markdown,
        extract_mode,
        respect_robots,
        path_filter,
        max_attempts,
        max_output_bytes,
        focus,
        no_cache,
        public_only: !ctx.config.allow_local_mcp_batch_for_tests,
        include_document_leaves,
        ..Default::default()
    };

    match crawl::crawl(ctx, &url, opts).await {
        Ok(result) => format_mcp_crawl_output(budget, &result, &url),
        Err(err) => match err.downcast::<FetchError>() {
            Ok(fetch_err) => Ok(tool_error_from_fetch(&fetch_err)),
            Err(other) => Ok(tool_error(json!({
                "error": other.to_string(),
                "kind": "crawl_error",
                "exit_code": 1,
            }))),
        },
    }
}

async fn call_map(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let url = validate_public_seed(ctx, &required_str(args, "url")?, "url")?;
    let limit = opt_u32_range(args, "limit", 1, MAP_URL_LIMIT)?.unwrap_or(100);
    let use_sitemap = opt_bool(args, "use_sitemap")?.unwrap_or(true);
    let path_filter = opt_nonempty_str(args, "path_filter")?;
    let max_attempts = opt_u32_range(args, "max_attempts", 1, TRAVERSAL_ATTEMPT_LIMIT)?;
    let no_cache = opt_bool(args, "no_cache")?.unwrap_or(false);
    let respect_robots = opt_bool(args, "respect_robots")?.unwrap_or(true);

    let opts = MapOptions {
        limit,
        use_sitemap,
        respect_robots,
        path_filter,
        max_attempts,
        no_cache,
        public_only: !ctx.config.allow_local_mcp_batch_for_tests,
    };

    match crawl::map(ctx, &url, opts).await {
        Ok(result) if budget.structured => format_structured_map(budget, &result, &url),
        Ok(result) => {
            let host = crawl::url_host_or_raw(&url);
            budget.require_fit(tool_ok(format_mcp_map_output(budget.id, &result, &host)))
        }
        Err(err) => match err.downcast::<FetchError>() {
            Ok(fetch_err) => Ok(tool_error_from_fetch(&fetch_err)),
            Err(other) => Ok(tool_error(json!({
                "error": other.to_string(),
                "kind": "map_error",
                "exit_code": 1,
            }))),
        },
    }
}

fn build_mcp_status(ctx: &RuntimeContext) -> Value {
    let cef_renderer = cef::probe_renderer_with_override(
        &ctx.config.state_dir,
        ctx.config.cef_renderer_executable.as_deref(),
    )
    .to_status();

    let cdp_url = ctx
        .configured_cdp_url()
        .map(|u| crate::transport::cdp::sanitize_cdp_url_for_display(&u));
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "cronet_enabled": cfg!(feature = "cronet"),
        "cef_renderer": cef_renderer,
        "cdp_renderer": {
            "configured": cdp_url.is_some(),
            "url": cdp_url,
            "prefer_cdp": ctx.config.prefer_cdp,
        },
        "state_dir": ctx.config.state_dir.display().to_string(),
        "page_cache": crate::policy::page_cache::page_cache_stats(&ctx.config.state_dir),
    })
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

fn tool_error(payload: Value) -> Value {
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

fn tool_error_from_fetch(err: &FetchError) -> Value {
    let mut payload = json!({
        "error": err.to_string(),
        "kind": err.kind(),
        "exit_code": err.exit_code(),
    });
    if let Some(reason) = err.block_reason() {
        payload["block_reason"] = json!(reason);
    }
    tool_error(payload)
}

fn required_str(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<String, RpcError> {
    let val = args
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("missing or empty string '{key}'")))?;
    Ok(val.to_string())
}

fn opt_nonempty_str(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<String>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string()).filter(|v| !v.is_empty())),
        Some(_) => Err(RpcError::invalid_params(format!(
            "'{key}' must be a string"
        ))),
    }
}

fn opt_bool(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<bool>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(RpcError::invalid_params(format!(
            "'{key}' must be a boolean"
        ))),
    }
}

fn json_as_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let float = value.as_f64()?;
        // u64::MAX rounds up to 2^64 as f64, which is outside the integer range.
        (float.is_finite() && float >= 0.0 && float.fract() == 0.0 && float < u64::MAX as f64)
            .then_some(float as u64)
    })
}

fn opt_nonneg_usize(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<usize>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = json_as_u64(v).ok_or_else(|| {
                RpcError::invalid_params(format!("'{key}' must be an integer >= 0"))
            })?;
            Ok(Some(n.min(usize::MAX as u64) as usize))
        }
    }
}

fn opt_positive_usize(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<usize>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = json_as_u64(v).ok_or_else(|| {
                RpcError::invalid_params(format!("'{key}' must be an integer >= 1"))
            })?;
            if n == 0 {
                return Err(RpcError::invalid_params(format!("'{key}' must be >= 1")));
            }
            Ok(Some(n.min(usize::MAX as u64) as usize))
        }
    }
}

fn opt_u32_range(
    args: &serde_json::Map<String, Value>,
    key: &str,
    min: u32,
    max: u32,
) -> std::result::Result<Option<u32>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = json_as_u64(v)
                .ok_or_else(|| RpcError::invalid_params(format!("'{key}' must be an integer")))?;
            if n < u64::from(min) || n > u64::from(max) {
                return Err(RpcError::invalid_params(format!(
                    "'{key}' must be between {min} and {max}"
                )));
            }
            Ok(Some(n as u32))
        }
    }
}

fn parse_opt_enum<T: ValueEnum>(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<T>, RpcError> {
    let Some(raw) = opt_nonempty_str(args, key)? else {
        return Ok(None);
    };
    T::from_str(&raw, true)
        .map(Some)
        .map_err(|msg| RpcError::invalid_params(format!("invalid '{key}': {msg}")))
}

fn opt_string_list(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Vec<String>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(s
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        RpcError::invalid_params(format!(
                            "'{key}' array items must be non-empty strings"
                        ))
                    })
            })
            .collect(),
        Some(_) => Err(RpcError::invalid_params(format!(
            "'{key}' must be a comma-separated string or array of strings"
        ))),
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::extract::SliceOrigin;

    fn batch_item(url: &str, body: &str, metadata_only: bool) -> BatchItemResult {
        BatchItemResult::from_result(
            url,
            Ok(fetch::FetchOutput {
                url: url.into(),
                final_url: url.into(),
                status_code: 200,
                content_type: Some("text/markdown".into()),
                title: None,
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
            format_mcp_batch_output(budget, vec![(first, None), (second, None)], 12000, true),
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
        for (raw, ceiling, chars, expected, next_offset) in [
            ("abcdefgh", 8, 3, "abc", 3),
            ("```\nééabcd", 12, 7, "```\néé\n```", 8),
        ] {
            let items = vec![(batch_item(url, raw, false), Some(ceiling))];
            let result =
                emitted_result(&id, format_mcp_batch_output(budget, items, chars, true)).await;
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
            format_mcp_batch_output(budget, vec![(item, None)], 3, true),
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

    #[test]
    fn integer_arguments_accept_exact_json_numbers() {
        let args = json!({"limit": 2.0});
        assert_eq!(
            opt_u32_range(args.as_object().unwrap(), "limit", 1, 10).unwrap(),
            Some(2)
        );
        assert_eq!(json_as_u64(&json!(u64::MAX)), Some(u64::MAX));
        for value in [
            json!(1.5),
            json!(-1.0),
            json!("2"),
            json!(true),
            json!(f64::NAN),
            json!(2.0_f64.powi(64)),
        ] {
            assert_eq!(json_as_u64(&value), None, "{value}");
        }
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
        let batch = emitted_result(&id, format_mcp_batch_output(budget, items, 12000, true)).await;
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
            seed_final_origin: Some("https://canonical.example.com".to_owned()),
            pages,
            extract_mode: ExtractMode::Clean,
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
            urls,
            timing_ms: 1,
            from_sitemap: 5000,
            pages_attempted: 1,
            sitemaps_fetched: 1,
            failed_pages: Vec::new(),
            document_leaves: Vec::new(),
            omitted_document_leaves: 0,
            seed_final_origin: None,
            stop_reason: crawl::TraversalStopReason::ResultLimitReached,
        };
        let response = emitted_result(&id, format_structured_map(budget, &map, seed)).await;
        let text = response["content"][0]["text"].as_str().unwrap();
        let machine = &response["structuredContent"];
        let urls = machine["urls"].as_array().unwrap();
        assert!(!urls.is_empty() && urls.len() < 5000);
        assert_eq!(machine["wire_omitted_urls"], 5000 - urls.len());
        for (retained, url) in urls.iter().zip(&map.urls) {
            assert_eq!(retained, url);
            assert!(!text.contains(url));
        }
    }
}
