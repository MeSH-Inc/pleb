//! Lazy MCP tool registry, profiles, annotations, and input schemas.

use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use super::plan::{
    CrawlToolArguments, EvidenceToolArguments, ExtractToolArguments, FetchToolArguments,
    MapToolArguments, SearchToolArguments,
};
use crate::arguments::{catalog_input_schema, compact_tool_input};
use crate::context::McpProfile;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolOperation {
    Fetch,
    Search,
    Crawl,
    Map,
    Extract,
    Evidence,
    Status,
}

impl ToolOperation {
    pub(crate) const OPERATIONS: [Self; 7] = [
        Self::Fetch,
        Self::Search,
        Self::Crawl,
        Self::Map,
        Self::Extract,
        Self::Evidence,
        Self::Status,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Search => "search",
            Self::Crawl => "crawl",
            Self::Map => "map",
            Self::Extract => "extract",
            Self::Evidence => "evidence",
            Self::Status => "status",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Fetch => 0,
            Self::Search => 1,
            Self::Crawl => 2,
            Self::Map => 3,
            Self::Extract => 4,
            Self::Evidence => 5,
            Self::Status => 6,
        }
    }
}

const CORE_OPERATIONS: [ToolOperation; 3] = [
    ToolOperation::Fetch,
    ToolOperation::Search,
    ToolOperation::Status,
];

const CORE_FETCH_PROPERTIES: &[&str] = &[
    "url",
    "scope",
    "focus",
    "find",
    "outline",
    "sections",
    "max_bytes",
    "offset",
    "expected_sha256",
    "no_links",
];

const CORE_SEARCH_PROPERTIES: &[&str] = &[
    "query",
    "read_bytes",
    "focus",
    "outline",
    "no_links",
    "limit",
    "mode",
    "freshness",
    "site",
    "exclude_site",
    "after",
    "budget",
    "no_cache",
];

fn build_tool_annotations(operation: ToolOperation) -> Value {
    // Only `pleb_evidence` creates, modifies, or deletes durable user archives
    // (`<state_dir>/evidence/`). All other tools (including `pleb_fetch` in both
    // `full` and `core` profiles) only update disposable internal caches
    // (`page-cache/`, `search-cache/`, `artifacts/` with `CACHEDIR.TAG`, `stats/`,
    // and opt-in `history/`) and never mutate user workspace or durable state.
    let writes = operation == ToolOperation::Evidence;
    json!({
        "readOnlyHint": !writes,
        "destructiveHint": writes,
        "idempotentHint": !writes,
        "openWorldHint": !matches!(operation, ToolOperation::Status | ToolOperation::Extract),
    })
}

pub(crate) fn mcp_tool_definitions_for_profile(profile: McpProfile) -> &'static [Value] {
    match profile {
        McpProfile::Full => mcp_tool_definitions(),
        McpProfile::Core => mcp_core_tool_definitions(),
    }
}

fn mcp_tool_definitions() -> &'static [Value] {
    static TOOLS: OnceLock<[Value; ToolOperation::OPERATIONS.len()]> = OnceLock::new();
    TOOLS.get_or_init(|| {
        ToolOperation::OPERATIONS.map(|operation| {
            let schema = typed_input(operation);
            let mut input = compact_tool_input(schema.clone());
            if operation == ToolOperation::Evidence {
                let properties = &mut input["properties"];
                // Full citation and diff operand grammars live in the catalog.
                for name in ["citation", "left", "right"] {
                    properties[name] = json!({"type": "string"});
                }
            }
            if let Some(properties) = input["properties"].as_object_mut() {
                for (key, prop) in properties.iter_mut() {
                    prop["description"] = json!(description_summary(&schema["properties"][key]));
                }
            }
            json!({
                "name": format!("pleb_{}", operation.name()),
                "description": description_summary(schema),
                "inputSchema": input,
                "annotations": build_tool_annotations(operation),
            })
        })
    })
}

fn mcp_core_tool_definitions() -> &'static [Value] {
    static TOOLS: OnceLock<[Value; CORE_OPERATIONS.len()]> = OnceLock::new();
    TOOLS.get_or_init(|| {
        CORE_OPERATIONS.map(|operation| {
            let schema = typed_input(operation);
            let compact = compact_tool_input(schema.clone());
            let allowed: &[&str] = match operation {
                ToolOperation::Fetch => CORE_FETCH_PROPERTIES,
                ToolOperation::Search => CORE_SEARCH_PROPERTIES,
                ToolOperation::Status => &[],
                _ => unreachable!("core profile only exposes fetch, search, and status"),
            };
            let mut props = Map::new();
            for &key in allowed {
                let mut prop = compact["properties"][key].clone();
                prop["description"] = json!(description_summary(&schema["properties"][key]));
                props.insert(key.to_owned(), prop);
            }
            let mut input = json!({
                "type": "object",
                "properties": props,
                "additionalProperties": false,
            });
            match operation {
                ToolOperation::Fetch => {
                    input["required"] = json!(["url"]);
                }
                ToolOperation::Search => {
                    input["required"] = json!(["query"]);
                }
                ToolOperation::Status => {}
                _ => unreachable!(),
            }
            let description = match operation {
                ToolOperation::Fetch => {
                    "Fetch a URL as clean Markdown (24 KiB default; max_bytes up to 256 KiB). Prefer find, focus, or outline then sections on long docs"
                }
                ToolOperation::Search => {
                    "Web search. Pass read_bytes (e.g. 2000) or outline to read top public hits in one call"
                }
                ToolOperation::Status => description_summary(schema),
                _ => unreachable!(),
            };
            json!({
                "name": format!("pleb_{}", operation.name()),
                "description": description,
                "inputSchema": input,
                "annotations": build_tool_annotations(operation),
            })
        })
    })
}

fn description_summary(schema: &Value) -> &str {
    let description = schema["description"]
        .as_str()
        .expect("tool or property schema carries a description");
    description
        .split_once("\n\n")
        .map_or(description, |(summary, _)| summary)
        .trim_end_matches('.')
}

pub(crate) fn mcp_input_property_keys_for_profile(
    operation: ToolOperation,
    profile: McpProfile,
) -> &'static [String] {
    match profile {
        McpProfile::Full => mcp_input_property_keys(operation),
        McpProfile::Core => {
            static CORE_KEYS: [OnceLock<Vec<String>>; CORE_OPERATIONS.len()] =
                [OnceLock::new(), OnceLock::new(), OnceLock::new()];
            let (slot, props): (&OnceLock<Vec<String>>, &[&str]) = match operation {
                ToolOperation::Fetch => (&CORE_KEYS[0], CORE_FETCH_PROPERTIES),
                ToolOperation::Search => (&CORE_KEYS[1], CORE_SEARCH_PROPERTIES),
                ToolOperation::Status => (&CORE_KEYS[2], &[]),
                _ => unreachable!("core MCP tool operation"),
            };
            slot.get_or_init(|| props.iter().map(|&s| s.to_owned()).collect())
        }
    }
}

pub(crate) fn mcp_input_property_keys(operation: ToolOperation) -> &'static [String] {
    static KEYS: [OnceLock<Vec<String>>; ToolOperation::OPERATIONS.len()] = [
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
    ];
    KEYS[operation.index()].get_or_init(|| {
        typed_input(operation)["properties"]
            .as_object()
            .expect("MCP tool input declares properties")
            .keys()
            .cloned()
            .collect()
    })
}

/// Lazily generates and caches the full catalog input schema for a single MCP tool operation.
pub(crate) fn typed_input(operation: ToolOperation) -> &'static Value {
    use ToolOperation::*;
    static INPUTS: [OnceLock<Value>; ToolOperation::OPERATIONS.len()] = [
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
    ];
    INPUTS[operation.index()].get_or_init(|| match operation {
        Fetch => catalog_input_schema::<FetchToolArguments>(),
        Extract => catalog_input_schema::<ExtractToolArguments>(),
        Search => catalog_input_schema::<SearchToolArguments>(),
        Crawl => catalog_input_schema::<CrawlToolArguments>(),
        Map => catalog_input_schema::<MapToolArguments>(),
        Evidence => catalog_input_schema::<EvidenceToolArguments>(),
        Status => json!({
            "description": "Runtime status, search onboarding, and exposed evidence.",
            "type": "object",
            "properties": {}
        }),
    })
}
