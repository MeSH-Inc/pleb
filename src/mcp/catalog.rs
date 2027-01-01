//! Static MCP operation descriptors, profiles, annotations, and input schemas.

use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use super::input::{
    CrawlToolArguments, EvidenceToolArguments, ExtractToolArguments, FetchToolArguments,
    MapToolArguments, SearchToolArguments,
};
use crate::arguments::{catalog_input_schema, compact_tool_input};
use crate::context::McpProfile;
use crate::surface::Surface;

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

#[derive(Clone, Copy)]
pub(crate) struct CoreProfileSpec {
    pub(crate) description: Option<&'static str>,
    pub(crate) required: &'static [&'static str],
    pub(crate) properties: &'static [&'static str],
    pub(crate) property_descriptions: &'static [(&'static str, &'static str)],
}

#[derive(Clone, Copy)]
pub(crate) struct OperationSpec {
    pub(crate) operation: ToolOperation,
    pub(crate) name: &'static str,
    pub(crate) tool_name: &'static str,
    /// `None` only for `pleb_evidence`, whose action contract is validated separately.
    pub(crate) surface: Option<Surface>,
    /// Only `pleb_evidence` creates, modifies, or deletes durable user archives
    /// (`<state_dir>/evidence/`). All other tools only touch disposable caches or
    /// opt-in history and stay pre-authorizable as read-only MCP tools.
    pub(crate) writes_durable_state: bool,
    pub(crate) open_world: bool,
    pub(crate) core: Option<CoreProfileSpec>,
    build_input: fn() -> Value,
}

impl OperationSpec {
    pub(crate) const fn exposed_in(self, profile: McpProfile) -> bool {
        matches!(profile, McpProfile::Full) || self.core.is_some()
    }
}

fn status_input_schema() -> Value {
    json!({
        "description": "Runtime, search and evidence status.",
        "type": "object",
        "properties": {}
    })
}

macro_rules! op_spec {
    ($op:ident, $name:literal, $surface:expr, writes: $writes:expr, open_world: $open:expr, core: $core:expr, $input:expr) => {
        OperationSpec {
            operation: ToolOperation::$op,
            name: $name,
            tool_name: concat!("pleb_", $name),
            surface: $surface,
            writes_durable_state: $writes,
            open_world: $open,
            core: $core,
            build_input: $input,
        }
    };
}

const CORE_FETCH: CoreProfileSpec = CoreProfileSpec {
    description: Some(
        "Fetch Markdown (url/urls[]). find: literals; focus: rank; outline (+find) then sections.",
    ),
    required: &[],
    properties: &[
        "url",
        "urls",
        "render",
        "scope",
        "focus",
        "find",
        "outline",
        "sections",
        "structure",
        "max_bytes",
        "offset",
        "expected_sha256",
        "no_links",
    ],
    property_descriptions: &[
        ("url", "URL"),
        ("urls", "Batch public URLs"),
        ("render", "cef if JS; cdp needs URL"),
        ("scope", "Mode"),
        ("outline", "Headings (+find)"),
        ("max_bytes", "Max"),
        ("no_links", "Plain"),
    ],
};
const CORE_SEARCH: CoreProfileSpec = CoreProfileSpec {
    description: Some(
        "Search public hits (read_bytes/outline). Verify publisher, edition, truncation.",
    ),
    required: &["query"],
    properties: &[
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
    ],
    property_descriptions: &[
        ("query", "Query"),
        ("read_bytes", "Bytes per hit (e.g. 2000)"),
        ("focus", "Rank"),
        ("outline", "TOC"),
        ("no_links", "Plain"),
        ("limit", "Default 5; >10 adds credits"),
        ("mode", "Mode"),
        ("freshness", "Age"),
        ("site", "Site"),
        ("exclude_site", "Skip"),
        ("after", "YYYY-MM-DD"),
        ("budget", "Budget"),
        ("no_cache", "Fresh"),
    ],
};
const CORE_STATUS: CoreProfileSpec = CoreProfileSpec {
    description: Some("Status"),
    required: &[],
    properties: &[],
    property_descriptions: &[],
};

impl ToolOperation {
    pub(crate) const OPERATION_SPECS: [OperationSpec; 7] = [
        op_spec!(Fetch, "fetch", Some(Surface::McpFetch), writes: false, open_world: true, core: Some(CORE_FETCH), catalog_input_schema::<FetchToolArguments>),
        op_spec!(Search, "search", Some(Surface::McpSearch), writes: false, open_world: true, core: Some(CORE_SEARCH), catalog_input_schema::<SearchToolArguments>),
        op_spec!(Crawl, "crawl", Some(Surface::McpCrawl), writes: false, open_world: true, core: None, catalog_input_schema::<CrawlToolArguments>),
        op_spec!(Map, "map", Some(Surface::McpMap), writes: false, open_world: true, core: None, catalog_input_schema::<MapToolArguments>),
        op_spec!(Extract, "extract", Some(Surface::McpExtract), writes: false, open_world: false, core: None, catalog_input_schema::<ExtractToolArguments>),
        op_spec!(Evidence, "evidence", None, writes: true, open_world: true, core: None, catalog_input_schema::<EvidenceToolArguments>),
        op_spec!(Status, "status", Some(Surface::McpStatus), writes: false, open_world: false, core: Some(CORE_STATUS), status_input_schema),
    ];

    pub(crate) const fn specs() -> &'static [OperationSpec] {
        &Self::OPERATION_SPECS
    }

    pub(crate) fn spec(self) -> &'static OperationSpec {
        let spec = &Self::OPERATION_SPECS[self as usize];
        debug_assert_eq!(spec.operation, self);
        spec
    }

    pub(crate) fn by_name(name: &str) -> Option<Self> {
        Self::OPERATION_SPECS
            .iter()
            .find(|spec| spec.name == name)
            .map(|spec| spec.operation)
    }

    pub(crate) fn lookup(profile: McpProfile, tool_name: &str) -> Option<&'static OperationSpec> {
        Self::OPERATION_SPECS
            .iter()
            .find(|spec| spec.tool_name == tool_name && spec.exposed_in(profile))
    }
}

fn build_tool_definition(spec: &OperationSpec, profile: McpProfile) -> Value {
    let schema = typed_input(spec.operation);
    let compact = compact_tool_input(schema.clone());
    let (description, input) = match (profile, spec.core) {
        (McpProfile::Core, Some(core)) => {
            let mut props = Map::new();
            for &key in core.properties {
                let mut prop = compact["properties"][key].clone();
                // Server-side `NonblankString` validates `\S`; omit the trivial pattern
                // in the compact `< 4 KiB` Core catalog while preserving format patterns
                // (`url`, `urls.items`, `expected_sha256`, `structure`, `after`).
                if let Some(obj) = prop.as_object_mut() {
                    if obj.get("pattern") == Some(&json!(r"\S")) {
                        obj.remove("pattern");
                    }
                    if let Some(items) = obj.get_mut("items").and_then(Value::as_object_mut) {
                        if items.get("pattern") == Some(&json!(r"\S")) {
                            items.remove("pattern");
                        }
                    }
                }
                let desc = core
                    .property_descriptions
                    .iter()
                    .find_map(|&(name, text)| (name == key).then_some(text))
                    .unwrap_or_else(|| description_summary(&schema["properties"][key]));
                prop["description"] = json!(desc);
                props.insert(key.to_owned(), prop);
            }
            let mut input = json!({
                "type": "object",
                "properties": props,
                "additionalProperties": false,
            });
            if !core.required.is_empty() {
                input["required"] = json!(core.required);
            }
            (
                core.description
                    .unwrap_or_else(|| description_summary(schema)),
                input,
            )
        }
        _ => {
            let mut input = compact;
            if spec.operation == ToolOperation::Evidence {
                // Full citation and diff operand grammars live in the catalog.
                for name in ["citation", "left", "right"] {
                    input["properties"][name] = json!({"type": "string"});
                }
            }
            if let Some(properties) = input["properties"].as_object_mut() {
                for (key, prop) in properties.iter_mut() {
                    prop["description"] = json!(description_summary(&schema["properties"][key]));
                }
            }
            (description_summary(schema), input)
        }
    };
    json!({
        "name": spec.tool_name,
        "description": description,
        "inputSchema": input,
        "annotations": {
            "readOnlyHint": !spec.writes_durable_state,
            "destructiveHint": spec.writes_durable_state,
            "idempotentHint": !spec.writes_durable_state,
            "openWorldHint": spec.open_world,
        },
    })
}

pub(crate) fn mcp_tool_definitions_for_session(
    profile: McpProfile,
    cdp_configured: bool,
) -> Vec<Value> {
    let mut tools = mcp_tool_definitions_for_profile(profile).to_vec();
    if !cdp_configured {
        if let Some(fetch) = tools
            .iter_mut()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some("pleb_fetch"))
        {
            if let Some(render) = fetch
                .pointer_mut("/inputSchema/properties/render")
                .and_then(Value::as_object_mut)
            {
                if let Some(variants) = render.get_mut("enum").and_then(Value::as_array_mut) {
                    variants.retain(|v| v.as_str() != Some("cdp"));
                }
                if profile == McpProfile::Core
                    && render.get("description").and_then(Value::as_str)
                        == Some("cef if JS; cdp needs URL")
                {
                    render.insert("description".to_owned(), json!("cef if JS"));
                }
            }
        }
    }
    tools
}

pub(crate) fn mcp_tool_definitions_for_profile(profile: McpProfile) -> &'static [Value] {
    match profile {
        McpProfile::Full => {
            static TOOLS: OnceLock<Vec<Value>> = OnceLock::new();
            TOOLS.get_or_init(|| {
                ToolOperation::OPERATION_SPECS
                    .iter()
                    .map(|spec| build_tool_definition(spec, McpProfile::Full))
                    .collect()
            })
        }
        McpProfile::Core => {
            static TOOLS: OnceLock<Vec<Value>> = OnceLock::new();
            TOOLS.get_or_init(|| {
                ToolOperation::OPERATION_SPECS
                    .iter()
                    .filter(|spec| spec.core.is_some())
                    .map(|spec| build_tool_definition(spec, McpProfile::Core))
                    .collect()
            })
        }
    }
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
    if profile == McpProfile::Core {
        static CORE_KEYS: [OnceLock<Vec<String>>; ToolOperation::OPERATION_SPECS.len()] =
            [const { OnceLock::new() }; ToolOperation::OPERATION_SPECS.len()];
        return CORE_KEYS[operation as usize].get_or_init(|| {
            operation
                .spec()
                .core
                .expect("core MCP tool operation")
                .properties
                .iter()
                .map(|&s| s.to_owned())
                .collect()
        });
    }
    mcp_input_property_keys(operation)
}

pub(crate) fn mcp_input_property_keys(operation: ToolOperation) -> &'static [String] {
    static KEYS: [OnceLock<Vec<String>>; ToolOperation::OPERATION_SPECS.len()] =
        [const { OnceLock::new() }; ToolOperation::OPERATION_SPECS.len()];
    KEYS[operation as usize].get_or_init(|| {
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
    static INPUTS: [OnceLock<Value>; ToolOperation::OPERATION_SPECS.len()] =
        [const { OnceLock::new() }; ToolOperation::OPERATION_SPECS.len()];
    INPUTS[operation as usize].get_or_init(|| (operation.spec().build_input)())
}
