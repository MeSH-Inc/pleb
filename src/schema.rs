//! Offline, versioned JSON Schema catalog for pleb's machine interfaces.

use clap::ValueEnum;
use schemars::generate::{Contract, SchemaSettings};
use schemars::JsonSchema;
use serde_json::{json, Map, Value};

use crate::arguments::fetch::{public_batch_exclusions, BatchItemArguments};
use crate::evidence::diff::DiffOutput;
use crate::evidence::ops::{CaptureOutput, DeleteOutput, InitOutput, ListOutput, ReadOutput};
use crate::evidence::search::SearchOutput as EvidenceSearchOutput;
use crate::extract::MAX_SECTION_SELECTORS;
use crate::mcp::{typed_input, EvidenceActionContract, EvidenceActionKind, ToolOperation};

// v2 requires crawl scope, the worker containment observation and
// separate confirmed/held search accounting. Stored records and daemon
// negotiation have independent version numbers.
pub const CONTRACT_VERSION: u32 = 2;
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
    fn name(self) -> String {
        self.to_possible_value()
            .expect("visible operation")
            .get_name()
            .into()
    }

    fn tool_operation(self) -> ToolOperation {
        let name = self.name();
        ToolOperation::by_name(&name)
            .unwrap_or_else(|| unreachable!("{name} is handled outside MCP operations"))
    }
}

pub fn contract_catalog(operation: SchemaOperation) -> Value {
    let definitions = output_definitions_for(operation);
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
            ToolOperation::specs()
                .iter()
                .map(|spec| {
                    (
                        spec.name.to_owned(),
                        operation_entry(spec.operation, &definitions),
                    )
                })
                .collect(),
        );
    } else if operation == SchemaOperation::History {
        catalog["operation"] = json!("history");
        catalog["cli_only"] = json!(true);
        catalog["outputs"] = Value::Object(history_cli_output_schemas());
    } else {
        let op = operation.tool_operation();
        catalog["operation"] = json!(op.spec().name);
        let Value::Object(entry) = operation_entry(op, &definitions) else {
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
    macro_rules! insert {
        ($($key:literal => $ty:ty),+ $(,)?) => {
            $(map.insert($key.into(), gen::<$ty>());)+
        };
    }
    insert! {
        "cli_config_json" => crate::history::EffectiveHistoryConfig,
        "cli_list_json" => crate::history::HistoryListOutput,
        "cli_search_json" => crate::history::HistorySearchOutput,
        "cli_show_json" => crate::history::HistoryShowOutput,
        "cli_timeline_json" => crate::history::HistoryTimelineOutput,
        "cli_promote_json" => crate::history::HistoryPromoteOutput,
        "cli_delete_json" => crate::history::DeleteOutcome,
        "cli_prune_json" => crate::history::PruneOutcome,
        "cli_clear_json" => crate::history::ClearOutcome,
        "cli_jsonl_item" => crate::history::HistoryRecord,
    }
    map
}

fn operation_entry(operation: ToolOperation, definitions: &Value) -> Value {
    use ToolOperation::*;
    let mut outputs = match operation {
        Fetch => schema_entries(
            definitions,
            [
                ("cli_json", reference("FetchOutput")),
                ("cli_metadata_json", reference("FetchMetadataOutput")),
                ("cli_batch_json", array(reference("BatchItemResult"))),
                (
                    "cli_jsonl_item",
                    json!({
                        "oneOf": [
                            reference("BatchItemResult"),
                            {
                                "type": "object",
                                "properties": {
                                    "index": {"type": "integer", "minimum": 0},
                                    "omitted": {"const": true},
                                    "kind": {"type": "string"},
                                    "ok": {"type": "boolean"},
                                    "truncated": {"const": true},
                                    "url": {"type": "string"},
                                },
                                "required": ["index", "omitted"],
                            }
                        ]
                    }),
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
                ("cli_verify_json", reference("VerifyOutput")),
                ("cli_recover_json", reference("RecoveryOutput")),
            ],
        ),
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
    };
    outputs.insert(
        "mcp_structured".into(),
        standalone_schema(structured, definitions),
    );
    json!({
        "tool": operation.spec().tool_name,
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

/// Catalog input of `operation`: generated properties plus the cross-field conditionals
/// that `validate()` enforces.
fn canonical_input(operation: ToolOperation) -> Value {
    let mut input = typed_input(operation).clone();
    input["additionalProperties"] = json!(false);
    match operation {
        ToolOperation::Fetch => {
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
                    "then": {"properties": {"requests": {"items": {"not": {"anyOf": [
                        when("focus", json!({"pattern": r"\S"})),
                        given("find")
                    ]}}}}}
                }),
                json!({
                    "if": when("render", json!({"const": "cronet"})),
                    "then": {"properties": {"scroll": {"const": 0}}}
                }),
            ]);
            input["allOf"] = json!(rules);
        }
        ToolOperation::Extract => {
            input["oneOf"] = json!([given("content"), given("artifact_path")]);
            input["allOf"] = json!(projection_constraints());
        }
        ToolOperation::Search => {
            let reading = json!({
                "anyOf": [
                    given("read_bytes"),
                    given("focus"),
                    when("outline", json!({"const": true}))
                ]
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
                    "if": when("no_links", json!({"const": true})),
                    "then": reading
                }
            ]);
        }
        ToolOperation::Evidence => {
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
        if contract.action == EvidenceActionKind::Read {
            case["if"] = given("structure");
            case["then"] =
                json!({"properties": {"offset": {"const": 0}, "citation": {"pattern": "#doc$"}}});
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

fn reference(name: &str) -> Value {
    json!({"$ref": format!("{DEFINITION_PREFIX}{name}")})
}

fn array(items: Value) -> Value {
    json!({"type": "array", "items": items})
}

fn output_definitions_for(operation: SchemaOperation) -> Value {
    use std::collections::BTreeSet;
    let mut g = SchemaSettings::draft2020_12()
        .with(|s| {
            (s.contract, s.inline_subschemas, s.meta_schema) = (Contract::Serialize, false, None)
        })
        .into_generator();
    macro_rules! reg { ($($t:ty),+) => { $(let _ = g.subschema_for::<$t>();)+ }; }
    reg!(
        crate::fetch::FetchOutput,
        crate::crawl::CrawlResult,
        crate::crawl::MapResult,
        crate::search::SearchResponse,
        crate::fetch::StagedAssetOutput,
        crate::artifacts::StagedArtifact,
        crate::policy::BlockReason,
        crate::transport::cef::RendererStatus,
        crate::extract::pdf::PdfContainmentReport,
        crate::policy::page_cache::PageCacheStats,
        crate::search::onboarding::SearchOnboarding,
        crate::daemon::protocol::DaemonStatus
    );
    let mut defs = g.take_definitions(true);
    let (s, b, u) = (
        json!({"type": "string"}),
        json!({"type": "boolean"}),
        json!({"type": "integer", "minimum": 0}),
    );
    let nullable = |t: Value| json!({"anyOf": [t, {"type": "null"}]});
    let (opt_s, opt_u, opt_cred) = (
        nullable(s.clone()),
        nullable(u.clone()),
        nullable(reference("CredentialSource")),
    );
    macro_rules! def_obj {
        (@p $m:ident $r:ident) => {};
        (@p $m:ident $r:ident ? $k:ident : $v:expr $(, $($rest:tt)*)?) => {
            $m.insert(stringify!($k).into(), $v);
            def_obj!(@p $m $r $($($rest)*)?);
        };
        (@p $m:ident $r:ident $k:ident : $v:expr $(, $($rest:tt)*)?) => {
            $m.insert(stringify!($k).into(), $v);
            $r.push(stringify!($k));
            def_obj!(@p $m $r $($($rest)*)?);
        };
        ($($name:ident { $($body:tt)* })+) => {$(
            let (mut m, mut r) = (Map::new(), Vec::<&str>::new());
            def_obj!(@p m r $($body)*);
            r.sort_unstable();
            defs.insert(stringify!($name).into(), json!({"type": "object", "properties": m, "required": r}));
        )+};
    }
    def_obj! {
        ErrorEnvelope { error: s.clone(), kind: s.clone(), exit_code: json!({"type": "integer", "minimum": 1, "maximum": 255}), ?block_reason: reference("BlockReason"), ?saved_file: reference("StagedArtifact"), ?hint: s.clone() }
        SearchSnippetFallback { title: s.clone(), snippet: s.clone(), ?published_date: s.clone(), ?extra_snippets: array(s.clone()), ?origin_verified: json!({"const": false}) }
        CdpStatus { configured: b.clone(), url: opt_s.clone(), prefer_cdp: b.clone() }
        CdpAccessStatus { configured: b.clone(), client_id_configured: b.clone(), client_id_source: opt_cred.clone(), client_secret_configured: b.clone(), client_secret_source: opt_cred.clone(), host_configured: b.clone(), host_source: opt_cred.clone(), access_host: opt_s.clone(), status_error: opt_s.clone() }
        AgentIdentityStatus { web_bot_auth_enabled: b.clone(), jwk_configured: b.clone(), jwk_source: opt_cred.clone(), agent_configured: b.clone(), agent_source: opt_cred.clone(), keyid: opt_s.clone(), status_error: opt_s.clone() }
        SkillStatusEntry { path: s.clone(), status: json!({"enum": ["up_to_date", "stale", "modified"]}) }
        ExposedEvidenceCollection { collection: s.clone(), mcp_access: json!({"enum": ["read_only", "read_write"]}) }
        SearchBudgetStatus { standing: json!({"enum": ["unmetered", "on_pace", "unknown", "conserve", "exhausted"]}), balance_known: b.clone(), paid: b.clone(), free: b.clone(), spent: u.clone(), reserved: u.clone(), ?remaining: u.clone(), ?limit: u.clone(), ?cycle_end_epoch_secs: u.clone(), ?source: json!({"enum": ["header", "usage_endpoint", "user", "default", "needs_redeclaration", "ceiling"]}), ?observed_at_epoch_secs: u.clone() }
        SearchProviderStatus { configured: b.clone(), source: opt_cred, cooldown_remaining_secs: u.clone(), month_requests: u, last_error_status: nullable(json!({"type": "integer", "minimum": 0, "maximum": 65535})), ?budget: reference("SearchBudgetStatus") }
        StatusJson { version: s.clone(), build_id: s.clone(), cronet_enabled: b.clone(), state_dir: s, cef_renderer: reference("RendererStatus"), pdf_sandbox: reference("PdfContainmentReport"), page_cache: reference("PageCacheStats"), ?docs_index_cache: reference("PageCacheStats"), cdp_renderer: reference("CdpStatus"), search_providers: json!({"type": "object", "additionalProperties": reference("SearchProviderStatus")}), search_onboarding: reference("SearchOnboarding"), agent_identity: reference("AgentIdentityStatus"), daemon: reference("DaemonStatus"), ?evidence_collections: array(reference("ExposedEvidenceCollection")), ?skills: array(reference("SkillStatusEntry")) }
    }
    // Refine real-type fields whose Rust representation is wider than the JSON contract.
    let rs = defs["RendererStatus"]["properties"]
        .as_object_mut()
        .unwrap();
    rs.insert(
        "status".into(),
        json!({"enum": ["ready", "protocol_mismatch", "not_installed"]}),
    );
    rs.insert(
        "sandbox_status".into(),
        json!({"enum": ["unverified", "legacy_unsandboxed", "protocol_mismatch", "not_installed"]}),
    );
    let ds = defs["DaemonStatus"].as_object_mut().unwrap();
    let dp = ds["properties"].as_object_mut().unwrap();
    for (k, v) in [
        ("supported", b.clone()),
        ("running", b),
        ("pid", opt_u.clone()),
        ("protocol_version", opt_u),
        ("build_id", opt_s),
    ] {
        dp.insert(k.into(), v);
    }
    ds["required"]
        .as_array_mut()
        .unwrap()
        .extend([json!("running"), json!("supported")]);
    let inlined: Map<String, Value> = "ResourceKind ResourceSalience UiGateKind UiGatePresence FindCaution FocusOutcome DocumentLeafKind PrefixCount SearchOnboardingState"
        .split_whitespace().filter_map(|n| defs.remove(n).map(|v| (n.to_string(), v))).collect();

    fn req_set(obj: &Map<String, Value>) -> BTreeSet<String> {
        obj.get("required")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }
    fn normalize(val: &mut Value, inlined: &Map<String, Value>, keep_cli_zero: bool) {
        let Some(obj) = val.as_object_mut() else {
            if let Value::Array(xs) = val {
                xs.iter_mut()
                    .for_each(|i| normalize(i, inlined, keep_cli_zero));
            }
            return;
        };
        if let Some(t) = obj
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|s| s.strip_prefix(DEFINITION_PREFIX))
            .and_then(|n| inlined.get(n))
        {
            *val = t.clone();
            return normalize(val, inlined, keep_cli_zero);
        }
        obj.remove("title");
        obj.remove("description");
        if obj
            .get("format")
            .and_then(Value::as_str)
            .is_some_and(|f| f.contains("int"))
        {
            obj.remove("format");
        }
        if let Some(cs) = obj.get("oneOf").and_then(Value::as_array).and_then(|xs| {
            xs.iter()
                .map(|x| x.get("const").filter(|v| v.is_string()).cloned())
                .collect()
        }) {
            obj.remove("oneOf");
            obj.remove("type");
            obj.insert("enum".into(), Value::Array(cs));
        } else if obj.get("enum").is_some() {
            obj.remove("type");
        }
        if let Some(nn) = obj
            .get("type")
            .and_then(Value::as_array)
            .filter(|ts| ts.len() == 2 && ts.iter().any(|t| t == "null"))
            .and_then(|ts| ts.iter().find(|t| *t != "null").cloned())
        {
            let mut inner = obj.clone();
            inner.insert("type".into(), nn);
            obj.clear();
            obj.insert(
                "anyOf".into(),
                json!([Value::Object(inner), {"type": "null"}]),
            );
        }
        if let Some(Value::Array(r)) = obj.get_mut("required") {
            r.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        }
        let req = req_set(obj);
        if let Some(Value::Object(props)) = obj.get_mut("properties") {
            for (k, v) in props.iter_mut() {
                normalize(v, inlined, keep_cli_zero);
                let name = k.as_str();
                if !req.contains(k) {
                    if let Some([inner, null]) =
                        v.get("anyOf").and_then(Value::as_array).map(Vec::as_slice)
                    {
                        if *null == json!({"type": "null"}) {
                            *v = inner.clone();
                        }
                    }
                    if v.get("type") == Some(&json!("array"))
                        && !matches!(name, "prefix_counts" | "dimensions")
                    {
                        v["minItems"] = json!(1);
                    }
                    let kz = (keep_cli_zero && name == "next_offset")
                        || matches!(
                            name,
                            "byte_count"
                                | "remaining"
                                | "limit"
                                | "cycle_end_epoch_secs"
                                | "observed_at_epoch_secs"
                                | "estimated_credits"
                        );
                    if v.get("type") == Some(&json!("integer"))
                        && v.get("minimum") == Some(&json!(0))
                        && !kz
                    {
                        v["minimum"] = json!(1);
                    }
                }
                match name {
                    "cached" | "capped" => *v = json!({"const": true}),
                    "acquired_sha256" | "digest" => {
                        *v = json!({"type": "string", "pattern": "^[0-9a-f]{64}$"})
                    }
                    "focus_section" => {
                        *v = json!({"type": "string", "pattern": "^#0*[1-9][0-9]*$"})
                    }
                    "sections" => {
                        *v = json!({"type": "array", "minItems": 1, "maxItems": MAX_SECTION_SELECTORS, "items": reference("SectionMatch")})
                    }
                    _ => {}
                }
            }
        }
        for key in ["additionalProperties", "items", "anyOf", "oneOf", "allOf"] {
            if let Some(sub) = obj.get_mut(key) {
                normalize(sub, inlined, keep_cli_zero);
            }
        }
    }

    for (name, schema) in defs.iter_mut() {
        normalize(
            schema,
            &inlined,
            matches!(name.as_str(), "FetchOutput" | "CrawlPage"),
        );
    }
    defs["MapResult"]["properties"]["prefix_counts"]["items"]["properties"]["count"] =
        json!({"type": "integer", "minimum": 1});
    defs["SectionMatch"]["properties"]["selector"] =
        json!({"type": "string", "minLength": 1, "pattern": r"\S"});
    defs["ResourceDescriptor"]["properties"]["dimensions"] = json!({"type": "array", "minItems": 2, "maxItems": 2, "items": {"type": "integer", "minimum": 0}});
    let error_kinds: BTreeSet<_> = crate::fetch::FetchError::ERROR_KINDS
        .iter()
        .chain(crate::evidence::EvidenceError::ERROR_KINDS)
        .chain(crate::surface::CliRuntimeErrorKind::ERROR_KINDS)
        .copied()
        .collect();
    defs["ErrorEnvelope"]["properties"]["kind"] = json!({"type": "string", "enum": error_kinds});
    defs.insert(
        "CredentialSource".into(),
        evidence_output_schema::<crate::auth::CredentialSource>(),
    );

    fn project(base: &Value, rm: &[&str], opt: &[&str], req_add: &[&str], extra: Value) -> Value {
        let mut out = base.clone();
        let mut req = req_set(out.as_object().unwrap());
        let props = out["properties"].as_object_mut().unwrap();
        rm.iter().for_each(|k| {
            props.remove(*k);
            req.remove(*k);
        });
        opt.iter().for_each(|k| {
            req.remove(*k);
        });
        if let Value::Object(map) = extra {
            props.extend(map);
        }
        req.extend(req_add.iter().map(|s| (*s).to_string()));
        if req.is_empty() {
            out.as_object_mut().unwrap().remove("required");
        } else {
            out["required"] = json!(req.into_iter().collect::<Vec<_>>());
        }
        out
    }

    macro_rules! proj {
        ($base:expr; $(-$rm:literal)* $(?$opt:literal)* $(+$req:literal)* $({ $($extra:tt)* })?) => {
            project($base, &[$($rm),*], &[$($opt),*], &[$($req),*], json!({ $($($extra)*)? }))
        };
    }
    macro_rules! put {
        ($name:literal = $base:expr; $($rest:tt)*) => { defs.insert($name.into(), proj!($base; $($rest)*)); };
    }

    let (pos, count, string, boolean) = (
        json!({"type": "integer", "minimum": 1}),
        json!({"type": "integer", "minimum": 0}),
        json!({"type": "string"}),
        json!({"type": "boolean"}),
    );
    let src = defs.clone();
    defs["CrawlPage"]["properties"]["url"]["description"] =
        json!("Final URL after navigation and redirects.");
    let mut fetch_meta = proj!(&src["FetchOutput"]; -"content");
    fetch_meta["not"] = json!({"required": ["content"]});
    defs.insert("FetchMetadataOutput".into(), fetch_meta);
    put!("BatchItemSuccess" = &src["FetchOutput"]; -"evidence" ?"content" +"ok" { "ok": {"const": true} });
    let batch_fail = proj!(&src["ErrorEnvelope"]; -"hint" +"url" +"ok" { "url": string, "ok": {"const": false}, "search_snippet": reference("SearchSnippetFallback") });
    defs.insert("McpFetchFailure".into(), batch_fail.clone());
    defs.insert("BatchItemFailure".into(), batch_fail);
    put!("McpToolError" = &src["ErrorEnvelope"]; -"exit_code" +"hint");
    defs.insert(
        "BatchItemResult".into(),
        json!({"oneOf": [reference("BatchItemSuccess"), reference("BatchItemFailure")]}),
    );
    defs.insert(
        "McpFetchItem".into(),
        json!({"oneOf": [reference("McpFetchSuccess"), reference("McpFetchFailure")]}),
    );
    defs.insert("McpFetchBatch".into(), json!({"type": "object", "properties": {"truncated": boolean, "items": {"type": "array", "minItems": 1, "items": reference("McpFetchItem")}}, "required": ["items", "truncated"]}));
    let extract = proj!(&src["FetchOutput"]; -"url" -"final_url" -"representation_url" -"status_code" -"strategy" -"escalated" -"cached" -"evidence" ?"content" { "url": string, "content_type": string });
    put!("McpExtract" = &extract; -"content_bytes" -"timing_ms" -"content" ?"title" ?"content_type" { "title": string, "content_type": string, "sections_cue": string, "next_offset": pos, "omitted_resources": pos, "omitted_ui_gates": pos, "omitted_headers": pos });
    defs.insert("ExtractOutput".into(), extract);
    let mcp_fetch = proj!(&src["FetchOutput"]; -"content" -"content_bytes" -"timing_ms" -"evidence" ?"final_url" ?"title" ?"content_type" ?"escalated" { "title": string, "content_type": string, "escalated": {"const": true}, "representation_note": string, "sections_cue": string, "next_offset": pos, "omitted_resources": pos, "omitted_ui_gates": pos, "omitted_headers": pos });
    put!("McpFetchSuccess" = &mcp_fetch; -"sections_cue" +"ok" { "ok": {"const": true} });
    defs.insert("McpFetch".into(), mcp_fetch);
    let search_read = proj!(&src["SearchResponse"]; -"results" +"items" { "items": array(reference("BatchItemResult")), "omitted_results": pos });
    put!("McpSearchRead" = &search_read; -"timing_ms" -"paced_ms" +"truncated" { "truncated": boolean, "items": array(reference("McpFetchItem")) });
    defs.insert("SearchReadOutput".into(), search_read);
    put!("McpSearch" = &src["SearchResponse"]; { "omitted_results": pos });
    put!("McpSearchUrls" = &src["SearchResponse"]; -"results" +"urls" { "urls": array(string.clone()), "omitted_urls": pos });
    put!("McpCrawlPage" = &src["CrawlPage"]; -"content" -"content_bytes" -"content_type" ?"title" { "title": string, "next_offset": pos, "omitted_urls": pos });
    put!("McpCrawl" = &src["CrawlResult"]; -"urls_discovered" -"output_bytes" -"timing_ms" -"omitted_document_leaves" -"sitemaps_fetched" -"remaining_frontier" +"seed_url" +"truncated" +"document_leaves" +"failed_pages" { "seed_url": string, "truncated": boolean, "document_leaves": array(reference("DiscoveredDocumentLeaf")), "failed_pages": array(reference("CrawlFailure")), "traversal_omitted_leaves": pos, "wire_omitted_leaves": pos, "wire_omitted_failures": pos, "pages": array(reference("McpCrawlPage")), "scope": {"enum": ["clean", "article", "full"]}, "wire_omitted_pages": pos });
    put!("McpMap" = &src["MapResult"]; -"timing_ms" -"omitted_document_leaves" +"seed_url" +"truncated" +"total_urls" +"document_leaves" +"failed_pages" +"sitemaps_fetched" { "seed_url": string, "truncated": boolean, "document_leaves": array(reference("DiscoveredDocumentLeaf")), "failed_pages": array(reference("CrawlFailure")), "traversal_omitted_leaves": pos, "wire_omitted_leaves": pos, "wire_omitted_failures": pos, "total_urls": count, "sitemaps_fetched": count, "wire_omitted_urls": pos });
    put!("CliCdpStatus" = &src["CdpStatus"]; +"proxy_blocked" +"access" +"status_error" { "proxy_blocked": boolean, "access": reference("CdpAccessStatus"), "status_error": {"anyOf": [string, {"type": "null"}]} });
    put!("McpStatusJson" = &src["StatusJson"]; -"skills" { "cdp_renderer": reference("CdpStatus"), "client_hint": string });
    defs["StatusJson"]["properties"]["cdp_renderer"] = reference("CliCdpStatus");

    if matches!(operation, SchemaOperation::All | SchemaOperation::Evidence) {
        defs.extend(evidence_output_definitions());
    }
    Value::Object(defs)
}

fn projection_constraints() -> Vec<Value> {
    let focus = when("focus", json!({"pattern": r"\S"}));
    let find = given("find");
    let section = given("sections");
    let outline = when("outline", json!({"const": true}));
    let offset = when("offset", json!({"minimum": 1}));
    let metadata_only = when("metadata_only", json!({"const": true}));
    vec![
        json!({
            "if": given("structure"),
            "then": {
                "properties": {"format": {"const":"markdown"}},
                "not": {"anyOf":[focus.clone(), find.clone(), section.clone(), outline.clone(), offset.clone(), metadata_only.clone()]}
            }
        }),
        json!({
            "if": when("sections", json!({"minItems": 2})),
            "then": {"not": offset}
        }),
        json!({
            "if": focus.clone(),
            "then": {
                "properties": {"format": {"enum": ["markdown", "text"]}},
                "not": {"anyOf": [outline.clone(), section.clone(), offset.clone()]}
            }
        }),
        json!({
            "if": find,
            "then": {
                "properties": {"format": {"enum": ["markdown", "text"]}},
                "not": {"anyOf": [focus, offset.clone(), metadata_only]}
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

fn evidence_output_definitions() -> Map<String, Value> {
    let outline = evidence_output_schema::<crate::evidence::ops::OutlineOutput>();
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
        "OutlineOutput": outline.clone(),
        "InitOutput": evidence_output_schema::<InitOutput>(),
        "CaptureOutput": capture,
        "ReadOutput": read,
        "EvidenceSearchOutput": search,
        "DiffOutput": diff,
        "ListOutput": list,
        "DeleteOutput": delete,
        "VerifyOutput": evidence_output_schema::<crate::evidence::ops::VerifyOutput>(),
        "RecoveryOutput": evidence_output_schema::<crate::evidence::ops::RecoveryOutput>(),
        "McpEvidenceOutline": evidence_action_output(outline, EvidenceActionKind::Outline, Some("omitted_units")),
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
