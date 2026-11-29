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

        match dispatch_method(&ctx, &req_id, method, params).await {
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
            call_tool(ctx, req_id, name, &args).await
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
                    "site": { "type": "string", "description": "Restrict results to domain" },
                    "urls_only": { "type": "boolean", "description": "Return compact bare URLs (one per line, default false)" },
                    "extra_snippets": { "type": "boolean", "description": "Request additional snippet excerpts from supported providers (default false)" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "pleb_crawl",
            "description": "Crawl same-origin pages from a seed URL under explicit attempt/output budgets and return clean Markdown, document leaves, and typed failures within a 256 KiB wire cap.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Starting http or https URL" },
                    "depth": { "type": "integer", "minimum": 0, "maximum": 5, "description": "Maximum BFS link depth (0-5, default 2)" },
                    "max_pages": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum pages to fetch (1-50, default 10)" },
                    "extract": { "type": "string", "enum": ["clean", "article", "full"], "description": "Extraction scope (default clean)" },
                    "path_filter": { "type": "string", "description": "Restrict crawl to URLs whose path starts with prefix" },
                    "focus": { "type": "string", "description": "Optional query for per-page BM25 section projection" },
                    "max_attempts": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum total page acquisition attempts including seed, failures, and skips" },
                    "max_output_bytes": { "type": "integer", "minimum": 1, "description": "Maximum aggregate extracted content bytes across returned pages" },
                    "no_cache": { "type": "boolean", "description": "Bypass the local anonymous HTTP page cache (default false)" },
                    "include_leaves": { "type": "boolean", "description": "Fetch discovered PDF/JSON/NDJSON/CSV/TSV/feed leaves during crawl (default false: inventory only)" },
                    "respect_robots": { "type": "boolean", "description": "Enforce robots.txt and Crawl-delay (default true)" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "pleb_map",
            "description": "Discover URLs and document leaves on a website via sitemap.xml and bounded HTML traversal within a 256 KiB wire cap.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Starting http or https URL" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Maximum URLs to return (1-5000, default 100)" },
                    "use_sitemap": { "type": "boolean", "description": "Inspect robots.txt sitemaps and sitemap.xml (default true)" },
                    "path_filter": { "type": "string", "description": "Restrict discovered URLs to path prefix" },
                    "max_attempts": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum HTML page attempts during discovery (default 20)" },
                    "no_cache": { "type": "boolean", "description": "Bypass the local anonymous HTTP page cache (default false)" },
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
    req_id: &Value,
    name: &str,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    match name {
        "pleb_fetch" => call_fetch(ctx, req_id, args).await,
        "pleb_extract" => call_extract(ctx, args).await,
        "pleb_search" => call_search(ctx, args).await,
        "pleb_crawl" => call_crawl(ctx, req_id, args).await,
        "pleb_map" => call_map(ctx, req_id, args).await,
        "pleb_status" => Ok(tool_ok(build_mcp_status_text(ctx))),
        _ => Err(RpcError::invalid_params(format!("unknown tool: {name}"))),
    }
}

async fn call_fetch(
    ctx: &Arc<RuntimeContext>,
    req_id: &Value,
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
    validate_extract_projection_params(format, focus.is_some(), section.is_some(), offset)?;

    let has_stage_request = !stage_resources.is_empty();

    if let Some(validated_urls) = batch_urls {
        let public_only_batch = !ctx.config.allow_local_mcp_batch_for_tests;
        if public_only_batch
            && ctx
                .config
                .proxy
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
        {
            return Err(RpcError::invalid_params(
                "MCP public batch 'urls' is unsupported when an explicit proxy is configured",
            ));
        }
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
        // Preflight-check that the caller's JSON-RPC `id` leaves enough room inside the
        // 256 KiB wire cap for the mandatory per-item index/URL/status headers before fetching.
        let min_headers_skeleton: String = (1..=item_count)
            .map(|i| {
                format!(
                    "---\n## [{i}/{item_count}] {}\nStatus: 200 | Strategy: cronet | Bytes: 0 | Time: 0ms\n\n",
                    clamp_meta_field(&validated_urls[i - 1], 256)
                )
            })
            .collect();
        let min_wire_bytes = serialized_tool_ok_envelope_len(
            req_id,
            &format!("Batch Results: {item_count} URL(s)\n\n{min_headers_skeleton}"),
        );
        if min_wire_bytes > MAX_MCP_BATCH_RESPONSE_BYTES {
            return Err(RpcError::invalid_params(
                "request 'id' leaves insufficient space for mandatory batch headers within the 256 KiB response limit",
            ));
        }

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
            public_only: !ctx.config.allow_local_mcp_batch_for_tests,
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
        let rendered = format_mcp_batch_output(
            req_id,
            &ordered,
            per_url_char_cap,
            offset,
            metadata_only,
            format == OutputFormat::Markdown,
        );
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
            let cached_part = if res.cached { " | Cached: true" } else { "" };
            lines.push(format!(
                "Status: {} | Strategy: {}{} | Bytes: {} | Time: {}ms",
                res.status_code, res.strategy, cached_part, res.content_bytes, res.timing_ms
            ));
            if res.content_outcome != ContentOutcome::Complete {
                lines.push(format!("Content-Outcome: {}", res.content_outcome.as_str()));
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

fn format_mcp_batch_output(
    req_id: &Value,
    items: &[BatchItemResult],
    max_chars_per_url: usize,
    _requested_offset: usize,
    metadata_only: bool,
    is_markdown: bool,
) -> String {
    let total = items.len();
    let mut full_headers: Vec<String> = Vec::with_capacity(total);
    let mut minimal_headers: Vec<String> = Vec::with_capacity(total);
    let mut raw_bodies: Vec<Option<String>> = Vec::with_capacity(total);
    let mut orig_next_offsets: Vec<Option<usize>> = Vec::with_capacity(total);
    let mut slice_origins: Vec<crate::extract::SliceOrigin> = Vec::with_capacity(total);

    for (idx, item) in items.iter().enumerate() {
        let ordinal = idx + 1;
        match item {
            BatchItemResult::Success(s) => {
                let url_clamped = clamp_meta_field(&s.url, 256);
                let cached_part = if s.cached { " | Cached: true" } else { "" };
                let status_line = format!(
                    "Status: {} | Strategy: {}{} | Bytes: {} | Time: {}ms\n",
                    s.status_code, s.strategy, cached_part, s.content_bytes, s.timing_ms
                );
                let min_hdr = format!("---\n## [{ordinal}/{total}] {url_clamped}\n{status_line}");
                let mut hdr = format!("---\n## [{ordinal}/{total}] {url_clamped}\n");
                if let Some(ref title) = s.title {
                    hdr.push_str(&format!("Title: {}\n", clamp_meta_field(title, 200)));
                }
                if s.final_url != s.url {
                    hdr.push_str(&format!(
                        "Final-URL: {}\n",
                        clamp_meta_field(&s.final_url, 256)
                    ));
                }
                hdr.push_str(&status_line);
                if let Some(ref warning) = s.warning {
                    hdr.push_str(&format!("Warning: {}\n", clamp_meta_field(warning, 240)));
                }
                minimal_headers.push(min_hdr);
                full_headers.push(hdr);
                orig_next_offsets.push(s.next_offset);
                slice_origins.push(s.slice_origin);
                if metadata_only {
                    raw_bodies.push(None);
                } else {
                    raw_bodies.push(Some(s.content.clone().unwrap_or_default()));
                }
            }
            BatchItemResult::Failure(f) => {
                let url_clamped = clamp_meta_field(&f.url, 256);
                let min_hdr = format!(
                    "---\n## [{ordinal}/{total}] {url_clamped}\nError: kind={}, exit_code={}\n",
                    f.kind, f.exit_code
                );
                let hdr = format!(
                    "---\n## [{ordinal}/{total}] {url_clamped}\nError: {} (kind={}, exit_code={})\n",
                    clamp_meta_field(&f.error, 240),
                    f.kind,
                    f.exit_code
                );
                minimal_headers.push(min_hdr);
                full_headers.push(hdr);
                orig_next_offsets.push(None);
                slice_origins.push(Default::default());
                raw_bodies.push(None);
            }
        }
    }

    let summary = format!("Batch Results: {total} URL(s)\n\n");
    let success_body_count = raw_bodies.iter().filter(|b| b.is_some()).count();

    let assemble_with_headers = |headers: &[String], per_body_byte_cap: Option<usize>| -> String {
        let mut out = String::new();
        out.push_str(&summary);
        for idx in 0..total {
            out.push_str(&headers[idx]);
            let mut rendered_body: Option<String> = None;
            let mut further_shortened = false;
            let mut delivered_source_bytes = 0usize;

            if let Some(ref raw) = raw_bodies[idx] {
                let (char_end, char_trunc) = char_limit_byte_end(raw, max_chars_per_url);
                let byte_cap = per_body_byte_cap.unwrap_or(raw.len());
                let raw_limit = char_end.min(byte_cap);
                let exact_end = if raw_limit < raw.len() {
                    further_shortened = true;
                    let mut cut = raw_limit;
                    while cut > 0 && !raw.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    cut
                } else {
                    raw.len()
                };
                // Subtract synthetic prefix bytes (e.g. reopened fence) and clamp to
                // `source_bytes` (excluding any synthetic truncation suffix from extraction)
                // so continuation counts exact original source bytes without skipping.
                let origin = slice_origins[idx];
                let raw_delivered = exact_end.saturating_sub(origin.prefix_bytes);
                delivered_source_bytes = if origin.source_bytes > 0 {
                    raw_delivered.min(origin.source_bytes)
                } else {
                    raw_delivered
                };
                let slice_end = if further_shortened && origin.source_bytes > 0 {
                    exact_end.min(origin.prefix_bytes.saturating_add(origin.source_bytes))
                } else {
                    exact_end
                };
                let prefix = &raw[..slice_end];
                if slice_end > 0 {
                    if further_shortened {
                        let mut closing = String::new();
                        if is_markdown {
                            let mut tracker = crate::extract::markdown::FenceTracker::default();
                            for line in prefix.lines() {
                                tracker.step(line);
                            }
                            if let Some(close_fence) = tracker.closing_fence() {
                                if !prefix.ends_with('\n') {
                                    closing.push('\n');
                                }
                                closing.push_str(&close_fence);
                            }
                        }
                        let suffix = if char_trunc && exact_end == char_end {
                            format!("\n\n[... truncated to {max_chars_per_url} chars]")
                        } else {
                            "\n\n[... truncated for batch wire limit]".to_string()
                        };
                        rendered_body = Some(format!("{prefix}{closing}{suffix}"));
                    } else {
                        rendered_body = Some(prefix.to_string());
                    }
                }
            }

            if further_shortened {
                if delivered_source_bytes > 0 {
                    let next_off = slice_origins[idx]
                        .start_offset
                        .saturating_add(delivered_source_bytes);
                    out.push_str(&format!("Next-Offset: {next_off}\n"));
                }
            } else if let Some(next_off) = orig_next_offsets[idx] {
                out.push_str(&format!("Next-Offset: {next_off}\n"));
            }

            if let Some(body) = rendered_body {
                out.push('\n');
                out.push_str(&body);
                out.push('\n');
            }
            out.push('\n');
        }
        out.trim_end().to_string()
    };

    let candidate = assemble_with_headers(&full_headers, None);
    if serialized_tool_ok_envelope_len(req_id, &candidate) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return candidate;
    }

    // Choose full headers if mandatory + optional headers fit; otherwise drop optional fields
    // first so every item's mandatory index/URL/status header is preserved.
    let active_headers: &[String] =
        if serialized_tool_ok_envelope_len(req_id, &assemble_with_headers(&full_headers, Some(0)))
            <= MAX_MCP_BATCH_RESPONSE_BYTES
        {
            &full_headers
        } else {
            &minimal_headers
        };

    if let Some(mut hi) = MAX_MCP_BATCH_RESPONSE_BYTES.checked_div(success_body_count) {
        // Binary-search the largest per-body byte cap whose actual serialized JSON-RPC envelope
        // (including caller `id` and trailing newline) fits within 256 KiB.
        let mut lo = 0usize;
        let mut best = assemble_with_headers(active_headers, Some(0));
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let attempt = assemble_with_headers(active_headers, Some(mid));
            if serialized_tool_ok_envelope_len(req_id, &attempt) <= MAX_MCP_BATCH_RESPONSE_BYTES {
                best = attempt;
                lo = mid.saturating_add(1);
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }
        if serialized_tool_ok_envelope_len(req_id, &best) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            return best;
        }
    }

    assemble_with_headers(&minimal_headers, Some(0))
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

    validate_extract_projection_params(format, focus.is_some(), section.is_some(), offset)?;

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
        section,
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
        lines.push(format!("Content-Outcome: {}", content_outcome.as_str()));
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

fn validate_extract_projection_params(
    format: OutputFormat,
    has_focus: bool,
    has_section: bool,
    offset: usize,
) -> std::result::Result<(), RpcError> {
    crate::extract::validate_projection_options(format, has_focus, has_section, offset, false)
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
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let query = required_str(args, "query")?;
    let limit = opt_u32_range(args, "limit", 1, 20)?.unwrap_or(8) as usize;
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
        Ok(resp) => {
            let formatted = if urls_only {
                search::format_urls_only(&resp)
            } else {
                search::format_results(&resp)
            };
            Ok(tool_ok(formatted))
        }
        Err(err) => Ok(tool_error(json!({
            "error": err.to_string(),
            "kind": "search_error",
            "exit_code": 1,
        }))),
    }
}

fn clamp_wire_text_to_envelope(req_id: &Value, text: &str) -> String {
    if serialized_tool_ok_envelope_len(req_id, text) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return text.to_string();
    }
    let suffix = "\n\n[... truncated for 256 KiB MCP wire limit]";
    let mut lo = 0usize;
    let mut hi = text.len();
    let mut best = String::new();
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let mut cut = mid;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let prefix = &text[..cut];
        let mut tracker = crate::extract::markdown::FenceTracker::default();
        for line in prefix.lines() {
            tracker.step(line);
        }
        let mut candidate = String::with_capacity(cut + suffix.len() + 16);
        candidate.push_str(prefix);
        if let Some(close_fence) = tracker.closing_fence() {
            if !prefix.ends_with('\n') {
                candidate.push('\n');
            }
            candidate.push_str(&close_fence);
        }
        candidate.push_str(suffix);
        if serialized_tool_ok_envelope_len(req_id, &candidate) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            best = candidate;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    if best.is_empty() {
        let tiny = "[truncated for 256 KiB MCP wire limit]";
        if serialized_tool_ok_envelope_len(req_id, tiny) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            return tiny.to_string();
        }
    }
    best
}

fn slice_markdown_body_for_wire(
    raw: &str,
    byte_cap: usize,
    origin: crate::extract::SliceOrigin,
) -> (String, Option<usize>) {
    let shortened = byte_cap < raw.len();
    let end = if shortened && origin.source_bytes > 0 {
        byte_cap.min(origin.prefix_bytes.saturating_add(origin.source_bytes))
    } else {
        raw.len().min(byte_cap)
    };
    let cut = crate::extract::floor_char_boundary(raw, end);
    let prefix = &raw[..cut];
    let mut tracker = crate::extract::markdown::FenceTracker::default();
    for line in prefix.lines() {
        tracker.step(line);
    }
    let mut out = prefix.to_string();
    if let Some(close_fence) = tracker.closing_fence() {
        if !prefix.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&close_fence);
    }
    if shortened && cut > 0 {
        out.push_str("\n\n[... truncated for 256 KiB MCP wire limit]");
    }
    let delivered = cut
        .saturating_sub(origin.prefix_bytes)
        .min(origin.source_bytes);
    (
        out,
        (shortened && origin.source_bytes > 0)
            .then(|| origin.start_offset.saturating_add(delivered)),
    )
}

fn format_mcp_crawl_output(req_id: &Value, result: &crawl::CrawlResult, host: &str) -> String {
    let total = result.pages.len();
    let mut summary = format!(
        "# Crawl Results: {}\nPages: {} | Attempted: {} | Stop-Reason: {} | Output-Bytes: {} | Time: {}ms",
        clamp_meta_field(host, 200),
        total,
        result.pages_attempted,
        result.stop_reason.as_str(),
        result.output_bytes,
        result.timing_ms
    );
    if result.omitted_document_leaves > 0 {
        summary.push_str(&format!(
            " | Document-Leaves-Omitted: {}",
            result.omitted_document_leaves
        ));
    }
    if !result.failed_pages.is_empty() {
        summary.push_str(&format!(" | Failed: {}", result.failed_pages.len()));
    }
    if !result.document_leaves.is_empty() {
        summary.push_str(&format!(
            " | Document-Leaves: {}",
            result.document_leaves.len()
        ));
    }
    if result.remaining_frontier > 0 {
        summary.push_str(&format!(
            " | Remaining-Frontier: {}",
            result.remaining_frontier
        ));
    }
    summary.push_str("\n\n");

    let mut full_headers = Vec::with_capacity(total);
    let mut minimal_headers = Vec::with_capacity(total);
    for (idx, page) in result.pages.iter().enumerate() {
        let ordinal = idx + 1;
        let url = wire_url(&page.url);
        let cached_part = if page.cached { " | Cached: true" } else { "" };
        let outcome_part = if page.content_outcome != ContentOutcome::Complete {
            format!(" | Outcome: {}", page.content_outcome.as_str())
        } else {
            String::new()
        };
        let status_line = format!(
            "Status: {} | Strategy: {}{}{} | Depth: {} | Bytes: {}\n",
            page.status_code,
            page.strategy,
            cached_part,
            outcome_part,
            page.depth,
            page.content_bytes
        );
        let min_hdr = format!("---\n## [{ordinal}/{total}] {url}\n{status_line}");
        let mut hdr = format!("---\n## [{ordinal}/{total}] {url}\n");
        if let Some(ref title) = page.title {
            hdr.push_str(&format!("Title: {}\n", clamp_meta_field(title, 200)));
        }
        if let Some(ref repr) = page.representation_url {
            hdr.push_str(&format!("Representation-URL: {}\n", wire_url(repr)));
        }
        if !page.alias_urls.is_empty() {
            let aliases: Vec<String> = page.alias_urls.iter().map(|a| wire_url(a)).collect();
            hdr.push_str(&format!("Aliases: {}\n", aliases.join(", ")));
        }
        hdr.push_str(&status_line);
        if let Some(ref warning) = page.warning {
            hdr.push_str(&format!("Warning: {}\n", clamp_meta_field(warning, 240)));
        }
        minimal_headers.push(min_hdr);
        full_headers.push(hdr);
    }

    let append_leaves_and_failures = |out: &mut String, max_leaves: usize, max_failures: usize| {
        if !result.document_leaves.is_empty() {
            out.push_str("## Discovered Document Leaves\n");
            let take_n = result.document_leaves.len().min(max_leaves);
            for leaf in &result.document_leaves[..take_n] {
                let u = wire_url(&leaf.url);
                match leaf.title.as_deref() {
                    Some(title) => out.push_str(&format!(
                        "- [{}] {} — {} (follow up with pleb_fetch)\n",
                        leaf.kind.as_str(),
                        u,
                        clamp_meta_field(title, 120)
                    )),
                    None => out.push_str(&format!(
                        "- [{}] {} (follow up with pleb_fetch)\n",
                        leaf.kind.as_str(),
                        u
                    )),
                }
            }
            if take_n < result.document_leaves.len() {
                out.push_str(&format!(
                    "*... {} more document leaves omitted for 256 KiB MCP wire limit*\n",
                    result.document_leaves.len() - take_n
                ));
            }
            out.push('\n');
        }
        if !result.failed_pages.is_empty() {
            out.push_str("## Failed Pages\n");
            let take_n = result.failed_pages.len().min(max_failures);
            for fail in &result.failed_pages[..take_n] {
                out.push_str(&format!(
                    "- {} (kind={}, depth={}): {}\n",
                    wire_url(&fail.url),
                    fail.kind,
                    fail.depth,
                    clamp_meta_field(&fail.error, 200)
                ));
            }
            if take_n < result.failed_pages.len() {
                out.push_str(&format!(
                    "*... {} more failed pages omitted for 256 KiB MCP wire limit*\n",
                    result.failed_pages.len() - take_n
                ));
            }
        }
    };

    let assemble = |headers: &[String],
                    per_body_cap: Option<usize>,
                    max_pages_shown: usize,
                    max_leaves: usize,
                    max_failures: usize|
     -> String {
        let mut out = summary.clone();
        let shown = total.min(max_pages_shown);
        for (idx, header) in headers.iter().enumerate().take(shown) {
            out.push_str(header);
            let page = &result.pages[idx];
            let (body, next_offset) = slice_markdown_body_for_wire(
                &page.content,
                per_body_cap.unwrap_or(0),
                page.slice_origin,
            );
            if let Some(next_off) = next_offset.or(page.next_offset) {
                let url = wire_url(&page.url);
                let extract = crate::crawl::extract_mode_arg(result.extract_mode, " extract=");
                out.push_str(&format!(
                    "Next-Offset: {next_off} (follow up with pleb_fetch url=\"{url}\" offset={next_off}{extract})\n"
                ));
            }
            if !body.is_empty() {
                out.push('\n');
                out.push_str(&body);
                out.push('\n');
            }
            out.push('\n');
        }
        if shown < total {
            out.push_str(&format!(
                "*... {} more pages omitted for 256 KiB MCP wire limit*\n\n",
                total - shown
            ));
        }
        append_leaves_and_failures(&mut out, max_leaves, max_failures);
        out.trim_end().to_string()
    };

    let max_body_len = result
        .pages
        .iter()
        .map(|p| p.content.len())
        .max()
        .unwrap_or(0);
    let full_candidate = assemble(
        &full_headers,
        Some(max_body_len),
        total,
        result.document_leaves.len(),
        result.failed_pages.len(),
    );
    if serialized_tool_ok_envelope_len(req_id, &full_candidate) <= MAX_MCP_BATCH_RESPONSE_BYTES {
        return full_candidate;
    }

    for headers in [&full_headers, &minimal_headers] {
        let zero_body = assemble(
            headers,
            Some(0),
            total,
            result.document_leaves.len(),
            result.failed_pages.len(),
        );
        if serialized_tool_ok_envelope_len(req_id, &zero_body) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            let mut lo = 0usize;
            let mut hi = max_body_len;
            let mut best = zero_body;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let cand = assemble(
                    headers,
                    Some(mid),
                    total,
                    result.document_leaves.len(),
                    result.failed_pages.len(),
                );
                if serialized_tool_ok_envelope_len(req_id, &cand) <= MAX_MCP_BATCH_RESPONSE_BYTES {
                    best = cand;
                    lo = mid + 1;
                } else if mid == 0 {
                    break;
                } else {
                    hi = mid - 1;
                }
            }
            return best;
        }
    }

    // Even zero-body minimal headers + all leaves/failures exceeded 256 KiB; binary-search item counts.
    let mut lo = 0usize;
    let mut hi = total;
    let mut best_pages = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let cand = assemble(&minimal_headers, None, mid, 0, 0);
        if serialized_tool_ok_envelope_len(req_id, &cand) <= MAX_MCP_BATCH_RESPONSE_BYTES {
            best_pages = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    let fallback = assemble(&minimal_headers, None, best_pages, 0, 0);
    clamp_wire_text_to_envelope(req_id, &fallback)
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
        if !result.document_leaves.is_empty() {
            out.push_str("\n## Discovered Document Leaves\n");
            let shown_leaves = result.document_leaves.len().min(max_leaves);
            for leaf in &result.document_leaves[..shown_leaves] {
                let u = wire_url(&leaf.url);
                match leaf.title.as_deref() {
                    Some(title) => out.push_str(&format!(
                        "- [{}] {} — {}\n",
                        leaf.kind.as_str(),
                        u,
                        clamp_meta_field(title, 120)
                    )),
                    None => out.push_str(&format!("- [{}] {}\n", leaf.kind.as_str(), u)),
                }
            }
            if shown_leaves < result.document_leaves.len() {
                out.push_str(&format!(
                    "*... {} more document leaves omitted for 256 KiB MCP wire limit*\n",
                    result.document_leaves.len() - shown_leaves
                ));
            }
        }
        if !result.failed_pages.is_empty() {
            out.push_str("\n## Failed Pages\n");
            let shown_fails = result.failed_pages.len().min(max_failures);
            for fail in &result.failed_pages[..shown_fails] {
                out.push_str(&format!(
                    "- {} (kind={}, depth={}): {}\n",
                    wire_url(&fail.url),
                    fail.kind,
                    fail.depth,
                    clamp_meta_field(&fail.error, 200)
                ));
            }
            if shown_fails < result.failed_pages.len() {
                out.push_str(&format!(
                    "*... {} more failed pages omitted for 256 KiB MCP wire limit*\n",
                    result.failed_pages.len() - shown_fails
                ));
            }
        }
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
    req_id: &Value,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let url = validate_public_seed(ctx, &required_str(args, "url")?, "url")?;
    let max_depth = opt_u32_range(args, "depth", 0, 5)?.unwrap_or(2);
    let max_pages = opt_u32_range(args, "max_pages", 1, 50)?.unwrap_or(10);
    let extract_mode =
        parse_opt_enum::<ExtractMode>(args, "extract")?.unwrap_or(ExtractMode::Clean);
    let path_filter = opt_nonempty_str(args, "path_filter")?;
    let focus = opt_nonempty_str(args, "focus")?;
    let max_attempts = opt_u32_range(args, "max_attempts", 1, 200)?;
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
        Ok(result) => {
            let host = crawl::url_host_or_raw(&url);
            Ok(tool_ok(format_mcp_crawl_output(req_id, &result, &host)))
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
    req_id: &Value,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Value, RpcError> {
    let url = validate_public_seed(ctx, &required_str(args, "url")?, "url")?;
    let limit = opt_u32_range(args, "limit", 1, 5000)?.unwrap_or(100);
    let use_sitemap = opt_bool(args, "use_sitemap")?.unwrap_or(true);
    let path_filter = opt_nonempty_str(args, "path_filter")?;
    let max_attempts = opt_u32_range(args, "max_attempts", 1, 200)?;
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
        Ok(result) => {
            let host = crawl::url_host_or_raw(&url);
            Ok(tool_ok(format_mcp_map_output(req_id, &result, &host)))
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
