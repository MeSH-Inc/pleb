//! Document conversion and selection groups shared by `fetch` and `extract`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ArgumentError, ByteCount, NonblankString, Parameter};
use crate::extract::{
    ExtractOptions, ExtractionScope, OutputFormat, ResourceKind, RevealPolicy,
    MAX_SECTION_SELECTORS,
};
use crate::policy::ToolPolicy;

/// How a document converts to text.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct TextArguments {
    /// Extraction scope.
    #[arg(long, value_enum, default_value_t)]
    pub scope: ExtractionScope,
    /// Hidden panels to reveal.
    ///
    /// Browser renders click matching controls before capture; every path then rescues
    /// matching panels already present in the DOM.
    #[arg(long, value_enum, default_value_t)]
    pub reveal: RevealPolicy,
    /// WebMCP tool manifest.
    #[arg(long, value_enum, default_value_t)]
    pub tools: ToolPolicy,
    /// Strip images from Markdown.
    #[arg(long)]
    pub no_images: bool,
    /// Unwrap links in Markdown.
    #[arg(long)]
    pub no_links: bool,
}

/// Per-item document selection; every field may be overridden by an MCP `requests` item.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct SelectionArguments {
    /// BM25 query.
    ///
    /// Projects long Markdown or text onto the sections relevant to the query, within
    /// `max_bytes` or a 16,000-byte budget.
    #[arg(long)]
    pub focus: Option<NonblankString>,
    /// Markdown sections by heading.
    ///
    /// Each selector includes its subsections; several selectors return their union and
    /// exclude `offset`.
    #[arg(long = "section", value_name = "SELECTOR")]
    #[schemars(length(max = MAX_SECTION_SELECTORS))]
    pub sections: Vec<NonblankString>,
    /// Heading outline instead of the body.
    ///
    /// Lists each heading with the size of its subtree.
    #[arg(long)]
    pub outline: bool,
    /// Content byte budget.
    ///
    /// MCP caps single documents at 262,144 bytes. MCP batch items default to 12,000 bytes
    /// and share at most 120,000 bytes.
    #[arg(long)]
    pub max_bytes: Option<ByteCount>,
    /// Resource kinds to keep.
    #[arg(long = "resource-kind", value_name = "KIND", value_enum)]
    pub resource_kinds: Vec<ResourceKind>,
    /// Omit the body.
    #[arg(long)]
    pub metadata_only: bool,
}

impl SelectionArguments {
    /// Checks the projection rules against the delivered `format` and the start `offset`.
    pub(crate) fn validate(&self, format: OutputFormat, offset: u64) -> Result<(), ArgumentError> {
        check_projection(
            format,
            self.focus.is_some(),
            self.sections.len(),
            self.outline,
            offset,
        )
    }

    /// Domain extraction options for `format`, `text` and `offset`.
    pub(crate) fn into_extract_options(
        self,
        format: OutputFormat,
        text: TextArguments,
        offset: u64,
    ) -> ExtractOptions {
        ExtractOptions {
            format,
            scope: text.scope,
            reveal: text.reveal,
            include_images: !text.no_images,
            include_links: !text.no_links,
            max_bytes: self.max_bytes.map(ByteCount::as_usize),
            focus: self.focus.map(NonblankString::into_string),
            sections: self
                .sections
                .into_iter()
                .map(NonblankString::into_string)
                .collect(),
            resource_kinds: self.resource_kinds,
            outline: self.outline,
            offset: usize::try_from(offset).unwrap_or(usize::MAX),
        }
    }
}

const _: () = assert!(
    MAX_SECTION_SELECTORS == 16,
    "update the selector-count message"
);

/// Projection and slicing rules shared by every operation that delivers a document.
pub(crate) fn check_projection(
    format: OutputFormat,
    has_focus: bool,
    section_count: usize,
    outline: bool,
    offset: u64,
) -> Result<(), ArgumentError> {
    let focus = || Parameter::named("focus");
    let sections = || Parameter::named("sections");
    let outline_parameter = || Parameter::named("outline");
    let offset_parameter = || Parameter::named("offset");
    let markdown = || Parameter::set_to("format", "markdown");
    let excluded = |first: Parameter, second: Parameter| {
        Err(ArgumentError::rule(
            "{0} cannot be combined with {1}",
            [first, second],
        ))
    };
    let has_sections = section_count > 0;
    let has_offset = offset > 0;
    if section_count > MAX_SECTION_SELECTORS {
        return Err(ArgumentError::rule(
            "{0} accepts at most 16 selectors",
            [sections()],
        ));
    }
    if section_count >= 2 && has_offset {
        return Err(ArgumentError::rule(
            "{0} cannot be combined with more than one of {1}",
            [offset_parameter(), sections()],
        ));
    }
    if has_focus && !matches!(format, OutputFormat::Markdown | OutputFormat::Text) {
        return Err(ArgumentError::rule(
            "{0} requires {1} or {2}",
            [focus(), markdown(), Parameter::set_to("format", "text")],
        ));
    }
    if outline && format != OutputFormat::Markdown {
        return Err(ArgumentError::rule(
            "{0} requires {1}",
            [outline_parameter(), markdown()],
        ));
    }
    if has_sections && format != OutputFormat::Markdown {
        return Err(ArgumentError::rule(
            "{0} requires {1}",
            [sections(), markdown()],
        ));
    }
    if outline && has_focus {
        return excluded(outline_parameter(), focus());
    }
    if outline && has_sections {
        return excluded(outline_parameter(), sections());
    }
    if outline && has_offset {
        return excluded(outline_parameter(), offset_parameter());
    }
    if has_sections && has_focus {
        return excluded(sections(), focus());
    }
    if has_offset && has_focus {
        return excluded(offset_parameter(), focus());
    }
    Ok(())
}
