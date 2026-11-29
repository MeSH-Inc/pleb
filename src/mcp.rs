use anyhow::Result;
use clap::ValueEnum;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Component, Path};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::context::RuntimeContext;
use crate::crawl::{self, CrawlOptions, MapOptions};
use crate::extract::{ExtractMode, ExtractOptions, OutputFormat};
use crate::fetch::{
    self, BatchFetchOptions, BatchItemResult, ContentOutcome, FetchError, FetchOptions,
};
use crate::policy::{RenderMode, ResourcePolicy, SourceMode};
use crate::search::{self, Freshness, SearchMode, SearchOptions, SearchProvider};
use crate::transport::cef;
use crate::transport::reveal::{RevealPolicy, MAX_SCROLL_STEPS};

const MAX_MCP_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MCP_BATCH_URLS: usize = 10;
pub const MAX_MCP_BATCH_TOTAL_CHARS: usize = 120_000;
pub const MAX_MCP_BATCH_RESPONSE_BYTES: usize = 256 * 1024;
const DEFAULT_MCP_BATCH_MAX_CHARS_PER_URL: usize = 12_000;
pub const MAX_MCP_INLINE_EXTRACT_BYTES: usize = 1_572_864;
pub const MAX_MCP_EXTRACT_OUTPUT_BYTES: usize = 256 * 1024;
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL: &str = "2025-03-26";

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

        let id = obj.get("id").cloned();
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

        match dispatch_method(&ctx, method, params).await {
            Ok(result) => write_json_result(&mut writer, req_id, result).await?,
            Err(rpc_err) => {
                write_json_error(&mut writer, req_id, rpc_err.code, rpc_err.message).await?;
            }
        }
    }

    Ok(())
}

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

async fn write_json_result<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    result: Value,
) -> Result<()> {
    let resp = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    write_json_line(writer, &resp).await
}

async fn write_json_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    code: i64,
    message: impl Into<String>,
) -> Result<()> {
    let resp = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    });
    write_json_line(writer, &resp).await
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
    method: &str,
    params: Option<&Value>,
) -> std::result::Result<Value, RpcError> {
    match method {
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let negotiated = requested
                .filter(|v| SUPPORTED_PROTOCOLS.contains(v))
                .unwrap_or(DEFAULT_PROTOCOL);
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
            call_tool(ctx, name, &args).await
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "pleb_fetch",
            "description": "Fetch a public URL from this machine using Chrome's TLS/HTTP2 stack (Cronet) with automatic CEF/CDP escalation on 403 blocks and JS shells, returning clean Markdown or text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Single http or https URL to fetch (mutually exclusive with 'urls')" },
                    "urls": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 10,
                        "description": "Batch of 1-10 public http/https URLs to fetch concurrently with ordered bounded output (mutually exclusive with 'url' and 'no_navigate')"
                    },
                    "max_chars_per_url": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 120000,
                        "description": "Batch mode only: maximum Unicode characters returned per URL (default 12000; clamped so total chars across items <= 120000)"
                    },
                    "format": {
                        "type": "string",
                        "enum": ["markdown", "html", "text", "axtree"],
                        "description": "Output format (default markdown; axtree inspects the CDP accessibility tree)"
                    },
                    "extract": {
                        "type": "string",
                        "enum": ["clean", "article", "full"],
                        "description": "Extraction scope: clean strips chrome across page (default); article focuses primary <article>/<main>; full preserves verbatim body"
                    },
                    "expand": {
                        "type": "string",
                        "enum": ["none", "tabs", "all"],
                        "description": "In-landmark ARIA disclosure rescue policy: none (default), tabs (paired tabpanels), or all (tabpanels plus aria-expanded=false disclosures)"
                    },
                    "reveal": {
                        "type": "string",
                        "enum": ["none", "tabs", "disclosures", "all"],
                        "description": "Pre-capture DOM reveal policy for unmounted tabs and disclosures inside main content: none (default), tabs, disclosures, or all"
                    },
                    "scroll": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 20,
                        "description": "Bounded progressive downward scroll steps before DOM capture (0-20, default 0)"
                    },
                    "render": {
                        "type": "string",
                        "enum": ["auto", "cef", "cdp", "cronet"],
                        "description": "Transport mode: auto tries Chrome-TLS network fetch and escalates 403/JS shells to CEF/CDP; cronet stays network-only; cef/cdp force browser rendering"
                    },
                    "no_navigate": {
                        "type": "boolean",
                        "description": "Attach read-only to an already-loaded loopback /devtools/page/<id> CDP tab without navigating (requires render='cdp'; url becomes optional origin assertion)"
                    },
                    "source": {
                        "type": "string",
                        "enum": ["auto", "negotiate", "none"],
                        "description": "Source negotiation: auto rewrites GitHub/GitLab/Gist to raw and follows Markdown mirrors; negotiate adds Accept: text/markdown; none disables rewrites"
                    },
                    "resources": {
                        "type": "string",
                        "enum": ["none", "manifest", "transcripts", "diagrams", "all"],
                        "description": "Linked asset handling: none (default) skips asset downloads and appends a zero-fetch Resources cue when diagrams/docs/transcripts exist; manifest appends a Linked Resources table of stable IDs and URLs; transcripts inlines captions; diagrams stages high-salience visuals locally; all stages diagrams/docs/datasets/schemas and inlines transcripts"
                    },
                    "stage_resources": {
                        "type": "string",
                        "description": "Comma-separated stable resource IDs from a prior Resources cue or resources='manifest' (e.g., \"r_a1b2c3d4\") or exact resource URLs to download locally (returns local file paths in a Staged header; transcripts are also inlined). Re-fetches the page on each call."
                    },
                    "focus": { "type": "string", "description": "Optional query for BM25 section projection (markdown/text only; cannot be combined with section or offset)" },
                    "section": { "type": "string", "description": "Optional Markdown heading selector (exact, prefix, or substring match) to return intact section(s) including subsections (cannot be combined with focus)" },
                    "offset": { "type": "integer", "minimum": 0, "description": "Optional byte offset within the extracted output for fence-safe continuation (pass Next-Offset from a prior truncated response; cannot be combined with focus)" },
                    "max_bytes": { "type": "integer", "minimum": 1, "description": "Maximum UTF-8 bytes of returned content" },
                    "no_images": { "type": "boolean", "description": "Omit images in Markdown output (default false)" },
                    "no_links": { "type": "boolean", "description": "Unwrap hyperlink URLs in Markdown output (default false)" },
                    "no_rewrite": { "type": "boolean", "description": "Disable URL rewriting rules (default false)" },
                    "no_cache": { "type": "boolean", "description": "Bypass the local unauthenticated HTTP pagination cache (default false)" },
                    "metadata_only": { "type": "boolean", "description": "Return header metadata only and omit document body (default false)" },
                    "tools": {
                        "type": "string",
                        "enum": ["none", "manifest"],
                        "description": "WebMCP tool indexing: none (default) surfaces a zero-cost Tools cue when tools exist; manifest appends a ## Page Tools (WebMCP) table"
                    },
                    "wait_for_selector": { "type": "string", "description": "CSS selector to wait for when CEF/CDP renders" },
                    "respect_robots": { "type": "boolean", "description": "Enforce robots.txt rules (default false for single-URL fetch)" }
                },
                "required": []
            }
        },
        {
            "name": "pleb_search",
            "description": "Search the web using configured search providers (Brave, Tavily, Serper, Exa, SearXNG) with DuckDuckGo fallback.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "description": "Maximum results (1-20, default 8)" },
                    "provider": { "type": "string", "enum": ["auto", "brave", "tavily", "serper", "exa", "searxng", "duckduckgo", "federated"], "description": "Search backend (auto balances configured keys; federated merges via RRF)" },
                    "mode": { "type": "string", "enum": ["auto", "exact", "semantic"], "description": "Query intent routing hint in auto mode" },
                    "freshness": { "type": "string", "enum": ["day", "week", "month", "year"], "description": "Recency filter window" },
                    "site": { "type": "string", "description": "Restrict results to domain" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "pleb_crawl",
            "description": "Crawl same-origin pages from a seed URL and return clean Markdown.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Starting http or https URL" },
                    "depth": { "type": "integer", "minimum": 0, "maximum": 5, "description": "Maximum BFS link depth (0-5, default 2)" },
                    "max_pages": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum pages to fetch (1-50, default 10)" },
                    "extract": { "type": "string", "enum": ["clean", "article", "full"], "description": "Extraction scope (default clean)" },
                    "path_filter": { "type": "string", "description": "Restrict crawl to URLs whose path starts with prefix" },
                    "respect_robots": { "type": "boolean", "description": "Enforce robots.txt and Crawl-delay (default true)" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "pleb_map",
            "description": "Discover URLs on a website via sitemap.xml and link traversal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Starting http or https URL" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Maximum URLs to return (1-5000, default 100)" },
                    "use_sitemap": { "type": "boolean", "description": "Inspect robots.txt sitemaps and sitemap.xml (default true)" },
                    "path_filter": { "type": "string", "description": "Restrict discovered URLs to path prefix" },
                    "respect_robots": { "type": "boolean", "description": "Enforce robots.txt directives (default true)" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "pleb_extract",
            "description": "Extract clean Markdown, text, or HTML completely offline from inline content (HTML, Markdown, JSON, NDJSON, CSV) or a staged artifact inside <state_dir>/artifacts (including PDFs). Performs zero network requests.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "Inline textual payload (HTML, Markdown, JSON, NDJSON, CSV, plain text; max 1.5 MiB; mutually exclusive with artifact_path)" },
                    "artifact_path": { "type": "string", "description": "Staged artifact basename or path inside <state_dir>/artifacts (supports PDFs and binary-verified staged files; mutually exclusive with content)" },
                    "url": { "type": "string", "description": "Optional credential-free http/https base URL for resolving relative links (never fetched; relative links remain unexpanded when omitted)" },
                    "content_type": { "type": "string", "description": "Optional MIME Content-Type hint (inferred from artifact_path/url extension when omitted)" },
                    "format": {
                        "type": "string",
                        "enum": ["markdown", "text", "html"],
                        "description": "Output format (default markdown)"
                    },
                    "extract": {
                        "type": "string",
                        "enum": ["clean", "article", "full"],
                        "description": "Extraction scope (default clean)"
                    },
                    "expand": {
                        "type": "string",
                        "enum": ["none", "tabs", "all"],
                        "description": "In-landmark ARIA disclosure rescue policy (default none)"
                    },
                    "resources": {
                        "type": "string",
                        "enum": ["none", "manifest"],
                        "description": "Linked resource manifest policy (default none)"
                    },
                    "tools": {
                        "type": "string",
                        "enum": ["none", "manifest"],
                        "description": "WebMCP tool manifest policy (default none)"
                    },
                    "focus": { "type": "string", "description": "Optional BM25 query projection (markdown/text only; cannot be combined with section or offset)" },
                    "section": { "type": "string", "description": "Optional Markdown heading selector (cannot be combined with focus)" },
                    "offset": { "type": "integer", "minimum": 0, "description": "Optional byte offset for fence-safe continuation (cannot be combined with focus)" },
                    "max_bytes": { "type": "integer", "minimum": 1, "description": "Maximum UTF-8 bytes of returned content (default 262144)" },
                    "no_images": { "type": "boolean", "description": "Omit images in Markdown output (default false)" },
                    "no_links": { "type": "boolean", "description": "Unwrap hyperlink URLs in Markdown output (default false)" },
                    "metadata_only": { "type": "boolean", "description": "Return header metadata only and omit document body (default false)" }
                },
                "required": []
            }
        },
        {
            "name": "pleb_status",
            "description": "Inspect local pleb transport readiness (Cronet TLS, CEF v6-meta renderer, CDP endpoint, and state dir).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

async fn call_tool(
    ctx: &Arc<RuntimeContext>,
    name: &str,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    match name {
        "pleb_fetch" => call_fetch(ctx, args).await,
        "pleb_extract" => call_extract(ctx, args).await,
        "pleb_search" => call_search(ctx, args).await,
        "pleb_crawl" => call_crawl(ctx, args).await,
        "pleb_map" => call_map(ctx, args).await,
        "pleb_status" => Ok(tool_ok(build_mcp_status_text(ctx))),
        _ => Err(RpcError::invalid_params(format!("unknown tool: {name}"))),
    }
}

async fn call_fetch(
    ctx: &Arc<RuntimeContext>,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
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
                let parsed = fetch::parse_http_url(raw)
                    .map_err(|e| RpcError::invalid_params(format!("invalid 'urls[{idx}]': {e}")))?;
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(RpcError::invalid_params(format!(
                        "'urls[{idx}]' must not contain userinfo credentials"
                    )));
                }
                let host = parsed.host_str().unwrap_or("");
                if !ctx.config.allow_local_mcp_batch_for_tests
                    && crate::policy::is_local_or_private_host(host)
                {
                    return Err(RpcError::invalid_params(format!(
                        "'urls[{idx}]' targets a local or private host, which is disallowed in MCP batch mode"
                    )));
                }
                validated.push(parsed.to_string());
            }
            Some(validated)
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "parameter 'urls' must be an array of http/https URL strings",
            ));
        }
    };

    let url = if batch_urls.is_some() {
        None
    } else {
        match args.get("url") {
            None | Some(Value::Null) => {
                if no_navigate {
                    None
                } else {
                    return Err(RpcError::invalid_params(
                        "missing required parameter 'url' (or 'urls')",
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
    let focus = opt_nonempty_str(args, "focus")?;
    let section = opt_nonempty_str(args, "section")?;
    let offset = opt_nonneg_usize(args, "offset")?.unwrap_or(0);
    let max_bytes = opt_positive_usize(args, "max_bytes")?;
    let max_chars_per_url = opt_positive_usize(args, "max_chars_per_url")?;
    let no_images = opt_bool(args, "no_images")?.unwrap_or(false);
    let no_links = opt_bool(args, "no_links")?.unwrap_or(false);
    let no_rewrite = opt_bool(args, "no_rewrite")?.unwrap_or(false);
    let no_cache = opt_bool(args, "no_cache")?.unwrap_or(false);
    let metadata_only = opt_bool(args, "metadata_only")?.unwrap_or(false);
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
    if focus.is_some() && !matches!(format, OutputFormat::Markdown | OutputFormat::Text) {
        return Err(RpcError::invalid_params(
            "'focus' is only supported with format 'markdown' or 'text'",
        ));
    }
    if section.is_some() && focus.is_some() {
        return Err(RpcError::invalid_params(
            "'section' cannot be combined with 'focus'",
        ));
    }
    if offset > 0 && focus.is_some() {
        return Err(RpcError::invalid_params(
            "'offset' cannot be combined with 'focus'",
        ));
    }
    if section.is_some() && format != OutputFormat::Markdown {
        return Err(RpcError::invalid_params(
            "'section' is only supported with format 'markdown'",
        ));
    }

    let has_stage_request = !stage_resources.is_empty();

    if let Some(validated_urls) = batch_urls {
        if has_stage_request
            || reveal != RevealPolicy::None
            || scroll > 0
            || render == RenderMode::Cdp
            || format == OutputFormat::Axtree
            || !matches!(resources, ResourcePolicy::None | ResourcePolicy::Manifest)
        {
            return Err(RpcError::invalid_params(
                "MCP batch 'urls' forbids stage_resources, reveal, scroll, render='cdp', format='axtree', and network resources policies (use resources='none' or 'manifest')",
            ));
        }

        let item_count = validated_urls.len();
        let per_url_char_cap = max_chars_per_url
            .unwrap_or(DEFAULT_MCP_BATCH_MAX_CHARS_PER_URL)
            .min((MAX_MCP_BATCH_TOTAL_CHARS / item_count).max(1));

        let opts = FetchOptions {
            extract: ExtractOptions {
                format,
                mode,
                expand,
                include_images: !no_images,
                include_links: !no_links,
                max_bytes,
                focus,
                section,
                offset,
            },
            render,
            reveal: RevealPolicy::None,
            scroll_steps: 0,
            source,
            resources,
            tools,
            stage_resources: Vec::new(),
            wait_for_selector,
            respect_robots,
            apply_rewrites: !no_rewrite,
            no_cache,
            ..Default::default()
        };

        let mut results = fetch::fetch_batch(
            Arc::clone(ctx),
            validated_urls,
            BatchFetchOptions {
                fetch: opts,
                concurrency: 4,
                metadata_only,
            },
            |_, _| {},
        )
        .await;
        results.sort_by_key(|(idx, _)| *idx);
        let ordered: Vec<BatchItemResult> = results.into_iter().map(|(_, item)| item).collect();
        let rendered = format_mcp_batch_output(&ordered, per_url_char_cap, metadata_only);
        return Ok(tool_ok(rendered));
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

    let opts = FetchOptions {
        extract: ExtractOptions {
            format,
            mode,
            expand,
            include_images: !no_images,
            include_links: !no_links,
            max_bytes,
            focus,
            section,
            offset,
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

    let target = if no_navigate {
        fetch::FetchTarget::AttachCdp {
            expected_origin: url,
        }
    } else {
        fetch::FetchTarget::Navigate(url.expect("validated above"))
    };

    match fetch::fetch_target(ctx, target, &opts).await {
        Ok(res) => {
            let mut lines = Vec::new();
            if let Some(ref title) = res.title {
                lines.push(format!("Title: {title}"));
            }
            lines.push(format!("URL: {}", res.final_url));
            if res.cached {
                lines.push(format!(
                    "Status: {} | Strategy: {} | Cached: true | Bytes: {} | Time: {}ms",
                    res.status_code, res.strategy, res.content_bytes, res.timing_ms
                ));
            } else {
                lines.push(format!(
                    "Status: {} | Strategy: {} | Bytes: {} | Time: {}ms",
                    res.status_code, res.strategy, res.content_bytes, res.timing_ms
                ));
            }
            if res.content_outcome != ContentOutcome::Complete {
                let outcome_str = match res.content_outcome {
                    ContentOutcome::Complete => "complete",
                    ContentOutcome::IncompleteShell => "incomplete_shell",
                    ContentOutcome::ImageOnlyDocument => "image_only_document",
                };
                lines.push(format!("Content-Outcome: {outcome_str}"));
            }
            if resources == ResourcePolicy::None && !has_stage_request {
                if let Some(cue) = fetch::format_resource_cue_with_hint(
                    &res.resources,
                    "pass resources=\"manifest\" or stage_resources=\"<ids>\" to pleb_fetch",
                ) {
                    lines.push(cue);
                }
            }
            if tools == crate::policy::ToolPolicy::None {
                if let Some(cue) = crate::extract::webmcp::format_webmcp_cue_with_hint(
                    &res.tools,
                    "pass tools=\"manifest\" to pleb_fetch",
                ) {
                    lines.push(cue);
                }
            }
            let allow_expand_hint = matches!(mode, ExtractMode::Clean | ExtractMode::Article)
                && matches!(format, OutputFormat::Markdown | OutputFormat::Text);
            if let Some(cue) = crate::extract::format_ui_gates_cue_with_hint(
                &res.ui_gates,
                allow_expand_hint,
                None,
                "escalate to browser or attach via no_navigate=true",
            ) {
                lines.push(cue);
            }
            if let Some(staged) = fetch::format_staged_resources_line(&res.resources) {
                lines.push(staged);
            }
            if let Some(ref warning) = res.warning {
                lines.push(format!("Warning: {warning}"));
            }
            if let Some(next_offset) = res.next_offset {
                lines.push(format!(
                    "Next-Offset: {next_offset} (pass offset={next_offset} to pleb_fetch for continuation)"
                ));
            }
            let text = if metadata_only {
                lines.join("\n")
            } else {
                format!("{}\n\n{}", lines.join("\n"), res.content)
            };
            Ok(tool_ok(text))
        }
        Err(err) => Ok(tool_error_from_fetch(&err)),
    }
}

fn slice_unicode_chars(s: &str, max_chars: usize) -> (String, bool) {
    let mut end_byte = s.len();
    let mut truncated = false;
    for (idx, (byte_pos, _)) in s.char_indices().enumerate() {
        if idx == max_chars {
            end_byte = byte_pos;
            truncated = true;
            break;
        }
    }
    if truncated {
        (
            format!("{}\n\n[... truncated to {max_chars} chars]", &s[..end_byte]),
            true,
        )
    } else {
        (s.to_string(), false)
    }
}

fn format_mcp_batch_output(
    items: &[BatchItemResult],
    max_chars_per_url: usize,
    metadata_only: bool,
) -> String {
    let total = items.len();
    let mut headers: Vec<String> = Vec::with_capacity(total);
    let mut bodies: Vec<Option<String>> = Vec::with_capacity(total);

    for (idx, item) in items.iter().enumerate() {
        let ordinal = idx + 1;
        match item {
            BatchItemResult::Success(s) => {
                let mut hdr = format!("---\n## [{ordinal}/{total}] {}\n", s.url);
                if let Some(ref title) = s.title {
                    hdr.push_str(&format!("Title: {title}\n"));
                }
                if s.final_url != s.url {
                    hdr.push_str(&format!("Final-URL: {}\n", s.final_url));
                }
                let cached_part = if s.cached { " | Cached: true" } else { "" };
                hdr.push_str(&format!(
                    "Status: {} | Strategy: {}{} | Bytes: {} | Time: {}ms\n",
                    s.status_code, s.strategy, cached_part, s.content_bytes, s.timing_ms
                ));
                if let Some(ref warning) = s.warning {
                    hdr.push_str(&format!("Warning: {warning}\n"));
                }
                if let Some(next_offset) = s.next_offset {
                    hdr.push_str(&format!("Next-Offset: {next_offset}\n"));
                }
                headers.push(hdr);
                if metadata_only {
                    bodies.push(None);
                } else {
                    let raw = s.content.as_deref().unwrap_or("");
                    let (sliced, _) = slice_unicode_chars(raw, max_chars_per_url);
                    bodies.push(Some(sliced));
                }
            }
            BatchItemResult::Failure(f) => {
                let hdr = format!(
                    "---\n## [{ordinal}/{total}] {}\nError: {} (kind={}, exit_code={})\n",
                    f.url, f.error, f.kind, f.exit_code
                );
                headers.push(hdr);
                bodies.push(None);
            }
        }
    }

    let summary = format!("Batch Results: {total} URL(s)\n\n");
    let header_bytes: usize = summary.len() + headers.iter().map(|h| h.len() + 2).sum::<usize>();
    let success_body_count = bodies.iter().filter(|b| b.is_some()).count();

    // Reserve full metadata for all N items upfront; cap remaining wire budget evenly across bodies.
    let available_body_bytes = MAX_MCP_BATCH_RESPONSE_BYTES.saturating_sub(header_bytes);
    let total_body_bytes: usize = bodies
        .iter()
        .filter_map(|b| b.as_deref().map(str::len))
        .sum();
    let per_body_byte_cap = if total_body_bytes > available_body_bytes && success_body_count > 0 {
        Some(available_body_bytes / success_body_count)
    } else {
        None
    };

    let mut out =
        String::with_capacity((header_bytes + total_body_bytes).min(MAX_MCP_BATCH_RESPONSE_BYTES));
    out.push_str(&summary);
    for (hdr, body_opt) in headers.into_iter().zip(bodies) {
        out.push_str(&hdr);
        if let Some(body) = body_opt {
            if !body.is_empty() {
                out.push('\n');
                if let Some(cap) = per_body_byte_cap {
                    let (trimmed, _) = crate::extract::truncate_utf8(&body, cap);
                    out.push_str(&trimmed);
                } else {
                    out.push_str(&body);
                }
                out.push('\n');
            }
        }
        out.push('\n');
    }

    if out.len() > MAX_MCP_BATCH_RESPONSE_BYTES {
        let (clamped, _) = crate::extract::truncate_utf8(&out, MAX_MCP_BATCH_RESPONSE_BYTES);
        clamped
    } else {
        out.trim_end().to_string()
    }
}

async fn call_extract(
    ctx: &Arc<RuntimeContext>,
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

    let url_str = opt_nonempty_str(args, "url")?;
    let parsed_url = match url_str {
        Some(raw) => {
            let parsed = fetch::parse_http_url(&raw)
                .map_err(|e| RpcError::invalid_params(format!("invalid 'url': {e}")))?;
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(RpcError::invalid_params(
                    "'url' must not contain userinfo credentials",
                ));
            }
            parsed
        }
        None => url::Url::parse(crate::extract::url::OFFLINE_NO_BASE_URL)
            .expect("static offline sentinel URL is valid"),
    };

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
    let section = opt_nonempty_str(args, "section")?;
    let offset = opt_nonneg_usize(args, "offset")?.unwrap_or(0);
    let max_bytes = Some(
        opt_positive_usize(args, "max_bytes")?
            .unwrap_or(MAX_MCP_EXTRACT_OUTPUT_BYTES)
            .min(MAX_MCP_EXTRACT_OUTPUT_BYTES),
    );
    let no_images = opt_bool(args, "no_images")?.unwrap_or(false);
    let no_links = opt_bool(args, "no_links")?.unwrap_or(false);
    let metadata_only = opt_bool(args, "metadata_only")?.unwrap_or(false);
    let explicit_ct = opt_nonempty_str(args, "content_type")?;

    if focus.is_some() && !matches!(format, OutputFormat::Markdown | OutputFormat::Text) {
        return Err(RpcError::invalid_params(
            "'focus' is only supported with format 'markdown' or 'text'",
        ));
    }
    if section.is_some() && focus.is_some() {
        return Err(RpcError::invalid_params(
            "'section' cannot be combined with 'focus'",
        ));
    }
    if offset > 0 && focus.is_some() {
        return Err(RpcError::invalid_params(
            "'offset' cannot be combined with 'focus'",
        ));
    }
    if section.is_some() && format != OutputFormat::Markdown {
        return Err(RpcError::invalid_params(
            "'section' is only supported with format 'markdown'",
        ));
    }

    let (raw_bytes, inferred_ext): (Vec<u8>, Option<String>) = if let Some(text) = inline_content {
        if text.len() > MAX_MCP_INLINE_EXTRACT_BYTES {
            return Err(RpcError::invalid_params(format!(
                "'content' exceeded {MAX_MCP_INLINE_EXTRACT_BYTES} byte inline limit; stage large inputs and pass 'artifact_path'"
            )));
        }
        let bytes = text.into_bytes();
        if crate::artifacts::has_pdf_magic(&bytes) {
            return Err(RpcError::invalid_params(
                "binary PDFs cannot be passed as inline 'content'; pass a staged 'artifact_path'",
            ));
        }
        (bytes, None)
    } else {
        let raw_ref = artifact_ref.expect("checked XOR above");
        let (basename, ext) = resolve_confined_artifact_basename(&ctx.config.state_dir, &raw_ref)?;
        let read_limit = artifact_read_limit(explicit_ct.as_deref(), ext.as_deref());
        let bytes = read_confined_artifact_bytes(&ctx.config.state_dir, &basename, read_limit)?;
        (bytes, ext)
    };

    let mut content_type = explicit_ct.unwrap_or_else(|| {
        infer_mcp_extract_content_type(inferred_ext.as_deref(), parsed_url.path()).to_string()
    });
    let declared_html = matches!(
        crate::extract::extract_mime(Some(&content_type)).as_deref(),
        Some("text/html" | "application/xhtml+xml")
    );
    let sniffed_html = crate::extract::has_positive_html_prefix(&raw_bytes);
    if sniffed_html && !declared_html {
        content_type = "text/html; charset=utf-8".to_string();
    }

    let acquired_sha256 = fetch::sha256_hex(&raw_bytes);
    let extract_opts = ExtractOptions {
        format,
        mode,
        expand,
        include_images: !no_images,
        include_links: !no_links,
        max_bytes,
        focus,
        section,
        offset,
    };

    let (doc, content_outcome) = if !declared_html
        && !sniffed_html
        && crate::extract::is_verified_pdf_payload(
            Some(&content_type),
            parsed_url.path(),
            &raw_bytes,
        ) {
        match crate::extract::pdf::extract_pdf_supervised(
            &raw_bytes,
            &extract_opts,
            ctx.config.pdf_worker_executable.as_deref(),
        )
        .await
        {
            Ok(pdf_res) => (pdf_res.document, pdf_res.content_outcome),
            Err(worker_err) => {
                let reason = worker_err.into_unsupported_reason();
                return Ok(tool_error(json!({
                    "error": format!("unsupported content ({reason}, application/pdf) ({} bytes)", raw_bytes.len()),
                    "kind": "unsupported_content_type",
                    "exit_code": 5,
                })));
            }
        }
    } else {
        if let Some(detected_mime) = crate::extract::detect_binary_content_with_magic_sniff(
            Some(&content_type),
            &raw_bytes,
            true,
        ) {
            return Ok(tool_error(json!({
                "error": format!(
                    "unsupported binary content ({}) in offline extract ({} bytes)",
                    detected_mime.as_deref().unwrap_or("binary"),
                    raw_bytes.len()
                ),
                "kind": "unsupported_content_type",
                "exit_code": 5,
            })));
        }

        let initial_opts = ExtractOptions {
            max_bytes: None,
            focus: None,
            section: None,
            offset: 0,
            ..extract_opts.clone()
        };
        let mut doc = match crate::extract::extract_document_bytes(
            &raw_bytes,
            &parsed_url,
            Some(&content_type),
            &initial_opts,
        ) {
            Ok(doc) => doc,
            Err(err) => {
                return Ok(tool_error(json!({
                    "error": err.to_string(),
                    "kind": "extract_error",
                    "exit_code": 1,
                })));
            }
        };
        crate::extract::finalize_extracted_document(
            &mut doc,
            &extract_opts,
            resources == ResourcePolicy::Manifest,
            tools == crate::policy::ToolPolicy::Manifest,
        );
        (doc, ContentOutcome::Complete)
    };

    let mut lines = Vec::new();
    if let Some(ref title) = doc.title {
        lines.push(format!("Title: {title}"));
    }
    lines.push(format!(
        "Content-Type: {} | Bytes: {} | SHA256: {}",
        content_type,
        doc.content.len(),
        acquired_sha256
    ));
    if content_outcome != ContentOutcome::Complete {
        let outcome_str = match content_outcome {
            ContentOutcome::Complete => "complete",
            ContentOutcome::IncompleteShell => "incomplete_shell",
            ContentOutcome::ImageOnlyDocument => "image_only_document",
        };
        lines.push(format!("Content-Outcome: {outcome_str}"));
    }
    if let Some(ref warning) = doc.warning {
        lines.push(format!("Warning: {warning}"));
    }
    if let Some(next_offset) = doc.next_offset {
        lines.push(format!("Next-Offset: {next_offset}"));
    }
    let text = if metadata_only {
        lines.join("\n")
    } else {
        format!("{}\n\n{}", lines.join("\n"), doc.content)
    };
    Ok(tool_ok(text))
}

fn infer_mcp_extract_content_type(ext: Option<&str>, url_path: &str) -> &'static str {
    match ext {
        Some("pdf") => return "application/pdf",
        Some("json") => return "application/json",
        Some("ndjson" | "jsonl") => return "application/x-ndjson",
        Some("csv") => return "text/csv",
        Some("tsv") => return "text/tab-separated-values",
        Some("md" | "markdown") => return "text/markdown; charset=utf-8",
        Some("txt") => return "text/plain; charset=utf-8",
        _ => {}
    }
    if crate::extract::url_path_ends_with_pdf(url_path) {
        return "application/pdf";
    }
    "text/html; charset=utf-8"
}

fn artifact_read_limit(explicit_ct: Option<&str>, ext: Option<&str>) -> usize {
    let mime = crate::extract::extract_mime(explicit_ct);
    if matches!(
        mime.as_deref(),
        Some("application/pdf" | "application/x-pdf")
    ) || ext == Some("pdf")
    {
        crate::transport::DEFAULT_PDF_MAX_RESPONSE_BYTES
    } else if crate::extract::data::detect_data_format(mime.as_deref()).is_some()
        || matches!(ext, Some("json" | "ndjson" | "jsonl" | "csv" | "tsv"))
    {
        crate::extract::data::MAX_DATA_EXTRACT_BYTES
    } else {
        crate::transport::DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES
    }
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
fn read_confined_artifact_bytes(
    state_dir: &Path,
    basename: &str,
    limit: usize,
) -> std::result::Result<Vec<u8>, RpcError> {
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
    let file = unsafe { std::fs::File::from_raw_fd(file_fd) };

    let mut file_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(file_fd, &mut file_stat) } != 0 {
        return Err(RpcError::invalid_params(
            "failed to inspect staged artifact",
        ));
    }
    if (file_stat.st_mode & libc::S_IFMT) != libc::S_IFREG
        || file_stat.st_uid != current_uid
        || file_stat.st_nlink != 1
        || (file_stat.st_mode & 0o077) != 0
    {
        return Err(RpcError::invalid_params(
            "staged artifact failed confinement checks (must be owner-only regular file with nlink=1 and 0600 mode)",
        ));
    }

    let mut buf = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| RpcError::invalid_params(format!("failed reading staged artifact: {e}")))?;
    if buf.len() > limit {
        return Err(RpcError::invalid_params(format!(
            "staged artifact exceeded {limit} byte extraction limit"
        )));
    }
    Ok(buf)
}

#[cfg(not(unix))]
fn read_confined_artifact_bytes(
    state_dir: &Path,
    basename: &str,
    limit: usize,
) -> std::result::Result<Vec<u8>, RpcError> {
    let target = state_dir.join("artifacts").join(basename);
    let meta = std::fs::symlink_metadata(&target)
        .map_err(|_| RpcError::invalid_params("staged artifact not found"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid_params(
            "staged artifact must be a regular file",
        ));
    }
    let file = std::fs::File::open(&target)
        .map_err(|e| RpcError::invalid_params(format!("failed opening staged artifact: {e}")))?;
    let mut buf = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| RpcError::invalid_params(format!("failed reading staged artifact: {e}")))?;
    if buf.len() > limit {
        return Err(RpcError::invalid_params(format!(
            "staged artifact exceeded {limit} byte extraction limit"
        )));
    }
    Ok(buf)
}

async fn call_search(
    ctx: &RuntimeContext,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let query = required_str(args, "query")?;
    let limit = opt_u32_range(args, "limit", 1, 20)?.unwrap_or(8) as usize;
    let provider =
        parse_opt_enum::<SearchProvider>(args, "provider")?.unwrap_or(SearchProvider::Auto);
    let mode = parse_opt_enum::<SearchMode>(args, "mode")?.unwrap_or(SearchMode::Auto);
    let freshness = parse_opt_enum::<Freshness>(args, "freshness")?;
    let site = opt_nonempty_str(args, "site")?;

    let opts = SearchOptions {
        limit,
        provider,
        mode,
        freshness,
        site,
        extra_snippets: false,
    };
    match search::search(ctx, &query, &opts).await {
        Ok(resp) => Ok(tool_ok(search::format_results(&resp))),
        Err(err) => Ok(tool_error(json!({
            "error": err.to_string(),
            "kind": "search_error",
            "exit_code": 1,
        }))),
    }
}

async fn call_crawl(
    ctx: &RuntimeContext,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let url = required_str(args, "url")?;
    let max_depth = opt_u32_range(args, "depth", 0, 5)?.unwrap_or(2);
    let max_pages = opt_u32_range(args, "max_pages", 1, 50)?.unwrap_or(10);
    let extract_mode =
        parse_opt_enum::<ExtractMode>(args, "extract")?.unwrap_or(ExtractMode::Clean);
    let path_filter = opt_nonempty_str(args, "path_filter")?;
    let respect_robots = opt_bool(args, "respect_robots")?.unwrap_or(true);

    let opts = CrawlOptions {
        max_depth,
        max_pages,
        format: OutputFormat::Markdown,
        extract_mode,
        respect_robots,
        path_filter,
    };

    match crawl::crawl(ctx, &url, opts).await {
        Ok(result) => {
            let host = crawl::url_host_or_raw(&url);
            Ok(tool_ok(crawl::format_crawl_output(&result, &host)))
        }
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
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let url = required_str(args, "url")?;
    let limit = opt_u32_range(args, "limit", 1, 5000)?.unwrap_or(100);
    let use_sitemap = opt_bool(args, "use_sitemap")?.unwrap_or(true);
    let path_filter = opt_nonempty_str(args, "path_filter")?;
    let respect_robots = opt_bool(args, "respect_robots")?.unwrap_or(true);

    let opts = MapOptions {
        limit,
        use_sitemap,
        respect_robots,
        path_filter,
    };

    match crawl::map(ctx, &url, opts).await {
        Ok(result) => {
            let host = crawl::url_host_or_raw(&url);
            Ok(tool_ok(crawl::format_map_output(&result, &host)))
        }
        Err(err) => Ok(tool_error(json!({
            "error": err.to_string(),
            "kind": "map_error",
            "exit_code": 1,
        }))),
    }
}

fn build_mcp_status_text(ctx: &RuntimeContext) -> String {
    let cef_renderer = cef::probe_renderer_with_override(
        &ctx.config.state_dir,
        ctx.config.cef_renderer_executable.as_deref(),
    )
    .to_status();

    let cdp_url = ctx
        .configured_cdp_url()
        .map(|u| crate::transport::cdp::sanitize_cdp_url_for_display(&u));
    let payload = json!({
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
    });
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
}

fn tool_ok(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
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

fn opt_nonneg_usize(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<usize>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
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
            let n = v.as_u64().ok_or_else(|| {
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
            let n = v
                .as_u64()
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
