//! Offline, versioned JSON Schema catalog for pleb's machine interfaces.

use clap::ValueEnum;
use schemars::generate::{Contract, SchemaSettings};
use schemars::JsonSchema;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use crate::arguments::fetch::{public_batch_exclusions, BatchItemArguments};
use crate::arguments::{catalog_input_schema, compact_tool_input};
use crate::context::McpProfile;
use crate::evidence::diff::DiffOutput;
use crate::evidence::ops::{CaptureOutput, DeleteOutput, InitOutput, ListOutput, ReadOutput};
use crate::evidence::search::SearchOutput as EvidenceSearchOutput;
use crate::extract::{ResourceKind, MAX_SECTION_SELECTORS};
use crate::mcp::{
    CrawlToolArguments, EvidenceActionContract, EvidenceActionKind, EvidenceToolArguments,
    ExtractToolArguments, FetchToolArguments, MapToolArguments, SearchToolArguments,
};

pub const CONTRACT_VERSION: u32 = 1;
const DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";
const DEFINITION_PREFIX: &str = "#/$defs/";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SchemaOperation {
    All,
    Fetch,
    Extract,
    Search,
    Crawl,
    Map,
    Status,
    Evidence,
    /// CLI-only opt-in acquisition history contracts (not exposed as an MCP tool)
    History,
}

impl SchemaOperation {
    const OPERATIONS: [Self; 7] = [
        Self::Fetch,
        Self::Search,
        Self::Crawl,
        Self::Map,
        Self::Extract,
        Self::Evidence,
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
                    "description": "Structured error for MCP 2025-06-18 and newer.",
                    "$ref": "#/$defs/McpToolError"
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
    } else if operation == SchemaOperation::History {
        catalog["operation"] = json!("history");
        catalog["cli_only"] = json!(true);
        catalog["outputs"] = Value::Object(history_cli_output_schemas());
    } else {
        catalog["operation"] = json!(operation.name());
        let Value::Object(entry) = operation_entry(operation, &definitions) else {
            unreachable!("operation entry is an object");
        };
        catalog.as_object_mut().unwrap().extend(entry);
    }
    catalog
}

fn history_cli_output_schemas() -> Map<String, Value> {
    fn gen<T: JsonSchema>() -> Value {
        let generator = SchemaSettings::draft2020_12()
            .with(|s| s.contract = Contract::Serialize)
            .into_generator();
        serde_json::to_value(generator.into_root_schema_for::<T>())
            .expect("history schema serializes")
    }
    let mut map = Map::new();
    map.insert(
        "cli_config_json".into(),
        gen::<crate::history::EffectiveHistoryConfig>(),
    );
    map.insert(
        "cli_list_json".into(),
        gen::<crate::history::HistoryListOutput>(),
    );
    map.insert(
        "cli_search_json".into(),
        gen::<crate::history::HistorySearchOutput>(),
    );
    map.insert(
        "cli_show_json".into(),
        gen::<crate::history::HistoryShowOutput>(),
    );
    map.insert(
        "cli_timeline_json".into(),
        gen::<crate::history::HistoryTimelineOutput>(),
    );
    map.insert(
        "cli_promote_json".into(),
        gen::<crate::history::HistoryPromoteOutput>(),
    );
    map.insert(
        "cli_delete_json".into(),
        gen::<crate::history::DeleteOutcome>(),
    );
    map.insert(
        "cli_prune_json".into(),
        gen::<crate::history::PruneOutcome>(),
    );
    map.insert(
        "cli_clear_json".into(),
        gen::<crate::history::ClearOutcome>(),
    );
    map.insert(
        "cli_jsonl_item".into(),
        gen::<crate::history::HistoryRecord>(),
    );
    map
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
                (
                    "cli_jsonl_item",
                    json!({"oneOf":[reference("BatchItemResult"),object(json!({"index":{"type":"integer","minimum":0},"omitted":{"const":true}}),json!({"kind":{"type":"string"},"ok":{"type":"boolean"},"truncated":{"const":true},"url":{"type":"string"}}))]}),
                ),
                ("cli_stage_json", reference("StagedAssetOutput")),
            ],
        ),
        Extract => schema_entries(definitions, [("cli_json", reference("ExtractOutput"))]),
        Search => schema_entries(
            definitions,
            [
                ("cli_json", reference("SearchResponse")),
                ("cli_read_json", reference("SearchReadOutput")),
            ],
        ),
        Crawl => schema_entries(definitions, [("cli_json", reference("CrawlResult"))]),
        Map => schema_entries(definitions, [("cli_json", reference("MapResult"))]),
        Status => schema_entries(
            definitions,
            [
                ("cli_json", reference("StatusJson")),
                ("mcp_status_json", reference("McpStatusJson")),
            ],
        ),
        Evidence => schema_entries(
            definitions,
            [
                ("cli_init_json", reference("InitOutput")),
                ("cli_capture_json", reference("CaptureOutput")),
                ("cli_import_json", reference("CaptureOutput")),
                ("cli_outline_json", reference("OutlineOutput")),
                ("cli_read_json", reference("ReadOutput")),
                ("cli_search_json", reference("EvidenceSearchOutput")),
                ("cli_diff_json", reference("DiffOutput")),
                ("cli_list_json", reference("ListOutput")),
                ("cli_delete_json", reference("DeleteOutput")),
            ],
        ),
        All | History => unreachable!("all and history are handled outside MCP operations"),
    };
    let structured = match operation {
        Fetch => json!({"oneOf": [reference("McpFetch"), reference("McpFetchBatch")]}),
        Extract => reference("McpExtract"),
        Search => {
            json!({"oneOf": [reference("McpSearch"), reference("McpSearchUrls"), reference("McpSearchRead")]})
        }
        Crawl => reference("McpCrawl"),
        Map => reference("McpMap"),
        Status => reference("McpStatusJson"),
        Evidence => json!({"oneOf": [
            reference("McpEvidenceCapture"), reference("McpEvidenceRead"),
            reference("McpEvidenceOutline"),reference("McpEvidenceSearch"), reference("McpEvidenceDiff"),
            reference("McpEvidenceList"), reference("McpEvidenceDelete"),
        ]}),
        All | History => unreachable!("all and history are handled outside MCP operations"),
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

const CORE_OPERATIONS: [SchemaOperation; 3] = [
    SchemaOperation::Fetch,
    SchemaOperation::Search,
    SchemaOperation::Status,
];
const CORE_FETCH_PROPERTIES: &[&str] = &[
    "url",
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

fn build_tool_annotations(operation: SchemaOperation) -> Value {
    // Fetch staging can evict artifacts. Extract only reads inputs and lists resources.
    let writes = matches!(
        operation,
        SchemaOperation::Fetch | SchemaOperation::Evidence
    );
    json!({
        "readOnlyHint": !writes,
        "destructiveHint": operation == SchemaOperation::Evidence,
        "idempotentHint": !writes,
        "openWorldHint": !matches!(operation, SchemaOperation::Status | SchemaOperation::Extract),
    })
}

pub(crate) fn mcp_tool_definitions_for_profile(profile: McpProfile) -> &'static [Value] {
    match profile {
        McpProfile::Full => mcp_tool_definitions(),
        McpProfile::Core => mcp_core_tool_definitions(),
    }
}

pub(crate) fn mcp_tool_definitions() -> &'static [Value] {
    static TOOLS: OnceLock<[Value; SchemaOperation::OPERATIONS.len()]> = OnceLock::new();
    TOOLS.get_or_init(|| {
        SchemaOperation::OPERATIONS.map(|operation| {
            let schema = typed_input(operation);
            let mut input = compact_tool_input(schema.clone());
            if operation == SchemaOperation::Evidence {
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
                SchemaOperation::Fetch => CORE_FETCH_PROPERTIES,
                SchemaOperation::Search => CORE_SEARCH_PROPERTIES,
                SchemaOperation::Status => &[],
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
                SchemaOperation::Fetch => {
                    input["required"] = json!(["url"]);
                }
                SchemaOperation::Search => {
                    input["required"] = json!(["query"]);
                }
                SchemaOperation::Status => {}
                _ => unreachable!(),
            }
            let description = match operation {
                SchemaOperation::Fetch => {
                    "Fetch a URL as clean Markdown. Use focus, find, or outline then sections."
                }
                SchemaOperation::Search => {
                    "Web search. Use read_bytes or outline to read top public hits."
                }
                SchemaOperation::Status => description_summary(schema),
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
}

fn operation_index(operation: SchemaOperation) -> usize {
    SchemaOperation::OPERATIONS
        .iter()
        .position(|candidate| *candidate == operation)
        .expect("MCP tool operation")
}

pub(crate) fn mcp_input_property_keys_for_profile(
    operation: SchemaOperation,
    profile: McpProfile,
) -> &'static [String] {
    match profile {
        McpProfile::Full => mcp_input_property_keys(operation),
        McpProfile::Core => {
            static CORE_KEYS: OnceLock<[Vec<String>; CORE_OPERATIONS.len()]> = OnceLock::new();
            let keys = CORE_KEYS.get_or_init(|| {
                [
                    CORE_FETCH_PROPERTIES
                        .iter()
                        .map(|&s| s.to_owned())
                        .collect(),
                    CORE_SEARCH_PROPERTIES
                        .iter()
                        .map(|&s| s.to_owned())
                        .collect(),
                    Vec::new(),
                ]
            });
            let idx = CORE_OPERATIONS
                .iter()
                .position(|candidate| *candidate == operation)
                .expect("core MCP tool operation");
            &keys[idx]
        }
    }
}

pub(crate) fn mcp_input_property_keys(operation: SchemaOperation) -> &'static [String] {
    static KEYS: OnceLock<[Vec<String>; SchemaOperation::OPERATIONS.len()]> = OnceLock::new();
    &KEYS.get_or_init(|| {
        SchemaOperation::OPERATIONS.map(|operation| {
            typed_input(operation)["properties"]
                .as_object()
                .expect("MCP tool input declares properties")
                .keys()
                .cloned()
                .collect()
        })
    })[operation_index(operation)]
}

fn typed_input(operation: SchemaOperation) -> &'static Value {
    use SchemaOperation::*;
    static INPUTS: OnceLock<[Value; SchemaOperation::OPERATIONS.len()]> = OnceLock::new();
    &INPUTS.get_or_init(|| {
        SchemaOperation::OPERATIONS.map(|operation| match operation {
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
            All | History => unreachable!("all and history are handled outside MCP operations"),
        })
    })[operation_index(operation)]
}

/// Catalog input of `operation`: generated properties plus the cross-field conditionals
/// that `validate()` enforces.
fn canonical_input(operation: SchemaOperation) -> Value {
    let mut input = typed_input(operation).clone();
    input["additionalProperties"] = json!(false);
    match operation {
        SchemaOperation::Fetch => {
            input["properties"]["requests"]["items"]["allOf"] = json!(projection_constraints());
            input["oneOf"] = json!([
                {
                    "allOf": [given("url")],
                    "not": {"anyOf": [given("urls"), given("requests"), when("no_navigate", json!({"const": true}))]}
                },
                {
                    "required": ["no_navigate", "render"],
                    "not": {"anyOf": [given("urls"), given("requests")]},
                    "properties": {
                        "no_navigate": {"const": true},
                        "render": {"const": "cdp"},
                        "scroll": {"const": 0},
                        "source": {"enum": ["auto", "literal"]},
                        "robots": {"const": "ignore"},
                        "resources": {"enum": ["none", "manifest"]},
                        "stage_resources": {"maxItems": 0}
                    }
                },
                public_batch_input("urls", ["url", "requests", "expected_sha256"].map(String::from)),
                public_batch_input(
                    "requests",
                    ["url", "urls", "offset"]
                        .map(String::from)
                        .into_iter()
                        .chain(BatchItemArguments::override_names().iter().cloned())
                )
            ]);
            let mut rules = projection_constraints();
            rules.extend([
                json!({
                    "if": when("format", json!({"enum": ["html", "text"]})),
                    "then": {"properties": {"requests": {"items": {"not": {"anyOf": [
                        given("sections"), when("outline", json!({"const": true}))
                    ]}}}}}
                }),
                json!({
                    "if": when("format", json!({"const": "html"})),
                    "then": {"properties": {"requests": {"items": {"not": when("focus", json!({"pattern": r"\S"}))}}}}
                }),
                json!({
                    "if": when("render", json!({"const": "cronet"})),
                    "then": {"properties": {"scroll": {"const": 0}}}
                }),
            ]);
            input["allOf"] = json!(rules);
        }
        SchemaOperation::Extract => {
            input["oneOf"] = json!([given("content"), given("artifact_path")]);
            input["allOf"] = json!(projection_constraints());
        }
        SchemaOperation::Search => {
            let reading = json!({
                "anyOf": [given("read_bytes"), when("outline", json!({"const": true}))]
            });
            input["allOf"] = json!([
                {
                    "if": reading.clone(),
                    "then": {
                        "properties": {
                            "urls_only": {"const": false},
                            "limit": {"maximum": crate::arguments::search::MAX_SEARCH_READ_LIMIT}
                        }
                    }
                },
                {
                    "if": when("outline", json!({"const": true})),
                    "then": {"not": given("focus")}
                },
                {
                    "if": given("focus"),
                    "then": given("read_bytes")
                },
                {
                    "if": when("no_links", json!({"const": true})),
                    "then": reading
                }
            ]);
        }
        SchemaOperation::Evidence => {
            input["$comment"] = json!(
                "Validate action and allowed keys on the original arguments, then omit optional null values and empty arrays before validating argument types."
            );
            input["oneOf"] = evidence_action_constraints(input["properties"].as_object().unwrap());
        }
        _ => {}
    }
    input
}

fn evidence_action_constraints(properties: &Map<String, Value>) -> Value {
    let case_schema = |contract: &EvidenceActionContract| {
        let mut constraints =
            Map::from_iter([("action".into(), json!({"const": contract.action}))]);
        let mut forbidden = Vec::new();
        for key in properties.keys().map(String::as_str) {
            if contract.required.contains(&key) {
                constraints.insert(key.into(), json!({"not": absent()}));
            } else if !contract.allows(key) {
                if contract.allows_disabled_flag(key) {
                    constraints.insert(key.into(), json!({"const": false}));
                } else {
                    // `pleb_evidence` rejects a forbidden key whatever its value, null included.
                    forbidden.push(json!({"required": [key]}));
                }
            }
        }
        let mut case = json!({"required": contract.required, "properties": constraints});
        if !forbidden.is_empty() {
            case["not"] = json!({"anyOf": forbidden});
        }
        if contract.is_diff_pair() {
            let citation = json!({"pattern": "^cite:"});
            let snapshot = json!({"not": citation});
            case["oneOf"] = json!([
                {"properties": {"left": citation, "right": citation}},
                {"properties": {"left": snapshot, "right": snapshot}},
            ]);
        }
        case
    };
    json!(EvidenceActionKind::value_variants()
        .iter()
        .map(|action| {
            let mut cases = EvidenceActionContract::CASES
                .iter()
                .filter(|contract| contract.action == *action)
                .map(case_schema);
            let first = cases.next().expect("every evidence action has a contract");
            match cases.next() {
                Some(second) => json!({"oneOf": [first, second]}),
                None => first,
            }
        })
        .collect::<Vec<_>>())
}

fn public_batch_input(name: &str, exclusions: impl IntoIterator<Item = String>) -> Value {
    let forbidden: Vec<_> = public_batch_exclusions()
        .iter()
        .map(|name| given(name))
        .chain(exclusions.into_iter().map(|name| given(&name)))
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

/// Parameter `name` is given: present, and neither `null` nor an empty array, which the MCP
/// parser treats as absent.
fn given(name: &str) -> Value {
    json!({"required": [name], "properties": {name: {"not": absent()}}})
}

/// Parameter `name` is given and its value satisfies `test`.
fn when(name: &str, test: Value) -> Value {
    json!({"required": [name], "properties": {name: {"allOf": [{"not": absent()}, test]}}})
}

/// Values the MCP parser treats as an absent parameter.
fn absent() -> Value {
    json!({"anyOf": [{"type": "null"}, {"type": "array", "maxItems": 0}]})
}

fn resource_kind_schema() -> Value {
    json!({"enum": ResourceKind::value_variants().iter().map(|kind| kind.as_str()).collect::<Vec<_>>()})
}

fn nonblank_string() -> Value {
    json!({"type": "string", "minLength": 1, "pattern": r"\S"})
}

fn projection_constraints() -> Vec<Value> {
    let focus = when("focus", json!({"pattern": r"\S"}));
    let section = given("sections");
    let outline = when("outline", json!({"const": true}));
    let offset = when("offset", json!({"minimum": 1}));
    vec![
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
    let error_kinds = crate::fetch::FetchError::ERROR_KINDS
        .iter()
        .chain(crate::evidence::EvidenceError::ERROR_KINDS)
        .copied()
        .chain([
            "auth_error",
            "context_error",
            "crawl_error",
            "daemon_error",
            "dialog_unavailable",
            "extract_error",
            "hook_error",
            "interrupted",
            "io_error",
            "map_error",
            "mcp_error",
            "runtime_error",
            "search_error",
            "serialization_error",
            "session_error",
            "setup_error",
            "skill_error",
            "status_error",
            "wire_limit",
        ])
        .collect::<std::collections::BTreeSet<_>>();
    let error_required = json!({
        "error": string, "kind": {"type": "string", "enum": error_kinds},
        "exit_code": {"type": "integer", "minimum": 1, "maximum": u8::MAX}
    });
    let error_optional = json!({"block_reason": reference("BlockReason")});

    let focus_section = json!({"type": "string", "pattern": "^#0*[1-9][0-9]*$"});
    let focus_outcome = json!({"enum": ["ranked", "missing_literal", "no_match"]});
    let discovery = json!({
        "author": string,
        "published_date": string,
        "resources": nonempty_array(reference("ResourceDescriptor")),
        "sections": {
            "type": "array", "minItems": 1, "maxItems": MAX_SECTION_SELECTORS,
            "items": reference("SectionMatch")
        },
        "ui_gates": nonempty_array(reference("UiGateDescriptor")),
        "next_offset": count, "warning": string,
        "focus_outcome": focus_outcome,
        "focus_section": focus_section,
        "find_result": reference("FindResult"),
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
    fetch_optional["evidence"] = reference("SavedEvidenceReceipt");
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
    crawl_optional["path_filter_hint"] = string.clone();
    crawl_optional["seed_final_origin"] = string.clone();
    crawl_optional["remaining_frontier"] = positive_count.clone();
    let mut map_optional = traversal_optional;
    let prefix_counts = array(object(
        json!({"prefix":string,"count":positive_count}),
        json!({}),
    ));
    map_optional["prefix_counts"] = prefix_counts.clone();
    map_optional["path_filter_hint"] = string.clone();
    map_optional["sitemap_total_matching"] = positive_count.clone();
    map_optional["sitemap_incomplete"] = boolean.clone();
    map_optional["seed_final_origin"] = string.clone();

    let mut status_required = json!({
        "version": string, "build_id": string, "cronet_enabled": boolean, "state_dir": string,
        "cef_renderer": reference("RendererStatus"), "page_cache": reference("PageCacheStats"),
        "cdp_renderer": reference("CdpStatus"),
    });
    status_required["search_providers"] = json!({
        "type": "object",
        "additionalProperties": reference("SearchProviderStatus"),
    });
    status_required["search_onboarding"] = reference("SearchOnboarding");
    status_required["agent_identity"] = reference("AgentIdentityStatus");
    status_required["daemon"] = reference("DaemonStatus");
    let mcp_status_required = status_required.clone();
    status_required["cdp_renderer"] = reference("CliCdpStatus");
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
    let mcp_document_optional = json!({
        "title": string,
        "content_type": string,
        "author": string, "published_date": string,
        "sections": extract_optional["sections"],
        "sections_cue": string,
        "next_offset": positive_count, "warning": string,
        "focus_outcome": focus_outcome,
        "focus_section": focus_section,
        "find_result": reference("FindResult"),
        "resources": nonempty_array(reference("ResourceDescriptor")),
        "ui_gates": nonempty_array(reference("UiGateDescriptor")),
        "omitted_resources": positive_count,
        "omitted_ui_gates": positive_count, "omitted_headers": positive_count,
    });
    let mcp_fetch_required = json!({
        "url": string, "status_code": status_code, "strategy": string,
        "content_outcome": reference("ContentOutcome"), "acquired_sha256": digest,
        "truncated": boolean,
    });
    let mut mcp_fetch_optional = mcp_document_optional.clone();
    mcp_fetch_optional["final_url"] = string.clone();
    mcp_fetch_optional["representation_url"] = string.clone();
    mcp_fetch_optional["cached"] = cached.clone();
    mcp_fetch_optional["escalated"] = json!({"const": true});
    let mut mcp_success_required = mcp_fetch_required.clone();
    mcp_success_required["ok"] = json!({"const": true});
    let mut mcp_success_optional = mcp_fetch_optional.clone();
    mcp_success_optional
        .as_object_mut()
        .unwrap()
        .remove("sections_cue");
    let mcp_extract_required = json!({
        "content_outcome": reference("ContentOutcome"), "acquired_sha256": digest,
        "truncated": boolean,
    });
    let mut mcp_extract_optional = mcp_document_optional;
    mcp_extract_optional["url"] = string.clone();

    let search_optional = json!({
        "providers_used": nonempty_strings, "timing_ms": positive_count, "paced_ms": positive_count,
        "collapsed_duplicates": positive_count, "site_dropped_results": positive_count,
        "fallback_from": nonempty_array(reference("FallbackEntry")),
        "cached": cached.clone(),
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
    mcp_crawl_required["pages"] = array(reference("McpCrawlPage"));
    let mut mcp_crawl_optional = mcp_traversal_optional.clone();
    mcp_crawl_optional["path_filter_hint"] = string.clone();
    mcp_crawl_optional["scope"] = json!({"enum": ["article", "full"]});
    mcp_crawl_optional["wire_omitted_pages"] = positive_count.clone();
    let mut mcp_map_required = mcp_traversal_required;
    mcp_map_required["total_urls"] = count.clone();
    mcp_map_required["from_sitemap"] = count.clone();
    mcp_map_required["sitemaps_fetched"] = count.clone();
    mcp_map_required["urls"] = strings.clone();
    let mut mcp_map_optional = mcp_traversal_optional;
    mcp_map_optional["prefix_counts"] = prefix_counts;
    mcp_map_optional["path_filter_hint"] = string.clone();
    mcp_map_optional["sitemap_total_matching"] = positive_count.clone();
    mcp_map_optional["sitemap_incomplete"] = boolean.clone();
    mcp_map_optional["wire_omitted_urls"] = positive_count.clone();

    let mut batch_failure_optional = error_optional.clone();
    batch_failure_optional["search_snippet"] = reference("SearchSnippetFallback");
    let mut structured = json!({
        "McpFetch": object(mcp_fetch_required, mcp_fetch_optional),
        "McpFetchBatch": object(json!({
            "truncated": boolean, "items": nonempty_array(reference("McpFetchItem")),
        }), json!({})),
        "McpFetchItem": {"oneOf": [reference("McpFetchSuccess"), reference("McpFetchFailure")]},
        "McpFetchSuccess": object(mcp_success_required, mcp_success_optional),
        "McpFetchFailure": object(batch_failure_required.clone(), batch_failure_optional.clone()),
        "McpExtract": object(mcp_extract_required, mcp_extract_optional),
        "McpSearchRead": object(json!({
            "provider": string, "truncated": boolean,
            "items": array(reference("McpFetchItem")),
        }), json!({
            "omitted_results": positive_count,
            "collapsed_duplicates": positive_count,
            "site_dropped_results": positive_count,
            "providers_used": nonempty_strings,
            "fallback_from": nonempty_array(reference("FallbackEntry")),
            "cached": cached.clone(),
        })),
        "McpSearch": object(json!({
            "provider": string, "results": array(reference("SearchResult")),
        }), mcp_search_optional),
        "McpSearchUrls": object(json!({"provider": string, "urls": strings}), mcp_search_urls_optional),
        "McpCrawl": object(mcp_crawl_required, mcp_crawl_optional),
        "McpCrawlPage": object(json!({
            "url": string, "status_code": status_code, "depth": count, "strategy": string,
            "content_outcome": reference("ContentOutcome"), "acquired_sha256": digest,
            "truncated": boolean,
        }), json!({
            "requested_url": string, "representation_url": string, "title": string,
            "alias_urls": nonempty_strings, "cached": cached, "next_offset": positive_count,
            "warning": string, "omitted_urls": positive_count,
            "focus_outcome": focus_outcome, "focus_section": focus_section,
        })),
        "McpMap": object(mcp_map_required, mcp_map_optional),
    });
    let mut fetch_metadata_output = object(fetch_required, fetch_optional.clone());
    fetch_metadata_output["not"] = json!({"required": ["content"]});
    let mut definitions = json!({
        "FetchOutput": object(fetch_body_required, fetch_optional),
        "FetchMetadataOutput": fetch_metadata_output,
        "BatchItemResult": {"oneOf": [reference("BatchItemSuccess"), reference("BatchItemFailure")]},
        "BatchItemSuccess": object(batch_success_required, batch_success_optional),
        "BatchItemFailure": object(batch_failure_required, batch_failure_optional),
        "SearchSnippetFallback": object(json!({
            "title": string, "snippet": string,
        }), json!({
            "published_date": string, "extra_snippets": nonempty_strings,
        })),
        "SearchReadOutput": object(json!({
            "provider": string,
            "items": array(reference("BatchItemResult")),
        }), json!({
            "providers_used": nonempty_strings,
            "timing_ms": positive_count,
            "paced_ms": positive_count,
            "collapsed_duplicates": positive_count,
            "site_dropped_results": positive_count,
            "omitted_results": positive_count,
            "fallback_from": nonempty_array(reference("FallbackEntry")),
            "cached": cached.clone(),
        })),

        "ErrorEnvelope": object(error_required.clone(), json!({"block_reason":reference("BlockReason"),"hint":string})),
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
        "UiGateDescriptor": object(json!({
            "identifier": string,
            "kind": {"enum": ["tablist", "disclosure", "pagination", "switch", "modal_overlay", "visual_canvas"]},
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
        }), json!({"published_date": string, "extra_snippets": nonempty_strings, "alternate_urls": nonempty_strings})),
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
            "focus_outcome": focus_outcome,
            "focus_section": focus_section,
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
        "StatusJson": object(status_required, json!({
            "evidence_collections": nonempty_array(reference("ExposedEvidenceCollection")),
            "skills": nonempty_array(reference("SkillStatusEntry")),
        })),
        "McpStatusJson": object(mcp_status_required, json!({
            "evidence_collections": nonempty_array(reference("ExposedEvidenceCollection")),
        })),
        "RendererStatus": object(json!({
            "status": {"enum": ["ready", "protocol_mismatch", "not_installed"]},
            "path": nullable_string, "found_protocol": nullable_string, "expected_protocol": string,
            "sandbox_capability": nullable_string,
            "sandbox_status": {"enum": ["unverified", "legacy_unsandboxed", "protocol_mismatch", "not_installed"]},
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
        "CredentialSource": {"enum": ["environment", "keychain", "file"]},
        "SkillStatusEntry": object(json!({
            "path": string, "status": {"enum": ["up_to_date", "stale", "modified"]},
        }), json!({})),
    });
    // Assigned outside the literal above, which is at the `json!` recursion limit.
    definitions["ExposedEvidenceCollection"] = object(
        json!({
            "collection": string,
            "mcp_access": {"enum": ["read_only", "read_write"]},
        }),
        json!({}),
    );
    definitions["SavedEvidenceReceipt"] = object(
        json!({
            "collection": string,
            "snapshot_id": string,
            "citation": string,
        }),
        json!({}),
    );
    definitions["FindMatch"] = object(json!({"snippet": string}), json!({"section": string}));
    definitions["FindTerm"] = object(
        json!({"query": string, "total_matches": count, "certified_absent": boolean}),
        json!({"caution": {"enum": ["pattern_syntax", "outside_scope"]}}),
    );
    definitions["FindResult"] = object(
        json!({
            "checked_scope": string,
            "complete": boolean,
            "certified_absent": boolean,
            "total_matches": count,
            "expanded": boolean,
        }),
        json!({
            "digest": digest,
            "matches": nonempty_array(reference("FindMatch")),
            "terms": nonempty_array(reference("FindTerm")),
        }),
    );
    structured["FallbackReason"] = json!({
        "enum": ["exhausted", "rate_limited", "cooldown", "empty", "timed_out", "error"]
    });
    structured["FallbackEntry"] = object(
        json!({
            "provider": string, "reason": reference("FallbackReason"),
        }),
        json!({}),
    );
    structured["SearchCapabilityCoverage"] = object(
        json!({
            "exact": boolean, "semantic": boolean, "unmetered": boolean,
        }),
        json!({}),
    );
    structured["SearchOnboarding"] = object(
        json!({"state": {"enum": ["pending", "declined", "configured", "unknown"]}}),
        json!({
            "coverage": reference("SearchCapabilityCoverage"),
            "missing": nonempty_array(reference("MissingSearchProvider")), "next": string,
            "error": string,
        }),
    );
    structured["SearchProviderStatus"] = object(
        json!({
            "configured": boolean, "source": credential_source, "cooldown_remaining_secs": count,
            "month_requests": count, "last_error_status": nullable(&status_code),
        }),
        json!({"budget": reference("SearchBudgetStatus")}),
    );
    structured["SearchBudgetStatus"] = object(
        json!({
            "standing": {"enum": ["unmetered", "on_pace", "unknown", "conserve", "exhausted"]},
            "paid": boolean,
        }),
        json!({
            "remaining": count, "limit": count, "cycle_end_epoch_secs": count,
            "source": {"enum": ["header", "usage_endpoint", "user", "default"]},
            "observed_at_epoch_secs": count,
        }),
    );
    structured["MissingSearchProvider"] = object(
        json!({
            "provider": string, "role": string, "obtain_label": string, "obtain_url": string,
            "env_var": string,
        }),
        json!({}),
    );
    let Value::Object(structured) = structured else {
        unreachable!("structured schema definitions are an object");
    };
    let entries = definitions.as_object_mut().unwrap();
    entries.insert(
        "McpToolError".into(),
        object(
            json!({"kind": error_required["kind"], "error": string, "hint": string}),
            error_optional,
        ),
    );
    entries.extend(structured);
    entries.extend(evidence_output_definitions());
    definitions
}

fn evidence_output_definitions() -> Map<String, Value> {
    let capture = evidence_output_schema::<CaptureOutput>();
    let read = evidence_output_schema::<ReadOutput>();
    let search = evidence_output_schema::<EvidenceSearchOutput>();
    let mut diff = evidence_output_schema::<DiffOutput>();
    let list = evidence_output_schema::<ListOutput>();
    let delete = evidence_output_schema::<DeleteOutput>();

    // Flattened enum variants share the containing object's fields on the wire.
    // Give each diff alternative its own full set before closing the object.
    let alternatives = diff
        .as_object_mut()
        .unwrap()
        .remove("anyOf")
        .expect("flattened diff details alternatives");
    diff = json!({"anyOf": alternatives.as_array().unwrap().iter().map(|variant| {
        let mut schema = diff.clone();
        schema["properties"].as_object_mut().unwrap()
            .extend(variant["properties"].as_object().unwrap().clone());
        schema["required"].as_array_mut().unwrap()
            .extend(variant["required"].as_array().unwrap().iter().cloned());
        schema
    }).collect::<Vec<_>>()});

    let mut mcp_read = evidence_action_output(read.clone(), EvidenceActionKind::Read, None);
    mcp_read["properties"]
        .as_object_mut()
        .unwrap()
        .remove("content");
    mcp_read["properties"]["next_offset"] = json!({"type": "integer", "minimum": 1});
    mcp_read["required"]
        .as_array_mut()
        .unwrap()
        .retain(|field| field != "content" && field != "next_offset");

    let mcp_list = evidence_alternatives(
        &list,
        EvidenceActionKind::List,
        "collections",
        "omitted_collections",
        Some("omitted_snapshots"),
    );
    let mcp_diff = evidence_alternatives(
        &diff,
        EvidenceActionKind::Diff,
        "changed_units",
        "omitted_units",
        Some("omitted_line_diff_bytes"),
    );

    let mut mcp_delete = evidence_action_output(delete.clone(), EvidenceActionKind::Delete, None);
    mcp_delete["properties"]["deleted_all"] = json!({"const": false});
    mcp_delete["properties"]["deleted_snapshot_id"]["type"] = json!("string");

    let mut definitions = json!({
        "OutlineOutput": evidence_output_schema::<crate::evidence::ops::OutlineOutput>(),
        "InitOutput": evidence_output_schema::<InitOutput>(),
        "CaptureOutput": capture,
        "ReadOutput": read,
        "EvidenceSearchOutput": search,
        "DiffOutput": diff,
        "ListOutput": list,
        "DeleteOutput": delete,
        "McpEvidenceOutline": evidence_action_output(evidence_output_schema::<crate::evidence::ops::OutlineOutput>(),EvidenceActionKind::Outline,Some("omitted_units")),
        "McpEvidenceCapture": evidence_action_output(capture, EvidenceActionKind::Capture, Some("omitted_units")),
        "McpEvidenceRead": mcp_read,
        "McpEvidenceSearch": evidence_action_output(search, EvidenceActionKind::Search, Some("omitted_matches")),
        "McpEvidenceDiff": mcp_diff,
        "McpEvidenceList": mcp_list,
        "McpEvidenceDelete": mcp_delete,
    });
    definitions.as_object_mut().map(std::mem::take).unwrap()
}

fn evidence_output_schema<T: JsonSchema>() -> Value {
    let mut schema = SchemaSettings::draft2020_12()
        .with(|settings| {
            settings.contract = Contract::Serialize;
            settings.inline_subschemas = true;
            settings.meta_schema = None;
        })
        .into_generator()
        .into_root_schema_for::<T>()
        .to_value();
    schema.as_object_mut().unwrap().remove("title");
    schema
}

fn evidence_action_output(
    mut schema: Value,
    action: EvidenceActionKind,
    omission: Option<&str>,
) -> Value {
    schema["properties"]["action"] = json!({"const": action});
    schema["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("action"));
    if let Some(omission) = omission {
        schema["properties"][omission] = json!({"type": "integer", "minimum": 1});
    }
    schema
}

fn evidence_alternatives(
    schema: &Value,
    action: EvidenceActionKind,
    property: &str,
    omission: &str,
    other_omission: Option<&str>,
) -> Value {
    let alternatives = schema["anyOf"]
        .as_array()
        .expect("evidence output alternatives");
    json!({"oneOf": alternatives.iter().map(|alternative| {
        let omission = if alternative["properties"].get(property).is_some() {
            Some(omission)
        } else {
            other_omission
        };
        evidence_action_output(alternative.clone(), action, omission)
    }).collect::<Vec<_>>()})
}
