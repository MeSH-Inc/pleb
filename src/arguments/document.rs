//! Document conversion and selection groups shared by `fetch` and `extract`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ArgumentError, ByteCount, NonblankString, Parameter};
use crate::extract::{
    ExtractOptions, ExtractionScope, FindTerms, OutputFormat, ResourceKind, RevealPolicy,
    MAX_FIND_TERMS, MAX_SECTION_SELECTORS, RESOURCE_KIND_COUNT,
};

/// How a document converts to text.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct TextArguments {
    /// Scope.
    #[arg(long, value_enum, default_value_t)]
    pub scope: ExtractionScope,
    /// Panels to reveal.
    ///
    /// Browser renders click matching controls before capture; every path then rescues
    /// matching panels already present in the DOM.
    #[arg(long, value_enum, default_value_t)]
    pub reveal: RevealPolicy,
    /// Drop images.
    #[arg(long)]
    pub no_images: bool,
    /// Unwrap links.
    #[arg(long)]
    pub no_links: bool,
}

/// Per-item document selection; every field may be overridden by an MCP `requests` item.
#[derive(clap::Args, Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct SelectionArguments {
    /// Known term.
    ///
    /// Projects Markdown or text onto the sections relevant to the query, within
    /// `max_bytes` or an 8,000-byte budget.
    #[arg(
        long,
        long_help = "Rank relevant sections with BM25 within --max-bytes (default 8,000 bytes). Use a short known term. For unfamiliar documents start with --outline --max-bytes 2000, then select --section."
    )]
    pub focus: Option<NonblankString>,
    /// Whole-doc literal phrases.
    ///
    /// Searches the complete extracted document for up to 8 exact case-insensitive phrases,
    /// returning matched excerpts and certifying absence per phrase on complete acquisitions.
    /// Phrases are literal: list `price` and `stock` separately instead of `price|stock`. MCP
    /// also accepts one phrase as a string.
    #[arg(
        long,
        value_name = "QUERY",
        help = "Whole-doc phrase find; repeat for several",
        long_help = "Search the complete extracted document for an exact case-insensitive phrase, returning matched sections or certifying absence. Repeat --find for up to 8 phrases in one read. Phrases are literal: use --find price --find stock, not --find 'price|stock'."
    )]
    #[serde(deserialize_with = "super::one_or_many")]
    #[schemars(length(max = MAX_FIND_TERMS))]
    pub find: Vec<NonblankString>,
    /// Heading or #index.
    ///
    /// Each selector includes its subsections; several selectors return their union and
    /// exclude `offset`.
    #[arg(
        long = "section",
        value_name = "SELECTOR",
        long_help = "Match a heading by exact text, prefix, substring or #index. Repeat --section to combine sections and their subsections without --offset."
    )]
    #[schemars(length(max = MAX_SECTION_SELECTORS))]
    pub sections: Vec<NonblankString>,
    /// Inspect before sections.
    ///
    /// Lists each heading with the size of its subtree instead of the body.
    #[arg(long)]
    pub outline: bool,
    /// Byte cap.
    ///
    /// MCP single documents default to 24576 bytes (ceiling 262144), or 8000 with `focus`, and
    /// `outline`/`sections` allow up to 262144 bytes. MCP batch items default to 12000 bytes and
    /// share at most 120000 bytes.
    #[arg(
        long,
        long_help = "Limit output bytes per URL. Plain single-URL fetch defaults to 32 KiB on stdout without a projection. Continue with --offset or disable this default with --scope full. Multi-URL plain and JSONL batches default to 32 KiB total on stdout. Plain pages saved with > or piped to another command are not cut by default."
    )]
    pub max_bytes: Option<ByteCount>,
    /// Resource kinds to keep.
    #[arg(long = "resource-kind", value_name = "KIND", value_enum)]
    #[schemars(length(max = RESOURCE_KIND_COUNT))]
    pub resource_kinds: Vec<ResourceKind>,
    /// Omit body.
    #[arg(long)]
    pub metadata_only: bool,
}

impl SelectionArguments {
    /// Checks the projection rules against the delivered `format` and the start `offset`.
    pub(crate) fn validate(&self, format: OutputFormat, offset: u64) -> Result<(), ArgumentError> {
        debug_assert_eq!(
            <ResourceKind as clap::ValueEnum>::value_variants().len(),
            RESOURCE_KIND_COUNT
        );
        if self.resource_kinds.len() > RESOURCE_KIND_COUNT {
            return Err(ArgumentError::rule(
                "{0} accepts at most 6 kinds",
                [Parameter::named("resource_kinds")],
            ));
        }
        check_projection(
            format,
            self.focus.is_some(),
            self.find.len(),
            self.sections.len(),
            self.outline,
            self.metadata_only,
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
            raw_available: false,
            format,
            scope: text.scope,
            reveal: text.reveal,
            include_images: !text.no_images,
            include_links: !text.no_links,
            max_entries: None,
            max_bytes: self.max_bytes.map(ByteCount::as_usize),
            condense_focus_misses: false,
            focus: self.focus.map(NonblankString::into_string),
            find: FindTerms::new(self.find.into_iter().map(NonblankString::into_string)),
            sections: self
                .sections
                .into_iter()
                .map(NonblankString::into_string)
                .collect(),
            resource_kinds: self.resource_kinds,
            outline: self.outline,
            offset: usize::try_from(offset).unwrap_or(usize::MAX),
            cut_line_bytes: 0,
        }
    }
}

const _: () = assert!(
    MAX_SECTION_SELECTORS == 16,
    "update the selector-count message"
);
const _: () = assert!(MAX_FIND_TERMS == 8, "update the phrase-count message");
const _: () = assert!(RESOURCE_KIND_COUNT == 6, "update the kind-count message");

/// Projection and slicing rules shared by every operation that delivers a document.
pub(crate) fn check_projection(
    format: OutputFormat,
    has_focus: bool,
    find_count: usize,
    section_count: usize,
    outline: bool,
    metadata_only: bool,
    offset: u64,
) -> Result<(), ArgumentError> {
    let focus = || Parameter::named("focus");
    let find = || Parameter::named("find");
    let sections = || Parameter::named("sections");
    let outline_parameter = || Parameter::named("outline");
    let offset_parameter = || Parameter::named("offset");
    let metadata = || Parameter::named("metadata_only");
    let markdown = || Parameter::set_to("format", "markdown");
    let excluded = |first: Parameter, second: Parameter| {
        Err(ArgumentError::rule(
            "{0} cannot be combined with {1}",
            [first, second],
        ))
    };
    let has_find = find_count > 0;
    let has_sections = section_count > 0;
    let has_offset = offset > 0;
    if section_count > MAX_SECTION_SELECTORS {
        return Err(ArgumentError::rule(
            "{0} accepts at most 16 selectors",
            [sections()],
        ));
    }
    if find_count > MAX_FIND_TERMS {
        return Err(ArgumentError::rule(
            "{0} accepts at most 8 phrases",
            [find()],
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
    if has_find && !matches!(format, OutputFormat::Markdown | OutputFormat::Text) {
        return Err(ArgumentError::rule(
            "{0} requires {1} or {2}",
            [find(), markdown(), Parameter::set_to("format", "text")],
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
    if outline && has_find {
        return excluded(outline_parameter(), find());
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
    if has_sections && has_find {
        return excluded(sections(), find());
    }
    if has_offset && has_focus {
        return excluded(offset_parameter(), focus());
    }
    if has_offset && has_find {
        return excluded(offset_parameter(), find());
    }
    if has_find && has_focus {
        return excluded(find(), focus());
    }
    if has_find && metadata_only {
        return excluded(find(), metadata());
    }
    Ok(())
}
