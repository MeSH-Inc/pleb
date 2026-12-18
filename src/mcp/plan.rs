use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    invalid_evidence_arguments, DEFAULT_MCP_BATCH_ITEM_BYTES, MAX_MCP_BATCH_CONTENT_BYTES,
    MAX_MCP_BATCH_URLS,
};
use crate::arguments::evidence::{CollectionByteLimit, EvidenceSearchLimit};
use crate::arguments::extract::{ExtractArguments, ExtractPlan};
use crate::arguments::fetch::{
    public_batch_exclusions, BatchItemArguments, FetchArguments, FetchPlan,
};
use crate::arguments::search::{SearchArguments, SearchPlan};
use crate::arguments::traversal::{CrawlArguments, CrawlPlan, MapArguments, MapPlan};
use crate::arguments::{
    is_absent, parse_group, reject_unknown_keys, remove_absent, ArgumentError, Bounded, ByteCount,
    ByteOffset, HttpUrl, NonblankString, Parameter, Sha256Digest, Surface, ValidationContext,
};
use crate::context::McpProfile;
use crate::evidence::diff::DiffReference;
use crate::evidence::{CitationHandle, CollectionName, SnapshotId};
use crate::extract::OutputFormat;
use crate::fetch::FetchOptions;
use crate::policy::{RenderMode, ResourcePolicy};
use crate::schema::{mcp_input_property_keys, SchemaOperation};

/// A `tools/call` whose arguments passed parsing and every argument rule.
pub enum ToolCall {
    Fetch(FetchToolPlan),
    Extract {
        input: ExtractInputArguments,
        plan: ExtractPlan,
    },
    Search {
        plan: SearchPlan,
        read_bytes: Option<usize>,
    },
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
    plan_with_output(profile, name, arguments, context).map(|(call, _)| call)
}

pub(super) fn plan_with_output(
    profile: McpProfile,
    name: &str,
    arguments: &serde_json::Map<String, Value>,
    context: &ValidationContext,
) -> Result<(ToolCall, OutputMode), ToolCallError> {
    use SchemaOperation::*;
    let (operation, surface) = match name {
        "pleb_fetch" => (Fetch, Surface::McpFetch),
        "pleb_search" => (Search, Surface::McpSearch),
        "pleb_status" => (Status, Surface::McpStatus),
        "pleb_extract" if profile == McpProfile::Full => (Extract, Surface::McpExtract),
        "pleb_crawl" if profile == McpProfile::Full => (Crawl, Surface::McpCrawl),
        "pleb_map" if profile == McpProfile::Full => (Map, Surface::McpMap),
        "pleb_evidence" if profile == McpProfile::Full => {
            reject_unknown_keys(arguments, mcp_input_property_keys(Evidence))
                .map_err(invalid_evidence_arguments)?;
            EvidenceActionContract::validate_arguments(arguments)?;
            let mut normalized = arguments.clone();
            remove_absent(&mut normalized);
            let evidence: EvidenceToolArguments =
                parse_group(&normalized).map_err(invalid_evidence_arguments)?;
            evidence.validate_diff_operands()?;
            return Ok((ToolCall::Evidence(Box::new(evidence)), OutputMode::Full));
        }
        _ => return Err(ToolCallError::UnknownTool(name.to_owned())),
    };
    let mut arguments = arguments.clone();
    remove_absent(&mut arguments);
    let arguments = &arguments;
    let plan = || {
        reject_unknown_keys(
            arguments,
            crate::schema::mcp_input_property_keys_for_profile(operation, profile),
        )?;
        let output_args = parse_group::<OutputArguments>(arguments)?;
        let compact = output_args.compact;
        let mut output = output_args.validate()?;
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
                ToolCall::Extract { input, plan }
            }
            Search => {
                let plan = parse_group::<SearchArguments>(arguments)?.plan();
                let read_bytes = parse_group::<SearchRead>(arguments)?
                    .read_bytes
                    .map(Bounded::as_usize);
                if read_bytes.is_some() {
                    if plan.urls_only
                        || compact == Some(false)
                        || plan.options.limit.as_usize() > MAX_MCP_BATCH_URLS
                    {
                        return Err(ArgumentError::rule(
                            "{0} requires compact output, no urls_only and limit <= 10",
                            [Parameter::named("read_bytes")],
                        ));
                    }
                    if matches!(output, OutputMode::Full) {
                        output = OutputMode::Compact { limit: None };
                    }
                }
                ToolCall::Search { plan, read_bytes }
            }
            Crawl => ToolCall::Crawl(parse_group::<CrawlArguments>(arguments)?.plan()),
            Map => ToolCall::Map(parse_group::<MapArguments>(arguments)?.plan()),
            Status => ToolCall::Status,
            All | Evidence => unreachable!("evidence is planned before the shared rules"),
        };
        Ok((call, output))
    };
    plan().map_err(|error| ToolCallError::Arguments { surface, error })
}

#[derive(Clone, Copy)]
pub(super) enum OutputMode {
    Full,
    Compact { limit: Option<usize> },
}

#[derive(Deserialize, JsonSchema)]
pub struct OutputArguments {
    /// Concise.
    ///
    /// Requires structured output. Each passage appears once.
    compact: Option<bool>,
    /// o200k.
    ///
    /// Counts the full JSON-RPC reply and enables compact mode.
    max_tokens: Option<Bounded<128, { u64::MAX }>>,
    /// Reserve.
    ///
    /// Subtract this many tokens from `max_tokens` for follow-up. Leave at least 128.
    reserve_tokens: Option<Bounded<0, { u64::MAX }>>,
}

impl OutputArguments {
    fn validate(self) -> Result<OutputMode, ArgumentError> {
        let Some(max) = self.max_tokens else {
            if self.reserve_tokens.is_some() {
                return Err(ArgumentError::rule(
                    "{0} requires {1}",
                    [
                        Parameter::named("reserve_tokens"),
                        Parameter::named("max_tokens"),
                    ],
                ));
            }
            return Ok(if self.compact.unwrap_or_default() {
                OutputMode::Compact { limit: None }
            } else {
                OutputMode::Full
            });
        };
        if self.compact == Some(false) {
            return Err(ArgumentError::rule(
                "{0} cannot be false with {1}",
                [Parameter::named("compact"), Parameter::named("max_tokens")],
            ));
        }
        let limit = max
            .as_usize()
            .saturating_sub(self.reserve_tokens.map_or(0, Bounded::as_usize));
        if limit < 128 {
            return Err(ArgumentError::rule(
                "{0} minus {1} must leave at least 128 tokens",
                [
                    Parameter::named("max_tokens"),
                    Parameter::named("reserve_tokens"),
                ],
            ));
        }
        Ok(OutputMode::Compact { limit: Some(limit) })
    }
}

/// Fetch URLs. Use focus, find, or outline then sections.
///
/// Pass exactly one of `url`, `urls` or `requests`; `url` may be omitted with `no_navigate`.
#[derive(JsonSchema)]
pub struct FetchToolArguments {
    #[schemars(flatten)]
    pub output: OutputArguments,
    #[schemars(flatten)]
    pub target: FetchTargetArguments,
    #[schemars(flatten)]
    pub fetch: FetchArguments,
}

/// Extract offline.
///
/// Pass exactly one of `content` or `artifact_path`.
#[derive(JsonSchema)]
pub struct ExtractToolArguments {
    #[schemars(flatten)]
    pub output: OutputArguments,
    #[schemars(flatten)]
    pub input: ExtractInputArguments,
    #[schemars(flatten)]
    pub extract: ExtractArguments,
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchRead {
    /// Focused bytes per hit.
    ///
    /// Public pages only. Up to ten hits. Implies compact output.
    pub read_bytes: Option<Bounded<1, 12000>>,
}

/// Web search.
#[derive(JsonSchema)]
pub struct SearchToolArguments {
    #[schemars(flatten)]
    pub output: OutputArguments,
    #[schemars(flatten)]
    pub search: SearchArguments,
    #[schemars(flatten)]
    pub read: SearchRead,
}

/// Crawl same-origin pages.
#[derive(JsonSchema)]
pub struct CrawlToolArguments {
    #[schemars(flatten)]
    pub output: OutputArguments,
    #[schemars(flatten)]
    pub crawl: CrawlArguments,
}

/// Map site URLs.
#[derive(JsonSchema)]
pub struct MapToolArguments {
    #[schemars(flatten)]
    pub output: OutputArguments,
    #[schemars(flatten)]
    pub map: MapArguments,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceActionKind {
    Capture,
    Outline,
    Read,
    Search,
    Diff,
    List,
    Delete,
}

/// Manage evidence.
///
/// Collections grant MCP read or write access. Capture acquires a fresh public
/// representation, while all other actions operate on local snapshots.
#[derive(Deserialize, JsonSchema)]
pub struct EvidenceToolArguments {
    /// Action.
    pub(super) action: EvidenceActionKind,
    /// Needs --mcp-access.
    pub(super) collection: Option<CollectionName>,
    /// URL.
    pub(super) url: Option<HttpUrl>,
    /// SHA-256.
    ///
    /// SHA-256 of the acquired source bytes for capture.
    pub(super) expected_sha256: Option<Sha256Digest>,
    /// Quota.
    ///
    /// Verify the existing collection byte limit.
    pub(super) max_collection_bytes: Option<CollectionByteLimit>,
    /// cite:col/id#locator[@start..end]
    pub(super) citation: Option<CitationHandle>,
    /// Local passages.
    pub(super) query: Option<NonblankString>,
    /// Limit.
    ///
    /// Maximum matching passages or outline units (default 8).
    #[serde(default)]
    pub(super) limit: EvidenceSearchLimit,
    /// cite: or col/id.
    ///
    /// Left diff operand; both operands must be citations or both must be collection/snapshot IDs.
    pub(super) left: Option<DiffReference>,
    /// Like left.
    ///
    /// Right diff operand; both operands must be citations or both must be collection/snapshot IDs.
    pub(super) right: Option<DiffReference>,
    /// Snapshot.
    ///
    /// Snapshot ID (`ev_<16-hex>`).
    pub(super) snapshot_id: Option<SnapshotId>,
    /// Offset.
    ///
    /// Start byte offset within the cited passage or unit offset for outline.
    #[serde(default)]
    pub(super) offset: ByteOffset,
    /// Cap.
    ///
    /// Maximum bytes for the passage, each search snippet, or the combined line diff.
    pub(super) max_bytes: Option<ByteCount>,
    /// Verify.
    ///
    /// Also verify the original acquired source blob against `acquired_sha256`.
    #[serde(default)]
    pub(super) verify_blob: bool,
    /// Re-extract.
    ///
    /// Project both verified raw blobs again using the current extractor without mutating disk.
    #[serde(default)]
    pub(super) reextract: bool,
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
                optional: &["offset", "max_bytes", "verify_blob"],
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

/// Target parameters of MCP `pleb_fetch`; exactly one is given unless `no_navigate` is set.
#[derive(Deserialize, JsonSchema, Default)]
#[serde(default)]
pub struct FetchTargetArguments {
    /// HTTP(S) URL.
    pub url: Option<HttpUrl>,
    /// Public URL batch.
    #[schemars(length(min = 1, max = MAX_MCP_BATCH_URLS))]
    pub urls: Vec<HttpUrl>,
    /// Per-URL public batch.
    #[schemars(with = "Vec<BatchItemArguments>", length(min = 1, max = MAX_MCP_BATCH_URLS))]
    pub requests: Vec<Value>,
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

/// Options a public batch item permits beyond the shared fetch rules: network-only
/// acquisition of a text format with at most a resource manifest.
fn check_public_options(options: &FetchOptions) -> std::result::Result<(), ArgumentError> {
    if matches!(options.render, RenderMode::Cef | RenderMode::Cdp) {
        return Err(ArgumentError::rule(
            "public batches require {0} or {1}",
            [
                Parameter::set_to("render", "auto"),
                Parameter::set_to("render", "cronet"),
            ],
        ));
    }
    if !matches!(
        options.resources,
        ResourcePolicy::None | ResourcePolicy::Manifest
    ) {
        return Err(ArgumentError::rule(
            "public batches permit only {0} or {1}",
            [
                Parameter::set_to("resources", "none"),
                Parameter::set_to("resources", "manifest"),
            ],
        ));
    }
    Ok(())
}

/// Input parameters of MCP `pleb_extract`; exactly one is given.
#[derive(Deserialize, JsonSchema, Default)]
#[serde(default)]
pub struct ExtractInputArguments {
    /// Inline text, at most 1.5 MiB.
    pub content: Option<String>,
    /// Staged file.
    pub artifact_path: Option<NonblankString>,
}
