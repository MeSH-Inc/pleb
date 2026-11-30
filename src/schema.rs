//! Offline, versioned JSON Schema catalog for pleb's machine interfaces.

use clap::ValueEnum;
use serde_json::{json, Map, Value};

use crate::extract::{ResourceKind, MAX_SECTION_SELECTORS};
use crate::mcp::{
    BATCH_FORBIDDEN_OPTIONS, BATCH_ITEM_OPTIONS, MAX_MCP_BATCH_TOTAL_CHARS, MAX_MCP_BATCH_URLS,
    MAX_MCP_INLINE_EXTRACT_BYTES, REQUESTS_EXCLUDED_OPTIONS,
};
use crate::transport::reveal::MAX_SCROLL_STEPS;

pub const CONTRACT_VERSION: u32 = 1;
const DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";
const DEFINITION_PREFIX: &str = "#/$defs/";
const HTTP_URL_PATTERN: &str = r"^\s*[Hh][Tt][Tt][Pp][Ss]?:\s*\S";

pub(crate) const SEARCH_LIMIT: u32 = 20;
pub(crate) const CRAWL_DEPTH_LIMIT: u32 = 5;
pub(crate) const CRAWL_PAGE_LIMIT: u32 = 50;
pub(crate) const TRAVERSAL_ATTEMPT_LIMIT: u32 = 200;
pub(crate) const MAP_URL_LIMIT: u32 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SchemaOperation {
    All,
    Fetch,
    Extract,
    Search,
    Crawl,
    Map,
    Status,
}

impl SchemaOperation {
    const OPERATIONS: [Self; 6] = [
        Self::Fetch,
        Self::Extract,
        Self::Search,
        Self::Crawl,
        Self::Map,
        Self::Status,
    ];

    fn name(self) -> String {
        self.to_possible_value()
            .expect("visible operation")
            .get_name()
            .into()
    }
}

pub fn contract_catalog(operation: SchemaOperation) -> Value {
    let definitions = output_definitions();
    let errors = schema_entries(
        &definitions,
        [
            ("cli_error_envelope", reference("ErrorEnvelope")),
            (
                "mcp_tool_error",
                json!({
                    "description": "Decoded JSON payload in content[0].text of an MCP tool result with isError=true.",
                    "$ref": "#/$defs/ErrorEnvelope"
                }),
            ),
            ("batch_item_failure", reference("BatchItemFailure")),
        ],
    );

    let mut catalog = json!({
        "contract_version": CONTRACT_VERSION,
        "pleb_version": env!("CARGO_PKG_VERSION"),
        "errors": errors,
    });
    if operation == SchemaOperation::All {
        catalog["operations"] = Value::Object(
            SchemaOperation::OPERATIONS
                .into_iter()
                .map(|operation| (operation.name(), operation_entry(operation, &definitions)))
                .collect(),
        );
    } else {
        catalog["operation"] = json!(operation.name());
        let Value::Object(entry) = operation_entry(operation, &definitions) else {
            unreachable!("operation entry is an object");
        };
        catalog.as_object_mut().unwrap().extend(entry);
    }
    catalog
}

fn operation_entry(operation: SchemaOperation, definitions: &Value) -> Value {
    use SchemaOperation::*;
    let outputs = match operation {
        Fetch => schema_entries(
            definitions,
            [
                ("cli_json", reference("FetchOutput")),
                ("cli_metadata_json", reference("FetchMetadataOutput")),
                ("cli_batch_json", array(reference("BatchItemResult"))),
                ("cli_jsonl_item", reference("BatchItemResult")),
                ("cli_stage_json", reference("StagedAssetOutput")),
            ],
        ),
        Extract => schema_entries(definitions, [("cli_json", reference("ExtractOutput"))]),
        Search => schema_entries(definitions, [("cli_json", reference("SearchResponse"))]),
        Crawl => schema_entries(definitions, [("cli_json", reference("CrawlResult"))]),
        Map => schema_entries(definitions, [("cli_json", reference("MapResult"))]),
        Status => schema_entries(
            definitions,
            [
                ("cli_json", reference("StatusJson")),
                ("mcp_status_json", reference("McpStatusJson")),
            ],
        ),
        All => unreachable!("all is a catalog selector"),
    };
    json!({
        "tool": format!("pleb_{}", operation.name()),
        "mcp_input": standalone_schema(canonical_input(operation), definitions),
        "outputs": outputs,
    })
}

fn schema_entries(
    definitions: &Value,
    entries: impl IntoIterator<Item = (&'static str, Value)>,
) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(name, body)| (name.into(), standalone_schema(body, definitions)))
        .collect()
}

fn standalone_schema(mut body: Value, all_defs: &Value) -> Value {
    fn collect(schema: &Value, all_defs: &Value, reachable: &mut Map<String, Value>) {
        match schema {
            Value::Object(object) => {
                if let Some(reference) = object.get("$ref") {
                    let name = reference
                        .as_str()
                        .and_then(|value| value.strip_prefix(DEFINITION_PREFIX))
                        .expect("contract references must name a local definition");
                    if !reachable.contains_key(name) {
                        let definition = all_defs
                            .get(name)
                            .unwrap_or_else(|| panic!("missing schema definition {name}"));
                        reachable.insert(name.into(), definition.clone());
                        collect(definition, all_defs, reachable);
                    }
                }
                for value in object.values() {
                    collect(value, all_defs, reachable);
                }
            }
            Value::Array(values) => {
                for value in values {
                    collect(value, all_defs, reachable);
                }
            }
            _ => {}
        }
    }

    let mut reachable = Map::new();
    collect(&body, all_defs, &mut reachable);
    body["$schema"] = json!(DRAFT);
    body["$defs"] = Value::Object(reachable);
    body
}

/// Shared property schemas for the MCP tool list and the standalone catalog.
pub(crate) fn mcp_input_schema(operation: SchemaOperation) -> Value {
    match operation {
        SchemaOperation::Fetch => fetch_input(),
        SchemaOperation::Extract => extract_input(),
        SchemaOperation::Search => search_input(),
        SchemaOperation::Crawl => crawl_input(),
        SchemaOperation::Map => map_input(),
        SchemaOperation::Status => status_input(),
        SchemaOperation::All => unreachable!("all is a catalog selector"),
    }
}

fn canonical_input(operation: SchemaOperation) -> Value {
    let mut input = mcp_input_schema(operation);
    input["additionalProperties"] = json!(false);
    match operation {
        SchemaOperation::Fetch => {
            input["oneOf"] = json!([
                {
                    "required": ["url"],
                    "not": {"anyOf": [required("urls"), required("requests"), when("no_navigate", json!({"const": true}))]}
                },
                {
                    "required": ["no_navigate", "render"],
                    "not": {"anyOf": [required("urls"), required("requests")]},
                    "properties": {
                        "no_navigate": {"const": true},
                        "render": {"const": "cdp"},
                        "reveal": {"const": "none"},
                        "scroll": {"const": 0},
                        "source": {"enum": ["auto", "none"]},
                        "respect_robots": {"const": false},
                        "resources": {"enum": ["none", "manifest"]},
                        "stage_resources": {"maxItems": 0}
                    }
                },
                public_batch_input("urls", ["url", "requests", "expected_sha256"].into_iter()),
                public_batch_input("requests", REQUESTS_EXCLUDED_OPTIONS.iter().chain(BATCH_ITEM_OPTIONS).copied())
            ]);
            let mut rules = projection_constraints();
            rules.extend([
                json!({
                    "if": when("format", json!({"enum": ["html", "text"]})),
                    "then": {"properties": {"requests": {"items": {"not": {"anyOf": [
                        required("section"), required("sections"), when("outline", json!({"const": true}))
                    ]}}}}}
                }),
                json!({
                    "if": when("format", json!({"const": "html"})),
                    "then": {"properties": {"requests": {"items": {"not": when("focus", json!({"pattern": r"\S"}))}}}}
                }),
                json!({
                    "if": when("render", json!({"const": "cronet"})),
                    "then": {"properties": {"scroll": {"const": 0}, "reveal": {"const": "none"}}}
                }),
                json!({
                    "if": when("format", json!({"const": "axtree"})),
                    "then": {"properties": {
                        "expand": {"const": "none"},
                        "render": {"enum": ["auto", "cdp"]}
                    }}
                }),
            ]);
            input["allOf"] = json!(rules);
        }
        SchemaOperation::Extract => {
            input["oneOf"] = json!([required("content"), required("artifact_path")]);
            input["allOf"] = json!(projection_constraints());
        }
        _ => {}
    }
    input
}

fn public_batch_input<'a>(name: &str, exclusions: impl Iterator<Item = &'a str>) -> Value {
    let forbidden: Vec<_> = BATCH_FORBIDDEN_OPTIONS
        .iter()
        .copied()
        .chain(exclusions)
        .map(required)
        .collect();
    json!({
        "required": [name],
        "not": {"anyOf": forbidden},
        "properties": {
            "no_navigate": {"const": false},
            "render": {"enum": ["auto", "cronet"]},
            "format": {"enum": ["markdown", "html", "text"]},
            "resources": {"enum": ["none", "manifest"]}
        }
    })
}

fn required(name: &str) -> Value {
    json!({"required": [name]})
}

fn when(name: &str, test: Value) -> Value {
    json!({"required": [name], "properties": {name: test}})
}

fn nonblank_string() -> Value {
    json!({"type": "string", "minLength": 1, "pattern": r"\S"})
}

fn http_url(description: &str) -> Value {
    json!({"type": "string", "minLength": 1, "pattern": HTTP_URL_PATTERN, "description": description})
}

fn projection_constraints() -> Vec<Value> {
    let focus = when("focus", json!({"pattern": r"\S"}));
    let section = json!({"anyOf": [required("section"), required("sections")]});
    let outline = when("outline", json!({"const": true}));
    let offset = when("offset", json!({"minimum": 1}));
    vec![
        json!({"not": {"required": ["section", "sections"]}}),
        json!({
            "if": when("sections", json!({"minItems": 2})),
            "then": {"not": offset}
        }),
        json!({
            "if": focus,
            "then": {
                "properties": {"format": {"enum": ["markdown", "text"]}},
                "not": {"anyOf": [outline, section, offset]}
            }
        }),
        json!({
            "if": outline,
            "then": {"properties": {"format": {"const": "markdown"}}, "not": {"anyOf": [section, offset]}}
        }),
        json!({
            "if": section,
            "then": {"properties": {"format": {"const": "markdown"}}}
        }),
    ]
}

fn resource_kind_schema() -> Value {
    json!({"enum": ResourceKind::value_variants().iter().map(|kind| kind.as_str()).collect::<Vec<_>>()})
}

fn resource_kinds_schema() -> Value {
    json!({
        "type": "array", "minItems": 1, "maxItems": ResourceKind::value_variants().len(),
        "items": resource_kind_schema(),
        "description": "Filter linked resources by kind before manifest, cues, or downloads"
    })
}

fn sections_schema() -> Value {
    json!({
        "type": "array", "minItems": 1, "maxItems": MAX_SECTION_SELECTORS,
        "items": nonblank_string(),
        "description": "Markdown heading selectors, alternative to section. Multiple selectors return their deduplicated union and forbid a nonzero offset."
    })
}

fn fetch_input() -> Value {
    let mut input = json!({
        "type": "object",
        "properties": {
            "url": http_url("Single http or https URL to fetch (mutually exclusive with 'urls' and 'requests')"),
            "urls": {
                "type": "array",
                "items": http_url("Public http or https URL without userinfo. The runtime enforces public network address policy."),
                "minItems": 1,
                "maxItems": MAX_MCP_BATCH_URLS,
                "description": "Batch of 1-10 public http/https URLs to fetch concurrently with ordered bounded output (mutually exclusive with 'url' and 'no_navigate')"
            },
            "max_chars_per_url": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_MCP_BATCH_TOTAL_CHARS,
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
                "maximum": MAX_SCROLL_STEPS,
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
                "type": "array",
                "items": nonblank_string(),
                "description": "Stable resource IDs from a prior Resources cue or resources='manifest' (e.g., \"r_a1b2c3d4\") or exact resource URLs to download locally (a comma-separated string is also accepted) (returns local file paths in a Staged header; transcripts are also inlined). Re-fetches the page on each call."
            },
            "focus": { "type": "string", "description": "Optional query for BM25 section projection (markdown/text only; cannot be combined with section, outline, or offset)" },
            "section": { "type": "string", "minLength": 1, "pattern": r"\S", "description": "Optional Markdown heading selector (exact, prefix, or substring match) returning intact section(s) including subsections (cannot combine with sections, focus, or outline)" },
            "sections": sections_schema(),
            "resource_kinds": resource_kinds_schema(),
            "expected_sha256": {
                "type": "string", "minLength": 64, "maxLength": 64, "pattern": "^[0-9a-fA-F]{64}$",
                "description": "Expected SHA-256 of the acquired representation (single URL or one requests item)"
            },
            "outline": { "type": "boolean", "description": "Return a compact indented Markdown heading outline with subtree sizes instead of full body (markdown only; cannot be combined with focus, section, or offset)" },
            "offset": { "type": "integer", "minimum": 0, "description": "Optional byte offset within the extracted output for fence-safe continuation (pass Next-Offset from a prior truncated response; cannot be combined with focus or outline)" },
            "max_bytes": { "type": "integer", "minimum": 1, "description": "Maximum UTF-8 bytes of returned content for a single URL (ceiling 262144; default 262144, or 16000 when focus is set; pass Next-Offset as offset to continue)" },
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
    });
    let mut item_properties = Map::new();
    item_properties.insert(
        "url".into(),
        http_url("Public http or https URL without userinfo. The runtime enforces public network address policy."),
    );
    for &key in BATCH_ITEM_OPTIONS {
        item_properties.insert(key.into(), input["properties"][key].clone());
    }
    input["properties"]["requests"] = json!({
        "type": "array", "minItems": 1, "maxItems": MAX_MCP_BATCH_URLS,
        "description": "Public network batch with per-URL projection, digest, metadata and resource filters. Shared acquisition and format fields are set at the top level.",
        "items": {
            "type": "object",
            "required": ["url"],
            "additionalProperties": false,
            "properties": item_properties,
            "allOf": projection_constraints(),
        }
    });
    input
}

fn search_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "minLength": 1, "pattern": "\\S", "description": "Search query" },
            "limit": { "type": "integer", "minimum": 1, "maximum": SEARCH_LIMIT, "description": "Maximum results (1-20, default 8)" },
            "provider": { "type": "string", "enum": ["auto", "brave", "tavily", "serper", "exa", "searxng", "duckduckgo", "federated"], "description": "Search backend (auto balances configured keys; federated merges via RRF)" },
            "mode": { "type": "string", "enum": ["auto", "exact", "semantic"], "description": "Query intent routing hint in auto mode" },
            "freshness": { "type": "string", "enum": ["day", "week", "month", "year"], "description": "Recency filter window" },
            "site": { "type": "string", "description": "Restrict results to domain" },
            "urls_only": { "type": "boolean", "description": "Return compact bare URLs (one per line, default false)" },
            "extra_snippets": { "type": "boolean", "description": "Request additional snippet excerpts from supported providers (default false)" }
        },
        "required": ["query"]
    })
}

fn crawl_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": http_url("Starting http or https URL"),
            "depth": { "type": "integer", "minimum": 0, "maximum": CRAWL_DEPTH_LIMIT, "description": "Maximum BFS link depth (0-5, default 2)" },
            "max_pages": { "type": "integer", "minimum": 1, "maximum": CRAWL_PAGE_LIMIT, "description": "Maximum pages to fetch (1-50, default 10)" },
            "extract": { "type": "string", "enum": ["clean", "article", "full"], "description": "Extraction scope (default clean)" },
            "path_filter": { "type": "string", "description": "Restrict crawl to URLs whose path starts with prefix" },
            "focus": { "type": "string", "description": "Optional query for per-page BM25 section projection" },
            "max_attempts": { "type": "integer", "minimum": 1, "maximum": TRAVERSAL_ATTEMPT_LIMIT, "description": "Maximum total page acquisition attempts including seed, failures, and skips" },
            "max_output_bytes": { "type": "integer", "minimum": 1, "description": "Maximum aggregate extracted content bytes across returned pages" },
            "no_cache": { "type": "boolean", "description": "Bypass the local anonymous HTTP page cache (default false)" },
            "include_leaves": { "type": "boolean", "description": "Fetch discovered PDF/JSON/NDJSON/CSV/TSV/feed leaves during crawl (default false: inventory only)" },
            "respect_robots": { "type": "boolean", "description": "Enforce robots.txt and Crawl-delay (default true)" }
        },
        "required": ["url"]
    })
}

fn map_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": http_url("Starting http or https URL"),
            "limit": { "type": "integer", "minimum": 1, "maximum": MAP_URL_LIMIT, "description": "Maximum URLs to return (1-5000, default 100)" },
            "use_sitemap": { "type": "boolean", "description": "Inspect robots.txt sitemaps and sitemap.xml (default true)" },
            "path_filter": { "type": "string", "description": "Restrict discovered URLs to path prefix" },
            "max_attempts": { "type": "integer", "minimum": 1, "maximum": TRAVERSAL_ATTEMPT_LIMIT, "description": "Maximum HTML page attempts during discovery (default 20)" },
            "no_cache": { "type": "boolean", "description": "Bypass the local anonymous HTTP page cache (default false)" },
            "respect_robots": { "type": "boolean", "description": "Enforce robots.txt directives (default true)" }
        },
        "required": ["url"]
    })
}

fn extract_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "content": { "type": "string", "maxLength": MAX_MCP_INLINE_EXTRACT_BYTES, "description": "Inline textual payload (HTML, Markdown, JSON, NDJSON, CSV, plain text; max 1.5 MiB; mutually exclusive with artifact_path)" },
            "artifact_path": { "type": "string", "minLength": 1, "pattern": "\\S", "description": "Staged artifact basename or path inside <state_dir>/artifacts (supports PDFs and binary-verified staged files; mutually exclusive with content)" },
            "url": http_url("Optional credential-free http/https base URL for resolving relative links (never fetched; relative links remain unexpanded when omitted)"),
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
            "focus": { "type": "string", "description": "Optional BM25 query projection (markdown/text only; cannot be combined with section, outline, or offset)" },
            "section": { "type": "string", "minLength": 1, "pattern": r"\S", "description": "Optional Markdown heading selector (exact, prefix, or substring match) returning intact section(s) including subsections (cannot combine with sections, focus, or outline)" },
            "sections": sections_schema(),
            "resource_kinds": resource_kinds_schema(),
            "outline": { "type": "boolean", "description": "Return a compact indented Markdown heading outline with subtree sizes instead of full body (markdown only; cannot be combined with focus, section, or offset)" },
            "offset": { "type": "integer", "minimum": 0, "description": "Optional byte offset for fence-safe continuation (cannot be combined with focus or outline)" },
            "max_bytes": { "type": "integer", "minimum": 1, "description": "Maximum UTF-8 bytes of returned content (ceiling 262144; default 262144, or 16000 when focus is set)" },
            "no_images": { "type": "boolean", "description": "Omit images in Markdown output (default false)" },
            "no_links": { "type": "boolean", "description": "Unwrap hyperlink URLs in Markdown output (default false)" },
            "metadata_only": { "type": "boolean", "description": "Return header metadata only and omit document body (default false)" }
        },
        "required": []
    })
}

fn status_input() -> Value {
    json!({
        "type": "object",
        "properties": {}
    })
}

fn reference(name: &str) -> Value {
    json!({"$ref": format!("{DEFINITION_PREFIX}{name}")})
}

fn array(items: Value) -> Value {
    json!({"type": "array", "items": items})
}

fn nonempty_array(items: Value) -> Value {
    json!({"type": "array", "minItems": 1, "items": items})
}

fn nullable(schema: &Value) -> Value {
    json!({"anyOf": [schema, {"type": "null"}]})
}

fn object(required: Value, optional: Value) -> Value {
    let Value::Object(mut properties) = required else {
        unreachable!("required properties must be an object");
    };
    let names: Vec<_> = properties.keys().cloned().collect();
    properties.extend(
        optional
            .as_object()
            .expect("optional properties must be an object")
            .clone(),
    );
    json!({
        "type": "object",
        "properties": properties,
        "required": names,
        "additionalProperties": false,
    })
}

fn output_definitions() -> Value {
    let string = json!({"type": "string"});
    let nullable_string = nullable(&string);
    let strings = array(string.clone());
    let nonempty_strings = nonempty_array(string.clone());
    let boolean = json!({"type": "boolean"});
    let count = json!({"type": "integer", "minimum": 0});
    let positive_count = json!({"type": "integer", "minimum": 1});
    let status_code = json!({"type": "integer", "minimum": 0, "maximum": u16::MAX});
    let digest = json!({"type": "string", "pattern": "^[0-9a-f]{64}$"});
    let cached = json!({"const": true});
    let error_required = json!({
        "error": string, "kind": {"type": "string", "examples": ["digest_mismatch"]},
        "exit_code": {"type": "integer", "minimum": 1, "maximum": u8::MAX}
    });
    let error_optional = json!({"block_reason": reference("BlockReason")});

    let discovery = json!({
        "resources": nonempty_array(reference("ResourceDescriptor")),
        "sections": {
            "type": "array", "minItems": 2, "maxItems": MAX_SECTION_SELECTORS,
            "items": reference("SectionMatch")
        },
        "tools": nonempty_array(reference("WebMcpToolDescriptor")),
        "ui_gates": nonempty_array(reference("UiGateDescriptor")),
        "next_offset": count, "warning": string,
    });
    let fetch_required = json!({
        "url": string, "final_url": string, "status_code": status_code,
        "content_type": nullable_string, "title": nullable_string, "strategy": string,
        "content_outcome": reference("ContentOutcome"), "acquired_sha256": digest,
        "escalated": boolean, "truncated": boolean, "timing_ms": count, "content_bytes": count,
    });
    let mut fetch_optional = discovery.clone();
    fetch_optional["representation_url"] = string.clone();
    fetch_optional["cached"] = cached.clone();
    let mut fetch_body_required = fetch_required.clone();
    fetch_body_required["content"] = string.clone();
    let mut batch_success_required = fetch_required.clone();
    batch_success_required["ok"] = json!({"const": true});
    let mut batch_success_optional = fetch_optional.clone();
    batch_success_optional["content"] = string.clone();
    let mut batch_failure_required = error_required.clone();
    batch_failure_required["url"] = string.clone();
    batch_failure_required["ok"] = json!({"const": false});

    let mut extract_optional = discovery;
    extract_optional["url"] = string.clone();
    extract_optional["content"] = string.clone();
    let traversal_optional = json!({
        "document_leaves": nonempty_array(reference("DiscoveredDocumentLeaf")),
        "failed_pages": nonempty_array(reference("CrawlFailure")),
        "omitted_document_leaves": positive_count, "sitemaps_fetched": positive_count,
    });
    let mut crawl_optional = traversal_optional.clone();
    crawl_optional["remaining_frontier"] = positive_count.clone();
    let mut map_optional = traversal_optional;
    map_optional["seed_final_origin"] = string.clone();

    let mut status_required = json!({
        "version": string, "cronet_enabled": boolean, "state_dir": string,
        "cef_renderer": reference("RendererStatus"), "page_cache": reference("PageCacheStats"),
        "cdp_renderer": reference("CdpStatus"),
    });
    let mcp_status_required = status_required.clone();
    status_required["cdp_renderer"] = reference("CliCdpStatus");
    status_required["daemon"] = reference("DaemonStatus");
    status_required["search_providers"] = json!({
        "type": "object",
        "additionalProperties": reference("SearchProviderStatus"),
    });
    status_required["agent_identity"] = reference("AgentIdentityStatus");
    let cdp_required =
        json!({"configured": boolean, "url": nullable_string, "prefer_cdp": boolean});
    let mut cli_cdp_required = cdp_required.clone();
    cli_cdp_required["proxy_blocked"] = boolean.clone();
    cli_cdp_required["access"] = reference("CdpAccessStatus");
    cli_cdp_required["status_error"] = nullable_string.clone();
    let credential_source = nullable(&reference("CredentialSource"));

    json!({
        "FetchOutput": object(fetch_body_required, fetch_optional.clone()),
        "FetchMetadataOutput": object(fetch_required, fetch_optional),
        "BatchItemResult": {"oneOf": [reference("BatchItemSuccess"), reference("BatchItemFailure")]},
        "BatchItemSuccess": object(batch_success_required, batch_success_optional),
        "BatchItemFailure": object(batch_failure_required, error_optional.clone()),
        "ErrorEnvelope": object(error_required, error_optional),
        "BlockReason": {
            "enum": ["cloudflare_challenge", "bot_challenge", "edge_waf_block", "origin_forbidden",
                "login_wall", "cookie_wall", "rate_limited"]
        },
        "StagedAssetOutput": object(json!({
            "url": string, "final_url": string, "status_code": status_code,
            "content_type": nullable_string, "byte_count": count, "staged_path": string, "timing_ms": count,
        }), json!({})),
        "ExtractOutput": object(json!({
            "content_type": string, "title": nullable_string, "content_bytes": count,
            "content_outcome": reference("ContentOutcome"), "acquired_sha256": digest,
            "truncated": boolean, "timing_ms": count,
        }), extract_optional),
        "ContentOutcome": {"enum": ["complete", "incomplete_shell", "image_only_document"]},
        "SectionMatch": object(json!({
            "selector": nonblank_string(), "matched": boolean,
            "content_bytes": count, "truncated": boolean,
        }), json!({"warning": string})),
        "ResourceDescriptor": object(json!({
            "identifier": string, "url": string,
            "kind": resource_kind_schema(),
            "salience": {"enum": ["high", "medium"]},
        }), json!({
            "mime_hint": string, "section_heading": string, "label": string, "staged_path": string,
            "byte_count": count, "content_type": string,
            "dimensions": {"type": "array", "minItems": 2, "maxItems": 2, "items": count},
        })),
        "WebMcpToolDescriptor": object(json!({
            "name": string, "description": string, "source": {"enum": ["declarative", "imperative"]},
        }), json!({
            "title": string, "input_schema": {}, "annotations": reference("WebMcpToolAnnotations"),
            "action_url": string, "method": string,
        })),
        "WebMcpToolAnnotations": object(json!({}), json!({
            "read_only": boolean, "autosubmit": boolean, "untrusted_content": boolean,
        })),
        "UiGateDescriptor": object(json!({
            "identifier": string,
            "kind": {"enum": ["tablist", "disclosure", "pagination", "modal_overlay", "visual_canvas"]},
            "presence": {"enum": ["in_dom", "unmounted", "mixed", "opaque"]},
            "gated_count": count, "untrusted_content": boolean,
        }), json!({
            "section_heading": string, "in_dom_labels": nonempty_strings, "unmounted_labels": nonempty_strings,
            "capped": {"const": true}, "active_label": string,
        })),
        "SearchResponse": object(json!({
            "provider": string, "results": array(reference("SearchResult")),
        }), json!({
            "providers_used": nonempty_strings, "timing_ms": positive_count, "paced_ms": positive_count,
            "collapsed_duplicates": positive_count, "fallback_from": nonempty_strings,
        })),
        "SearchResult": object(json!({
            "title": string, "url": string, "snippet": string,
        }), json!({"extra_snippets": nonempty_strings, "alternate_urls": nonempty_strings})),
        "CrawlResult": object(json!({
            "pages": array(reference("CrawlPage")), "urls_discovered": count,
            "pages_attempted": count, "output_bytes": count, "timing_ms": count,
            "stop_reason": reference("TraversalStopReason"),
        }), crawl_optional),
        "CrawlPage": object(json!({
            "url": {"type": "string", "description": "Final URL after navigation and redirects."},
            "title": nullable_string, "content": string, "content_bytes": count, "depth": count,
            "status_code": status_code, "strategy": string, "content_outcome": reference("ContentOutcome"),
            "truncated": boolean, "acquired_sha256": digest,
        }), json!({
            "requested_url": string, "representation_url": string, "alias_urls": nonempty_strings,
            "content_type": string, "cached": cached, "next_offset": count, "warning": string,
        })),
        "CrawlFailure": object(json!({"url": string, "depth": count, "error": string, "kind": string}), json!({})),
        "DiscoveredDocumentLeaf": object(json!({
            "url": string, "parent_url": string, "depth": count,
            "kind": {"enum": ["pdf", "json", "ndjson", "csv", "tsv", "feed"]},
        }), json!({"title": string})),
        "TraversalStopReason": {"enum": [
            "frontier_exhausted", "result_limit_reached", "attempt_limit_reached",
            "discovery_limit_reached", "output_budget_reached"
        ]},
        "MapResult": object(json!({
            "urls": strings, "timing_ms": count, "from_sitemap": count, "pages_attempted": count,
            "stop_reason": reference("TraversalStopReason"),
        }), map_optional),
        "StatusJson": object(status_required, json!({"skills": nonempty_array(reference("SkillStatusEntry"))})),
        "McpStatusJson": object(mcp_status_required, json!({})),
        "RendererStatus": object(json!({
            "status": {"enum": ["ready", "protocol_mismatch", "not_installed"]},
            "path": nullable_string, "found_protocol": nullable_string, "expected_protocol": string,
        }), json!({})),
        "CdpStatus": object(cdp_required, json!({})),
        "CliCdpStatus": object(cli_cdp_required, json!({})),
        "CdpAccessStatus": object(json!({
            "configured": boolean, "client_id_configured": boolean, "client_id_source": credential_source,
            "client_secret_configured": boolean, "client_secret_source": credential_source,
            "host_configured": boolean, "host_source": credential_source, "access_host": nullable_string,
            "status_error": nullable_string,
        }), json!({})),
        "AgentIdentityStatus": object(json!({
            "web_bot_auth_enabled": boolean, "jwk_configured": boolean, "jwk_source": credential_source,
            "agent_configured": boolean, "agent_source": credential_source, "keyid": nullable_string,
            "status_error": nullable_string,
        }), json!({})),
        "DaemonStatus": object(json!({
            "supported": boolean, "running": boolean, "pid": nullable(&count),
            "protocol_version": nullable(&count), "build_id": nullable_string,
            "active_requests": count, "cronet_slots": count, "cef_renderers_alive": count,
        }), json!({})),
        "PageCacheStats": object(json!({"entries": count, "bytes": count}), json!({})),
        "SearchProviderStatus": object(json!({
            "configured": boolean, "source": credential_source, "cooldown_remaining_secs": count,
            "month_requests": count, "last_error_status": nullable(&status_code),
        }), json!({})),
        "CredentialSource": {"enum": ["environment", "keychain", "file"]},
        "SkillStatusEntry": object(json!({
            "path": string, "status": {"enum": ["up_to_date", "stale", "modified"]},
        }), json!({})),
    })
}
