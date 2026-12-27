use serde::Deserialize;
use serde_json::Value;

use super::catalog::{mcp_input_property_keys, mcp_input_property_keys_for_profile, ToolOperation};
use super::input::{
    EvidenceActionKind, EvidenceToolArguments, ExtractInputArguments, FetchTargetArguments,
    FetchToolArguments,
};
use super::{
    clamp_meta_field, DEFAULT_MCP_BATCH_ITEM_BYTES, MAX_MCP_BATCH_CONTENT_BYTES, MAX_MCP_BATCH_URLS,
};
use crate::arguments::extract::{ExtractArguments, ExtractPlan};
use crate::arguments::fetch::{
    public_batch_exclusions, BatchItemArguments, FetchArguments, FetchPlan,
};
use crate::arguments::search::{SearchArguments, SearchPlan};
use crate::arguments::traversal::{CrawlArguments, CrawlPlan, MapArguments, MapPlan};
use crate::arguments::{
    is_absent, parse_group, reject_unknown_keys, remove_absent, ArgumentError, HttpUrl, Parameter,
    Surface, ValidationContext,
};
use crate::context::McpProfile;
use crate::evidence::diff::DiffReference;
use crate::extract::OutputFormat;
use crate::fetch::{FetchOptions, PublicFetchRequest, PublicRequestError};

/// A `tools/call` whose arguments passed parsing and every argument rule.
pub enum ToolCall {
    Fetch(FetchToolPlan),
    Extract {
        input: ExtractInputArguments,
        plan: Box<ExtractPlan>,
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

fn validate_planned_operation(
    profile: McpProfile,
    operation: ToolOperation,
    surface: Surface,
    arguments: &serde_json::Map<String, Value>,
    context: &ValidationContext,
) -> std::result::Result<ToolCall, ToolCallError> {
    use ToolOperation::*;
    let plan = || {
        reject_unknown_keys(
            arguments,
            mcp_input_property_keys_for_profile(operation, profile),
        )?;
        let call = match operation {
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
                ToolCall::Extract {
                    input,
                    plan: Box::new(plan),
                }
            }
            Search => ToolCall::Search(parse_group::<SearchArguments>(arguments)?.validate()?),
            Crawl => ToolCall::Crawl(parse_group::<CrawlArguments>(arguments)?.plan()),
            Map => ToolCall::Map(parse_group::<MapArguments>(arguments)?.plan()),
            Status => ToolCall::Status,
            Evidence => unreachable!("evidence is planned before shared rules"),
        };
        Ok(call)
    };
    plan().map_err(|error| ToolCallError::Arguments { surface, error })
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

fn validate_evidence_call(
    arguments: &serde_json::Map<String, Value>,
) -> std::result::Result<ToolCall, ToolCallError> {
    let evidence: EvidenceToolArguments =
        parse_group(arguments).map_err(invalid_evidence_arguments)?;
    evidence.validate_diff_operands()?;
    if let (Some(_), Some(citation)) = (evidence.structure, &evidence.citation) {
        citation
            .check_structure(evidence.offset.as_usize())
            .map_err(|error| ToolCallError::Evidence(error.to_string()))?;
    }
    Ok(ToolCall::Evidence(Box::new(evidence)))
}

/// Parses and validates the arguments of tool `name` under the `Full` MCP profile.
pub fn plan_tool_call(
    name: &str,
    arguments: &serde_json::Map<String, Value>,
    context: &ValidationContext,
) -> std::result::Result<ToolCall, ToolCallError> {
    plan_tool_call_for_profile(McpProfile::Full, name, arguments, context)
}

/// Parses and validates the arguments of tool `name` under the selected MCP `profile`.
pub fn plan_tool_call_for_profile(
    profile: McpProfile,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
    context: &ValidationContext,
) -> std::result::Result<ToolCall, ToolCallError> {
    plan_tool_call_owned_for_profile(profile, name, arguments.clone(), context)
}

/// Parses and validates an owned `tools/call` argument map in place without
/// cloning inline payloads.
pub(super) fn plan_tool_call_owned_for_profile(
    profile: McpProfile,
    name: &str,
    mut arguments: serde_json::Map<String, Value>,
    context: &ValidationContext,
) -> std::result::Result<ToolCall, ToolCallError> {
    let Some(spec) = ToolOperation::lookup(profile, name) else {
        return Err(ToolCallError::UnknownTool(name.to_owned()));
    };
    if spec.operation == ToolOperation::Evidence {
        reject_unknown_keys(&arguments, mcp_input_property_keys(spec.operation))
            .map_err(invalid_evidence_arguments)?;
        EvidenceActionContract::validate_arguments(&arguments)?;
        remove_absent(&mut arguments);
        return validate_evidence_call(&arguments);
    }
    remove_absent(&mut arguments);
    validate_planned_operation(
        profile,
        spec.operation,
        spec.surface.expect("non-evidence tool declares a Surface"),
        &arguments,
        context,
    )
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
                optional: &["offset", "max_bytes", "verify_blob", "structure"],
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

/// Options a public batch item permits beyond the shared fetch rules, delegated to
/// [`PublicFetchRequest::validate_options`] so planning and execution share one check.
fn check_public_options(options: &FetchOptions) -> std::result::Result<(), ArgumentError> {
    match PublicFetchRequest::validate_options(options) {
        Ok(()) => Ok(()),
        Err(PublicRequestError::RenderMode) => Err(ArgumentError::rule(
            "public batches require {0} or {1}",
            [
                Parameter::set_to("render", "auto"),
                Parameter::set_to("render", "cronet"),
            ],
        )),
        Err(PublicRequestError::BrowserAction) => Err(ArgumentError::rule(
            "public batches forbid {0} and {1}",
            [
                Parameter::named("scroll"),
                Parameter::named("wait_for_selector"),
            ],
        )),
        Err(PublicRequestError::ResourcePolicy) => Err(ArgumentError::rule(
            "public batches permit only {0} or {1}",
            [
                Parameter::set_to("resources", "none"),
                Parameter::set_to("resources", "manifest"),
            ],
        )),
        Err(PublicRequestError::ResourceStaging) => Err(ArgumentError::rule(
            "public batches forbid {0}",
            [Parameter::named("stage_resources")],
        )),
        Err(other) => {
            unreachable!("PublicFetchRequest::validate_options returned non-option error: {other}")
        }
    }
}
