//! Offline, versioned JSON Schema catalog for pleb's machine interfaces.

use clap::ValueEnum;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use crate::crawl::{MAX_CRAWL_DEPTH, MAX_CRAWL_PAGES, MAX_MAP_URLS, MAX_TRAVERSAL_ATTEMPTS};
use crate::extract::{ResourceKind, MAX_SECTION_SELECTORS};
use crate::fetch::MAX_SCROLL_STEPS;
use crate::search::MAX_SEARCH_LIMIT;

pub const CONTRACT_VERSION: u32 = 1;
const DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";
const DEFINITION_PREFIX: &str = "#/$defs/";
const HTTP_URL_PATTERN: &str = r"^\s*[Hh][Tt][Tt][Pp][Ss]?:\s*\S";

pub const MAX_MCP_BATCH_URLS: usize = 10;
pub const MAX_MCP_BATCH_TOTAL_CHARS: usize = 120_000;
pub const MAX_MCP_INLINE_EXTRACT_BYTES: usize = 1_572_864;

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
    let mut outputs = match operation {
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
    let structured = match operation {
        Fetch => json!({"oneOf": [reference("McpFetch"), reference("McpFetchBatch")]}),
        Extract => reference("McpExtract"),
        Search => json!({"oneOf": [reference("McpSearch"), reference("McpSearchUrls")]}),
        Crawl => reference("McpCrawl"),
        Map => reference("McpMap"),
        Status => reference("McpStatusJson"),
        All => unreachable!("all is a catalog selector"),
    };
    outputs.insert(
        "mcp_structured".into(),
        standalone_schema(structured, definitions),
    );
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

pub(crate) fn mcp_input_property_keys(operation: SchemaOperation) -> &'static [String] {
    let index = SchemaOperation::OPERATIONS
        .iter()
        .position(|candidate| *candidate == operation)
        .expect("MCP tool operation");
    &mcp_input_property_key_table()[index]
}

pub(crate) fn mcp_input_property_key_table(
) -> &'static [Vec<String>; SchemaOperation::OPERATIONS.len()] {
    static PROPERTY_KEYS: OnceLock<[Vec<String>; SchemaOperation::OPERATIONS.len()]> =
        OnceLock::new();
    PROPERTY_KEYS.get_or_init(|| {
        SchemaOperation::OPERATIONS.map(|operation| {
            mcp_input_schema(operation)["properties"]
                .as_object()
                .expect("MCP tool input declares properties")
                .keys()
                .cloned()
                .collect()
        })
    })
}

fn canonical_input(operation: SchemaOperation) -> Value {
    let mut input = mcp_input_schema(operation);
    input["additionalProperties"] = json!(false);
    match operation {
        SchemaOperation::Fetch => {
            input["properties"]["requests"]["items"]["properties"]["url"] =
                input["properties"]["urls"]["items"].clone();
            for &key in BATCH_ITEM_OPTIONS {
                let property = input["properties"][key].clone();
                input["properties"]["requests"]["items"]["properties"][key] = property;
            }
            input["properties"]["requests"]["items"]["allOf"] = json!(projection_constraints());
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
        "description": "Kind filter"
    })
}

fn sections_schema() -> Value {
    json!({
        "type": "array", "minItems": 1, "maxItems": MAX_SECTION_SELECTORS,
        "items": nonblank_string(),
        "description": "Union (2+ bars offset)"
    })
}

fn fetch_input() -> Value {
    let mut input = json!({
        "type": "object",
        "required": [],
        "properties": {
            "url": http_url("HTTP(S) URL"),
            "urls": {
                "type": "array",
                "items": http_url("Public HTTP(S), no userinfo"),
                "minItems": 1,
                "maxItems": MAX_MCP_BATCH_URLS,
                "description": "Public URL list"
            },
            "max_chars_per_url": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_MCP_BATCH_TOTAL_CHARS,
                "description": "12000 chars/URL default, 120000 total"
            },
            "format": {
                "type": "string",
                "enum": ["markdown", "html", "text", "axtree"],
                "description": "Markdown default (CDP axtree)"
            },
            "extract": {
                "type": "string",
                "enum": ["clean", "article", "full"],
                "description": "Default clean"
            },
            "expand": {
                "type": "string",
                "enum": ["none", "tabs", "all"],
                "description": "ARIA (default none)"
            },
            "reveal": {
                "type": "string",
                "enum": ["none", "tabs", "disclosures", "all"],
                "description": "Reveal (default none)"
            },
            "scroll": {
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_SCROLL_STEPS,
                "description": "Steps (default 0)"
            },
            "render": {
                "type": "string",
                "enum": ["auto", "cef", "cdp", "cronet"],
                "description": "Default auto"
            },
            "no_navigate": {
                "type": "boolean",
                "description": "Read-only loopback CDP"
            },
            "source": {
                "type": "string",
                "enum": ["auto", "negotiate", "none"],
                "description": "Default auto"
            },
            "resources": {
                "type": "string",
                "enum": ["none", "manifest", "transcripts", "diagrams", "all"],
                "description": "Default none"
            },
            "stage_resources": {
                "type": "array",
                "items": nonblank_string(),
                "description": "IDs or URLs"
            },
            "focus": { "type": "string", "description": "BM25 query" },
            "section": { "type": "string", "minLength": 1, "pattern": r"\S", "description": "Heading selector" },
            "sections": sections_schema(),
            "resource_kinds": resource_kinds_schema(),
            "expected_sha256": {
                "type": "string", "minLength": 64, "maxLength": 64, "pattern": "^[0-9a-fA-F]{64}$",
                "description": "Source SHA-256"
            },
            "outline": { "type": "boolean", "description": "Markdown outline" },
            "offset": { "type": "integer", "minimum": 0, "description": "Next-Offset" },
            "max_bytes": { "type": "integer", "minimum": 1, "description": "262144 bytes, focus 16000" },
            "no_images": { "type": "boolean", "description": "Default false" },
            "no_links": { "type": "boolean", "description": "Default false" },
            "no_rewrite": { "type": "boolean", "description": "Default false" },
            "no_cache": { "type": "boolean", "description": "Default false" },
            "metadata_only": { "type": "boolean", "description": "Omit body" },
            "tools": {
                "type": "string",
                "enum": ["none", "manifest"],
                "description": "WebMCP (none default)"
            },
            "wait_for_selector": { "type": "string", "description": "CSS selector" },
            "respect_robots": { "type": "boolean", "description": "False for single URL" }
        }
    });
    let properties = &input["properties"];
    let item_properties: Map<_, _> = std::iter::once(("url", &properties["urls"]["items"]))
        .chain(
            BATCH_ITEM_OPTIONS
                .iter()
                .map(|&key| (key, &properties[key])),
        )
        .map(|(key, schema)| {
            let mut property = schema
                .as_object()
                .expect("property schema is an object")
                .clone();
            property.remove("description");
            (key.into(), Value::Object(property))
        })
        .collect();
    input["properties"]["requests"] = json!({
        "type": "array", "minItems": 1, "maxItems": MAX_MCP_BATCH_URLS,
        "description": "Public per-URL batch",
        "items": {
            "type": "object",
            "required": ["url"],
            "additionalProperties": false,
            "properties": item_properties,
        }
    });
    input
}

fn search_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "minLength": 1, "pattern": "\\S", "description": "Search query" },
            "limit": { "type": "integer", "minimum": 1, "maximum": MAX_SEARCH_LIMIT, "description": "Default 8" },
            "provider": { "type": "string", "enum": ["auto", "brave", "tavily", "serper", "exa", "searxng", "duckduckgo", "federated"], "description": "Default auto" },
            "mode": { "type": "string", "enum": ["auto", "exact", "semantic"], "description": "Default auto" },
            "freshness": { "type": "string", "enum": ["day", "week", "month", "year"], "description": "Recency" },
            "site": { "type": "string", "description": "Domain filter" },
            "urls_only": { "type": "boolean", "description": "Default false" },
            "extra_snippets": { "type": "boolean", "description": "Default false" }
        },
        "required": ["query"]
    })
}

fn crawl_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": http_url("Public HTTP(S), no userinfo"),
            "depth": { "type": "integer", "minimum": 0, "maximum": MAX_CRAWL_DEPTH, "description": "Default 2" },
            "max_pages": { "type": "integer", "minimum": 1, "maximum": MAX_CRAWL_PAGES, "description": "Default 10" },
            "extract": { "type": "string", "enum": ["clean", "article", "full"], "description": "Default clean" },
            "path_filter": { "type": "string", "description": "Path prefix" },
            "focus": { "type": "string", "description": "Page query" },
            "max_attempts": { "type": "integer", "minimum": 1, "maximum": MAX_TRAVERSAL_ATTEMPTS, "description": "Seed and skips count" },
            "max_output_bytes": { "type": "integer", "minimum": 1, "description": "Total body bytes" },
            "no_cache": { "type": "boolean", "description": "Default false" },
            "include_leaves": { "type": "boolean", "description": "False inventories leaves" },
            "respect_robots": { "type": "boolean", "description": "Honors delay by default" }
        },
        "required": ["url"]
    })
}

fn map_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": http_url("Public HTTP(S), no userinfo"),
            "limit": { "type": "integer", "minimum": 1, "maximum": MAX_MAP_URLS, "description": "Default 100" },
            "use_sitemap": { "type": "boolean", "description": "Default true" },
            "path_filter": { "type": "string", "description": "Path prefix" },
            "max_attempts": { "type": "integer", "minimum": 1, "maximum": MAX_TRAVERSAL_ATTEMPTS, "description": "Default 20" },
            "no_cache": { "type": "boolean", "description": "Default false" },
            "respect_robots": { "type": "boolean", "description": "Default true" }
        },
        "required": ["url"]
    })
}

fn extract_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "content": { "type": "string", "description": format!("Text or artifact_path ({} MiB UTF-8 byte ceiling)", MAX_MCP_INLINE_EXTRACT_BYTES as f64 / (1024.0 * 1024.0)) },
            "artifact_path": { "type": "string", "minLength": 1, "pattern": "\\S", "description": "Within state_dir/artifacts" },
            "url": http_url("Offline base without userinfo"),
            "content_type": { "type": "string", "description": "MIME hint" },
            "format": {
                "type": "string",
                "enum": ["markdown", "text", "html"],
                "description": "Default markdown"
            },
            "extract": {
                "type": "string",
                "enum": ["clean", "article", "full"],
                "description": "Default clean"
            },
            "expand": {
                "type": "string",
                "enum": ["none", "tabs", "all"],
                "description": "ARIA (default none)"
            },
            "resources": {
                "type": "string",
                "enum": ["none", "manifest"],
                "description": "Default none"
            },
            "tools": {
                "type": "string",
                "enum": ["none", "manifest"],
                "description": "WebMCP (none default)"
            },
            "focus": { "type": "string", "description": "BM25 query" },
            "section": { "type": "string", "minLength": 1, "pattern": r"\S", "description": "Heading selector" },
            "sections": sections_schema(),
            "resource_kinds": resource_kinds_schema(),
            "outline": { "type": "boolean", "description": "Markdown outline" },
            "offset": { "type": "integer", "minimum": 0, "description": "Next-Offset" },
            "max_bytes": { "type": "integer", "minimum": 1, "description": "262144 bytes, focus 16000" },
            "no_images": { "type": "boolean", "description": "Default false" },
            "no_links": { "type": "boolean", "description": "Default false" },
            "metadata_only": { "type": "boolean", "description": "Omit body" }
        }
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
    crawl_optional["seed_final_origin"] = string.clone();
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

    let extract_required = json!({
        "content_type": string, "title": nullable_string, "content_bytes": count,
        "content_outcome": reference("ContentOutcome"), "acquired_sha256": digest,
        "truncated": boolean, "timing_ms": count,
    });
    let mcp_discovery = json!({
        "resources": array(reference("ResourceDescriptor")),
        "tools": array(reference("WebMcpToolDescriptor")),
        "ui_gates": array(reference("UiGateDescriptor")),
    });
    let mcp_document_optional = json!({
        "sections": extract_optional["sections"],
        "next_offset": positive_count, "warning": string,
        "omitted_resources": positive_count, "omitted_tools": positive_count,
        "omitted_ui_gates": positive_count, "omitted_headers": positive_count,
    });
    let mut mcp_fetch_required = fetch_required.clone();
    mcp_fetch_required
        .as_object_mut()
        .unwrap()
        .extend(mcp_discovery.as_object().unwrap().clone());
    mcp_fetch_required["cached"] = boolean.clone();
    let mut mcp_fetch_optional = mcp_document_optional.clone();
    mcp_fetch_optional["representation_url"] = string.clone();
    let mut mcp_success_required = mcp_fetch_required.clone();
    mcp_success_required["index"] = count.clone();
    mcp_success_required["ok"] = json!({"const": true});
    let mut mcp_failure_required = batch_failure_required.clone();
    mcp_failure_required["index"] = count.clone();
    let mut mcp_extract_required = extract_required.clone();
    mcp_extract_required
        .as_object_mut()
        .unwrap()
        .extend(mcp_discovery.as_object().unwrap().clone());
    let mut mcp_extract_optional = mcp_document_optional;
    mcp_extract_optional["url"] = string.clone();

    let search_optional = json!({
        "providers_used": nonempty_strings, "timing_ms": positive_count, "paced_ms": positive_count,
        "collapsed_duplicates": positive_count, "fallback_from": nonempty_strings,
    });
    let mut mcp_search_optional = search_optional.clone();
    mcp_search_optional["omitted_results"] = positive_count.clone();
    let mut mcp_search_urls_optional = search_optional.clone();
    mcp_search_urls_optional["omitted_urls"] = positive_count.clone();

    let mcp_traversal_required = json!({
        "seed_url": string, "stop_reason": reference("TraversalStopReason"),
        "pages_attempted": count, "truncated": boolean,
        "document_leaves": array(reference("DiscoveredDocumentLeaf")),
        "failed_pages": array(reference("CrawlFailure")),
    });
    let mcp_traversal_optional = json!({
        "seed_final_origin": string, "traversal_omitted_leaves": positive_count,
        "wire_omitted_leaves": positive_count, "wire_omitted_failures": positive_count,
    });
    let mut mcp_crawl_required = mcp_traversal_required.clone();
    mcp_crawl_required["pages_fetched"] = count.clone();
    mcp_crawl_required["pages"] = array(reference("McpCrawlPage"));
    let mut mcp_crawl_optional = mcp_traversal_optional.clone();
    mcp_crawl_optional["wire_omitted_pages"] = positive_count.clone();
    let mut mcp_map_required = mcp_traversal_required;
    mcp_map_required["total_urls"] = count.clone();
    mcp_map_required["from_sitemap"] = count.clone();
    mcp_map_required["sitemaps_fetched"] = count.clone();
    mcp_map_required["urls"] = strings.clone();
    let mut mcp_map_optional = mcp_traversal_optional;
    mcp_map_optional["wire_omitted_urls"] = positive_count.clone();

    let structured = json!({
        "McpFetch": object(mcp_fetch_required, mcp_fetch_optional.clone()),
        "McpFetchBatch": object(json!({
            "mode": {"const": "batch"}, "count": positive_count, "succeeded": count, "failed": count,
            "truncated": boolean, "items": nonempty_array(reference("McpFetchItem")),
        }), json!({})),
        "McpFetchItem": {"oneOf": [reference("McpFetchSuccess"), reference("McpFetchFailure")]},
        "McpFetchSuccess": object(mcp_success_required, mcp_fetch_optional),
        "McpFetchFailure": object(mcp_failure_required, error_optional.clone()),
        "McpExtract": object(mcp_extract_required, mcp_extract_optional),
        "McpSearch": object(json!({
            "provider": string, "results": array(reference("SearchResult")),
        }), mcp_search_optional),
        "McpSearchUrls": object(json!({"provider": string, "urls": strings}), mcp_search_urls_optional),
        "McpCrawl": object(mcp_crawl_required, mcp_crawl_optional),
        "McpCrawlPage": object(json!({
            "url": string, "status_code": status_code, "depth": count, "content_bytes": count,
            "acquired_sha256": digest,
        }), json!({
            "requested_url": string, "title": string, "alias_urls": nonempty_strings,
            "omitted_urls": positive_count,
        })),
        "McpMap": object(mcp_map_required, mcp_map_optional),
    });
    let mut definitions = json!({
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
        "ExtractOutput": object(extract_required, extract_optional),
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
        }), search_optional),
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
    });
    let Value::Object(structured) = structured else {
        unreachable!("structured schema definitions are an object");
    };
    definitions.as_object_mut().unwrap().extend(structured);
    definitions
}
