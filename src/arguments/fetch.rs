//! Arguments of CLI `pleb fetch` and MCP `pleb_fetch`, and their validation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::OnceLock;

use super::document::{SelectionArguments, TextArguments};
use super::{
    parse_group, property_names, reject_unknown_keys, remove_absent, ArgumentError, ByteOffset,
    CdpEndpoint, HttpUrl, NonblankString, Parameter, ScrollSteps, Sha256Digest, ValidationContext,
};
use crate::extract::OutputFormat;
use crate::fetch::FetchOptions;
use crate::policy::{RenderMode, ResourcePolicy, RobotsPolicy, SourceMode};

/// What `fetch` delivers and from where.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct FetchDocumentArguments {
    /// Output format.
    ///
    /// `axtree` returns the accessibility tree and requires CDP.
    #[arg(long, value_enum, default_value_t)]
    pub format: OutputFormat,
    /// Resource policy.
    #[arg(long, value_enum, default_value_t)]
    pub resources: ResourcePolicy,
    /// Start byte from `Next-Offset`.
    #[arg(long, default_value_t)]
    pub offset: ByteOffset,
    /// Read the CDP tab in place.
    ///
    /// Never navigates or mutates the page. Requires `render` `cdp` and a
    /// `ws://<loopback>/devtools/page/<id>` endpoint; a given URL only asserts the expected
    /// origin.
    #[arg(long, conflicts_with = "storage_state")]
    pub no_navigate: bool,
}

/// How `fetch` acquires the representation.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct AcquisitionArguments {
    /// Transport.
    #[arg(long, value_enum, default_value_t)]
    pub render: RenderMode,
    /// Source selection.
    ///
    /// `negotiate` requests structured sources; `literal` disables host rewrites, forge
    /// raw-source rewrites and negotiation.
    #[arg(long, value_enum, default_value_t)]
    pub source: SourceMode,
    /// robots.txt policy.
    #[arg(long, value_enum, default_value_t = AcquisitionArguments::default().robots)]
    pub robots: RobotsPolicy,
    /// Skip the page cache.
    #[arg(long)]
    pub no_cache: bool,
    /// Expected SHA-256.
    ///
    /// A different digest of the acquired representation fails with `digest_mismatch`.
    #[arg(
        long = "expect-sha256",
        alias = "expected-sha256",
        value_name = "SHA256"
    )]
    pub expected_sha256: Option<Sha256Digest>,
    /// Resources to stage.
    ///
    /// Copy IDs from the page's resource manifest or cue; small text resources are inlined.
    #[arg(long, value_delimiter = ',', value_name = "ID")]
    pub stage_resources: Vec<NonblankString>,
}

impl Default for AcquisitionArguments {
    fn default() -> Self {
        Self {
            render: RenderMode::default(),
            source: SourceMode::default(),
            robots: RobotsPolicy::Ignore,
            no_cache: false,
            expected_sha256: None,
            stage_resources: Vec::new(),
        }
    }
}

/// Browser interactions before capture.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BrowserActionArguments {
    /// Scroll steps.
    #[arg(long, default_value_t)]
    pub scroll: ScrollSteps,
    /// CSS selector to await.
    #[arg(long, value_name = "SELECTOR")]
    pub wait_for_selector: Option<NonblankString>,
}

/// Parameters a public batch forbids: every browser action, and resource staging.
pub fn public_batch_exclusions() -> &'static [String] {
    static KEYS: OnceLock<Vec<String>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let mut keys = property_names::<BrowserActionArguments>();
        keys.push("stage_resources".into());
        keys
    })
}

/// Options shared by CLI `pleb fetch` and MCP `pleb_fetch`.
#[derive(clap::Args, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchArguments {
    #[command(flatten)]
    #[schemars(flatten)]
    pub document: FetchDocumentArguments,
    #[command(flatten)]
    #[schemars(flatten)]
    pub text: TextArguments,
    #[command(flatten)]
    #[schemars(flatten)]
    pub selection: SelectionArguments,
    #[command(flatten)]
    #[schemars(flatten)]
    pub acquisition: AcquisitionArguments,
    #[command(flatten)]
    #[schemars(flatten)]
    pub browser: BrowserActionArguments,
}

/// Validated fetch request.
#[derive(Clone, Debug)]
pub struct FetchPlan {
    pub options: FetchOptions,
    /// Deliver metadata without the body.
    pub metadata_only: bool,
    /// Attach read-only to the configured CDP tab instead of navigating.
    pub passive_attach: bool,
}

impl FetchArguments {
    /// Parses each leaf group from an MCP argument object.
    pub fn from_map(arguments: &Map<String, Value>) -> Result<Self, ArgumentError> {
        Ok(Self {
            document: parse_group(arguments)?,
            text: parse_group(arguments)?,
            selection: parse_group(arguments)?,
            acquisition: parse_group(arguments)?,
            browser: parse_group(arguments)?,
        })
    }

    /// Applies every rule both surfaces share and builds the domain options.
    pub fn validate(self, context: &ValidationContext) -> Result<FetchPlan, ArgumentError> {
        let Self {
            document,
            text,
            selection,
            acquisition,
            browser,
        } = self;
        let render = acquisition.render;
        selection.validate(document.format, document.offset.get())?;

        if browser.scroll.get() > 0 {
            if document.no_navigate {
                return Err(ArgumentError::rule(
                    "{0} is passive and cannot be combined with {1}",
                    [Parameter::named("no_navigate"), Parameter::named("scroll")],
                ));
            }
            if render == RenderMode::Cronet {
                return Err(ArgumentError::rule(
                    "{0} requires a browser renderer and cannot be combined with {1}",
                    [
                        Parameter::named("scroll"),
                        Parameter::set_to("render", "cronet"),
                    ],
                ));
            }
        }

        if document.format == OutputFormat::Axtree {
            let axtree = || Parameter::set_to("format", "axtree");
            if matches!(render, RenderMode::Cronet | RenderMode::Cef) {
                return Err(ArgumentError::rule(
                    "{0} requires {1} or {2}",
                    [
                        axtree(),
                        Parameter::set_to("render", "auto"),
                        Parameter::set_to("render", "cdp"),
                    ],
                ));
            }
            if context.proxy {
                return Err(ArgumentError::rule(
                    "{0} cannot be combined with --proxy",
                    [axtree()],
                ));
            }
            if context.cdp_endpoint.is_none() {
                return Err(ArgumentError::rule(
                    "{0} requires --cdp-url or PLEB_CDP_URL",
                    [axtree()],
                ));
            }
        }

        if document.no_navigate {
            let no_navigate = || Parameter::named("no_navigate");
            if render != RenderMode::Cdp {
                return Err(ArgumentError::rule(
                    "{0} requires {1}",
                    [no_navigate(), Parameter::set_to("render", "cdp")],
                ));
            }
            if context.proxy {
                return Err(ArgumentError::rule(
                    "{0} cannot be combined with --proxy",
                    [no_navigate()],
                ));
            }
            if context.cdp_endpoint != Some(CdpEndpoint::LoopbackPage) {
                return Err(ArgumentError::rule(
                    "{0} requires --cdp-url or PLEB_CDP_URL set to a ws://<loopback>/devtools/page/<id> endpoint",
                    [no_navigate()],
                ));
            }
            let conflict = if acquisition.source == SourceMode::Negotiate {
                Some(Parameter::set_to("source", "negotiate"))
            } else if acquisition.robots.is_respected() {
                Some(Parameter::set_to("robots", "respect"))
            } else if !acquisition.stage_resources.is_empty() {
                Some(Parameter::named("stage_resources"))
            } else if !matches!(
                document.resources,
                ResourcePolicy::None | ResourcePolicy::Manifest
            ) {
                Some(Parameter::set_to_variant("resources", document.resources))
            } else {
                None
            };
            if let Some(conflict) = conflict {
                return Err(ArgumentError::rule(
                    "{0} is passive and cannot be combined with {1}",
                    [no_navigate(), conflict],
                ));
            }
        }

        let metadata_only = selection.metadata_only;
        let tools = text.tools;
        let extract = selection.into_extract_options(document.format, text, document.offset.get());
        Ok(FetchPlan {
            options: FetchOptions {
                extract,
                render,
                source: acquisition.source,
                resources: document.resources,
                tools,
                stage_resources: acquisition
                    .stage_resources
                    .into_iter()
                    .map(NonblankString::into_string)
                    .collect(),
                referer: None,
                wait_for_selector: browser.wait_for_selector.map(NonblankString::into_string),
                respect_robots: acquisition.robots.is_respected(),
                scroll_steps: browser.scroll.as_usize(),
                no_cache: acquisition.no_cache,
                public_only: false,
                expected_sha256: acquisition.expected_sha256,
            },
            metadata_only,
            passive_attach: document.no_navigate,
        })
    }
}

/// Target and digest of one MCP `requests` item.
#[derive(Deserialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
pub struct BatchItemTarget {
    /// Public HTTP(S) URL.
    pub url: HttpUrl,
    /// Expected SHA-256.
    #[serde(default)]
    pub expected_sha256: Option<Sha256Digest>,
}

/// One MCP `requests` item: a public URL with its own selection and digest.
#[derive(JsonSchema, Clone, Debug, PartialEq, Eq)]
#[schemars(deny_unknown_fields)]
pub struct BatchItemArguments {
    #[schemars(flatten)]
    pub target: BatchItemTarget,
    #[schemars(flatten)]
    pub selection: SelectionArguments,
}

fn batch_item_property_keys() -> &'static [String] {
    static KEYS: OnceLock<Vec<String>> = OnceLock::new();
    KEYS.get_or_init(property_names::<BatchItemArguments>)
}

impl BatchItemArguments {
    /// Parses item `index` of the `requests` list; errors name the item.
    pub fn from_value(index: usize, value: Value) -> Result<Self, ArgumentError> {
        let path = format!("requests[{index}]");
        let Value::Object(mut item) = value else {
            return Err(ArgumentError::Invalid {
                path,
                message: "expected an object".to_owned(),
            });
        };
        remove_absent(&mut item);
        let parse = || {
            reject_unknown_keys(&item, batch_item_property_keys())?;
            Ok(Self {
                target: parse_group(&item)?,
                selection: parse_group(&item)?,
            })
        };
        parse().map_err(|error: ArgumentError| error.within(&path))
    }

    /// Parameters a `requests` item overrides, which therefore cannot appear at top level.
    pub fn override_names() -> &'static [String] {
        static KEYS: OnceLock<Vec<String>> = OnceLock::new();
        KEYS.get_or_init(|| {
            batch_item_property_keys()
                .iter()
                .filter(|name| *name != "url")
                .cloned()
                .collect()
        })
    }

    /// The fetch arguments of this item: `shared` with the item's selection and digest.
    pub fn fetch_arguments(&self, shared: &FetchArguments) -> FetchArguments {
        FetchArguments {
            selection: self.selection.clone(),
            acquisition: AcquisitionArguments {
                expected_sha256: self.target.expected_sha256.clone(),
                ..shared.acquisition.clone()
            },
            ..shared.clone()
        }
    }
}
