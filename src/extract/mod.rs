pub mod charset;
mod cmark;
pub mod data;
pub mod dom;
pub(crate) mod edition;
mod exceptions;
pub mod feed;
pub mod fields;
mod find;
pub mod focus;
pub mod fragment;
mod html_markdown;
pub mod html_tree;
mod json;
pub mod markdown;
pub mod native_markdown;
mod openapi;
pub mod pdf;
mod pdf_cmaps;
mod pdf_engine;
pub(crate) mod relationships;
pub mod resources;
pub(crate) mod spa_api;
pub mod structure;
pub mod structure_view;
pub mod transcript;
pub mod ui_gates;
pub mod url;
pub(crate) mod xml;
mod yaml;
pub mod youtube;

pub use charset::{decode_text_bytes, decode_text_bytes_cow, decode_text_bytes_with_status};
pub(crate) use dom::is_pdf_viewer;
pub use dom::ParsedHtml;
pub use fields::{parse_fields_arg, FieldPath, MAX_FIELD_SELECTORS, MAX_VIEW_NODE_VISITS};
pub use find::{
    format_find_cue, FindCaution, FindMatch, FindResult, FindTerm, FindTerms, MAX_FIND_TERMS,
};
pub use focus::{
    extract_outline, format_sections_cue, OutlineResult, PreSliceSections, SECTIONS_CUE_MIN_BYTES,
};
pub use fragment::{format_fragment_cue, parse_url_fragment, FragmentParse, FragmentTarget};
pub use markdown::truncate_markdown;
pub use resources::{
    format_resource_manifest_markdown, resource_identifier, ResourceDescriptor, ResourceKind,
    ResourceSalience, RESOURCE_KIND_COUNT,
};
pub use ui_gates::{
    format_ui_gates_cue, format_ui_gates_cue_with_details, reconcile_revealed_gates,
    ui_gate_identifier, InDomRescue, UiGateDescriptor, UiGateKind, UiGatePresence,
};

use crate::surface::{ArgumentError, Parameter, Surface};
use anyhow::Result;

pub(crate) const TRUNCATED_SUFFIX: &str = "\n\n[... truncated]";

pub const EXTRACTOR_EPOCH: u32 = 11;

pub fn current_extractor_version() -> String {
    format!("pleb-extract-e{EXTRACTOR_EPOCH}")
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CanonicalExtractOptions {
    pub format: OutputFormat,
    pub scope: ExtractionScope,
    pub reveal: RevealPolicy,
    pub include_images: bool,
    pub include_links: bool,
    pub append_resources_manifest: bool,
}

impl CanonicalExtractOptions {
    /// The options every new snapshot is projected with. `auto` reads only the
    /// stored bytes, so the projection replays offline.
    pub const fn canonical() -> Self {
        Self {
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            reveal: RevealPolicy::Auto,
            include_images: true,
            include_links: true,
            append_resources_manifest: false,
        }
    }

    pub fn to_extract_options(&self) -> ExtractOptions {
        ExtractOptions {
            format: self.format,
            scope: self.scope,
            reveal: self.reveal,
            include_images: self.include_images,
            include_links: self.include_links,
            ..ExtractOptions::default()
        }
    }
}

/// Delivered document format.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    #[default]
    Markdown,
    Html,
    Text,
}

/// Extraction scope: how much of the page counts as document content.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionScope {
    #[default]
    Clean,
    Article,
    Full,
}

impl ExtractionScope {
    /// Canonical lowercase name matching CLI/JSON contracts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Article => "article",
            Self::Full => "full",
        }
    }
}

/// Hidden-panel reveal policy.
///
/// Browser renders click matching controls before capture; every path then rescues
/// matching panels already present in the captured DOM without clicking.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RevealPolicy {
    /// Disclosures in the DOM, only when they hold most of the page's text. Never clicks.
    #[default]
    Auto,
    /// Keep hidden and collapsed panels pruned.
    None,
    /// In-landmark `[role="tabpanel"]` tabs.
    Tabs,
    /// Collapsed disclosures with explicit targets or an unambiguous hidden sibling.
    Disclosures,
    /// Tabs and disclosures.
    All,
}

impl RevealPolicy {
    /// Canonical lowercase token shared with CEF `v6-meta` and the CLI and MCP contracts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Tabs => "tabs",
            Self::Disclosures => "disclosures",
            Self::All => "all",
        }
    }

    /// Whether paired in-landmark tabpanels are revealed.
    pub const fn reveals_tabs(self) -> bool {
        matches!(self, Self::Tabs | Self::All)
    }

    /// Whether paired in-landmark disclosures are revealed.
    pub const fn reveals_disclosures(self) -> bool {
        matches!(self, Self::Disclosures | Self::All)
    }

    /// Whether the caller named panels to reveal. Only a named request drives a browser.
    pub const fn is_explicit(self) -> bool {
        matches!(self, Self::Tabs | Self::Disclosures | Self::All)
    }

    /// The policy a browser render acts on. `auto` rescues statically and never clicks.
    pub const fn browser(self) -> Self {
        if self.is_explicit() {
            self
        } else {
            Self::None
        }
    }
}

/// Recovery actions supported by the caller. Choose hints before byte
/// fitting so a short reply can never expose a disallowed operation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SourceAccess {
    ScopeOnly,
    #[default]
    Formats,
    OriginalBytes,
}

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub source_access: SourceAccess,
    pub structure: Option<structure_view::StructureSelection>,
    pub format: OutputFormat,
    pub scope: ExtractionScope,
    pub reveal: RevealPolicy,
    pub include_images: bool,
    pub include_links: bool,
    pub max_bytes: Option<usize>,
    pub max_entries: Option<usize>,
    pub focus: Option<String>,
    /// Whole-document exact case-insensitive phrase search.
    pub find: Option<FindTerms>,
    /// Crawls keep page metadata but omit unrelated body text.
    pub condense_focus_misses: bool,
    pub sections: Vec<String>,
    pub resource_kinds: Vec<ResourceKind>,
    pub outline: bool,
    pub offset: usize,
    /// Validated URL fragment target for bounded Markdown window-starts (`docs/89` Track 1).
    pub fragment: Option<FragmentTarget>,
    /// True when the input URL carried a non-landmark fragment that failed validation.
    pub fragment_rejected: bool,
    /// CLI-only JSON field-path projection (`--fields`, `docs/89` Track 2).
    pub fields: Vec<FieldPath>,
    /// Bytes of `max_bytes` that a cut page leaves free for a line the caller adds.
    pub cut_line_bytes: usize,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            source_access: SourceAccess::default(),
            structure: None,
            format: OutputFormat::Markdown,
            scope: ExtractionScope::Clean,
            reveal: RevealPolicy::default(),
            include_images: true,
            include_links: true,
            max_bytes: None,
            max_entries: None,
            focus: None,
            find: None,
            condense_focus_misses: false,
            sections: Vec::new(),
            resource_kinds: Vec::new(),
            outline: false,
            offset: 0,
            fragment: None,
            fragment_rejected: false,
            fields: Vec::new(),
            cut_line_bytes: 0,
        }
    }
}

impl ExtractOptions {
    /// Checks the projection and slicing rules that shared CLI/MCP argument validation enforces.
    pub(crate) fn validate_projection(&self) -> std::result::Result<(), ArgumentError> {
        if self.structure.is_some() {
            check_structure(
                self.format,
                self.focus.is_some(),
                self.find.is_some(),
                !self.sections.is_empty(),
                self.outline,
                false,
                self.offset as u64,
            )?;
        }
        check_projection(
            self.format,
            self.focus.is_some(),
            self.find.as_ref().map_or(0, FindTerms::count),
            self.sections.len(),
            self.outline,
            false,
            self.offset as u64,
        )
    }

    pub fn has_projection_or_slice(&self) -> bool {
        self.max_bytes.is_some() || self.has_selection_or_offset()
    }

    pub(crate) fn has_selection_or_offset(&self) -> bool {
        self.structure.is_some()
            || self.focus.is_some()
            || self.find.is_some()
            || !self.sections.is_empty()
            || self.outline
            || self.offset > 0
            || self.fragment.is_some()
            || self.fragment_rejected
            || !self.fields.is_empty()
    }

    /// True when automatic URL-fragment window-starting is permitted (`docs/89` §4.1).
    pub fn fragment_window_eligible(&self) -> bool {
        self.format == OutputFormat::Markdown
            && matches!(
                self.scope,
                ExtractionScope::Clean | ExtractionScope::Article
            )
            && self.max_bytes.is_some()
            && self.structure.is_none()
            && self.focus.is_none()
            && self.find.is_none()
            && self.sections.is_empty()
            && !self.outline
            && self.offset == 0
            && self.fields.is_empty()
    }

    fn shows_sections_cue(&self) -> bool {
        self.structure.is_none()
            && self.format == OutputFormat::Markdown
            && !self.outline
            && self.sections.is_empty()
            && self.focus.is_none()
            && self.find.is_none()
    }

    pub fn sections_cue(
        &self,
        summary: Option<&PreSliceSections>,
        content: &str,
        surface: Surface,
    ) -> Option<String> {
        if !self.shows_sections_cue() {
            return None;
        }
        PreSliceSections::format_or_scan(summary, content, surface)
    }

    pub fn without_projection_or_slice(&self) -> Self {
        Self {
            structure: None,
            max_bytes: None,
            focus: None,
            find: None,
            sections: Vec::new(),
            outline: false,
            offset: 0,
            fragment: None,
            fragment_rejected: false,
            fields: Vec::new(),
            ..self.clone()
        }
    }
}

/// Coordinate adjustment introduced when reopening a fenced code block rewrites
/// its interior closing fence (positions relative to `start_offset` in the source
/// and relative to `prefix_bytes` in the displayed output).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SliceRewrite {
    pub orig_body_len: usize,
    pub rw_close_end: usize,
    pub orig_tail_rel: usize,
    pub rw_tail_rel: usize,
}

impl SliceRewrite {
    fn map_pos(self, pos: usize, is_resume: bool) -> usize {
        if pos <= self.orig_body_len {
            pos
        } else if pos >= self.rw_tail_rel {
            self.orig_tail_rel.saturating_add(pos - self.rw_tail_rel)
        } else if is_resume {
            if pos >= self.rw_close_end {
                self.orig_tail_rel
            } else {
                self.orig_body_len
            }
        } else {
            self.orig_body_len
                + (pos - self.orig_body_len)
                    .min(self.orig_tail_rel.saturating_sub(self.orig_body_len))
        }
    }
}

/// Source-document byte origin for a projected or sliced output body.
/// Preserves the effective starting offset (after UTF-8 boundary and fence alignment),
/// the length of any synthetic prefix (such as a reopened Markdown code fence), and
/// any interior closing-fence rewrite so downstream formatters can compute exact
/// continuation offsets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SliceOrigin {
    pub start_offset: usize,
    pub prefix_bytes: usize,
    /// Exact number of original source bytes contained in `content` immediately
    /// following `prefix_bytes` (excluding any synthetic truncation suffix).
    pub source_bytes: usize,
    /// Length of the whole text that offsets count into. `0` when it is not known.
    pub total_bytes: usize,
    /// Present when reopening a fenced code block rewrote its interior closing fence.
    pub interior_rewrite: Option<SliceRewrite>,
}

impl SliceOrigin {
    /// Convert a byte offset within the displayed slice into the corresponding
    /// resume offset in the original source document.
    pub fn source_offset_for_displayed(&self, displayed_bytes: usize) -> usize {
        if self.source_bytes == 0 {
            return self.start_offset;
        }
        let rel = displayed_bytes.saturating_sub(self.prefix_bytes);
        let progress = match self.interior_rewrite {
            Some(rw) => {
                let mapped = rw.map_pos(rel, true);
                let max_progress = if rel >= rw.rw_close_end {
                    self.source_bytes.max(rw.orig_tail_rel)
                } else {
                    self.source_bytes
                };
                mapped.min(max_progress)
            }
            None => rel.min(self.source_bytes),
        };
        self.start_offset.saturating_add(progress)
    }

    /// Upper bound in displayed bytes corresponding to `prefix_bytes` plus the
    /// delivered source bytes (excluding any synthetic truncation suffix).
    pub(crate) fn displayed_source_limit(&self) -> usize {
        let body = match self.interior_rewrite {
            Some(rw) if self.source_bytes >= rw.orig_tail_rel => rw
                .rw_tail_rel
                .saturating_add(self.source_bytes - rw.orig_tail_rel),
            _ => self.source_bytes,
        };
        self.prefix_bytes.saturating_add(body)
    }
}

pub const MAX_SECTION_SELECTORS: usize = 16;

const _: () = assert!(
    MAX_SECTION_SELECTORS == 16,
    "update the selector-count message"
);
const _: () = assert!(MAX_FIND_TERMS == 16, "update the phrase-count message");

/// Projection and slicing rules shared by every operation that delivers a document.
pub(crate) fn check_structure(
    format: OutputFormat,
    focus: bool,
    find: bool,
    sections: bool,
    outline: bool,
    metadata_only: bool,
    offset: u64,
) -> std::result::Result<(), ArgumentError> {
    if format != OutputFormat::Markdown {
        return Err(ArgumentError::rule(
            "{0} requires {1}",
            [
                Parameter::named("structure"),
                Parameter::set_to("format", "markdown"),
            ],
        ));
    }
    for (active, name) in [
        (focus, "focus"),
        (find, "find"),
        (sections, "sections"),
        (outline, "outline"),
        (metadata_only, "metadata_only"),
        (offset > 0, "offset"),
    ] {
        if active {
            return Err(ArgumentError::rule(
                "{0} cannot be combined with {1}",
                [Parameter::named("structure"), Parameter::named(name)],
            ));
        }
    }
    Ok(())
}

pub(crate) fn check_projection(
    format: OutputFormat,
    has_focus: bool,
    find_count: usize,
    section_count: usize,
    outline: bool,
    metadata_only: bool,
    offset: u64,
) -> std::result::Result<(), ArgumentError> {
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
            "{0} accepts at most 16 phrases",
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

#[derive(
    Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, schemars::JsonSchema,
)]
pub struct SectionMatch {
    pub selector: String,
    pub matched: bool,
    pub content_bytes: usize,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Ranges of selected source bytes in the rendered union, for downstream wire cuts.
    #[doc(hidden)]
    #[serde(skip)]
    pub delivered_ranges: Vec<std::ops::Range<usize>>,
}

impl SectionMatch {
    pub(crate) fn retain_prefix(&mut self, end: usize) {
        let delivered = self
            .delivered_ranges
            .iter()
            .map(|range| end.min(range.end).saturating_sub(range.start))
            .sum();
        self.truncated |= delivered < self.content_bytes;
        self.content_bytes = delivered;
    }
}

/// End in rendered bytes and corresponding restart position in --offset coordinates.
#[derive(Debug, Clone, Copy)]
pub struct FeedBoundary {
    pub end: usize,
    pub next_offset: Option<usize>,
}

/// A ranking signal for the selected excerpt, independent of source completeness.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FocusOutcome {
    Ranked,
    MissingLiteral,
    NoMatch,
}

/// Authoritative upstream context known before executing projection or emitting
/// any user-visible warnings, absence certificates, or excerpts.
#[derive(Debug, Clone)]
pub(crate) struct ProjectionContext {
    pub(crate) acquisition_complete: bool,
    pub(crate) acquisition_digest: Option<String>,
    pub(crate) authenticated: bool,
    pub(crate) append_resources_manifest: bool,
}

impl Default for ProjectionContext {
    fn default() -> Self {
        Self {
            acquisition_complete: true,
            acquisition_digest: None,
            authenticated: false,
            append_resources_manifest: false,
        }
    }
}

impl ProjectionContext {
    pub(crate) fn local(append_resources_manifest: bool, authenticated: bool) -> Self {
        Self {
            append_resources_manifest,
            authenticated,
            ..Self::default()
        }
    }

    pub(crate) fn acquired(
        acquisition_complete: bool,
        acquisition_digest: Option<String>,
        authenticated: bool,
        append_resources_manifest: bool,
    ) -> Self {
        Self {
            acquisition_complete,
            acquisition_digest,
            authenticated,
            append_resources_manifest,
        }
    }
}

/// Validated single selection executed against a prepared document.
#[derive(Debug, Clone, Copy)]
enum Selection<'a> {
    Body,
    Outline,
    Section(&'a str),
    Sections(&'a [String]),
    Focus,
    Find(&'a FindTerms),
}

impl<'a> Selection<'a> {
    fn from_options(options: &'a ExtractOptions) -> Self {
        if let Some(terms) = options.find.as_ref() {
            Self::Find(terms)
        } else if options.focus.is_some() {
            Self::Focus
        } else if options.outline && options.format == OutputFormat::Markdown {
            Self::Outline
        } else {
            match options.sections.as_slice() {
                [] => Self::Body,
                [selector] => Self::Section(selector.as_str()),
                selectors => Self::Sections(selectors),
            }
        }
    }
}

bitflags::bitflags! {
    /// Structured ledger of source-fidelity losses incurred during acquisition or extraction.
    /// Any non-empty flag set invalidates `--find` absence certification and whole-document
    /// `--focus` absence claims even when `truncated` is `false`.
    ///
    /// Bit positions are persisted in durable `SnapshotRecord.completeness_flags` (`Option<u32>`)
    /// and hashed into `structure_digest`. Never reuse or renumber assigned bits:
    /// - `1 << 16`: `PAYWALL_TRUNCATED` (`docs/82` W1)
    /// - `1 << 17`: reserved for future partial-hydration completeness (`docs/81` W1a)
    /// - `1 << 18`: `ALTERNATE_SUBSET` (`docs/89` Wave 0 — partial alternate representation such as feed rewrite or escalated metadata API)
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct CompletenessFlags: u32 {
        const UPSTREAM_CLIPPED   = 1 << 0;
        const REVEAL_CAPPED      = 1 << 1;
        const MALFORMED_RECORD   = 1 << 2;
        const ALTERNATE_OMITTED  = 1 << 3;
        const LOSSY_DECODE       = 1 << 4;
        const ROW_CAP_TRUNCATED  = 1 << 5;
        const SCANNED_PDF_PAGES  = 1 << 6;
        const INCOMPLETE_SHELL   = 1 << 7;
        const TRANSCRIPT_OMITTED = 1 << 8;
        const EXCERPT_CLIPPED    = 1 << 9;
        const STILL_LOADING      = 1 << 10;
        const SVG_LABELS_CAPPED  = 1 << 11;
        const SHADOW_ROOTS_CAPPED = 1 << 12;
        const URLS_OMITTED       = 1 << 13;
        const TABLES_CLIPPED     = 1 << 14;
        const MATH_OMITTED       = 1 << 15;
        const PAYWALL_TRUNCATED  = 1 << 16;
        const ALTERNATE_SUBSET   = 1 << 18;
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExtractedDocument {
    /// A standalone graphic carries an action hint specific to its caller.
    #[doc(hidden)]
    pub includes_svg_guidance: bool,
    /// Source relationships before focus, literal search, or byte slicing.
    #[doc(hidden)]
    pub structure: Option<structure::DocumentStructure>,
    /// Requested, fully fitted relationships only. Never duplicate the full index on the wire.
    pub structure_view: Option<structure_view::StructureView>,
    pub focus_outcome: Option<FocusOutcome>,
    /// Exact selector for an omitted literal or the sole child of a title-only hit.
    pub focus_section: Option<String>,
    pub find_result: Option<FindResult>,
    /// `--find` terms the page source holds outside the extracted text.
    #[doc(hidden)]
    pub find_elsewhere: Vec<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub published_date: Option<String>,
    pub content: String,
    pub truncated: bool,
    /// Structured ledger of source-fidelity losses (excerpted feed bodies, failed/scanned
    /// PDF pages, lossy charset decoding, capped reveals, etc.) even when `truncated` is `false`.
    #[doc(hidden)]
    pub completeness: CompletenessFlags,
    pub next_offset: Option<usize>,
    /// Complete rendered feed part boundaries, for subsequent wire cuts.
    pub feed_ends: Option<Vec<crate::extract::FeedBoundary>>,
    /// Captions can have untimed continuation lines between timestamp anchors.
    pub transcript: bool,
    pub slice_origin: SliceOrigin,
    pub pre_slice_sections: Option<PreSliceSections>,
    /// SHA-256 digest of the complete pre-slice extracted text (for honest history change timelines).
    #[doc(hidden)]
    pub projected_text_sha256: Option<String>,
    /// Up to 24 ATX Markdown headings captured before focus/find/section/offset slicing.
    #[doc(hidden)]
    pub pre_slice_headings: Vec<String>,
    pub warning: Option<String>,
    pub fragment_matched: Option<String>,
    pub omitted_fields: Vec<String>,
    pub resources: Vec<ResourceDescriptor>,
    pub section_matches: Vec<SectionMatch>,
    pub ui_gates: Vec<UiGateDescriptor>,
}

/// Format optional document provenance (`Published: ... | Author: ...`) as a single
/// compact header line shared across CLI `stderr` and MCP text headers.
pub fn format_provenance_line(
    published_date: Option<&str>,
    author: Option<&str>,
) -> Option<String> {
    match (published_date, author) {
        (Some(date), Some(author)) => Some(format!("Published: {date} | Author: {author}")),
        (Some(date), None) => Some(format!("Published: {date}")),
        (None, Some(author)) => Some(format!("Author: {author}")),
        (None, None) => None,
    }
}

impl ExtractedDocument {
    fn advise_tables(&mut self, options: &ExtractOptions, original: Option<&str>) {
        if options.format != OutputFormat::Markdown || self.structure_view.is_some() {
            return;
        }
        let Some(index) = self.structure.as_ref() else {
            return;
        };
        let needs_context = match Selection::from_options(options) {
            Selection::Outline => return,
            Selection::Body => {
                let slice = self.slice_origin;
                index.needs_table_context(
                    slice.start_offset..slice.start_offset.saturating_add(slice.source_bytes),
                )
            }
            _ => original.is_some_and(|full| index.excerpt_needs_context(full, &self.content)),
        };
        if needs_context || index.has_unindexed_rows(&self.content) {
            self.advise(structure::TABLE_ADVISORY);
        }
    }

    const ADVICE_SEPARATOR: &str = "; ";

    fn advise(&mut self, detail: &str) {
        let warning = self.warning.get_or_insert_default();
        if !warning.is_empty() {
            warning.push_str(Self::ADVICE_SEPARATOR);
        }
        warning.push_str(detail);
    }

    /// Returns `true` when any source-fidelity loss flag has been recorded.
    pub fn is_source_incomplete(&self) -> bool {
        !self.completeness.is_empty()
    }

    pub(crate) fn note_expansion_limits(&mut self, urls: bool, tables: bool) {
        for (omitted, flag, detail) in [
            (
                urls,
                CompletenessFlags::URLS_OMITTED,
                "link destinations omitted at URL expansion limit",
            ),
            (
                tables,
                CompletenessFlags::TABLES_CLIPPED,
                "table content omitted at expansion limit",
            ),
        ] {
            if omitted && !self.completeness.contains(flag) {
                self.mark_incomplete(flag);
                self.advise(detail);
            }
        }
    }

    /// Record one or more source-fidelity loss flags into the completeness ledger.
    pub fn mark_incomplete(&mut self, flags: CompletenessFlags) {
        self.completeness |= flags;
    }

    /// Conditionally record completeness flags when `cond` holds.
    pub fn mark_incomplete_if(&mut self, cond: bool, flags: CompletenessFlags) {
        if cond {
            self.completeness |= flags;
        }
    }

    pub(crate) fn filter_resources(&mut self, kinds: &[ResourceKind]) {
        if !kinds.is_empty() {
            self.resources
                .retain(|resource| kinds.contains(&resource.kind));
        }
    }

    pub(crate) fn plain(title: Option<String>, content: String, truncated: bool) -> Self {
        Self {
            title,
            content,
            truncated,
            ..Self::default()
        }
    }

    pub(crate) fn with_warning(mut self, warning: Option<String>) -> Self {
        self.warning = warning;
        self
    }
}

pub fn format_page_section(
    index: usize,
    total: usize,
    title: Option<&str>,
    url: &str,
    content: &str,
) -> String {
    let title = title.unwrap_or("Untitled");
    format!(
        "\n---\n## [{}/{}] {}\n**URL:** {}\n\n{}\n",
        index, total, title, url, content
    )
}

pub fn wrap_raw_code_document(
    filename: &str,
    code: &str,
    language: Option<&str>,
    options: &ExtractOptions,
) -> anyhow::Result<ExtractedDocument> {
    debug_assert!(
        options.validate_projection().is_ok(),
        "unvalidated projection"
    );
    Ok(raw_code_draft(filename, code, language, options).finalize(options, false))
}

pub(crate) fn raw_code_draft(
    filename: &str,
    code: &str,
    language: Option<&str>,
    options: &ExtractOptions,
) -> ExtractedDocumentDraft {
    let mut code = code.to_string();
    if strips_concealed_unicode(options) {
        strip_concealed_unicode(&mut code);
    }
    let mut resolved_fragment = None;
    let mut fragment_miss_warning = None;
    let raw = if options.format == OutputFormat::Markdown {
        let fence = "`".repeat((longest_backtick_run(&code) + 1).max(3));
        let lang = language.unwrap_or("");
        let trimmed_code = code.trim_end_matches('\n');
        let header = format!("# {filename}\n\n{fence}{lang}\n");
        let code_start = header.len();
        let code_end = code_start + trimmed_code.len();
        let full = format!("{header}{trimmed_code}\n{fence}");
        if options.fragment_window_eligible() {
            if let Some(target @ FragmentTarget::SourceLines { start, .. }) =
                options.fragment.as_ref()
            {
                if let Some(offset) =
                    fragment::find_source_line_offset(&full, code_start, code_end, *start)
                {
                    let start_offset = if offset == code_start { 0 } else { offset };
                    resolved_fragment = Some(fragment::ResolvedFragment {
                        label: target.label(),
                        start_offset,
                        allow_heading_context: false,
                    });
                } else {
                    fragment_miss_warning = Some(
                        "Requested source line range is out of range; returning document from start."
                            .to_string(),
                    );
                }
            }
        }
        full
    } else {
        code
    };
    let mut draft = ExtractedDocumentDraft::from(ExtractedDocument::plain(
        Some(filename.to_string()),
        raw,
        false,
    ));
    draft.resolved_fragment = resolved_fragment;
    draft.fragment_miss_warning = fragment_miss_warning;
    draft
}

pub(crate) fn longest_backtick_run(s: &str) -> usize {
    let mut best = 0usize;
    let mut current = 0usize;
    for b in s.bytes() {
        if b == b'`' {
            current += 1;
            if current > best {
                best = current;
            }
        } else {
            current = 0;
        }
    }
    best
}

pub(super) fn format_markdown_inline_code(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let normalized: std::borrow::Cow<'_, str> = if s.contains(['\r', '\n']) {
        let mut out = String::with_capacity(s.len());
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i..].starts_with(b"  \r\n") {
                out.push(' ');
                i += 4;
            } else if bytes[i..].starts_with(b"  \n") {
                out.push(' ');
                i += 3;
            } else if bytes[i..].starts_with(b"\r\n") {
                out.push(' ');
                i += 2;
            } else if matches!(bytes[i], b'\r' | b'\n') {
                out.push(' ');
                i += 1;
            } else {
                let start = i;
                i += 1;
                while i < bytes.len() && !matches!(bytes[i], b' ' | b'\r' | b'\n') {
                    i += 1;
                }
                out.push_str(&s[start..i]);
            }
        }
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(s)
    };
    let code = normalized.as_ref();
    let delim = "`".repeat(longest_backtick_run(code) + 1);
    let needs_pad = code.starts_with('`')
        || code.ends_with('`')
        || (code.starts_with(' ') && code.ends_with(' ') && code.bytes().any(|b| b != b' '));
    if needs_pad {
        format!("{delim} {code} {delim}")
    } else {
        format!("{delim}{code}{delim}")
    }
}

pub(crate) fn effective_data_format(
    mime: Option<&str>,
    page_url: &::url::Url,
    body: &[u8],
) -> Option<data::DataFormat> {
    if let Some(fmt) = data::detect_data_format(mime) {
        return Some(fmt);
    }
    if mime == Some("text/plain") {
        let path = page_url.path().trim_end_matches('/').as_bytes();
        if matches!(body.trim_ascii_start().first(), Some(b'{' | b'[')) {
            if ends_with_ascii_ignore_case(path, b".json") {
                return Some(data::DataFormat::Json);
            }
            if ends_with_ascii_ignore_case(path, b".ndjson")
                || ends_with_ascii_ignore_case(path, b".jsonl")
            {
                return Some(data::DataFormat::Ndjson);
            }
        }
        if ends_with_ascii_ignore_case(path, b".csv") {
            return Some(data::DataFormat::Csv);
        }
        if ends_with_ascii_ignore_case(path, b".tsv") {
            return Some(data::DataFormat::Tsv);
        }
    }
    None
}

pub fn extract_document_bytes(
    body: &[u8],
    page_url: &::url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocument> {
    Ok(
        extract_document_bytes_draft(body, page_url, content_type, options)?
            .finalize(options, false),
    )
}

pub(crate) fn extract_document_bytes_draft(
    body: &[u8],
    page_url: &::url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocumentDraft> {
    let extract = |decoded: &str| {
        extract_document_core(decoded, None, page_url, page_url, content_type, options)
    };
    let mime = extract_mime(content_type);
    let oversized_data = (body.len() > data::MAX_DATA_EXTRACT_BYTES)
        .then(|| effective_data_format(mime.as_deref(), page_url, body))
        .flatten()
        .filter(|&fmt| {
            !(fmt == data::DataFormat::Json
                && mime.as_deref() == Some("application/json")
                && body
                    .windows(b"jsonfeed.org/version/1".len())
                    .any(|w| w == b"jsonfeed.org/version/1"))
        });
    let slice = if oversized_data.is_some() {
        &body[..data::MAX_DATA_EXTRACT_BYTES]
    } else {
        body
    };
    let (decoded, lossy_decode) = decode_text_bytes_with_status(slice, content_type);
    let mut draft = if let Some(data_format) = oversized_data {
        debug_assert!(
            options.validate_projection().is_ok(),
            "unvalidated projection"
        );
        data::extract_structured_data_draft_with_clip(&decoded, data_format, options, true)
    } else {
        extract(&decoded)?
    };
    draft
        .document
        .mark_incomplete_if(lossy_decode, CompletenessFlags::LOSSY_DECODE);
    if let Some(data_format) = oversized_data {
        let doc = &mut draft.document;
        doc.truncated = true;
        doc.mark_incomplete(CompletenessFlags::UPSTREAM_CLIPPED);
        let size_warning = data::DataWarningKind::InputTooLarge.message(data_format);
        doc.warning = Some(match doc.warning.take() {
            Some(prev) if prev.contains(&size_warning) => prev,
            Some(prev) => format!("{size_warning}; {prev}"),
            None => size_warning,
        });
    }
    Ok(draft)
}

pub fn extract_document(
    body: &str,
    page_url: &::url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocument> {
    extract_document_parsed(body, None, page_url, content_type, options)
}

pub fn is_concealed_unicode(c: char) -> bool {
    matches!(
        c,
        '\u{E0000}'..='\u{E007F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub(crate) fn is_stripped_control(ch: char) -> bool {
    ch < '\x20'
        || ch == '\x7f'
        || is_concealed_unicode(ch)
        || matches!(ch, '\u{061C}' | '\u{200E}'..='\u{200F}')
}

/// Strips control and bidi characters, collapses whitespace runs to single spaces, and caps
/// the result at `max_bytes` on a character boundary.
pub(crate) fn sanitize_collapsed_text(raw: &str, max_bytes: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if is_stripped_control(ch) {
            if matches!(ch, '\t' | '\n' | '\r') && !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(ch);
    }
    if cleaned.len() <= max_bytes {
        return cleaned;
    }
    let end = floor_char_boundary(&cleaned, max_bytes);
    cleaned[..end].trim_end().to_string()
}

const MAX_CSI_SEQUENCE_BYTES: usize = 256;
const MAX_STRING_SEQUENCE_BYTES: usize = 4096;

#[inline]
fn is_disallowed_terminal_control(c: char) -> bool {
    let code = c as u32;
    (code < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
        || code == 0x7F
        || (0x80..=0x9F).contains(&code)
}

fn find_csi_end(bytes: &[u8], start: usize) -> Option<usize> {
    let limit = bytes
        .len()
        .min(start.saturating_add(MAX_CSI_SEQUENCE_BYTES));
    let mut i = start;
    while i < limit && (0x30..=0x3F).contains(&bytes[i]) {
        i += 1;
    }
    while i < limit && (0x20..=0x2F).contains(&bytes[i]) {
        i += 1;
    }
    if i < limit && (0x40..=0x7E).contains(&bytes[i]) {
        Some(i + 1)
    } else {
        None
    }
}

fn find_string_sequence_end(bytes: &[u8], start: usize, allow_bel: bool) -> Option<usize> {
    let limit = bytes
        .len()
        .min(start.saturating_add(MAX_STRING_SEQUENCE_BYTES));
    let mut i = start;
    while i < limit {
        match bytes[i] {
            0x07 if allow_bel => return Some(i + 1),
            0x1B if i + 1 < limit && bytes[i + 1] == b'\\' => return Some(i + 2),
            0xC2 if i + 1 < limit && bytes[i + 1] == 0x9C => return Some(i + 2),
            _ => i += 1,
        }
    }
    None
}

fn find_esc_sequence_end(bytes: &[u8], esc_idx: usize) -> usize {
    let next = esc_idx + 1;
    let Some(&b) = bytes.get(next) else {
        return next;
    };
    match b {
        b'[' => find_csi_end(bytes, next + 1).unwrap_or(next + 1),
        b']' => find_string_sequence_end(bytes, next + 1, true).unwrap_or(next + 1),
        b'P' | b'X' | b'^' | b'_' => {
            find_string_sequence_end(bytes, next + 1, false).unwrap_or(next + 1)
        }
        0x20..=0x2F => {
            let limit = bytes.len().min(next.saturating_add(16));
            let mut i = next;
            while i < limit && (0x20..=0x2F).contains(&bytes[i]) {
                i += 1;
            }
            if i < limit && (0x30..=0x7E).contains(&bytes[i]) {
                i + 1
            } else {
                next
            }
        }
        b'7' | b'8' | b'=' | b'>' | b'D' | b'E' | b'H' | b'M' | b'N' | b'O' | b'c' | b'\\'
        | b'~' | b'}' | b'|' | b'n' | b'o' => next + 1,
        _ => next,
    }
}

/// Policy for bare (non-escape-sequence) control characters outside `\t`, `\n`, `\r`, and NEL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BareControlMode {
    /// Drop bare C0, DEL, and C1 control characters.
    Drop,
    /// Replace every bare C0, DEL, lone ESC, or C1 control character with `' '`.
    Space,
    /// Replace whitespace/separator C0 controls (`\x0b`, `\x0c`, `\x1c..=\x1f`) with `' '`
    /// while dropping NUL, BEL, ESC, DEL, and other C0/C1 controls (data-cell semantics).
    WsSpace,
}

fn strip_escapes_and_controls_impl(
    input: &str,
    strip_concealed: bool,
    single_line: bool,
    normalize_cr: bool,
    bare_control: BareControlMode,
) -> std::borrow::Cow<'_, str> {
    let needs_work = input.chars().any(|c| {
        is_disallowed_terminal_control(c)
            || (strip_concealed && is_concealed_unicode(c))
            || (single_line && matches!(c, '\t' | '\n' | '\r'))
            || (normalize_cr && c == '\r')
    });
    if !needs_work {
        return std::borrow::Cow::Borrowed(input);
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B {
            let end = find_esc_sequence_end(bytes, i);
            if bare_control == BareControlMode::Space && end == i + 1 {
                out.push(' ');
            }
            i = end;
            continue;
        }
        if b < 0x80 {
            if b == b'\r' {
                if !single_line {
                    if normalize_cr {
                        if bytes.get(i + 1) == Some(&b'\n') {
                            out.push('\n');
                            i += 2;
                            continue;
                        }
                        out.push('\n');
                    } else {
                        out.push('\r');
                    }
                }
                i += 1;
                continue;
            }
            if matches!(b, b'\t' | b'\n') {
                if !single_line {
                    out.push(b as char);
                }
                i += 1;
                continue;
            }
            if b >= 0x20 && b != 0x7F {
                out.push(b as char);
            } else if match bare_control {
                BareControlMode::Drop => false,
                BareControlMode::Space => true,
                BareControlMode::WsSpace => matches!(b, 0x0B | 0x0C | 0x1C..=0x1F),
            } {
                out.push(' ');
            }
            i += 1;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        let code = ch as u32;
        match code {
            0x85 => {
                if !single_line {
                    out.push('\n');
                }
                i += ch_len;
            }
            0x9B | 0x9D | 0x90 | 0x98 | 0x9E | 0x9F => {
                let seq_end = match code {
                    0x9B => find_csi_end(bytes, i + ch_len),
                    0x9D => find_string_sequence_end(bytes, i + ch_len, true),
                    _ => find_string_sequence_end(bytes, i + ch_len, false),
                };
                if let Some(end) = seq_end {
                    i = end;
                } else {
                    if bare_control == BareControlMode::Space {
                        out.push(' ');
                    }
                    i += ch_len;
                }
            }
            0x80..=0x9F => {
                if bare_control == BareControlMode::Space {
                    out.push(' ');
                }
                i += ch_len;
            }
            _ => {
                if !(strip_concealed && is_concealed_unicode(ch)) {
                    out.push(ch);
                }
                i += ch_len;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Strip complete ESC/C1 terminal escape sequences (CSI, OSC, DCS, SOS, PM, APC,
/// nF/2-byte ESC) plus residual C0 (except `\t`, `\n`, `\r`), DEL, and C1
/// control characters in place, mapping NEL (`U+0085`) to `\n`.
pub fn strip_terminal_escapes_and_controls(s: &mut String) {
    if let std::borrow::Cow::Owned(cleaned) =
        strip_escapes_and_controls_impl(s, false, false, false, BareControlMode::Drop)
    {
        *s = cleaned;
    }
}

pub(super) fn strip_terminal_escapes_and_controls_cow(
    s: &str,
    mode: BareControlMode,
) -> std::borrow::Cow<'_, str> {
    strip_escapes_and_controls_impl(s, false, false, false, mode)
}

/// Neutralize terminal escape sequences, C0/DEL/C1 controls, and lone `\r`
/// overwrites for multi-line terminal output while leaving plain text untouched.
pub fn sanitize_terminal_text(s: &str) -> std::borrow::Cow<'_, str> {
    strip_escapes_and_controls_impl(s, false, false, true, BareControlMode::Drop)
}

/// Neutralize terminal escape sequences and all control characters (including
/// `\r`, `\n`, `\t`) for single-line stderr cues and diagnostic lines.
pub fn sanitize_terminal_line(s: &str) -> std::borrow::Cow<'_, str> {
    strip_escapes_and_controls_impl(s, false, true, false, BareControlMode::Drop)
}

/// Unconditionally neutralize terminal escapes, C0/DEL/C1 controls, concealed Unicode tags,
/// bidi override/isolate/mark controls (`U+061C`, `U+200E..=U+200F`, `U+202A..=U+202E`,
/// `U+2066..=U+2069`, `U+E0000..=U+E007F`), and line/paragraph separators (`\r`, `\n`, `U+0085`,
/// `U+2028`, `U+2029`) into a single bounded line regardless of TTY state.
pub fn sanitize_untrusted_single_line(raw: &str, max_chars: usize) -> String {
    let stripped =
        strip_escapes_and_controls_impl(raw, true, false, false, BareControlMode::WsSpace);
    let mut cleaned = String::with_capacity(stripped.len().min(max_chars.saturating_mul(4)));
    let mut pending_space = false;
    let mut count = 0usize;
    let mut truncated = false;
    let limit = if max_chars == usize::MAX {
        usize::MAX
    } else {
        max_chars.saturating_sub(1)
    };
    for ch in stripped.chars() {
        if is_stripped_control(ch) {
            if matches!(ch, '\t' | '\n' | '\r') && !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if ch.is_whitespace() || matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}') {
            if !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if max_chars < usize::MAX && count >= limit {
                truncated = true;
                break;
            }
            cleaned.push(' ');
            count += 1;
            pending_space = false;
        }
        if max_chars < usize::MAX && count >= limit {
            truncated = true;
            break;
        }
        cleaned.push(ch);
        count += 1;
    }
    if truncated && max_chars > 0 {
        cleaned.push('…');
    }
    cleaned
}

/// Clean and article extraction drop concealed Unicode (tag characters and bidi
/// overrides/isolates) and terminal escape/control sequences from every textual
/// output, whatever the source content type; `Full` scope and HTML output
/// preserve these characters.
fn strips_concealed_unicode(options: &ExtractOptions) -> bool {
    options.scope != ExtractionScope::Full && options.format != OutputFormat::Html
}

fn strip_concealed_unicode(s: &mut String) {
    if let std::borrow::Cow::Owned(cleaned) =
        strip_escapes_and_controls_impl(s, true, false, false, BareControlMode::Drop)
    {
        *s = cleaned;
    }
}

pub(super) fn strip_concealed_unicode_cow(s: &str) -> std::borrow::Cow<'_, str> {
    strip_escapes_and_controls_impl(s, true, false, false, BareControlMode::Drop)
}

fn is_clean_single_line(s: &str) -> bool {
    !s.starts_with(char::is_whitespace)
        && !s.ends_with(char::is_whitespace)
        && !s.contains("  ")
        && !s
            .chars()
            .any(|c| (c.is_whitespace() && c != ' ') || c.is_control())
}

fn sanitize_single_line_text_inner(
    raw: &str,
    strip_concealed: bool,
    mode: BareControlMode,
) -> std::borrow::Cow<'_, str> {
    let stripped = strip_escapes_and_controls_impl(raw, strip_concealed, false, false, mode);
    if is_clean_single_line(&stripped) {
        return stripped;
    }
    std::borrow::Cow::Owned(stripped.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Strip terminal escape sequences and normalize bare controls per `mode`, then
/// collapse whitespace to single spaces for single-line metadata/cell text.
pub(crate) fn sanitize_single_line_text(
    raw: &str,
    mode: BareControlMode,
) -> std::borrow::Cow<'_, str> {
    sanitize_single_line_text_inner(raw, false, mode)
}

fn sanitize_title_field(title: &mut Option<String>) {
    let Some(raw) = title.as_deref() else {
        return;
    };
    match sanitize_single_line_text_inner(raw, true, BareControlMode::Space) {
        std::borrow::Cow::Borrowed(s) => {
            if s.is_empty() {
                *title = None;
            }
        }
        std::borrow::Cow::Owned(cleaned) => {
            *title = (!cleaned.is_empty()).then_some(cleaned);
        }
    }
}

pub fn extract_document_parsed(
    body: &str,
    parsed: Option<ParsedHtml>,
    page_url: &::url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocument> {
    Ok(
        extract_document_parsed_draft(body, parsed, page_url, content_type, options)?
            .finalize(options, false),
    )
}

pub(crate) fn extract_document_parsed_draft(
    body: &str,
    parsed: Option<ParsedHtml>,
    page_url: &::url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocumentDraft> {
    extract_document_core(body, parsed, page_url, page_url, content_type, options)
}

/// Escape inline and reference link bracket pairs (`[...](...)` / `[...][...]`) in literal
/// prose emitted into Markdown so source expressions like `callbacks[i](payload)` are not parsed
/// as Markdown links, while leaving ordinary bracketed text (`[3 items]`, `arr[0]`) unescaped.
pub(crate) fn escape_md_link_brackets(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains(']')
        || (!s.contains("](") && !s.contains("][") && !s.chars().any(is_concealed_unicode))
    {
        return std::borrow::Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut stack = Vec::new();
    let mut escape_positions = Vec::new();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => stack.push(i),
            b']' => {
                let next = s[i + 1..].chars().find(|&c| !is_concealed_unicode(c));
                if matches!(next, Some('(' | '[')) {
                    escape_positions.append(&mut stack);
                    escape_positions.push(i);
                } else {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
    if escape_positions.is_empty() {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + escape_positions.len());
    let mut last = 0usize;
    for pos in escape_positions {
        out.push_str(&s[last..pos]);
        out.push('\\');
        out.push(bytes[pos] as char);
        last = pos + 1;
    }
    out.push_str(&s[last..]);
    std::borrow::Cow::Owned(out)
}

enum AppliedSelection {
    PdfPages,
    Rows {
        matched: bool,
    },
    None,
    LiteralSource,
    Outline,
    SingleSection {
        matched: bool,
        warning: Option<String>,
    },
    MultiSection(Vec<SectionMatch>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionUnitStart {
    pub byte_start: usize,
    pub heading: String,
    pub alignment_key: String,
}

/// Holds renderer output while callers append manifests or browser-captured content.
pub(crate) struct ExtractedDocumentDraft {
    pub(crate) document: ExtractedDocument,
    selection: AppliedSelection,
    pub(crate) open_api_spans: Vec<ProjectionUnitStart>,
    outline_notes: Option<std::collections::HashMap<usize, String>>,
    feed_meta: Option<feed::FeedMeta>,
    pub(crate) resolved_fragment: Option<fragment::ResolvedFragment>,
    pub(crate) fragment_miss_warning: Option<String>,
    /// Whether the document is the same for any fragment and focus.
    unselected: bool,
}

impl From<ExtractedDocument> for ExtractedDocumentDraft {
    fn from(document: ExtractedDocument) -> Self {
        Self {
            document,
            selection: AppliedSelection::None,
            open_api_spans: Vec::new(),
            outline_notes: None,
            feed_meta: None,
            resolved_fragment: None,
            fragment_miss_warning: None,
            unselected: false,
        }
    }
}

impl ExtractedDocumentDraft {
    /// A copy to finish with another fragment or focus, if rendering again would give the same.
    pub(crate) fn for_other_selection(&self) -> Option<Self> {
        self.unselected.then(|| self.document.clone().into())
    }

    pub(super) fn literal(document: ExtractedDocument) -> Self {
        Self {
            document,
            selection: AppliedSelection::LiteralSource,
            open_api_spans: Vec::new(),
            outline_notes: None,
            feed_meta: None,
            resolved_fragment: None,
            fragment_miss_warning: None,
            unselected: false,
        }
    }

    pub(crate) fn finalize(
        self,
        options: &ExtractOptions,
        append_resources_manifest: bool,
    ) -> ExtractedDocument {
        self.finish(
            options,
            &ProjectionContext::local(append_resources_manifest, false),
        )
    }

    pub(crate) fn finish(
        self,
        options: &ExtractOptions,
        ctx: &ProjectionContext,
    ) -> ExtractedDocument {
        self.project(options, ctx, true)
    }

    /// Capture the canonical projection without display-only table advice.
    /// Archived reads decide from the original index and the requested range.
    pub(crate) fn capture(
        self,
        options: &ExtractOptions,
        ctx: &ProjectionContext,
    ) -> ExtractedDocument {
        self.project(options, ctx, false)
    }

    fn project(
        mut self,
        options: &ExtractOptions,
        ctx: &ProjectionContext,
        for_display: bool,
    ) -> ExtractedDocument {
        let original = finalize_document(
            &mut self.document,
            options,
            ctx,
            self.selection,
            self.outline_notes,
            self.feed_meta,
            self.resolved_fragment,
            self.fragment_miss_warning,
        );
        if for_display {
            self.document.advise_tables(options, original.as_deref());
        }
        self.document
    }
}

pub(crate) fn extract_document_core(
    body: &str,
    parsed: Option<ParsedHtml>,
    page_url: &::url::Url,
    link_base_url: &::url::Url,
    content_type: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocumentDraft> {
    debug_assert!(
        options.validate_projection().is_ok(),
        "unvalidated projection"
    );

    let mime = extract_mime(content_type);
    let inner = options.without_projection_or_slice();
    let html_anchor = match (
        options.fragment_window_eligible(),
        options.fragment.as_ref(),
    ) {
        (true, Some(FragmentTarget::Anchor(anchor))) => Some(anchor.as_str()),
        _ => None,
    };
    let draft = if native_markdown::is_markdown_mime(mime.as_deref()) {
        ExtractedDocumentDraft {
            unselected: true,
            ..native_markdown::extract_native_markdown_with_bases(
                body,
                link_base_url,
                page_url,
                &inner,
            )?
            .into()
        }
    } else if let Some(draft) =
        feed::try_extract_feed_draft(body, page_url, mime.as_deref(), options)?
    {
        draft
    } else if yaml::is_source(mime.as_deref(), page_url.path(), body) {
        yaml::extract(body, options)
    } else if let Some(data_format) =
        effective_data_format(mime.as_deref(), page_url, body.as_bytes())
    {
        data::extract_structured_data_draft(body, data_format, options)
    } else {
        extract_document_parsed_inner(
            body,
            parsed,
            page_url,
            content_type,
            mime.as_deref(),
            &inner,
            options.find.as_ref(),
            html_anchor,
        )?
    };

    Ok(draft)
}

#[allow(clippy::too_many_arguments)]
fn extract_document_parsed_inner(
    body: &str,
    parsed: Option<ParsedHtml>,
    page_url: &::url::Url,
    content_type: Option<&str>,
    mime: Option<&str>,
    options: &ExtractOptions,
    find: Option<&FindTerms>,
    html_anchor: Option<&str>,
) -> Result<ExtractedDocumentDraft> {
    if mime == Some("image/svg+xml")
        || (matches!(
            mime,
            None | Some("text/plain" | "text/xml" | "application/xml" | "application/octet-stream")
        ) && ends_with_ascii_ignore_case(page_url.path().as_bytes(), b".svg")
            && !has_positive_html_prefix(body.as_bytes(), None))
    {
        if let Some(draft) = standalone_svg(body, options) {
            return Ok(draft);
        }
    }
    let is_transcript = if mime == Some("application/octet-stream") {
        transcript::octet_transcript(page_url.path(), body.as_bytes())
    } else {
        transcript::is_transcript_document(mime, body)
    };
    if is_transcript {
        return Ok(ExtractedDocumentDraft::literal(
            transcript::extract_transcript(body, options)?,
        ));
    }

    if is_passthrough_non_html(content_type) {
        return Ok(ExtractedDocumentDraft::literal(ExtractedDocument::plain(
            None,
            body.to_string(),
            false,
        )));
    }

    if options.format != OutputFormat::Html
        && (matches!(mime, Some("text/html" | "application/xhtml+xml"))
            || (mime.is_none() && has_positive_html_prefix(body.as_bytes(), None)))
    {
        if let Some(doc) = youtube::extract_youtube_watch(body, page_url, options) {
            return Ok(doc.into());
        }
    }

    Ok(extract_html_draft(
        body,
        parsed,
        page_url,
        options,
        find,
        &dom::ExpansionBudget::default(),
        html_anchor,
    ))
}

fn pick_anchor_sentinel(body: &str) -> String {
    for idx in 0usize.. {
        let cand = format!("\u{F8FF}PLEB_ANCHOR_{idx}\u{F8FF}");
        if !body.contains(&cand) {
            return cand;
        }
    }
    unreachable!()
}

fn extract_html_draft(
    body: &str,
    parsed: Option<ParsedHtml>,
    page_url: &::url::Url,
    options: &ExtractOptions,
    find: Option<&FindTerms>,
    expansion: &dom::ExpansionBudget,
    html_anchor: Option<&str>,
) -> ExtractedDocumentDraft {
    let doc = parsed.unwrap_or_else(|| ParsedHtml::parse(body));
    let shadow_roots_capped = doc.shadow_roots_capped();
    let precomputed_elsewhere = find
        .filter(|_| !doc.tree_rewritten())
        .map(|terms| find::terms_in_html(terms, doc.html()));
    let strip_concealed = strips_concealed_unicode(options);
    let (mut title, meta, effective_base) = doc.extract_head_and_metadata(page_url);
    if strip_concealed {
        sanitize_title_field(&mut title);
    }
    let paywall_probe_text = (meta.is_paid_content
        && options.format != OutputFormat::Html
        && options.scope == ExtractionScope::Full)
        .then(|| doc.clean_plain_text_for_paywall_probe(options.reveal));

    let mut resolved_fragment = None;
    let (raw_content, resources, ui_gates, gate_notes) = match options.format {
        OutputFormat::Html => {
            let (resources, ui_gates, notes) =
                doc.extract_resources_and_gates(options.scope, OutputFormat::Html, &effective_base);
            (body.to_string(), resources, ui_gates, notes)
        }
        OutputFormat::Text => doc.into_plain_text_with_gates(
            options.scope,
            options.reveal,
            Some((&effective_base, &expansion.resources)),
        ),
        OutputFormat::Markdown => {
            let mut masthead = doc.opening_masthead();
            if strip_concealed {
                sanitize_title_field(&mut masthead);
            }
            let sentinel = html_anchor.map(|_| pick_anchor_sentinel(body));
            let anchor_spec = html_anchor.zip(sentinel.as_deref());
            let (md, resources, ui_gates, mut gate_notes) = doc
                .into_markdown_with_budget_and_anchor(
                    options.scope,
                    options.reveal,
                    &effective_base,
                    options.include_images,
                    options.include_links,
                    expansion,
                    anchor_spec,
                );
            let mut trimmed_md = md.trim();
            // A linked masthead can precede the actual article title.
            if let Some((first, tail)) = trimmed_md.split_once('\n') {
                let rest = tail.trim_start();
                if first.starts_with("# ")
                    && rest.starts_with("# ")
                    && title
                        .as_deref()
                        .is_some_and(|t| starts_with_title_heading(rest, t))
                    && (first == rest.lines().next().unwrap_or_default()
                        || masthead.as_deref().is_some_and(|m| {
                            first.strip_prefix("# ") == Some(m)
                                || first.starts_with(&format!("# [{m}]("))
                        }))
                {
                    trimmed_md = rest;
                }
            }
            let retained_len = trimmed_md.len();
            let removed = md.trim_end().len() - retained_len;
            let raw_content = match &title {
                Some(t) if !starts_with_title_heading(trimmed_md, t) => {
                    let heading = escape_md_link_brackets(t);
                    if trimmed_md.is_empty() {
                        format!("# {heading}")
                    } else {
                        format!("# {heading}\n\n{trimmed_md}")
                    }
                }
                _ if trimmed_md.len() == md.len() => md,
                _ => trimmed_md.to_string(),
            };
            let added = raw_content.len() - retained_len;
            if let (Some(target), Some(raw_off)) = (html_anchor, gate_notes.anchor_offset) {
                if let Some(shifted) = raw_off
                    .checked_sub(removed)
                    .map(|off| off + added)
                    .filter(|&off| off < raw_content.len() && raw_content.is_char_boundary(off))
                {
                    resolved_fragment = Some(fragment::ResolvedFragment {
                        label: target.to_owned(),
                        start_offset: shifted,
                        allow_heading_context: true,
                    });
                }
            }
            if let Some(structure) = gate_notes.structure.as_mut() {
                dom::table_trace::bind_projection(
                    structure,
                    &raw_content,
                    removed,
                    added,
                    strip_concealed,
                );
            }
            (raw_content, resources, ui_gates, gate_notes)
        }
    };
    let find_elsewhere = match (find, precomputed_elsewhere) {
        (Some(_), Some(mut hits)) => {
            if !hits.is_empty() {
                let is_markdown = options.format == OutputFormat::Markdown;
                let search = find::SearchText::new(&raw_content, is_markdown, None);
                hits.retain(|term| !search.has_match(term));
            }
            hits
        }
        (Some(terms), None) => {
            let is_markdown = options.format == OutputFormat::Markdown;
            find::terms_elsewhere(terms, &raw_content, body, is_markdown)
        }
        (None, _) => Vec::new(),
    };
    let paywall_truncated = meta.is_paid_content
        && options.format != OutputFormat::Html
        && looks_paywall_truncated(paywall_probe_text.as_deref().unwrap_or(&raw_content));
    let paywall_warning = paywall_truncated.then(|| PAYWALL_TRUNCATED_WARNING.to_string());
    let no_body_warning = no_body_text_warning(body, &raw_content, title.as_deref(), options);
    let warning = [
        paywall_warning,
        no_body_warning,
        withheld_hidden_text_warning(gate_notes.gates.withheld_hidden_bytes),
    ]
    .into_iter()
    .flatten()
    .reduce(|mut acc, part| {
        acc.push_str("; ");
        acc.push_str(&part);
        acc
    });
    let mut completeness = CompletenessFlags::empty();
    if paywall_truncated {
        completeness |= CompletenessFlags::PAYWALL_TRUNCATED;
    }
    if gate_notes.gates.reveal_capped {
        completeness |= CompletenessFlags::REVEAL_CAPPED;
    }
    if options.format != OutputFormat::Html && shadow_roots_capped {
        completeness |= CompletenessFlags::SHADOW_ROOTS_CAPPED;
    }
    let mut document = ExtractedDocument {
        title,
        author: meta.author,
        published_date: meta.published_date,
        content: raw_content,
        structure: gate_notes.structure,
        find_elsewhere,
        warning,
        resources,
        ui_gates,
        completeness,
        ..ExtractedDocument::default()
    };
    if gate_notes.math_omitted {
        document.mark_incomplete(CompletenessFlags::MATH_OMITTED);
        let reason = "unsupported MathML omitted from the projection";
        document.warning = Some(match document.warning.take() {
            Some(other) => format!("{other} · {reason}"),
            None => reason.to_owned(),
        });
    }
    document.note_expansion_limits(gate_notes.urls_omitted, gate_notes.tables_clipped);
    let mut draft = ExtractedDocumentDraft::from(document);
    draft.resolved_fragment = resolved_fragment;
    draft.unselected = !gate_notes.anchor_placed;
    draft
}

fn standalone_svg(body: &str, options: &ExtractOptions) -> Option<ExtractedDocumentDraft> {
    let doc = html_tree::Html::parse_document(body);
    let root = doc.tree.get(dom::body_or_root_id(&doc))?;
    let svg = root.children().find(|child| child.value().is_element())?;
    let el = svg.value().as_element()?;
    if el.name() != "svg" {
        return None;
    }
    if options.scope == ExtractionScope::Full || options.format == OutputFormat::Html {
        return Some(ExtractedDocumentDraft::literal(ExtractedDocument::plain(
            None,
            body.to_owned(),
            false,
        )));
    }
    let child_text = |tag| {
        svg.children()
            .filter(|child| {
                child
                    .value()
                    .as_element()
                    .is_some_and(|el| el.name() == tag)
                    && !dom::is_hidden_or_inert(*child)
            })
            .find_map(dom::collapsed_node_text)
    };
    let title =
        child_text("title").or_else(|| el.attr("aria-label").and_then(dom::collapse_non_empty));
    let description = child_text("desc").filter(|d| Some(d) != title.as_ref());
    let hint = if options.source_access == SourceAccess::OriginalBytes {
        "--scope full or --raw"
    } else {
        "--scope full"
    };
    // Standalone diagrams can have just one label. Only inline SVGs need
    // the icon and minimum-label heuristics.
    let svg_text = dom::collect_svg_text_segments(svg, true);
    let mut labels = svg_text.segments;
    labels.retain(|s| Some(s) != title.as_ref() && Some(s) != description.as_ref());
    let content = if title.is_none() && description.is_none() && labels.is_empty() {
        format!("[SVG graphic: no embedded text labels; pass {hint} for XML]")
    } else {
        let heading = title.as_deref().unwrap_or("SVG Diagram");
        let is_md = options.format == OutputFormat::Markdown;
        let escape = |s: &str| {
            if is_md {
                escape_md_link_brackets(s).into_owned()
            } else {
                s.to_owned()
            }
        };
        let mut parts = vec![if is_md {
            format!("# {}", escape(heading))
        } else {
            heading.to_owned()
        }];
        parts.extend(description.as_deref().map(escape));
        if !labels.is_empty() {
            parts.push(escape(&labels.join(", ")));
        }
        parts.push(format!("Vector paths omitted; pass {hint} for raw SVG XML"));
        parts.join("\n\n")
    };
    let mut doc = ExtractedDocument::plain(title, content, false);
    doc.includes_svg_guidance = true;
    doc.mark_incomplete_if(svg_text.truncated, CompletenessFlags::SVG_LABELS_CAPPED);
    Some(doc.into())
}

/// The least page text that makes an extraction without body text worth a
/// warning. A script page that shows less is reported as an unrendered shell.
const NO_BODY_TEXT_WARNING_BYTES: usize = 200;

/// Warns when a page has text and none of it reached the extraction.
fn no_body_text_warning(
    body: &str,
    content: &str,
    title: Option<&str>,
    options: &ExtractOptions,
) -> Option<String> {
    // Full scope prunes no text, and raw HTML is not an extraction.
    if options.format == OutputFormat::Html
        || options.scope == ExtractionScope::Full
        || !has_no_body_text(content, title)
    {
        return None;
    }
    // This is rare, so the page is parsed again here and not measured on
    // every extraction.
    let page_text = ParsedHtml::parse(body).text_metrics().visible_text_len;
    if page_text < NO_BODY_TEXT_WARNING_BYTES {
        return None;
    }
    Some(format!(
        "no body text was extracted: {page_text} bytes of page text were pruned as \
         navigation, boilerplate or hidden — try --render cef (render=cef) if scripts build \
         the content, or --scope full (scope=full) to keep the pruned text"
    ))
}

/// Hidden text below this size is not worth a warning: icon labels, a
/// dismissed notice, a form's error line. It is the floor `--reveal auto` uses.
const WITHHELD_HIDDEN_WARNING_BYTES: usize = 400;

/// Tell the reader about text the page keeps hidden that no gate names, so
/// its absence is not mistaken for the page not saying it.
fn withheld_hidden_text_warning(bytes: usize) -> Option<String> {
    (bytes >= WITHHELD_HIDDEN_WARNING_BYTES).then(|| {
        format!(
            "{bytes} bytes of text that the page keeps hidden were left out and --reveal \
             (reveal) cannot reach them — use --scope full (scope=full) to include hidden text"
        )
    })
}

/// Whether an extraction is empty or is one line that only names the page.
fn has_no_body_text(content: &str, title: Option<&str>) -> bool {
    let mut lines = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    match (lines.next(), lines.next()) {
        (None, _) => true,
        (Some(line), None) => {
            line.starts_with('#') || title.is_some_and(|title| heading_matches_title(line, title))
        }
        _ => false,
    }
}

pub(crate) const PAYWALL_TRUNCATED_WARNING: &str =
    "page declares paid/metered access (isAccessibleForFree=false); content may be truncated by a paywall";

pub(crate) fn looks_paywall_truncated(content: &str) -> bool {
    if content.len() < 2_500 {
        return true;
    }
    if content.len() >= 24_000 {
        return false;
    }
    let mut open_fence: Option<(u8, usize)> = None;
    for raw_line in content.lines() {
        let leading_spaces = raw_line.bytes().take_while(|&b| b == b' ').count();
        if leading_spaces <= 3 {
            let after_indent = raw_line[leading_spaces..].trim_end();
            if let Some((marker, open_len)) = open_fence {
                if let Some((ch, run_len, rest)) = parse_fence_run(after_indent) {
                    if ch == marker && run_len >= open_len && rest.is_empty() {
                        open_fence = None;
                        continue;
                    }
                }
            } else if let Some((ch, run_len, info)) = parse_fence_run(after_indent) {
                if ch == b'~' || !info.contains('`') {
                    open_fence = Some((ch, run_len));
                    continue;
                }
            }
        }
        let trimmed = raw_line.trim();
        if open_fence.is_some() || trimmed.is_empty() || trimmed.starts_with('>') {
            continue;
        }
        let normalized = normalize_paywall_line(trimmed);
        if line_has_paywall_cta(&normalized) {
            return true;
        }
    }
    false
}

fn parse_fence_run(line: &str) -> Option<(u8, usize, &str)> {
    let first = *line.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = line.bytes().take_while(|&b| b == first).count();
    (len >= 3).then(|| (first, len, &line[len..]))
}

fn normalize_paywall_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut chars: Vec<char> = Vec::with_capacity(line.len());
    let mut open_brackets: Vec<usize> = Vec::new();
    let mut no_close_paren = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b']' && bytes.get(i + 1) == Some(&b'(') && !no_close_paren {
            let mut depth = 1usize;
            let mut j = i + 2;
            let mut closed = false;
            while j < bytes.len() {
                match bytes[j] {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            closed = true;
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if closed {
                if let Some(open_pos) = open_brackets.pop() {
                    chars[open_pos] = ' ';
                }
                i = j + 1;
                continue;
            }
            no_close_paren = true;
        }
        let ch = line[i..].chars().next().expect("valid UTF-8 boundary");
        i += ch.len_utf8();
        if ch == '[' {
            open_brackets.push(chars.len());
        }
        if matches!(ch, '*' | '_') {
            continue;
        }
        chars.push(ch.to_ascii_lowercase());
    }
    let normalized: String = chars.into_iter().collect();
    normalized
        .trim_start_matches(['#', ' ', '\t'])
        .trim_end()
        .to_string()
}

fn matches_cta_at<'a>(line: &'a str, phrase: &str) -> Option<&'a str> {
    for (idx, _) in line.match_indices(phrase) {
        let before = &line[..idx];
        let after = &line[idx + phrase.len()..];
        if matches!(
            after.chars().next(),
            Some('"' | '\'' | '”' | '’' | '`' | '»')
        ) {
            continue;
        }
        let mut lead = before.trim_end();
        if let Some(rest) = lead.strip_suffix("please") {
            if rest.is_empty()
                || rest.ends_with(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '.' | '!' | '?' | ':' | '—' | '–' | '|' | '•' | '·')
                })
            {
                lead = rest.trim_end();
            }
        }
        if lead.is_empty()
            || lead.ends_with(|c: char| {
                matches!(c, '.' | '!' | '?' | ':' | '—' | '–' | '|' | '•' | '·')
            })
        {
            return Some(after);
        }
    }
    None
}

fn line_has_paywall_cta(line: &str) -> bool {
    const STRONG_PAYWALL_PROMPTS: &[&str] = &[
        "subscribe to continue reading",
        "this post is for paid subscribers",
        "this post is for paying subscribers",
        "become a paid subscriber",
        "subscribe to read the full",
        "sign in to continue reading",
        "log in to continue reading",
        "to continue reading, please subscribe",
        "create a free account to continue reading",
    ];
    if STRONG_PAYWALL_PROMPTS
        .iter()
        .any(|p| matches_cta_at(line, p).is_some())
    {
        return true;
    }
    if let Some(after) = matches_cta_at(line, "already a subscriber?") {
        let tail = after.trim_start();
        const LOGIN_FOLLOWUPS: &[&str] = &[
            "sign in",
            "log in",
            "login",
            "sign-in",
            "log-in",
            "restore",
            "access",
            "click here to sign in",
            "click here to log in",
        ];
        if tail.is_empty()
            || (tail.len() <= 80 && LOGIN_FOLLOWUPS.iter().any(|w| tail.starts_with(w)))
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevealedPanelKind {
    Tab,
    Disclosure,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RevealedPanelSnapshot {
    pub kind: RevealedPanelKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_heading: Option<String>,
    #[serde(default = "default_heading_level")]
    pub heading_level: u8,
    pub html: String,
}

fn default_heading_level() -> u8 {
    3
}

/// Extract and merge browser-revealed tab/disclosure panel snapshots through the standard
/// Rust `ElementVisibility` sanitizer, deduplicate against already extracted content, merge
/// newly discovered resources, and reconcile `doc.ui_gates`.
pub fn merge_revealed_panels(
    doc: &mut ExtractedDocument,
    panels: &[RevealedPanelSnapshot],
    reveal_capped: bool,
    base_url: &::url::Url,
    extract_opts: &ExtractOptions,
) {
    if panels.is_empty() && !reveal_capped {
        return;
    }
    let format = extract_opts.format;
    let panel_opts = ExtractOptions {
        format,
        scope: ExtractionScope::Clean,
        reveal: RevealPolicy::None,
        include_images: extract_opts.include_images,
        include_links: extract_opts.include_links,
        ..ExtractOptions::default()
    };

    let norm_ws = |s: &str| -> String { s.split_whitespace().collect::<Vec<_>>().join(" ") };
    let base_norm = norm_ws(&doc.content);
    let mut seen_bodies: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_res_ids: std::collections::HashSet<String> =
        doc.resources.iter().map(|r| r.identifier.clone()).collect();
    let mut revealed_gate_labels: Vec<(UiGateKind, String)> = Vec::new();
    let mut appended = String::new();
    let panel_offset = if strips_concealed_unicode(extract_opts) {
        strip_concealed_unicode_cow(&doc.content).len()
    } else {
        doc.content.len()
    } + if doc.content.trim().is_empty() { 0 } else { 2 };
    // These snapshots are one merged projection, not independent pages.
    let expansion = dom::ExpansionBudget::default();

    for snap in panels {
        let Some(clean_label) = ui_gates::sanitize_cue_label(&snap.label) else {
            continue;
        };
        let (gate_kind, kind_prefix) = match snap.kind {
            RevealedPanelKind::Tab => (UiGateKind::Tablist, "Tab"),
            RevealedPanelKind::Disclosure => (UiGateKind::Disclosure, "Disclosure"),
        };
        revealed_gate_labels.push((gate_kind, clean_label.clone()));

        let wrapped = format!(
            "<!doctype html><html><body><main>{}</main></body></html>",
            snap.html
        );
        let (panel_content, panel_resources, panel_structure) = if format == OutputFormat::Html {
            let (body, resources) =
                dom::ParsedHtml::parse(&wrapped).into_sanitized_html_fragment(base_url, &expansion);
            (body, resources, None)
        } else {
            let panel_doc = extract_html_draft(
                &wrapped,
                None,
                base_url,
                &panel_opts,
                None,
                &expansion,
                None,
            )
            .finalize(&panel_opts, false);
            (panel_doc.content, panel_doc.resources, panel_doc.structure)
        };
        for res in panel_resources {
            if seen_res_ids.insert(res.identifier.clone()) {
                doc.resources.push(res);
            }
        }
        let body = panel_content.trim();
        if body.is_empty() {
            continue;
        }
        let body_norm = norm_ws(body);
        if body_norm.is_empty()
            || (body_norm.len() >= 12 && base_norm.contains(&body_norm))
            || !seen_bodies.insert(body_norm)
        {
            continue;
        }

        let clean_section = snap
            .section_heading
            .as_deref()
            .and_then(ui_gates::sanitize_cue_label)
            .filter(|s| !s.eq_ignore_ascii_case(&clean_label));
        let heading = match clean_section {
            Some(sec) => format!("{kind_prefix}: {clean_label} — {sec}"),
            None => format!("{kind_prefix}: {clean_label}"),
        };
        let level = usize::from(snap.heading_level.clamp(2, 6));
        match format {
            OutputFormat::Markdown => {
                let hashes = "#".repeat(level);
                let escaped_heading = escape_md_link_brackets(&heading);
                let nested = nest_markdown_headings(body, level);
                appended.push_str(&format!("\n\n{hashes} {escaped_heading}\n\n"));
                if let Some(panel) = panel_structure {
                    // append_markdown_block trims the first pair of newlines.
                    dom::table_trace::merge_panel(
                        &mut doc.structure,
                        panel,
                        &panel_content,
                        &nested,
                        panel_offset + appended.len() - 2,
                    );
                }
                appended.push_str(&nested);
            }
            OutputFormat::Text => {
                appended.push_str(&format!("\n\n[{heading}]\n\n{body}"));
            }
            OutputFormat::Html => {
                let escaped_h = quick_xml::escape::partial_escape(&heading);
                appended.push_str(&format!(
                    "\n<section data-pleb-revealed=\"true\"><h{level}>{escaped_h}</h{level}>\n{body}\n</section>"
                ));
            }
        }
    }

    append_markdown_block(&mut doc.content, &appended);
    expansion.note_limits(doc);
    doc.mark_incomplete_if(reveal_capped, CompletenessFlags::REVEAL_CAPPED);
    reconcile_revealed_gates(&mut doc.ui_gates, &revealed_gate_labels, reveal_capped);
}

/// Move a revealed panel's Markdown headings down so the shallowest sits one
/// level below the panel heading and the panel's text stays inside its section.
fn nest_markdown_headings(body: &str, panel_level: usize) -> std::borrow::Cow<'_, str> {
    let headings: Vec<(usize, usize)> = focus::heading_boundaries(body)
        .map(|heading| (heading.start, usize::from(heading.level)))
        .filter(|&(start, level)| {
            let line = &body.as_bytes()[start..];
            line.len() > level && line[..level].iter().all(|&b| b == b'#') && line[level] == b' '
        })
        .collect();
    let shift = headings
        .iter()
        .map(|&(_, level)| level)
        .min()
        .map_or(0, |shallowest| (panel_level + 1).saturating_sub(shallowest));
    if shift == 0 {
        return std::borrow::Cow::Borrowed(body);
    }
    let mut nested = String::with_capacity(body.len() + headings.len() * shift);
    let mut copied = 0;
    for (start, level) in headings {
        nested.push_str(&body[copied..start]);
        nested.push_str(&"#".repeat((level + shift).min(6)));
        copied = start + level;
    }
    nested.push_str(&body[copied..]);
    std::borrow::Cow::Owned(nested)
}

fn append_markdown_block(content: &mut String, block: &str) {
    let trimmed = block.trim();
    if trimmed.is_empty() {
        return;
    }
    if !content.trim().is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(trimmed);
}

/// Finalize an extracted document by appending an optional resource manifest before running
/// `--focus`, `--section`, `--offset`, and `--max-bytes` projection or slicing.
pub fn finalize_extracted_document(
    doc: &mut ExtractedDocument,
    options: &ExtractOptions,
    append_resources_manifest: bool,
) -> anyhow::Result<()> {
    debug_assert!(
        options.validate_projection().is_ok(),
        "unvalidated projection"
    );
    let original = finalize_document(
        doc,
        options,
        &ProjectionContext::local(append_resources_manifest, false),
        AppliedSelection::None,
        None,
        None,
        None,
        None,
    );
    doc.advise_tables(options, original.as_deref());
    Ok(())
}

/// Return the replaced source buffer for display checks on rearranged excerpts.
/// A contiguous body slice already has exact source offsets.
#[allow(clippy::too_many_arguments)]
fn finalize_document(
    doc: &mut ExtractedDocument,
    options: &ExtractOptions,
    ctx: &ProjectionContext,
    selection: AppliedSelection,
    outline_notes: Option<std::collections::HashMap<usize, String>>,
    feed_meta: Option<feed::FeedMeta>,
    mut resolved_fragment: Option<fragment::ResolvedFragment>,
    fragment_miss_warning: Option<String>,
) -> Option<String> {
    doc.filter_resources(&options.resource_kinds);
    sanitize_extracted_document(doc, options);
    let literal_source = matches!(selection, AppliedSelection::LiteralSource);
    let is_markdown = options.format == OutputFormat::Markdown && !literal_source;
    // Capture pre-slice identity before manifest append, projection, outline, or byte slicing.
    let identity_content = feed_meta
        .as_ref()
        .and_then(|meta| meta.history_content.as_deref())
        .unwrap_or(&doc.content);
    if !identity_content.is_empty() {
        doc.projected_text_sha256 = Some(crate::sha256_hex(identity_content.as_bytes()));
        if is_markdown {
            doc.pre_slice_headings = scan_pre_slice_headings(identity_content, 24);
        }
    }
    let request = Selection::from_options(options);
    // Decide on the unmodified projection. An over-budget grouped match
    // uses the same metadata and exact retry size as an explicit row read.
    let mut selector = options.structure;
    let mut focused = None;
    if matches!(request, Selection::Focus)
        && selector.is_none()
        && matches!(
            selection,
            AppliedSelection::None | AppliedSelection::PdfPages
        )
        && matches!(options.format, OutputFormat::Markdown | OutputFormat::Text)
    {
        match relationships::focus_projection(
            &doc.content,
            doc.structure.as_ref(),
            options.focus.as_deref().unwrap_or_default(),
            options.max_bytes.unwrap_or(focus::DEFAULT_FOCUS_MAX_BYTES),
        ) {
            Some(relationships::Focused::Excerpt(text, truncated)) => {
                focused = Some((text, truncated))
            }
            Some(relationships::Focused::Retry(row)) => {
                selector = Some(row);
                doc.focus_outcome = Some(FocusOutcome::Ranked);
            }
            None => {}
        }
    }
    let skip_manifests = selector.is_some()
        || matches!(selection, AppliedSelection::MultiSection(_))
        || matches!(request, Selection::Find(_));
    if ctx.append_resources_manifest && !skip_manifests && !doc.resources.is_empty() {
        let mut manifest = resources::format_resource_manifest_markdown(&doc.resources);
        if strips_concealed_unicode(options) {
            strip_concealed_unicode(&mut manifest);
        }
        append_markdown_block(&mut doc.content, &manifest);
    }
    // Establish authoritative source completeness once before emitting any warnings,
    // absence certificates, excerpts, or delivery truncation flags.
    doc.mark_incomplete_if(
        !ctx.acquisition_complete,
        CompletenessFlags::INCOMPLETE_SHELL,
    );
    doc.mark_incomplete_if(
        matches!(selection, AppliedSelection::Rows { .. }),
        CompletenessFlags::ROW_CAP_TRUNCATED,
    );
    let source_complete = !doc.truncated && !doc.is_source_incomplete();
    if let Some(selector) = selector {
        let empty = structure::DocumentStructure::default();
        let index = Some(doc.structure.as_ref().unwrap_or(&empty));
        let (view, content) = structure_view::StructureSource {
            projection: &doc.content,
            index,
            acquired_sha256: ctx.acquisition_digest.as_deref(),
            extractor_version: &current_extractor_version(),
            scope: options.scope,
            citation: None,
            incomplete: !source_complete,
        }
        .view(
            selector,
            options.max_bytes.or_else(|| {
                options
                    .focus
                    .as_ref()
                    .map(|_| focus::DEFAULT_FOCUS_MAX_BYTES)
            }),
        );
        doc.content = content;
        doc.truncated = view.incomplete() || options.focus.is_some();
        doc.structure_view = Some(view);
        doc.next_offset = None;
        doc.feed_ends = None;
        doc.slice_origin = SliceOrigin::default();
        doc.pre_slice_sections = None;
        return None;
    }
    if let Selection::Find(terms) = request {
        const OUTLINE_PREFIX: &str = "## Outline\n";
        const MATCHES_SEPARATOR: &str = "\n\n## Matches\n";
        let include_outline = options.outline && options.format == OutputFormat::Markdown;
        let full_budget = options.max_bytes.unwrap_or(find::DEFAULT_FIND_MAX_BYTES);
        let extract_sections = |doc: &ExtractedDocument, max_bytes| {
            focus::extract_sections(
                &doc.content,
                &options.sections,
                max_bytes,
                matches!(selection, AppliedSelection::PdfPages),
                ctx.authenticated,
            )
        };
        let mut lead = String::new();
        let mut lead_truncated = false;
        let mut section_matches = Vec::new();
        if include_outline {
            if let Some(meta) = feed_meta.filter(|_| outline_notes.is_some()) {
                if meta.rendered_entries < meta.total && !meta.has_max_entries {
                    doc.advise(&format!(
                        "feed contains {} entries; showing first {}",
                        meta.total, meta.rendered_entries
                    ));
                }
            }
            if full_budget > OUTLINE_PREFIX.len() + MATCHES_SEPARATOR.len() + 16 {
                let outline = match outline_notes.as_ref() {
                    Some(notes) => focus::extract_outline_with_notes(&doc.content, notes),
                    None => focus::extract_outline(&doc.content),
                };
                let outline_cap = (full_budget / 2).saturating_sub(OUTLINE_PREFIX.len());
                let proj = bounded_markdown_projection(
                    &outline.content,
                    Some(outline_cap),
                    outline.warning,
                );
                if let Some(w) = proj.warning {
                    doc.advise(&w);
                }
                lead_truncated = proj.truncated;
                if !proj.content.is_empty() {
                    lead = format!("{OUTLINE_PREFIX}{}", proj.content);
                }
            } else {
                lead_truncated = true;
            }
        } else if !options.sections.is_empty() {
            (lead, _, section_matches) = extract_sections(doc, None);
        }
        // Sections without a byte limit are complete, and the matches keep their default budget.
        // Within a limit, long sections leave the matches half of it.
        let find_max_bytes = if lead.is_empty() {
            options.max_bytes
        } else if include_outline {
            Some(full_budget.saturating_sub(lead.len() + MATCHES_SEPARATOR.len()))
        } else {
            options
                .max_bytes
                .map(|max| max.saturating_sub(lead.len().min(max / 2) + MATCHES_SEPARATOR.len()))
        };
        let outcome = find::find_terms(
            &doc.content,
            terms,
            &doc.find_elsewhere,
            find::FindParams {
                source_access: options.source_access,
                scope: options.scope,
                is_markdown,
                max_bytes: find_max_bytes,
                source_complete,
                digest: ctx.acquisition_digest.clone(),
            },
        );
        let matches_block = match (lead.is_empty(), outcome.content.is_empty()) {
            (_, true) => String::new(),
            (true, false) => outcome.content,
            (false, false) => format!("{MATCHES_SEPARATOR}{}", outcome.content),
        };
        if !section_matches.is_empty() {
            let section_cap = options
                .max_bytes
                .map(|max| max.saturating_sub(matches_block.len()));
            if section_cap.is_some_and(|cap| lead.len() > cap) {
                (lead, lead_truncated, section_matches) = extract_sections(doc, section_cap);
            }
            report_section_misses(doc, &mut section_matches, ctx.authenticated);
            doc.section_matches = section_matches;
        }
        let content = lead + &matches_block;
        let original = std::mem::replace(&mut doc.content, content);
        doc.truncated = outcome.truncated || lead_truncated;
        doc.next_offset = None;
        doc.feed_ends = None;
        doc.slice_origin = SliceOrigin::default();
        doc.pre_slice_sections = None;
        doc.find_result = Some(outcome.result);
        return Some(original);
    }
    doc.pre_slice_sections = if !literal_source && options.shows_sections_cue() {
        PreSliceSections::scan(&doc.content, doc.content.len())
    } else {
        None
    };
    if let Some(notes) = outline_notes.filter(|_| matches!(request, Selection::Outline)) {
        if let Some(meta) = feed_meta {
            doc.feed_ends = None;
            doc.next_offset = None;
            if meta.rendered_entries < meta.total && !meta.has_max_entries {
                doc.warning = Some(format!(
                    "feed contains {} entries; showing first {}",
                    meta.total, meta.rendered_entries
                ));
            }
        }
        let outline = focus::extract_outline_with_notes(&doc.content, &notes);
        apply_document_projection(
            doc,
            bounded_markdown_projection(&outline.content, options.max_bytes, outline.warning),
        );
        return None;
    }
    if doc.feed_ends.is_some() {
        if let Some(meta) =
            feed_meta.filter(|_| matches!(request, Selection::Body) && options.offset == 0)
        {
            feed::project_body(doc, meta, options);
            return None;
        }
        let pre_projection = feed::project(doc, options, ctx.authenticated);
        if doc.feed_ends.is_some() {
            focus::annotate_with_whole_doc(
                doc,
                options,
                ctx.authenticated,
                pre_projection.as_deref(),
                source_complete,
                is_markdown,
            );
            return None;
        }
    }
    let pdf_pages = matches!(selection, AppliedSelection::PdfPages);
    let mut section_source = None;
    let (selection, section_truncated) = match (selection, request) {
        (
            AppliedSelection::None | AppliedSelection::LiteralSource | AppliedSelection::PdfPages,
            Selection::Section(selector),
        ) => {
            let section = focus::extract_section_with_redaction(
                &doc.content,
                selector,
                pdf_pages,
                ctx.authenticated,
            );
            section_source = Some(std::mem::replace(&mut doc.content, section.content));
            (
                AppliedSelection::SingleSection {
                    matched: section.matched,
                    warning: section.warning,
                },
                false,
            )
        }
        (
            AppliedSelection::None | AppliedSelection::LiteralSource | AppliedSelection::PdfPages,
            Selection::Sections(selectors),
        ) => {
            let (content, truncated, matches) = focus::extract_sections(
                &doc.content,
                selectors,
                options.max_bytes,
                pdf_pages,
                ctx.authenticated,
            );
            section_source = Some(std::mem::replace(&mut doc.content, content));
            (AppliedSelection::MultiSection(matches), truncated)
        }
        (selection, _) => (selection, false),
    };
    let single = match &selection {
        AppliedSelection::SingleSection { matched, .. } => Some(*matched),
        _ => None,
    };
    let is_outline = matches!(selection, AppliedSelection::Outline);
    if matches!(selection, AppliedSelection::Rows { matched: false }) {
        doc.focus_outcome = Some(FocusOutcome::NoMatch);
    }
    let active_fragment_jump = if options.fragment_window_eligible()
        && matches!(
            selection,
            AppliedSelection::None | AppliedSelection::LiteralSource | AppliedSelection::PdfPages
        )
        && matches!(request, Selection::Body)
    {
        if resolved_fragment.is_none() && !pdf_pages && is_markdown {
            if let Some(FragmentTarget::Anchor(ref anchor)) = options.fragment {
                if let Some(start_offset) =
                    fragment::find_markdown_slug_offset(&doc.content, anchor)
                {
                    resolved_fragment = Some(fragment::ResolvedFragment {
                        label: anchor.clone(),
                        start_offset,
                        allow_heading_context: false,
                    });
                }
            }
        }
        if let Some(frag) = resolved_fragment.filter(|f| f.start_offset < doc.content.len()) {
            let start = ceil_char_boundary(&doc.content, frag.start_offset);
            let heading_prefix = if frag.allow_heading_context && start > 0 && is_markdown {
                let max_prefix = options.max_bytes.unwrap_or(0) / 4;
                fragment::enclosing_heading_prefix(&doc.content, start, max_prefix)
            } else {
                None
            };
            doc.fragment_matched = Some(frag.label);
            Some((start, heading_prefix))
        } else {
            if options.fragment.is_some() || options.fragment_rejected {
                doc.advise(
                    fragment_miss_warning
                        .as_deref()
                        .unwrap_or(fragment::FRAGMENT_NOT_FOUND_WARNING),
                );
            }
            None
        }
    } else {
        None
    };
    let mut project = |content: &str, fragment_jump: Option<(usize, Option<String>)>| {
        project_document(
            content,
            options,
            ctx.authenticated,
            doc.transcript,
            is_markdown,
            focused.take(),
            &mut doc.focus_outcome,
            fragment_jump,
        )
    };
    let projection = match selection {
        AppliedSelection::Rows { matched: false } if options.condense_focus_misses => Some(
            focus_stub(options.max_bytes.unwrap_or(focus::DEFAULT_FOCUS_MAX_BYTES)),
        ),
        AppliedSelection::Rows { matched } => {
            let mut slice = options.clone();
            slice.focus = None;
            slice
                .max_bytes
                .get_or_insert(focus::DEFAULT_FOCUS_MAX_BYTES);
            let mut result = apply_projection_or_slice(&doc.content, &slice);
            result.next_offset = None;
            if !matched {
                result.warning =
                    Some("focus query matched no rows; showing document prefix".into());
            }
            Some(result)
        }
        AppliedSelection::MultiSection(mut matches) => {
            report_section_misses(doc, &mut matches, ctx.authenticated);
            if matches.iter().all(|section| !section.matched) {
                let comment =
                    focus::section_miss_comment(doc.warning.as_deref().unwrap_or_default());
                apply_document_projection(
                    doc,
                    bounded_markdown_projection(&comment, options.max_bytes, None),
                );
            }
            doc.section_matches = matches;
            doc.truncated |= section_truncated;
            doc.next_offset = None;
            doc.slice_origin = SliceOrigin::default();
            return section_source;
        }
        AppliedSelection::SingleSection {
            matched: false,
            mut warning,
        } => {
            if ctx.authenticated {
                warning = Some(focus::AUTHENTICATED_SECTION_MISS.to_owned());
                doc.content.clear();
            }
            if doc.content.is_empty() {
                doc.content = focus::section_miss_comment(warning.as_deref().unwrap_or_default());
            }
            Some(bounded_markdown_projection(
                &doc.content,
                options.max_bytes,
                warning,
            ))
        }
        AppliedSelection::SingleSection { matched: true, .. } => Some(project(&doc.content, None)),
        AppliedSelection::Outline => options
            .max_bytes
            .map(|max| bounded_markdown_projection(&doc.content, Some(max), None)),
        AppliedSelection::None | AppliedSelection::LiteralSource | AppliedSelection::PdfPages => {
            let needs_projection = !matches!(request, Selection::Body)
                || options.offset > 0
                || active_fragment_jump.is_some()
                || options.max_bytes.is_some_and(|cap| doc.content.len() > cap);
            needs_projection.then(|| project(&doc.content, active_fragment_jump))
        }
    };
    let pre_projection = if let Some(projection) = projection {
        if options.condense_focus_misses && projection.content == "[No focus matches]" {
            doc.truncated = false;
        }
        let prev = apply_document_projection(doc, projection);
        if doc.fragment_matched.is_some() && doc.slice_origin.start_offset > 0 {
            doc.truncated = true;
        }
        Some(prev)
    } else {
        if !is_outline {
            doc.slice_origin.source_bytes = doc.content.len();
            doc.slice_origin.total_bytes = doc.content.len();
        }
        None
    };
    focus::annotate_with_whole_doc(
        doc,
        options,
        ctx.authenticated,
        pre_projection.as_deref(),
        source_complete,
        is_markdown,
    );
    if is_markdown
        && source_complete
        && !ctx.authenticated
        && doc.focus_outcome == Some(FocusOutcome::Ranked)
    {
        focus::suggest_only_child(doc, pre_projection.as_deref());
    }
    if let (Some(matched), Selection::Section(selector)) = (single, request) {
        let bytes = if matched {
            doc.slice_origin.source_bytes
        } else {
            0
        };
        let start = doc.slice_origin.prefix_bytes;
        doc.section_matches.push(SectionMatch {
            selector: if !matched && ctx.authenticated {
                "[redacted]".into()
            } else {
                selector.to_owned()
            },
            matched,
            content_bytes: bytes,
            truncated: matched && doc.truncated,
            warning: if matched { None } else { doc.warning.clone() },
            delivered_ranges: (bytes > 0)
                .then_some(start..start + bytes)
                .into_iter()
                .collect(),
        });
    }
    section_source.or(pre_projection)
}

fn scan_pre_slice_headings(markdown: &str, max_headings: usize) -> Vec<String> {
    let mut headings = Vec::new();
    let mut fence = cmark::FenceTracker::default();
    for line in markdown.lines() {
        if fence.step(line) != cmark::FenceLine::Outside {
            continue;
        }
        let trimmed = line.trim_start();
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let clean = sanitize_collapsed_text(rest.trim().trim_end_matches('#').trim(), 120);
                if !clean.is_empty() {
                    headings.push(clean);
                    if headings.len() >= max_headings {
                        break;
                    }
                }
            }
        }
    }
    headings
}

fn sanitize_extracted_document(doc: &mut ExtractedDocument, options: &ExtractOptions) {
    if strips_concealed_unicode(options) {
        strip_concealed_unicode(&mut doc.content);
        sanitize_title_field(&mut doc.title);
        for field in [&mut doc.author, &mut doc.published_date, &mut doc.warning] {
            if let Some(val) = field {
                strip_concealed_unicode(val);
                if val.trim().is_empty() {
                    *field = None;
                }
            }
        }
    }
}

fn apply_document_projection(doc: &mut ExtractedDocument, projection: ProjectionResult) -> String {
    let previous = std::mem::replace(&mut doc.content, projection.content);
    doc.truncated |= projection.truncated;
    doc.next_offset = projection.next_offset;
    doc.slice_origin = projection.slice_origin;
    if let Some(warning) = projection.warning {
        doc.advise(&warning);
    }
    previous
}

/// Detect binary payloads by MIME type or leading magic/NUL bytes (for missing/octet-stream MIMEs,
/// or always sniffing magic headers when `sniff_magic_always` is true).
/// Returns `Some(detected_mime)` when the payload is binary and unsafe for text extraction.
pub fn detect_binary_content(content_type: Option<&str>, body: &[u8]) -> Option<Option<String>> {
    detect_binary_content_with_magic_sniff(content_type, body, false)
}

/// Detect binary payloads with explicit precedence:
/// 1) declared binary MIME, 2) magic headers (always when `sniff_magic_always` is true),
/// 3) UTF-16 BOM / declared UTF-16 charset exemption, 4) generic NUL-byte sniffing.
pub fn detect_binary_content_with_magic_sniff(
    content_type: Option<&str>,
    body: &[u8],
    sniff_magic_always: bool,
) -> Option<Option<String>> {
    detect_binary_content_bounded(content_type, body, sniff_magic_always, 8192)
}

pub(crate) fn detect_binary_content_full(
    content_type: Option<&str>,
    body: &[u8],
) -> Option<Option<String>> {
    detect_binary_content_bounded(content_type, body, true, body.len())
}

pub(crate) fn detect_binary_for_path(
    content_type: Option<&str>,
    body: &[u8],
    path: &str,
    sniff_magic: bool,
) -> Option<Option<String>> {
    if extract_mime(content_type).as_deref() == Some("application/octet-stream")
        && transcript::octet_transcript(path, body)
    {
        return None;
    }
    detect_binary_content_bounded(content_type, body, sniff_magic, body.len())
}

fn detect_binary_content_bounded(
    content_type: Option<&str>,
    body: &[u8],
    sniff_magic_always: bool,
    nul_scan_limit: usize,
) -> Option<Option<String>> {
    let mime = extract_mime(content_type);

    if let Some(ref m) = mime {
        let is_binary_mime = matches!(
            m.as_str(),
            "application/pdf"
                | "application/x-pdf"
                | "application/octet-stream"
                | "application/zip"
                | "application/gzip"
                | "application/x-gzip"
                | "application/x-tar"
                | "application/wasm"
                | "application/x-executable"
                | "application/vnd.ms-excel"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        ) || m.starts_with("audio/")
            || m.starts_with("video/")
            || m.starts_with("font/")
            || (m.starts_with("image/") && m != "image/svg+xml");

        if is_binary_mime {
            return Some(Some(m.clone()));
        }
    }

    if !sniff_magic_always && mime.is_some() {
        return None;
    }

    if has_binary_magic_header(body) {
        return Some(None);
    }

    if is_declared_or_bom_utf16(content_type, body) {
        return None;
    }

    let inspect = &body[..body.len().min(nul_scan_limit)];
    if inspect.contains(&0) {
        return Some(mime);
    }

    None
}

pub(crate) fn detect_evidence_binary_content(
    content_type: Option<&str>,
    bytes: &[u8],
) -> Option<Option<String>> {
    if has_positive_html_prefix(bytes, content_type) {
        // Use the effective HTML type while retaining any declared charset.
        detect_binary_content_full(Some(&html_content_type(content_type)), bytes)
    } else {
        detect_binary_content_full(content_type, bytes)
    }
}

pub(crate) fn html_content_type(content_type: Option<&str>) -> String {
    content_type
        .and_then(|mime| mime.split_once(';'))
        .map_or_else(
            || "text/html".into(),
            |(_, parameters)| format!("text/html;{parameters}"),
        )
}

fn has_binary_magic_header(body: &[u8]) -> bool {
    const MAGICS: &[&[u8]] = &[
        b"%PDF-",
        b"\x89PNG\r\n\x1a\n",
        b"\xFF\xD8\xFF",
        b"GIF87a",
        b"GIF89a",
        b"PK\x03\x04",
        b"\x1F\x8B",
        b"\x00asm",
    ];
    MAGICS.iter().any(|magic| body.starts_with(magic))
}

fn is_declared_or_bom_utf16(content_type: Option<&str>, body: &[u8]) -> bool {
    if body.starts_with(&[0xFF, 0xFE]) || body.starts_with(&[0xFE, 0xFF]) {
        return true;
    }
    charset::extract_charset_from_content_type(content_type)
        .as_deref()
        .is_some_and(charset::is_utf16_label)
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectionResult {
    pub content: String,
    pub truncated: bool,
    pub next_offset: Option<usize>,
    pub slice_origin: SliceOrigin,
    pub warning: Option<String>,
}

/// Warns about the selectors without a section, which it leaves out for signed-in pages.
fn report_section_misses(
    doc: &mut ExtractedDocument,
    matches: &mut [SectionMatch],
    authenticated: bool,
) {
    if authenticated {
        for section in matches.iter_mut().filter(|section| !section.matched) {
            section.warning = Some(focus::AUTHENTICATED_SECTION_MISS.to_owned());
        }
    }
    let misses: Vec<_> = matches
        .iter()
        .filter(|section| !section.matched)
        .map(|section| format!("{:?}", section.selector))
        .collect();
    if misses.is_empty() {
        return;
    }
    let warning = if authenticated {
        focus::AUTHENTICATED_SECTION_MISS.to_owned()
    } else {
        format!(
            "section(s) not matched: {} — use --outline to inspect headings",
            misses.join(", ")
        )
    };
    doc.warning = Some(match doc.warning.take() {
        Some(previous) => format!("{previous}; {warning}"),
        None => warning,
    });
}

fn bounded_markdown_projection(
    content: &str,
    max_bytes: Option<usize>,
    warning: Option<String>,
) -> ProjectionResult {
    let (content, truncated) = match max_bytes {
        Some(max) => {
            let (content, truncated, _) = markdown::truncate_markdown_with_offset(content, max);
            (content, truncated)
        }
        None => (content.to_owned(), false),
    };
    ProjectionResult {
        content,
        truncated,
        next_offset: None,
        slice_origin: SliceOrigin::default(),
        warning,
    }
}

fn focus_stub(budget: usize) -> ProjectionResult {
    bounded_markdown_projection("[No focus matches]", Some(budget), None)
}

pub(crate) fn apply_projection_or_slice(
    content: &str,
    options: &ExtractOptions,
) -> ProjectionResult {
    project_document(
        content,
        options,
        false,
        false,
        options.format == OutputFormat::Markdown,
        None,
        &mut None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_document(
    content: &str,
    options: &ExtractOptions,
    authenticated: bool,
    transcript: bool,
    is_markdown: bool,
    focused: Option<(String, bool)>,
    outcome: &mut Option<FocusOutcome>,
    fragment_jump: Option<(usize, Option<String>)>,
) -> ProjectionResult {
    let mut max_bytes = options.max_bytes;
    let mut warning = None;
    if let Some(query) = options.focus.as_deref() {
        if matches!(options.format, OutputFormat::Markdown | OutputFormat::Text) {
            let budget = *max_bytes.get_or_insert(focus::DEFAULT_FOCUS_MAX_BYTES);
            if let Some((content, truncated)) = focused.or_else(|| {
                focus::focused_projection_with_source(
                    content,
                    query,
                    budget,
                    is_markdown,
                    transcript,
                )
            }) {
                return ProjectionResult {
                    content,
                    truncated,
                    next_offset: None,
                    slice_origin: SliceOrigin::default(),
                    warning: None,
                };
            }
            *outcome = Some(FocusOutcome::NoMatch);
            if options.condense_focus_misses {
                return focus_stub(budget);
            }
            let label = if authenticated {
                String::new()
            } else {
                format!(" {query:?}")
            };
            warning = Some(format!("focus query{label} matched no sections; showing document prefix — remove --focus (MCP focus) before --outline (outline=true) or --offset (offset)"));
        }
    }

    if options.outline && options.format == OutputFormat::Markdown {
        let outline = focus::extract_outline(content);
        return bounded_markdown_projection(&outline.content, options.max_bytes, outline.warning);
    }

    let working_str = content;
    let requested_offset = fragment_jump
        .as_ref()
        .map_or(options.offset, |(start, _)| *start);
    let mut start = if requested_offset >= working_str.len() {
        working_str.len()
    } else {
        ceil_char_boundary(working_str, requested_offset)
    };
    if start >= working_str.len() {
        let exceeded = requested_offset > 0 && !working_str.is_empty();
        let warn_msg = || {
            format!(
                "offset {} exceeds extracted content length ({} bytes)",
                requested_offset,
                working_str.len()
            )
        };
        let warning = if requested_offset < working_str.len() {
            Some(warn_msg())
        } else {
            warning.or_else(|| exceeded.then(warn_msg))
        };
        return ProjectionResult {
            content: String::new(),
            truncated: false,
            next_offset: None,
            slice_origin: SliceOrigin {
                start_offset: working_str.len(),
                prefix_bytes: 0,
                source_bytes: 0,
                total_bytes: working_str.len(),
                interior_rewrite: None,
            },
            warning,
        };
    }

    let mut fence_prefix: Option<String> = None;
    let mut owned_rem: Option<String> = None;
    let mut rem_map: Option<SliceRewrite> = None;
    if start > 0 && is_markdown {
        if let Some(fence) = cmark::code_block_ranges(working_str).into_iter().find(|s| {
            s.is_fenced
                && s.open_line_start <= start
                && if s.is_closed() {
                    start <= s.close_line_start
                } else {
                    start < s.range.end
                }
        }) {
            let on_top_opener =
                start == fence.open_line_start && !fence.is_nested_container(working_str);
            if !on_top_opener && fence.open_line_end < working_str.len() {
                start = start.max(fence.open_line_end);
                let body = &working_str[start..fence.close_line_start.max(start)];
                let (open_line, close_line) = markdown::standalone_fence_lines(&fence, body);
                fence_prefix = Some(open_line);
                let need_nl = if fence.is_closed() {
                    let close_slice = &working_str[fence.close_line_start..fence.range.end];
                    let indent = close_slice.bytes().take_while(|&b| b == b' ').count();
                    let rest = &close_slice[indent..];
                    let run = rest
                        .bytes()
                        .take_while(|&b| b == fence.fence_char as u8)
                        .count();
                    (indent >= 4 || rest.starts_with(['>', '\t']) || run < close_line.len()).then(
                        || {
                            if close_slice.ends_with("\r\n") {
                                "\r\n"
                            } else if close_slice.ends_with('\n') {
                                "\n"
                            } else {
                                ""
                            }
                        },
                    )
                } else {
                    (fence.range.end < working_str.len()).then_some("\n")
                };
                if let Some(nl) = need_nl {
                    let sep = if body.is_empty() || body.ends_with('\n') {
                        ""
                    } else {
                        "\n"
                    };
                    let rw_close_end = body.len() + sep.len() + close_line.len();
                    rem_map = Some(SliceRewrite {
                        orig_body_len: body.len(),
                        rw_close_end,
                        orig_tail_rel: fence.range.end - start,
                        rw_tail_rel: rw_close_end + nl.len(),
                    });
                    owned_rem = Some(format!(
                        "{body}{sep}{close_line}{nl}{}",
                        &working_str[fence.range.end..]
                    ));
                }
            }
        }
    }
    if fence_prefix.is_none() {
        if let Some((_, Some(heading_prefix))) = fragment_jump {
            fence_prefix = Some(heading_prefix);
        }
    }

    let rem = owned_rem.as_deref().unwrap_or(&working_str[start..]);
    let map_pos = |pos: usize, is_resume: bool| match rem_map {
        Some(rw) => rw.map_pos(pos, is_resume),
        None => pos,
    };
    match max_bytes {
        None => {
            let (out, prefix_bytes) = match fence_prefix.as_deref() {
                Some(fp) => (format!("{fp}{rem}"), fp.len()),
                None => (rem.to_string(), 0),
            };
            ProjectionResult {
                content: out,
                truncated: false,
                next_offset: None,
                slice_origin: SliceOrigin {
                    start_offset: start,
                    prefix_bytes,
                    source_bytes: working_str.len() - start,
                    total_bytes: working_str.len(),
                    interior_rewrite: rem_map,
                },
                warning,
            }
        }
        Some(cap) => {
            let whole = fence_prefix.as_deref().map_or(0, str::len) + rem.len();
            let max = if whole > cap {
                cap.saturating_sub(options.cut_line_bytes)
            } else {
                cap
            };
            let (out, trunc, resume, delivered, prefix_bytes, interior_rewrite) = if !is_markdown {
                let (out, trunc, resume, delivered) = truncate_utf8_with_source(rem, max);
                (out, trunc, resume, delivered, 0, None)
            } else if let Some(fp) = fence_prefix.as_deref() {
                let prefixed = format!("{fp}{rem}");
                let (out, trunc, resume, delivered) =
                    markdown::truncate_markdown_with_source(&prefixed, max);
                if trunc && delivered <= fp.len() {
                    let empty_out = if max <= TRUNCATED_SUFFIX.len() {
                        String::new()
                    } else {
                        let trimmed = TRUNCATED_SUFFIX.trim_start_matches('\n');
                        trimmed[..floor_char_boundary(trimmed, max)].to_string()
                    };
                    (empty_out, true, 0, 0, 0, None)
                } else {
                    (
                        out,
                        trunc,
                        map_pos(resume.saturating_sub(fp.len()), true),
                        map_pos(delivered.saturating_sub(fp.len()), false),
                        delivered.min(fp.len()),
                        rem_map,
                    )
                }
            } else {
                let (out, trunc, resume, delivered) = if options.focus.is_some() {
                    markdown::truncate_focused_markdown(rem, max)
                } else {
                    markdown::truncate_markdown_with_source(rem, max)
                };
                (out, trunc, resume, delivered, 0, None)
            };
            let next_offset =
                (trunc && delivered > 0 && resume > 0 && start + resume < working_str.len())
                    .then_some(start + resume);
            if is_markdown
                && trunc
                && delivered == 0
                && warning.is_none()
                && options.focus.is_none()
            {
                warning = Some(format!(
                    "No source bytes fit. Raise --max-bytes above {cap} or use --scope full."
                ));
            }
            ProjectionResult {
                content: out,
                truncated: trunc,
                next_offset,
                slice_origin: SliceOrigin {
                    start_offset: start,
                    prefix_bytes,
                    source_bytes: delivered,
                    total_bytes: working_str.len(),
                    interior_rewrite,
                },
                warning,
            }
        }
    }
}

pub fn truncate_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    let (out, truncated, _) = truncate_utf8_with_offset(text, max_bytes);
    (out, truncated)
}

pub(crate) fn truncate_utf8_with_offset(text: &str, max_bytes: usize) -> (String, bool, usize) {
    let (out, truncated, resume, _) = truncate_utf8_with_source(text, max_bytes);
    (out, truncated, resume)
}

pub(super) fn truncate_utf8_with_source(
    text: &str,
    max_bytes: usize,
) -> (String, bool, usize, usize) {
    if text.len() <= max_bytes {
        return (text.to_string(), false, text.len(), text.len());
    }
    if max_bytes == 0 {
        return (String::new(), !text.is_empty(), 0, 0);
    }

    if max_bytes <= TRUNCATED_SUFFIX.len() {
        let end = floor_char_boundary(text, max_bytes);
        return (
            text[..end].to_string(),
            true,
            markdown::advance_past_newline(text, end),
            end,
        );
    }

    let limit = max_bytes - TRUNCATED_SUFFIX.len();
    let end = choose_boundary_cut(text, limit);
    let mut out = String::with_capacity(end + TRUNCATED_SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(TRUNCATED_SUFFIX);
    (out, true, markdown::advance_past_newline(text, end), end)
}

pub(crate) fn choose_boundary_cut(text: &str, limit: usize) -> usize {
    let clamped = floor_char_boundary(text, limit);
    let window_start = (limit * 85) / 100;
    if let Some(rel_nl) = text[..clamped].rfind('\n') {
        if rel_nl >= window_start && rel_nl > 0 {
            return rel_nl;
        }
    }
    clamped
}

pub(crate) fn ceil_char_boundary(text: &str, offset: usize) -> usize {
    text.ceil_char_boundary(offset)
}

pub(crate) fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    s.floor_char_boundary(max_bytes)
}

fn heading_matches_title(heading: &str, title: &str) -> bool {
    let title_trimmed = title.trim();
    let visible_heading = find::markdown_visible_text_cow(heading);
    let matches_candidate = |cand: &str| {
        heading.eq_ignore_ascii_case(cand) || visible_heading.eq_ignore_ascii_case(cand)
    };
    if matches_candidate(title_trimmed) {
        return true;
    }
    for sep in [" | ", " - ", " — ", " – ", " :: ", " · ", " • "] {
        if title_trimmed.contains(sep)
            && title_trimmed
                .split(sep)
                .map(str::trim)
                .any(|seg| !seg.is_empty() && matches_candidate(seg))
        {
            return true;
        }
    }
    false
}

pub(crate) fn normalize_navigation_title(raw: &str) -> Option<String> {
    normalize_navigation_title_parts(std::iter::once(raw))
}

fn normalize_navigation_title_parts<'a>(parts: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut text = String::new();
    let mut pending_space = false;
    let mut count = 0;
    for ch in parts.flat_map(str::chars) {
        if ch.is_whitespace() {
            pending_space = !text.is_empty();
            continue;
        }
        if pending_space {
            text.push(' ');
            pending_space = false;
            count += 1;
            if count == 120 {
                break;
            }
        }
        text.push(ch);
        count += 1;
        if count == 120 {
            break;
        }
    }
    (!text.is_empty()).then_some(text)
}

pub(crate) fn starts_with_title_heading(md: &str, title: &str) -> bool {
    let mut fence = cmark::FenceTracker::default();
    let mut checked = 0usize;
    for raw_line in md.lines() {
        if fence.step(raw_line) != cmark::FenceLine::Outside {
            return false;
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((level, _, heading)) = markdown::split_atx_heading(trimmed) {
            return level == 1 && heading_matches_title(heading, title);
        }
        checked += 1;
        if checked >= 6 || trimmed.len() > 200 {
            return false;
        }
    }
    false
}

pub fn extract_mime(content_type: Option<&str>) -> Option<String> {
    let ct = content_type?;
    let mime = ct.split(';').next()?.trim().to_ascii_lowercase();
    (!mime.is_empty()).then_some(mime)
}

pub fn is_html_content_type(content_type: Option<&str>) -> bool {
    match extract_mime(content_type).as_deref() {
        None => true,
        Some("text/html" | "application/xhtml+xml") => true,
        Some(_) => false,
    }
}

pub(crate) const HTML_PREFIX_BYTES: usize = 8 * 1024;

/// Recognize an HTML document marker after optional whitespace and HTML comments.
pub fn has_positive_html_prefix(bytes: &[u8], content_type: Option<&str>) -> bool {
    let prefix = decode_text_bytes(&bytes[..bytes.len().min(HTML_PREFIX_BYTES)], content_type);
    let mut rest = prefix.trim_start();
    while let Some(comment) = rest.strip_prefix("<!--") {
        let Some((_, following)) = comment.split_once("-->") else {
            return false;
        };
        rest = following.trim_start();
    }
    let Some(tag) = rest.strip_prefix('<') else {
        return false;
    };
    let name = tag
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '/' | '>'))
        .next()
        .unwrap_or_default();
    if name.eq_ignore_ascii_case("!doctype") {
        let document_type = tag[name.len()..].trim_start();
        return document_type
            .split(|ch: char| ch.is_ascii_whitespace() || ch == '>')
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("html"));
    }
    ["html", "head", "body", "meta", "script"]
        .iter()
        .any(|html| name.eq_ignore_ascii_case(html))
}

fn ends_with_ascii_ignore_case(bytes: &[u8], suffix: &[u8]) -> bool {
    bytes.len() >= suffix.len() && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

pub fn url_path_ends_with_pdf(path: &str) -> bool {
    ends_with_ascii_ignore_case(path.trim_end_matches('/').as_bytes(), b".pdf")
}

pub(crate) fn is_pdf_content_type(content_type: Option<&str>) -> bool {
    matches!(
        extract_mime(content_type).as_deref(),
        Some("application/pdf" | "application/x-pdf")
    )
}

/// Ordered PDF detection per Milestone 10 §5.1:
/// requires `%PDF-` magic within the first 1,024 bytes, non-HTML content, and either
/// `application/pdf` / `application/x-pdf` MIME or (`application/octet-stream`/absent + `.pdf` path).
/// Returns true if a `%PDF-` header marker appears within the leading 1,024 bytes
/// (matching ISO 32000-1 §7.5.2 while avoiding full-buffer scans).
pub fn has_pdf_magic(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    head.windows(5).any(|w| w == b"%PDF-")
}

pub fn is_verified_pdf_payload(content_type: Option<&str>, url_path: &str, bytes: &[u8]) -> bool {
    let mime = extract_mime(content_type);
    if matches!(mime.as_deref(), Some("text/html" | "application/xhtml+xml"))
        || has_positive_html_prefix(bytes, content_type)
    {
        return false;
    }
    if !has_pdf_magic(bytes) {
        return false;
    }
    match mime.as_deref() {
        Some("application/pdf" | "application/x-pdf") => true,
        None | Some("application/octet-stream") => url_path_ends_with_pdf(url_path),
        Some(_) => false,
    }
}

fn is_passthrough_non_html(content_type: Option<&str>) -> bool {
    let Some(mime) = extract_mime(content_type) else {
        return false;
    };
    if mime == "text/html" || mime == "application/xhtml+xml" {
        return false;
    }
    mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/ecmascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/graphql"
                | "image/svg+xml"
        )
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

#[cfg(test)]
mod document_tests {
    use super::*;

    #[test]
    fn standalone_svg_keeps_labels_and_preserves_full_xml() {
        let url = ::url::Url::parse("https://example.org/diagram.svg").unwrap();
        let svg = r#"<?xml version="1.0"?><svg><title>Architecture</title><desc>Request flow</desc>
            <defs><text>Unused</text></defs><path d="M0 0"/><text><tspan>SQL</tspan><tspan>Compiler</tspan></text></svg>"#;
        for scope in [
            ExtractionScope::Clean,
            ExtractionScope::Article,
            ExtractionScope::Full,
        ] {
            let options = ExtractOptions {
                scope,
                ..Default::default()
            };
            let doc = extract_document(svg, &url, Some("image/svg+xml"), &options).unwrap();
            if scope == ExtractionScope::Full {
                assert_eq!(doc.content, svg);
            } else {
                assert!(!doc.content.contains("--raw"));
                assert_eq!(doc.title.as_deref(), Some("Architecture"));
                assert!(
                    doc.content
                        .starts_with("# Architecture\n\nRequest flow\n\nSQL Compiler"),
                    "{}",
                    doc.content
                );
                assert!(!doc.content.contains("Unused"));
                assert!(!doc.content.contains("<path"));
            }
        }
        let fetch_options = ExtractOptions {
            source_access: SourceAccess::OriginalBytes,
            ..Default::default()
        };
        for input in [svg, "<svg><path d='M0 0'/></svg>"] {
            let doc = extract_document(input, &url, Some("image/svg+xml"), &fetch_options).unwrap();
            assert!(doc.content.contains("--scope full or --raw"));
        }
        let label = "Long chart label ".repeat(7);
        let mime = crate::fetch::infer_offline_content_type(None, url.path());
        assert_eq!(mime, "image/svg+xml");
        assert_eq!(
            crate::fetch::infer_offline_content_type(Some("svg"), ""),
            mime
        );
        let chart = format!("<svg><text>{label}</text></svg>");
        assert!(
            extract_document(&chart, &url, Some(mime), &Default::default())
                .unwrap()
                .content
                .contains(label.trim())
        );
        let icon = extract_document(
            "<svg><path d='M1 1'/></svg>",
            &url,
            None,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(
            icon.content,
            "[SVG graphic: no embedded text labels; pass --scope full for XML]"
        );
    }

    #[test]
    fn offline_relative_embeds_render_without_indexing() {
        let base = ::url::Url::parse(super::url::OFFLINE_NO_BASE_URL).unwrap();
        let doc = extract_document(
            r#"<object data="object.svg"></object><embed src="graphic.svg">"#,
            &base,
            Some("text/html"),
            &Default::default(),
        )
        .unwrap();
        assert!(
            doc.content.contains("![diagram](object.svg)")
                && doc.content.contains("![diagram](graphic.svg)"),
            "{}",
            doc.content
        );
        assert!(doc.resources.is_empty());
    }

    #[test]
    fn embedded_svg_uses_docbook_caption_and_skips_non_diagrams() {
        let url = ::url::Url::parse("https://example.org/manual").unwrap();
        let html = r#"<main><div class="figure"><p class="title">Page Layout</p>
            <div class="mediaobject"><object type="image/svg+xml" width="100%" data="/layout"></object></div></div>
            <embed src="/flow.SVG?v=1"><object type="application/x-shockwave-flash" data="/bad"></object>
            <object type="image/svg+xml" data=""></object><embed width="1" src="/tracker.svg">
            <object type="image/svg+xml" data="javascript:void(0)"></object></main>"#;
        let doc = extract_document(html, &url, Some("text/html"), &Default::default()).unwrap();
        assert_eq!(doc.resources.len(), 2, "{:?}", doc.resources);
        assert_eq!(doc.resources[0].label.as_deref(), Some("Page Layout"));
        assert!(doc
            .resources
            .iter()
            .all(|r| r.kind == ResourceKind::Diagram && r.salience == ResourceSalience::High));
        assert!(
            doc.content
                .contains("![Page Layout](https://example.org/layout)"),
            "{}",
            doc.content
        );
        assert!(doc
            .content
            .contains("![diagram](https://example.org/flow.SVG?v=1)"));
        assert_eq!(doc.content.matches("![").count(), 2);
    }

    #[test]
    fn feed_links_require_alternate_rel_and_feed_mime() {
        let url = ::url::Url::parse("https://example.org/manual").unwrap();
        let html = r#"<head>
            <link rel="alternate" type="application/rss+xml" href="/rss">
            <link rel="alternate" type="application/feed+json" href="/json">
            <link rel="next Alternate" type="Application/Atom+XML; charset=UTF-8" href="/atom" title="News">
            <link rel="alternate" type="text/html" href="/de">
            <link rel="not-alternate" type="application/rss+xml" href="/wrong">
            <link rel="alternate" type="application/rss+xml" href="javascript:void(0)">
            </head><main><h1>Blog</h1></main>"#;
        let doc = extract_document(html, &url, Some("text/html"), &Default::default()).unwrap();
        assert_eq!(doc.resources.len(), 3);
        assert_eq!(doc.resources[2].label.as_deref(), Some("News"));
        assert_eq!(
            doc.resources[2].mime_hint.as_deref(),
            Some("application/atom+xml")
        );
        assert!(doc
            .resources
            .iter()
            .all(|r| r.kind == ResourceKind::Document
                && r.salience == ResourceSalience::Medium
                && r.section_heading.is_none()));
    }

    #[test]
    fn headings_and_all_unmatched_selectors_survive_projection() {
        let url = ::url::Url::parse("https://example.org").unwrap();
        for first in ["2. http message components", "Allocator API", "Missing"] {
            let options = ExtractOptions {
                sections: vec![first.into(), "Lost".into(), "Absent".into()],
                ..Default::default()
            };
            let doc = extract_document("<main><h2><a href='#two'>2.</a> HTTP Message Components</h2><p>Example</p><h3><code>Allocator</code> <strong>API</strong></h3><p>Details</p></main>", &url,Some("text/html"),&options).unwrap();
            let warning = doc.warning.unwrap();
            assert!(
                warning.contains("Lost")
                    && warning.contains("Absent")
                    && warning.contains("--outline")
            );
            assert_eq!(warning.contains("Missing"), first == "Missing");
            assert_eq!(
                doc.content.contains("Details"),
                first != "Missing",
                "{}",
                doc.content
            );
            assert!(!doc.content.contains(r"2\."));
        }
        let section = focus::extract_section_with_redaction(
            r"## 5\. \[Read\-Only\] **Files** __API__ \#1",
            "5. [Read-Only] Files API #1",
            false,
            false,
        );
        assert!(section.matched);
    }

    #[test]
    fn section_selectors_keep_literal_identifier_punctuation() {
        let url = ::url::Url::parse("https://example.org").unwrap();
        for (mime, body, selector) in [
            (
                "text/html",
                "<main><h2>char*</h2><p>wanted</p><h2>char</h2><p>other</p></main>",
                "char*",
            ),
            (
                "text/html",
                "<main><h2><code>char*</code></h2><p>wanted</p><h2>char</h2><p>other</p></main>",
                "char*",
            ),
            (
                "text/markdown",
                "## `__init__`\n\nwanted\n\n## init\n\nother",
                "__init__",
            ),
        ] {
            let opts = ExtractOptions {
                sections: vec![selector.into()],
                ..Default::default()
            };
            let doc = extract_document(body, &url, Some(mime), &opts).unwrap();
            assert!(
                doc.content.contains("wanted") && !doc.content.contains("other"),
                "{}",
                doc.content
            );
        }
    }

    #[test]
    fn octet_stream_requires_text_and_transcript_signature() {
        let ct = Some("application/octet-stream");
        let url = ::url::Url::parse("https://example.org/talk.srt").unwrap();
        for body in [
            "1\n00:00:01,000 --> 00:00:03,000\nHello",
            "WEBVTT\n\n00:01.000 --> 00:03.000\nHello",
        ] {
            assert!(detect_binary_for_path(ct, body.as_bytes(), url.path(), true).is_none());
            assert!(detect_binary_for_path(ct, body.as_bytes(), "/x.bin", true).is_some());
            assert!(detect_binary_content(ct, body.as_bytes()).is_some());
            let doc = extract_document_bytes(body.as_bytes(), &url, ct, &ExtractOptions::default())
                .unwrap();
            assert_eq!(doc.content, "[00:01] Hello");
        }
        for body in [
            b"WEBVTT\n\xff".as_slice(),
            b"WEBVTT\n\0",
            b"WEBVTTx",
            b"WEBVTT comment",
            b"WEBVTT\n\n00:01.000 --> 00:03.000\n",
            b"WEBVTT\n\nNOTE\n00:01.000 --> 00:03.000\nignored",
            b"1\n00:00:00,000 --> nope\nHello",
            b"ordinary text",
        ] {
            assert!(detect_binary_for_path(ct, body, "/x.vtt", true).is_some());
        }
        let body="WEBVTT\n\n00:00.000 --> 00:01.000\nHi\n\n00:10.000 --> 00:11.000\nThere\n\n01:00.000 --> 01:01.000\nAgain\n\n01:02.000 --> 01:04.000\n<v Bob>Bye";
        let doc = extract_document(body, &url, ct, &ExtractOptions::default()).unwrap();
        assert_eq!(
            doc.content,
            "[00:00] Hi\nThere\n[01:00] Again\n[01:02] **[Bob]:** Bye"
        );
    }

    #[test]
    fn json_extensions_need_a_structured_prefix() {
        for ext in ["JSON", "ndjson", "jsonl"] {
            let url = ::url::Url::parse(&format!("https://example.org/data.{ext}")).unwrap();
            let mime = Some("text/plain");
            assert!(effective_data_format(mime, &url, b"<html>").is_none());
            let fmt = effective_data_format(mime, &url, b" \n {").unwrap();
            assert_eq!(
                fmt,
                if ext == "JSON" {
                    data::DataFormat::Json
                } else {
                    data::DataFormat::Ndjson
                }
            );
        }
    }

    #[test]
    fn ascii_suffix_checks_handle_multibyte_utf8_paths() {
        assert!(!url_path_ends_with_pdf("/日本語"));
        assert!(!url_path_ends_with_pdf("/🚀"));
        assert!(url_path_ends_with_pdf("/日本語/paper.PDF/"));

        let csv_url = ::url::Url::parse("https://example.com/data/table.CSV").unwrap();
        assert_eq!(
            effective_data_format(Some("text/plain"), &csv_url, b""),
            Some(data::DataFormat::Csv)
        );
        let non_ascii_url = ::url::Url::parse("https://example.com/%E6%97%A5").unwrap();
        assert_eq!(
            effective_data_format(Some("text/plain"), &non_ascii_url, b""),
            None
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_body_text_warning_needs_pruned_page_text_and_an_empty_extraction() {
        let url = ::url::Url::parse("https://example.net/listings").unwrap();
        let chrome = "Tenancy deposits are held with the national deposit scheme. ".repeat(6);
        let page = |main: &str, footer: &str| {
            format!(
                "<html><head><title>Flats to rent - Tidewater</title></head><body>\
                 <main>{main}</main><footer><p>{footer}</p></footer>\
                 <script src=/app.js></script></body></html>"
            )
        };
        let warning = |html: &str, format: OutputFormat, scope: ExtractionScope| {
            let options = ExtractOptions {
                format,
                scope,
                ..Default::default()
            };
            extract_document(html, &url, Some("text/html"), &options)
                .unwrap()
                .warning
        };
        use ExtractionScope::{Clean, Full};
        use OutputFormat::{Html, Markdown, Text};

        // Nothing but the title, or a heading that repeats it, came out.
        for main in ["<div id=results></div>", "<h1>Flats to rent</h1>"] {
            let html = page(main, &chrome);
            for format in [Markdown, Text] {
                let warning = warning(&html, format, Clean).unwrap();
                assert!(warning.contains("no body text was extracted"), "{warning}");
                assert!(warning.contains("--scope full"), "{warning}");
            }
        }

        let body = "The flat has two bedrooms and faces the harbour. ".repeat(6);
        for (html, format, scope) in [
            // The page has body text.
            (page(&format!("<p>{body}</p>"), &chrome), Markdown, Clean),
            (page("<p>Two bedrooms.</p>", &chrome), Markdown, Clean),
            (page("<p>Two bedrooms.</p>", &chrome), Text, Clean),
            // The page has almost no text at all, which is the shell case.
            (page("<div id=results></div>", "Terms"), Markdown, Clean),
            // Full scope keeps the footer, and raw HTML is not an extraction.
            (page("<div id=results></div>", &chrome), Markdown, Full),
            (page("<div id=results></div>", &chrome), Html, Clean),
        ] {
            assert_eq!(warning(&html, format, scope), None, "{html}");
        }

        // Hidden text counts as page text that did not come out.
        let hidden = format!("<title>Flats</title><body><div hidden><p>{body}</p></div></body>");
        assert!(warning(&hidden, Markdown, Clean).is_some());
        assert_eq!(warning(&hidden, Markdown, Full), None);
    }

    #[test]
    fn oversized_fence_opening_requires_larger_page() {
        let body = format!("```{}\ncode\n```", "x".repeat(33000));
        let page = apply_projection_or_slice(
            &body,
            &ExtractOptions {
                max_bytes: Some(32768),
                ..Default::default()
            },
        );
        assert!(
            page.truncated && page.next_offset.is_none() && page.slice_origin.source_bytes == 0
        );
        let warning = page.warning.unwrap();
        assert!(warning.contains("--max-bytes") && warning.contains("--scope full"));
    }

    #[test]
    fn authenticated_focus_miss_redacts_final_warning_and_repairs_fence() {
        for query in ["secretIdentifier", "secretIdentifier.hidden"] {
            let draft: ExtractedDocumentDraft =
                ExtractedDocument::plain(None, "~~~json\nhidden".into(), false).into();
            let options = ExtractOptions {
                focus: Some(query.into()),
                ..Default::default()
            };
            let doc = draft.finish(&options, &ProjectionContext::local(false, true));
            assert!(doc.content.ends_with("\n~~~"));
            let warning = doc.warning.unwrap();
            assert!(warning.contains("matched no sections"));
            assert!(!format!("warning: {warning}").contains("secretIdentifier"));
            assert!(!serde_json::json!({"warning":warning})
                .to_string()
                .contains("secretIdentifier"));
        }
    }

    #[test]
    fn focus_literals_check_only_excerpt_and_redact_private_queries() {
        let check = |query: &str, private| {
            let draft: ExtractedDocumentDraft = ExtractedDocument::plain(
                None,
                r"# Pool migration

Use connect\_pool with v2.50 and [the guide](https://docs.test/secretIdentifier)."
                    .into(),
                false,
            )
            .into();
            draft.finish(
                &ExtractOptions {
                    focus: Some(query.to_owned()),
                    ..Default::default()
                },
                &ProjectionContext::local(false, private),
            )
        };
        let hit = check(r#"pool migration connect_pool v2.50 "the guide""#, false);
        assert_eq!(
            hit.focus_outcome,
            Some(FocusOutcome::Ranked),
            "{:?}",
            hit.warning
        );
        assert!(hit.warning.is_none());
        let miss = check("pool migration secretIdentifier", true);
        assert_eq!(miss.focus_outcome, Some(FocusOutcome::MissingLiteral));
        assert!(!miss.warning.unwrap().contains("secretIdentifier"));
        let miss = check("missing_symbol", false);
        assert_eq!(miss.focus_outcome, Some(FocusOutcome::NoMatch));
        assert!(miss.warning.unwrap().contains("remove --focus"));
    }

    #[test]
    fn terminal_escape_and_control_sanitization_covers_csi_osc_c1_unterminated_and_newlines() {
        // 1. strip_terminal_escapes_and_controls: CSI, OSC 52 (BEL & ST), C1 CSI/OSC, NEL, controls, literal preservation.
        let mut s = String::from(
            "\x1b[31mred\x1b[0m \x1b]52;c;ZGF0YQ==\x07bel \x1b]52;c;c2VjcmV0\x1b\\st \x1b]0;c1st\u{009C}end \u{009B}1;32mgreen\u{009B}0m \u{009D}52;c;eHl6\x07c1osc\u{0085}next\x00\x07\x08\x7F\tkeep\r\n[31m literal",
        );
        strip_terminal_escapes_and_controls(&mut s);
        assert_eq!(s, "red bel st end green c1osc\nnext\tkeep\r\n[31m literal");

        // Unterminated CSI/OSC introducers strip only the introducer and preserve following prose.
        // Non-VT100 2-byte pairs like `\x1bW` drop only ESC and never eat `'W'`.
        let mut unterminated = String::from(
            "\x1b]52;c;unterminated prose\n\x1b[31;1\nstill here\n\u{009D}c1 prose\n\u{009B}31\nafter c1\n8288\x1bWeb\x1bcreset\x1b",
        );
        strip_terminal_escapes_and_controls(&mut unterminated);
        assert_eq!(
            unterminated,
            "52;c;unterminated prose\n31;1\nstill here\nc1 prose\n31\nafter c1\n8288Webreset"
        );

        // 2. sanitize_terminal_text: maps lone `\r` -> `\n`, normalizes `\r\n` -> `\n`, maps NEL -> `\n`, preserves literal `[31m`.
        assert_eq!(
            sanitize_terminal_text("fake\roverwrite\r\nline2\u{0085}line3 \x1b[31mred\x1b[0m [31m"),
            "fake\noverwrite\nline2\nline3 red [31m"
        );
        let plain = sanitize_terminal_text("plain text with [31m and \t\n");
        assert!(matches!(plain, std::borrow::Cow::Borrowed(_)));
        assert_eq!(plain, "plain text with [31m and \t\n");

        // 3. sanitize_terminal_line: strips `\r`, `\n`, `\t`, NEL, and all escape sequences while preserving literal `[31m`.
        assert_eq!(
            sanitize_terminal_line(
                "line1\r\nline2\rline3\u{0085}line4\t\x1b]52;c;ZGF0YQ==\x07[31m"
            ),
            "line1line2line3line4[31m"
        );
        let plain_line = sanitize_terminal_line("single line [31m");
        assert!(matches!(plain_line, std::borrow::Cow::Borrowed(_)));
        assert_eq!(plain_line, "single line [31m");

        // 4. sanitize_single_line_text covers Drop, Space, and WsSpace bare-control modes.
        let clean_single = sanitize_single_line_text("Already clean", BareControlMode::WsSpace);
        assert!(matches!(clean_single, std::borrow::Cow::Borrowed(_)));
        assert_eq!(clean_single, "Already clean");
        assert_eq!(
            sanitize_single_line_text(
                "a\x00b\x07c\x0bd\x0ce\x1cf\x1b]0;hide\x0bme\x07g",
                BareControlMode::WsSpace
            ),
            "abc d e fg"
        );
        assert_eq!(
            sanitize_single_line_text("a\x00b\x0cb", BareControlMode::Drop),
            "abb"
        );
        assert_eq!(
            sanitize_single_line_text("a\x00b\x0cb", BareControlMode::Space),
            "a b b"
        );
    }

    #[test]
    fn clean_and_article_markdown_strip_csi_and_osc_without_residue_while_preserving_full_and_literal(
    ) {
        let url = ::url::Url::parse("https://example.org/terminal").unwrap();
        let html = concat!(
            "<!doctype html><html><head><title>\x1b[31mStatus\x1b[0m</title></head>",
            "<body><main><article>",
            "<h1>\x1b[31mStatus\x1b[0m</h1>",
            "<p>\x1b[31mred\x1b[0m and \x1b]52;c;ZGF0YQ==\x07safe and \x1b]52;c;c2VjcmV0\x1b\\ok</p>",
            "<p>Literal [31m stays intact and <code>\x1b[32minline_fn\x1b[0m</code> works.</p>",
            "<pre><code>\x1b[31mfn main() {}\x1b[0m\n</code></pre>",
            "<p><img src=\"/chart.png\" alt=\"\x1b[31mChart\x1b[0m\" title=\"\x1b]0;evil\x07Caption\"></p>",
            "</article></main></body></html>",
        );

        for scope in [ExtractionScope::Clean, ExtractionScope::Article] {
            let opts = ExtractOptions {
                scope,
                ..Default::default()
            };
            let doc = extract_document(html, &url, Some("text/html"), &opts).unwrap();
            assert_eq!(doc.title.as_deref(), Some("Status"));
            assert!(
                !doc.content.contains('\x1b'),
                "{scope:?}: {:?}",
                doc.content
            );
            assert!(
                !doc.content.contains("52;c;ZGF0YQ==")
                    && !doc.content.contains("52;c;c2VjcmV0")
                    && !doc.content.contains("[0m")
                    && !doc.content.contains("[32m")
                    && !doc.content.contains("evil"),
                "{scope:?}: {:?}",
                doc.content
            );
            // No leaked `[31mred` or duplicate title heading.
            assert!(
                !doc.content.contains("31mred"),
                "{scope:?}: {:?}",
                doc.content
            );
            assert_eq!(
                doc.content.matches("# Status").count(),
                1,
                "{}",
                doc.content
            );
            assert!(
                doc.content.contains("red and safe and ok")
                    && doc.content.contains("31m stays intact")
                    && doc.content.contains("`inline_fn`")
                    && doc.content.contains("fn main() {}")
                    && doc
                        .content
                        .contains("![Chart](https://example.org/chart.png \"Caption\")"),
                "{scope:?}: {:?}",
                doc.content
            );
        }

        // Full scope and HTML output preserve raw ESC/OSC bytes.
        let full = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                scope: ExtractionScope::Full,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            full.content.contains("\x1b[31mfn main() {}\x1b[0m")
                && full.content.contains("52;c;ZGF0YQ==\x07")
                && full.content.contains('\x1b'),
            "{:?}",
            full.content
        );

        let raw_html = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                format: OutputFormat::Html,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            raw_html.content.contains("\x1b[31mred\x1b[0m")
                && raw_html.content.contains("\x1b]52;c;ZGF0YQ==\x07")
        );
    }

    #[test]
    fn sanitize_extracted_document_cleans_warning_field() {
        let draft: ExtractedDocumentDraft = ExtractedDocument::plain(
            Some("\x1b[31mTitle\x1b[0m".into()),
            "Body text".into(),
            false,
        )
        .with_warning(Some(
            "\x1b[31malert\x1b[0m \x1b]52;c;ZGF0YQ==\x07\u{202E}clean".into(),
        ))
        .into();
        let doc = draft.finalize(&ExtractOptions::default(), false);
        assert_eq!(doc.title.as_deref(), Some("Title"));
        assert_eq!(doc.warning.as_deref(), Some("alert clean"));

        let only_controls: ExtractedDocumentDraft =
            ExtractedDocument::plain(Some("\x1b".into()), "Body".into(), false)
                .with_warning(Some("\x1b]52;c;ZGF0YQ==\x07\u{E0041}".into()))
                .into();
        let cleaned = only_controls.finalize(&ExtractOptions::default(), false);
        assert!(cleaned.title.is_none(), "{:?}", cleaned.title);
        assert!(cleaned.warning.is_none(), "{:?}", cleaned.warning);

        // Title sanitization strips complete ESC/C1 sequences with zero space and maps bare controls to spaces.
        let url = ::url::Url::parse("https://example.org/rfc").unwrap();
        let bare_esc_doc = extract_document(
            "<title>RFC\n8288&#27;Web Linking</title><pre>Specification</pre>",
            &url,
            Some("text/html"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(
            bare_esc_doc.title.as_deref(),
            Some("RFC 8288 Web Linking"),
            "{:?}",
            bare_esc_doc.title
        );

        let csi_title_doc = extract_document(
            "<head><title>Alert: &#27;[31mred&#27;[0m</title></head><body><p>Body</p></body>",
            &url,
            Some("text/html"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(csi_title_doc.title.as_deref(), Some("Alert: red"));
    }

    #[test]
    fn feed_projection_and_openapi_with_embedded_esc_osc_keep_valid_offsets_without_panic() {
        // 1. RSS feed with embedded CSI/OSC/C1 in titles and descriptions exercised through feed::project.
        let feed_url = ::url::Url::parse("https://example.org/feed.xml").unwrap();
        let rss = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<rss version=\"2.0\"><channel>",
            "<title>\x1b[31mTech Feed\x1b[0m</title>",
            "<item><title>\x1b]52;c;ZGF0YQ==\x07Alpha Entry</title>",
            "<link>https://example.org/1</link>",
            "<description>First \x1b[32msummary\x1b[0m details.</description></item>",
            "<item><title>\u{009B}1mBeta Entry\u{009B}0m</title>",
            "<link>https://example.org/2</link>",
            "<description>Second \u{009D}0;spoof\u{009C}payload details.</description></item>",
            "</channel></rss>",
        );

        for opts in [
            ExtractOptions::default(),
            ExtractOptions {
                focus: Some("Beta".into()),
                ..Default::default()
            },
            ExtractOptions {
                sections: vec!["Beta Entry".into()],
                ..Default::default()
            },
            ExtractOptions {
                offset: 12,
                max_bytes: Some(200),
                ..Default::default()
            },
        ] {
            let doc = extract_document(rss, &feed_url, Some("application/rss+xml"), &opts).unwrap();
            assert!(!doc.content.contains('\x1b'), "{opts:?}: {:?}", doc.content);
            assert!(
                !doc.content.contains("52;c;ZGF0YQ==")
                    && !doc.content.contains("spoof")
                    && !doc.content.contains("[31m")
                    && !doc.content.contains("[32m"),
                "{opts:?}: {:?}",
                doc.content
            );
            if opts.focus.is_some() || !opts.sections.is_empty() {
                assert!(
                    doc.content.contains("Beta Entry") && doc.content.contains("payload details"),
                    "{opts:?}: {:?}",
                    doc.content
                );
            }
        }

        // 2. OpenAPI 3.0.3 with embedded CSI/OSC/C1 in title, summary, description, schema names,
        // unresolved $ref path, plus literal `[31m` without ESC.
        let api_url = ::url::Url::parse("https://api.example.org/openapi.json").unwrap();
        let spec = serde_json::json!({
            "openapi": "3.0.3",
            "info": {
                "title": "\u{001b}[31mWidget API\u{001b}[0m",
                "version": "1.0.0"
            },
            "paths": {
                "/widgets": {
                    "get": {
                        "operationId": "listWidgets",
                        "summary": "\u{001b}]52;c;ZGF0YQ==\u{0007}List all widgets literal [31m",
                        "responses": {
                            "200": { "description": "\u{009b}32mOK\u{009b}0m \u{009d}0;spoof\u{009c}done" }
                        }
                    }
                },
                "/broken/\u{001b}[31mref\u{001b}[0m": {
                    "$ref": "#/components/pathItems/Missing"
                }
            },
            "components": {
                "schemas": {
                    "\u{001b}[33mWidget\u{001b}[0m": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" }
                        }
                    }
                }
            }
        })
        .to_string();

        for format in [OutputFormat::Markdown, OutputFormat::Text] {
            let opts = ExtractOptions {
                format,
                ..Default::default()
            };
            let draft = extract_document_bytes_draft(
                spec.as_bytes(),
                &api_url,
                Some("application/json"),
                &opts,
            )
            .unwrap();
            let spans = draft.open_api_spans.clone();
            if format == OutputFormat::Markdown {
                assert!(!spans.is_empty(), "expected OpenAPI projection unit spans");
            }
            let doc = draft.finalize(&opts, false);
            assert!(
                !doc.content.contains('\x1b')
                    && !doc.content.contains('\x07')
                    && !doc.content.contains('\u{009B}')
                    && !doc.content.contains('\u{009D}')
                    && !doc.content.contains("52;c;ZGF0YQ==")
                    && !doc.content.contains("spoof")
                    && !doc.content.contains("32m")
                    && !doc.content.contains("[33m")
                    && !doc.content.contains("[0m")
                    && !doc.content.contains("[31mWidget")
                    && !doc.content.contains("[31mref"),
                "{format:?}: {:?}",
                doc.content
            );
            assert!(
                doc.content.contains("Widget API")
                    && doc.content.contains("List all widgets literal [31m")
                    && doc.content.contains("OK done"),
                "{format:?}: {:?}",
                doc.content
            );
            if let Some(warning) = doc.warning.as_deref() {
                assert!(
                    !warning.contains('\x1b') && !warning.contains("[31m"),
                    "{warning:?}"
                );
            }
            for span in &spans {
                assert!(
                    span.byte_start <= doc.content.len()
                        && doc.content.is_char_boundary(span.byte_start),
                    "invalid span offset {} for len {}",
                    span.byte_start,
                    doc.content.len()
                );
                assert!(
                    !span.heading.contains('\x1b')
                        && !span.heading.contains("[31m")
                        && !span.alignment_key.contains('\x1b')
                        && !span.alignment_key.contains("[31m"),
                    "unsanitized span metadata: {:?}",
                    span
                );
                let slice = &doc.content[span.byte_start..];
                assert!(!slice.is_empty(), "empty slice at span {:?}", span);
            }
        }

        // 3. Structured data (JSON/CSV) strips terminal escapes cleanly in Markdown and Text while keeping literal `[31m`.
        let csv_url = ::url::Url::parse("https://api.example.org/items.csv").unwrap();
        let csv_body = "name,note\n\x1b[31mAlpha\x1b[0m,\x1b]52;c;ZGF0YQ==\x07ok literal [31m\n\u{009B}32mBeta\u{009B}0m,\u{009D}0;spoof\u{009C}clean\n";
        for format in [OutputFormat::Markdown, OutputFormat::Text] {
            let doc = extract_document(
                csv_body,
                &csv_url,
                Some("text/csv"),
                &ExtractOptions {
                    format,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(
                !doc.content.contains('\x1b')
                    && !doc.content.contains("52;c;ZGF0YQ==")
                    && !doc.content.contains("spoof")
                    && !doc.content.contains("32m")
                    && !doc.content.contains("[31mAlpha")
                    && doc.content.contains("Alpha")
                    && doc.content.contains("ok literal [31m")
                    && doc.content.contains("Beta")
                    && doc.content.contains("clean"),
                "{format:?}: {:?}",
                doc.content
            );
        }
    }

    #[test]
    fn rendered_anchor_unwraps_tracking_redirect_while_preserving_img_crawl_and_rejected() {
        let base = ::url::Url::parse("https://news.example.com/feed").unwrap();
        let html = r#"<html><body><main>
            <p><a href="https://duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.example.org%2Fapi%3Futm_source%3Dddg%26v%3D2&amp;utm_medium=cpc">Docs</a></p>
            <p><a href="https://duckduckgo.com/l/?uddg=http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data">Blocked</a></p>
            <p><img src="https://redir.example.com/out?url=https%3A%2F%2Fcdn.example.org%2Fpic.png" alt="Diagram"></p>
        </main></body></html>"#;

        let parsed = ParsedHtml::parse(html);
        let crawl_links = parsed.navigation_links(&base);
        assert!(
            crawl_links
                .iter()
                .any(|(u, _, _)| u.as_str().contains("duckduckgo.com/l/")),
            "crawl discovery must keep outer URL: {crawl_links:?}"
        );

        let doc =
            extract_document(html, &base, Some("text/html"), &ExtractOptions::default()).unwrap();
        assert!(
            doc.content
                .contains("[Docs](https://docs.example.org/api?v=2)"),
            "rendered anchor should unwrap once and strip target tracking params:\n{}",
            doc.content
        );
        assert!(
            doc.content
                .contains("duckduckgo.com/l/?uddg=http%3A%2F%2F169.254.169.254"),
            "rejected SSRF redirect must preserve outer URL:\n{}",
            doc.content
        );
        assert!(
            doc.content.contains(
                "![Diagram](https://redir.example.com/out?url=https%3A%2F%2Fcdn.example.org%2Fpic.png)"
            ),
            "<img src> must NOT unwrap tracking redirect:\n{}",
            doc.content
        );
    }

    #[test]
    fn find_works_uniformly_across_html_feed_data_and_plain_text() {
        let html_url = ::url::Url::parse("https://example.org/doc").unwrap();
        let html = r#"<html><head><title>Doc</title></head><body><main>
            <h2>Alpha</h2><p>First section text.</p>
            <h2>Beta</h2><p>Unique marker_xyz lives here.</p>
        </main></body></html>"#;
        let doc = extract_document(
            html,
            &html_url,
            Some("text/html"),
            &ExtractOptions {
                find: Some("marker_xyz".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = doc.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && fr.expanded && !fr.certified_absent);
        assert_eq!(fr.checked_scope, "clean");
        assert!(doc.content.contains("## Beta") && !doc.content.contains("## Alpha"));

        // RSS feed with max_entries cap marks find incomplete and refuses to certify absence;
        // RSS feed with small max_bytes still searches all unclipped entries before formatting!
        let rss = r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Updates</title>
            <item><title>One</title><link>https://example.org/1</link><description>First body</description></item>
            <item><title>Two</title><link>https://example.org/2</link><description>Late feed_needle here</description></item>
        </channel></rss>"#;
        let feed_url = ::url::Url::parse("https://example.org/rss.xml").unwrap();
        let feed_hit = extract_document(
            rss,
            &feed_url,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("feed_needle".into()),
                max_bytes: Some(120),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(feed_hit.find_result.as_ref().unwrap().total_matches, 1);
        assert!(
            feed_hit.content.contains("feed_needle"),
            "{}",
            feed_hit.content
        );

        let feed_capped_miss = extract_document(
            rss,
            &feed_url,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("feed_needle".into()),
                max_entries: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let capped_fr = feed_capped_miss.find_result.as_ref().unwrap();
        assert_eq!(capped_fr.total_matches, 0);
        assert!(!capped_fr.complete && !capped_fr.certified_absent);
        assert!(feed_capped_miss.content.contains("absence not certified"));

        // Plain text + raw code document paths.
        let raw = wrap_raw_code_document(
            "lib.rs",
            "pub fn alpha() {}\npub fn find_me() {}\n",
            Some("rust"),
            &ExtractOptions {
                find: Some("find_me".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(raw.find_result.as_ref().unwrap().total_matches, 1);
        assert!(raw.content.contains("find_me"));

        // JSON data path.
        let json_url = ::url::Url::parse("https://api.example.org/users.json").unwrap();
        let json_doc = extract_document(
            r#"[{"id":1,"name":"Alice"},{"id":2,"name":"Bob"}]"#,
            &json_url,
            Some("application/json"),
            &ExtractOptions {
                find: Some("charlie".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let json_fr = json_doc.find_result.as_ref().unwrap();
        assert_eq!(json_fr.total_matches, 0);
        assert!(json_fr.complete && json_fr.certified_absent);

        // Authoritative incomplete acquisition context prevents certified absence and
        // emits the non-certified message in one pass without post-hoc string rewriting.
        let digest = "a".repeat(64);
        let opts = ExtractOptions {
            find: Some("clear_poison".into()),
            ..Default::default()
        };
        let incomplete_doc = extract_document_parsed_draft(
            "<html><body><div id=\"root\">Loading...</div></body></html>",
            None,
            &html_url,
            Some("text/html"),
            &opts,
        )
        .unwrap()
        .finish(
            &opts,
            &ProjectionContext::acquired(false, Some(digest.clone()), false, false),
        );
        let finalized = incomplete_doc.find_result.as_ref().unwrap();
        assert_eq!(finalized.digest.as_deref(), Some(digest.as_str()));
        assert!(!finalized.complete);
        assert!(!finalized.certified_absent);
        assert_eq!(
            incomplete_doc.content,
            "No matches for \"clear_poison\" (document incomplete; absence not certified)."
        );
        assert!(!incomplete_doc.content.contains("certified absent"));
    }

    #[test]
    fn completeness_honesty_for_lossy_charset_and_focus_provenance() {
        let url = ::url::Url::parse("https://example.org/legacy").unwrap();

        // Unsupported charset with non-ASCII bytes marks `source_incomplete = true`:
        // `--find` refuses to certify absence and `--focus` refuses whole-document absence claim.
        let cp1251_html =
            b"<html><body><main><h1>Notes</h1><p>Mutex locking \xD0\x90\xC0.</p></main></body></html>";
        let find_doc = extract_document_bytes(
            cp1251_html,
            &url,
            Some("text/html; charset=windows-1251"),
            &ExtractOptions {
                find: Some("missing_symbol".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(find_doc.is_source_incomplete());
        assert!(find_doc
            .completeness
            .contains(CompletenessFlags::LOSSY_DECODE));
        let fr = find_doc.find_result.as_ref().unwrap();
        assert!(!fr.complete && !fr.certified_absent);
        assert!(find_doc.content.contains("absence not certified"));

        let focus_doc = extract_document_bytes(
            cp1251_html,
            &url,
            Some("text/html; charset=windows-1251"),
            &ExtractOptions {
                focus: Some("Mutex nonexistent_symbol".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(focus_doc.is_source_incomplete());
        assert!(focus_doc
            .completeness
            .contains(CompletenessFlags::LOSSY_DECODE));
        assert_eq!(focus_doc.focus_outcome, Some(FocusOutcome::MissingLiteral));
        let focus_warn = focus_doc.warning.as_deref().unwrap_or("");
        assert!(
            focus_warn.contains("focus literal missing from excerpt")
                && !focus_warn.contains("absent from entire extracted document"),
            "{focus_warn:?}"
        );

        // Pure ASCII under unsupported charset remains complete.
        let ascii_html =
            b"<html><body><main><h1>Notes</h1><p>Pure ASCII body.</p></main></body></html>";
        let ascii_find = extract_document_bytes(
            ascii_html,
            &url,
            Some("text/html; charset=shift_jis"),
            &ExtractOptions {
                find: Some("missing_symbol".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!ascii_find.is_source_incomplete());
        assert!(ascii_find.find_result.as_ref().unwrap().certified_absent);

        // Authoritative completeness context emits whole-document absence wording only when
        // upstream acquisition is complete, preserving prior warnings in both cases.
        let focus_opts = ExtractOptions {
            focus: Some("Mutex nonexistent_symbol".into()),
            ..Default::default()
        };
        let make_focus_draft = || {
            let mut draft = extract_document_parsed_draft(
                "<html><body><main><h1>Notes</h1><p>Mutex locking overview.</p></main></body></html>",
                None,
                &url,
                Some("text/html"),
                &focus_opts,
            )
            .unwrap();
            draft.document.warning = Some("prior warning".into());
            draft
        };
        let complete_focus = make_focus_draft().finish(
            &focus_opts,
            &ProjectionContext::acquired(true, None, false, false),
        );
        assert!(complete_focus
            .warning
            .as_deref()
            .unwrap()
            .contains("absent from entire extracted document"));
        let incomplete_focus = make_focus_draft().finish(
            &focus_opts,
            &ProjectionContext::acquired(false, None, false, false),
        );
        let downgraded = incomplete_focus.warning.as_deref().unwrap();
        assert!(
            downgraded.starts_with("prior warning; ")
                && downgraded.contains("focus literal missing from excerpt")
                && !downgraded.contains("absent from entire extracted document")
                && !downgraded.contains("checked full extracted text"),
            "{downgraded:?}"
        );
    }

    #[test]
    fn round5_literal_source_and_md_link_bracket_escaper() {
        let url = ::url::Url::parse("https://example.org/app.js").unwrap();
        let js = "const msg = callbacks[i](payload);";

        // 1. Pass-through JS/plain text under default Markdown format treats source literally.
        for mime in ["application/javascript", "text/plain"] {
            let found = extract_document(
                js,
                &url,
                Some(mime),
                &ExtractOptions {
                    find: Some("payload".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr = found.find_result.as_ref().unwrap();
            assert_eq!(fr.total_matches, 1, "mime={mime}: {found:?}");
            assert!(fr.complete && !fr.certified_absent);

            let focused = extract_document(
                js,
                &url,
                Some(mime),
                &ExtractOptions {
                    focus: Some("payload".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(focused.focus_outcome, Some(FocusOutcome::Ranked));
            assert!(
                focused.warning.is_none(),
                "mime={mime}: {:?}",
                focused.warning
            );
        }

        // 2. Transcripts and full-scope passthrough feeds treat source literally too.
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\ncallbacks[i](payload)\n";
        let vtt_find = extract_document(
            vtt,
            &::url::Url::parse("https://example.org/talk.vtt").unwrap(),
            Some("text/vtt"),
            &ExtractOptions {
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(vtt_find.find_result.as_ref().unwrap().total_matches, 1);

        let full_feed = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"><title>T</title><entry><title>E</title><summary>callbacks[i](payload)</summary></entry></feed>"#;
        let feed_find = extract_document(
            full_feed,
            &::url::Url::parse("https://example.org/feed.xml").unwrap(),
            Some("application/atom+xml"),
            &ExtractOptions {
                scope: ExtractionScope::Full,
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(feed_find.find_result.as_ref().unwrap().total_matches, 1);

        // 3. Shared `escape_md_link_brackets` escapes `](` and `][` while leaving `[3 items]`/`arr[0]` borrowed.
        assert_eq!(
            escape_md_link_brackets("callbacks[i](payload)"),
            r"callbacks\[i\](payload)"
        );
        assert_eq!(
            escape_md_link_brackets("see [a][b] now"),
            r"see \[a\][b] now"
        );
        assert!(matches!(
            escape_md_link_brackets("[3 items] and arr[0]"),
            std::borrow::Cow::Borrowed("[3 items] and arr[0]")
        ));
    }

    #[test]
    fn round6_html_title_markdown_bracket_escaping() {
        let url = ::url::Url::parse("https://example.org/doc").unwrap();
        let html = "<title>Check arr[i](payload)</title><p>Details</p>";
        let doc =
            extract_document(html, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
        assert_eq!(doc.title.as_deref(), Some("Check arr[i](payload)"));
        assert!(
            doc.content.starts_with(r"# Check arr\[i\](payload)"),
            "{}",
            doc.content
        );

        let find = extract_document(
            html,
            &url,
            Some("text/html"),
            &ExtractOptions {
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = find.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "{find:?}");
        assert!(fr.complete && !fr.certified_absent);

        // Matching `<h1>` with link-like brackets does not emit a duplicate H1 heading.
        let with_h1 = "<html><head><title>Check arr[i](payload)</title></head><body><main><h1>Check arr[i](payload)</h1><p>Details</p></main></body></html>";
        let h1_doc =
            extract_document(with_h1, &url, Some("text/html"), &ExtractOptions::default()).unwrap();
        assert_eq!(h1_doc.title.as_deref(), Some("Check arr[i](payload)"));
        assert_eq!(
            h1_doc.content.matches("payload").count(),
            1,
            "{}",
            h1_doc.content
        );
    }

    #[test]
    fn round9_offset_landing_on_list_continuation_fence_opener_preserves_preamble() {
        let url = ::url::Url::parse("https://example.org/guide.md").unwrap();
        let md = "1. Install and configure the application locally before deployment.\n\n    ~~~js\n   callbacks[i](payload);\n   ~~~\n\nSee [docs](manual).";
        let expected_fence_start = md.find("    ~~~js").unwrap();

        let page1 = extract_document(
            md,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                max_bytes: Some(97),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(page1.truncated, "{page1:?}");
        let next_offset = page1.next_offset.expect("page1 next_offset");
        assert_eq!(
            next_offset, expected_fence_start,
            "page1 should rewind cleanly to the list-continuation fence opener: {page1:?}"
        );

        let page2 = extract_document(
            md,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: next_offset,
                max_bytes: Some(97),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!page2.truncated, "{page2:?}");
        assert!(
            page2.content.starts_with("~~~js\n"),
            "resumed page must open a standalone top-level fence:\n{:?}",
            page2.content
        );
        assert!(
            markdown::open_fence_at(&page2.content, page2.content.len()).is_none(),
            "resumed page must keep the tilde fence balanced:\n{}",
            page2.content
        );
        assert_eq!(
            page2.slice_origin.start_offset,
            expected_fence_start + "    ~~~js\n".len()
        );
        assert_eq!(page2.slice_origin.prefix_bytes, "~~~js\n".len());
        assert_eq!(
            page2.slice_origin.prefix_bytes + page2.slice_origin.source_bytes,
            page2.content.len()
        );

        let reextracted = extract_document(
            &page2.content,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                include_links: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            reextracted.content.contains("callbacks[i](payload);"),
            "code inside resumed list-continuation fence must not be stripped as a link:\n{}",
            reextracted.content
        );
        assert!(
            reextracted.content.contains("See docs.")
                && !reextracted.content.contains("[docs](")
                && !reextracted.content.contains("manual"),
            "prose link after closed fence must still be stripped under --no-links:\n{}",
            reextracted.content
        );
    }

    #[test]
    fn wave4_completeness_ledger_records_exact_loss_reasons() {
        let url = ::url::Url::parse("https://example.org/ledger").unwrap();

        // 1. Excerpted feed entry sets EXCERPT_CLIPPED, and omitted alternate sets ALTERNATE_OMITTED.
        let long_body = "Long release notes body explaining transport details. ".repeat(12);
        let atom = format!(
            "<feed><title>Feed</title><entry><title>Item</title>\
             <summary>{long_body}</summary><content>Distinct full content body.</content></entry></feed>"
        );
        let doc = extract_document(
            &atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(doc
            .completeness
            .contains(CompletenessFlags::EXCERPT_CLIPPED));
        assert!(doc
            .completeness
            .contains(CompletenessFlags::ALTERNATE_OMITTED));

        // 2. Malformed XML feed sets MALFORMED_RECORD.
        let broken = extract_document(
            "<feed><title>ok</TITLE></feed>",
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(broken
            .completeness
            .contains(CompletenessFlags::MALFORMED_RECORD));

        // 3. NDJSON with skipped bad line sets MALFORMED_RECORD; incomplete acquisition sets INCOMPLETE_SHELL.
        let ndjson_opts = ExtractOptions {
            find: Some("missing".into()),
            ..Default::default()
        };
        let ndjson = extract_document_bytes_draft(
            b"{\"a\":1}\nnot-json\n{\"a\":2}\n",
            &url,
            Some("application/x-ndjson"),
            &ndjson_opts,
        )
        .unwrap()
        .finish(
            &ndjson_opts,
            &ProjectionContext::acquired(false, Some("deadbeef".into()), false, false),
        );
        assert!(ndjson
            .completeness
            .contains(CompletenessFlags::MALFORMED_RECORD));
        assert_eq!(
            ndjson.find_result.as_ref().unwrap().digest.as_deref(),
            Some("deadbeef")
        );
        assert!(!ndjson.find_result.as_ref().unwrap().certified_absent);
        assert!(ndjson
            .completeness
            .contains(CompletenessFlags::INCOMPLETE_SHELL));
    }

    #[test]
    fn scan_pre_slice_headings_respects_fence_length() {
        let md = "\
# Real Heading

````markdown
```rust
# not a heading inside inner fence
```
# still inside outer four-backtick fence
````

## After Fence

~~~
```
# not a heading inside tilde fence
~~~

### Final Heading
";
        assert_eq!(
            scan_pre_slice_headings(md, 24),
            vec!["Real Heading", "After Fence", "Final Heading"]
        );
        assert_eq!(scan_pre_slice_headings(md, 2).len(), 2);
    }

    #[test]
    fn pre_slice_digest_and_headings_match_across_projections_for_identical_bytes() {
        let base = ::url::Url::parse("https://example.org/doc").unwrap();
        let assert_parity =
            |bytes: &[u8], mime: &str, section: &str, focus_q: &str, find_q: &str| {
                let variants = [
                    ExtractOptions::default(),
                    ExtractOptions {
                        max_bytes: Some(120),
                        ..Default::default()
                    },
                    ExtractOptions {
                        offset: 40,
                        max_bytes: Some(120),
                        ..Default::default()
                    },
                    ExtractOptions {
                        outline: true,
                        ..Default::default()
                    },
                    ExtractOptions {
                        sections: vec![section.into()],
                        ..Default::default()
                    },
                    ExtractOptions {
                        focus: Some(focus_q.into()),
                        max_bytes: Some(160),
                        ..Default::default()
                    },
                    ExtractOptions {
                        find: Some(find_q.into()),
                        max_bytes: Some(160),
                        ..Default::default()
                    },
                ];
                let baseline =
                    extract_document_bytes(bytes, &base, Some(mime), &variants[0]).unwrap();
                let want_digest = baseline
                    .projected_text_sha256
                    .as_deref()
                    .expect("pre-slice digest");
                let want_headings = &baseline.pre_slice_headings;
                for opts in &variants[1..] {
                    let doc = extract_document_bytes(bytes, &base, Some(mime), opts).unwrap();
                    assert_eq!(
                        doc.projected_text_sha256.as_deref(),
                        Some(want_digest),
                        "mime={mime} opts={opts:?}"
                    );
                    assert_eq!(
                        &doc.pre_slice_headings, want_headings,
                        "mime={mime} opts={opts:?}"
                    );
                }
            };

        let html = b"<html><body><main><h1>Guide</h1><h2>Alpha</h2><p>Alpha details about locking and queues for workers.</p><h2>Beta</h2><p>Beta details about retry policies and backoff timers.</p></main></body></html>";
        assert_parity(html, "text/html", "Beta", "locking", "backoff");

        let md = b"# Guide\n\n## Alpha\n\nAlpha details about locking and queues for workers.\n\n## Beta\n\nBeta details about retry policies and backoff timers.\n";
        assert_parity(md, "text/markdown", "Beta", "locking", "backoff");

        let rss = br#"<rss version="2.0"><channel><title>Updates</title><item><title>Alpha</title><description>Alpha details about locking and queues.</description></item><item><title>Beta</title><description>Beta details about retry policies and backoff.</description></item></channel></rss>"#;
        assert_parity(rss, "application/rss+xml", "Beta", "locking", "backoff");

        // Long feed entry (> 600 B): `--find` searches full bodies without 360 B excerpting,
        // yet history digest and headings remain selector-independent across all projections.
        let long_desc =
            "Routine release note covering queue stability and memory limits. ".repeat(12);
        let long_rss = format!(
            r#"<rss version="2.0"><channel><title>Updates</title><item><title>Alpha</title><description>{long_desc} Deep needle deep_backoff_marker appears past byte 600.</description></item><item><title>Beta</title><description>Beta details about retry policies and backoff.</description></item></channel></rss>"#
        );
        assert_parity(
            long_rss.as_bytes(),
            "application/rss+xml",
            "Beta",
            "stability",
            "deep_backoff_marker",
        );
        let long_find = extract_document_bytes(
            long_rss.as_bytes(),
            &base,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("deep_backoff_marker".into()),
                max_bytes: Some(240),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            long_find.find_result.as_ref().map(|r| r.total_matches),
            Some(1)
        );

        // Structured data: pre-cap focus/sections legitimately select before rendering,
        // while byte limits, offsets, outlines, and find share the identical pre-slice digest.
        let json = br#"[{"id":1,"name":"Alpha","note":"Locking details"},{"id":2,"name":"Beta","note":"Backoff details"}]"#;
        let json_variants = [
            ExtractOptions::default(),
            ExtractOptions {
                max_bytes: Some(80),
                ..Default::default()
            },
            ExtractOptions {
                offset: 30,
                max_bytes: Some(80),
                ..Default::default()
            },
            ExtractOptions {
                outline: true,
                ..Default::default()
            },
            ExtractOptions {
                find: Some("Backoff".into()),
                max_bytes: Some(80),
                ..Default::default()
            },
        ];
        let json_base =
            extract_document_bytes(json, &base, Some("application/json"), &json_variants[0])
                .unwrap();
        for opts in &json_variants[1..] {
            let doc = extract_document_bytes(json, &base, Some("application/json"), opts).unwrap();
            assert_eq!(doc.projected_text_sha256, json_base.projected_text_sha256);
            assert_eq!(doc.pre_slice_headings, json_base.pre_slice_headings);
        }
    }

    #[test]
    fn slice_origin_preserves_continuation_across_rewritten_closing_fences() {
        // Shrinking closer: `> ~~~\n` (6 B) rewritten to `~~~\n` (4 B).
        let shrinking = "> ~~~\n> alpha\n> beta\n> ~~~\n0123456789ABCDEF\n";
        let first = apply_projection_or_slice(
            shrinking,
            &ExtractOptions {
                offset: 6,
                ..Default::default()
            },
        );
        let rw = first
            .slice_origin
            .interior_rewrite
            .expect("quoted closing fence rewrite must be recorded");
        assert!(
            rw.rw_tail_rel < rw.orig_tail_rel,
            "expected shrinking rewrite: {rw:?}"
        );
        let p = first.slice_origin.prefix_bytes;
        let orig_body = "> alpha\n> beta\n";
        // `pulldown_cmark` ends the quoted fence right before the newline exiting the quote.
        let tail_start = shrinking.find("\n0123456789ABCDEF").unwrap();
        assert_eq!(6 + rw.orig_tail_rel, tail_start);
        // Before closer.
        let before_disp = p + 4;
        assert_eq!(
            first.slice_origin.source_offset_for_displayed(before_disp),
            6 + 4
        );
        // Within rewritten closer (`~~~`): resumes at closing fence line without duplicating body.
        let mid_closer = p + orig_body.len() + 1;
        assert_eq!(
            first.slice_origin.source_offset_for_displayed(mid_closer),
            6 + orig_body.len()
        );
        // After rewritten closer (5 bytes past fence end, i.e. `\n0123`): resumes at exact tail byte.
        let after_disp = p + rw.rw_tail_rel + 5;
        let next = first.slice_origin.source_offset_for_displayed(after_disp);
        assert_eq!(next, tail_start + 5);
        assert_eq!(&shrinking[next..], "456789ABCDEF\n");

        // Expanding closer: unclosed quoted fence before blank line + tail inserts `~~~\n`
        // (`orig_tail_rel < rw_tail_rel`).
        let expanding = "> ~~~\n> line1\n> line2\n\n0123456789ABCDEF\n";
        let exp_slice = apply_projection_or_slice(
            expanding,
            &ExtractOptions {
                offset: 6,
                ..Default::default()
            },
        );
        let exp_rw = exp_slice
            .slice_origin
            .interior_rewrite
            .expect("expanding closing fence rewrite must be recorded");
        assert!(
            exp_rw.rw_tail_rel > exp_rw.orig_tail_rel,
            "expected expanding rewrite: {exp_rw:?}"
        );
        let ep = exp_slice.slice_origin.prefix_bytes;
        let exp_tail_start = expanding.find("\n0123456789ABCDEF").unwrap();
        assert_eq!(6 + exp_rw.orig_tail_rel, exp_tail_start);
        assert_eq!(
            exp_slice.slice_origin.source_offset_for_displayed(ep + 2),
            6 + 2
        );
        assert_eq!(
            exp_slice
                .slice_origin
                .source_offset_for_displayed(ep + exp_rw.orig_body_len + 2),
            6 + exp_rw.orig_body_len
        );
        assert_eq!(
            exp_slice
                .slice_origin
                .source_offset_for_displayed(ep + exp_rw.rw_tail_rel + 5),
            exp_tail_start + 5
        );
        assert_eq!(
            &expanding[exp_slice
                .slice_origin
                .source_offset_for_displayed(ep + exp_rw.rw_tail_rel + 5)..],
            "456789ABCDEF\n"
        );
        assert_eq!(
            exp_slice.slice_origin.displayed_source_limit(),
            ep + exp_rw.rw_tail_rel + "\n0123456789ABCDEF\n".len()
        );
    }

    #[test]
    fn looks_paywall_truncated_tracks_commonmark_fence_lengths_and_closing_syntax() {
        let pad = "Full subscriber article paragraph delivered without truncation. ".repeat(50);
        assert!((2_500..24_000).contains(&pad.len()));

        // 4-backtick fence containing a 3-backtick example and a quoted CTA stays closed.
        let nested_backticks = format!(
            "{pad}\n\n````markdown\n```text\n```\nSubscribe to continue reading the full investigation.\n````\n"
        );
        assert!(!looks_paywall_truncated(&nested_backticks));

        // 4-backtick closer with non-whitespace trailing text does not close the fence.
        let trailing_text_closer = format!(
            "{pad}\n\n````\n```` not-a-close\nSubscribe to continue reading the full investigation.\n````\n"
        );
        assert!(!looks_paywall_truncated(&trailing_text_closer));

        // 4-space indented backtick line does not close the fence.
        let indented_closer = format!(
            "{pad}\n\n````\n    ````\nSubscribe to continue reading the full investigation.\n````\n"
        );
        assert!(!looks_paywall_truncated(&indented_closer));

        // Closer with >= opening length (5 >= 4) closes the fence, exposing a real CTA after it.
        let longer_closer = format!(
            "{pad}\n\n````markdown\n```\nexample\n```\n`````\n\nSubscribe to continue reading the full investigation.\n"
        );
        assert!(looks_paywall_truncated(&longer_closer));

        // Backtick run with another backtick in the info string is inline code, not an opening fence.
        let inline_backtick_run = format!(
            "{pad}\n\n```code```\n\nSubscribe to continue reading the full investigation.\n"
        );
        assert!(looks_paywall_truncated(&inline_backtick_run));

        // Tilde fence ignores shorter tilde runs and backtick runs; longer tilde run closes it.
        let nested_tildes = format!(
            "{pad}\n\n~~~~markdown\n~~~\n````\nSubscribe to continue reading the full investigation.\n~~~~\n"
        );
        assert!(!looks_paywall_truncated(&nested_tildes));

        let closed_tildes = format!(
            "{pad}\n\n~~~~\n~~~\n~~~~~\n\nSubscribe to continue reading the full investigation.\n"
        );
        assert!(looks_paywall_truncated(&closed_tildes));
    }
}
