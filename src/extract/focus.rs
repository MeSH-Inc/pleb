use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;

pub(crate) use super::cmark::MarkdownAnalysis;
use super::cmark::{self, slice_comment_ranges};
use super::edition::{numbered_version, versions};
pub use super::find::DEFAULT_FIND_MAX_BYTES;
use super::find::{
    atx_heading_label, fits_safely, fold_case_with_ascii, is_raw_target_query,
    is_unsegmented_script, join_gapped_parts, literal_span_in, markdown_inline_visible,
    markdown_visible_text_cow, markdown_visible_text_cow_with_refs, open_fence_body_at,
    phrase_span_for_mode_with_refs, split_subblock_ranges, split_subblock_ranges_with,
    truncate_for_mode, try_visible_hit_excerpt, LineBoundsScanner, TimestampMode, PART_SEPARATOR,
};
pub(crate) use super::find::{find_phrase_span, heading_boundaries, normalize_heading_label};
pub(super) use super::find::{is_md_emphasis_punct, literal_span, phrase_span_for_mode};
use super::markdown::{open_fence_at, standalone_fence_lines, truncate_markdown_with_source};
use super::{floor_char_boundary, sanitize_collapsed_text, SectionMatch};
use crate::surface::Surface;

/// Default byte budget (~2,000 tokens) when `--focus` is used without explicit `--max-bytes`.
pub const DEFAULT_FOCUS_MAX_BYTES: usize = 8_000;

/// Minimum extracted Markdown byte length before emitting a compact `Sections:` navigation cue.
pub const SECTIONS_CUE_MIN_BYTES: usize = 12_000;

const MAX_SECTIONS_CUE_LIST_BYTES: usize = 420;
const MAX_SECTION_CUE_LABEL_BYTES: usize = 80;

struct SectionBlock<'a> {
    heading: Cow<'a, str>,
    level: u8,
    body: Cow<'a, str>,
    start: usize,
    parent: Option<usize>,
    subtree_end: usize,
}

/// Result of extracting exact Markdown sections matching a heading selector.
pub struct SectionExtractResult {
    pub content: String,
    pub matched: bool,
    pub warning: Option<String>,
}

/// Result of building a Markdown heading outline with per-section subtree byte sizes.
pub struct OutlineResult {
    pub content: String,
    pub has_headings: bool,
    pub warning: Option<String>,
}

fn heading_selector(index: usize, collides: impl Fn(&str) -> bool) -> String {
    let mut selector = format!("#{}", index + 1);
    while collides(&selector[1..]) {
        selector.insert(1, '0');
    }
    selector
}

// Only suggest a section for a known omission, never a whole-document miss.
// Use an ordinal so untrusted heading text cannot become an argument, and
// decline ambiguous matches instead of sending the reader to the wrong API.
fn omitted_heading(
    analysis: &MarkdownAnalysis<'_>,
    missing: &[String],
    absent: &[String],
) -> Option<String> {
    let mut elsewhere = missing.iter().filter(|lit| !absent.contains(lit));
    let literal = elsewhere.next()?;
    if elsewhere.next().is_some() {
        return None;
    }
    let mut numeric = BTreeSet::new();
    let mut found = None;
    for (index, h) in analysis.headings().iter().enumerate() {
        let collapsed;
        let raw = if h.setext {
            collapsed = cmark::collapse_ws(&h.label);
            collapsed.as_str()
        } else {
            h.source.trim_start_matches('#').trim()
        };
        let label = cmark::collapse_ws(&markdown_inline_visible(raw, true, None));
        if literal_span(&label, literal).is_some() {
            if found.is_some() {
                return None;
            }
            found = Some(index);
        }
        if label.bytes().all(|b| b.is_ascii_digit()) {
            numeric.insert(label);
        }
    }
    Some(heading_selector(found?, |n| numeric.contains(n)))
}

/// Build a compact indented Markdown heading outline with subtree byte sizes so callers can
/// follow up directly with `--section "<heading>"` or `--focus "<query>"`.
pub fn extract_outline(markdown: &str) -> OutlineResult {
    extract_outline_with_notes(markdown, &HashMap::new())
}

/// Build an outline identical to [`extract_outline`], optionally annotating headings whose
/// starting byte offset in `markdown` appears in `notes`.
pub(super) fn extract_outline_with_notes(
    markdown: &str,
    notes: &HashMap<usize, String>,
) -> OutlineResult {
    let (_, sections) = split_sections(markdown);
    let entries: Vec<(usize, u8, String, usize)> = sections
        .iter()
        .enumerate()
        .filter_map(|(idx, sec)| {
            let label = normalize_heading_label(&sec.heading);
            (!label.is_empty()).then_some((idx, sec.level, label, sec.start))
        })
        .collect();

    if entries.is_empty() {
        return OutlineResult {
            content: format!(
                "<!-- Document has no Markdown headings ({} bytes). -->",
                markdown.len()
            ),
            has_headings: false,
            warning: Some("document has no Markdown headings for outline".to_string()),
        };
    }

    let min_level = entries.iter().map(|(_, lvl, _, _)| *lvl).min().unwrap_or(1);
    // Literal headings win over index selectors. Pad colliding numbers so
    // the printed selector still selects this exact subtree.
    let numeric: BTreeSet<_> = entries
        .iter()
        .filter_map(|(_, _, label, _)| {
            label
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then_some(label.as_str())
        })
        .collect();
    let mut lines = Vec::with_capacity(entries.len());
    for (idx, level, label, start) in &entries {
        let selector = heading_selector(*idx, |n| numeric.contains(n));
        let indent = "  ".repeat(usize::from(level.saturating_sub(min_level)));
        let hashes = "#".repeat(usize::from(*level));
        let size = format_byte_size(section_subtree_bytes(&sections, *idx));
        let note = notes
            .get(start)
            .filter(|n| !n.is_empty())
            .map_or(String::new(), |n| format!(" — {n}"));
        lines.push(format!(
            "{indent}- {hashes} {label}{note} ({size}) [{selector}]"
        ));
    }

    OutlineResult {
        content: lines.join("\n"),
        has_headings: true,
        warning: None,
    }
}

/// Format a compact one-line `Sections:` cue for large Markdown documents (>= `SECTIONS_CUE_MIN_BYTES`
/// with at least 2 headings), spelling flags/arguments for `surface`.
pub fn format_sections_cue(
    markdown: &str,
    content_bytes: usize,
    surface: Surface,
) -> Option<String> {
    PreSliceSections::scan(markdown, content_bytes).map(|sections| sections.format(surface))
}

/// Bounded heading summary for navigation after slicing the document body.
#[derive(Debug, Clone)]
pub struct PreSliceSections {
    content_bytes: usize,
    heading_count: usize,
    summary: String,
}

impl PreSliceSections {
    pub(super) fn scan(markdown: &str, content_bytes: usize) -> Option<Self> {
        if content_bytes < SECTIONS_CUE_MIN_BYTES {
            return None;
        }
        let (_, sections) = split_sections(markdown);
        let mut headings = Vec::new();
        let mut umbrella = None;
        let mut h2_count = 0;
        for (idx, sec) in sections.iter().enumerate() {
            if umbrella.is_some_and(|level| sec.level <= level) {
                umbrella = None;
            }
            let bytes = section_subtree_bytes(&sections, idx);
            if sec.level <= 2 && bytes >= content_bytes - content_bytes / 4 {
                umbrella.get_or_insert(sec.level);
            }
            if let Some(label) = sanitize_section_cue_label(
                &normalize_heading_label(&sec.heading),
                MAX_SECTION_CUE_LABEL_BYTES,
            ) {
                h2_count += usize::from(sec.level == 2);
                headings.push((
                    sec.level,
                    umbrella.is_some(),
                    format!("{label} ({})", format_byte_size(bytes)),
                ));
            }
        }
        if headings.len() < 2 {
            return None;
        }
        let shallow = headings.iter().filter(|(level, _, _)| *level <= 3).count();
        let display_labels: Vec<_> = headings
            .into_iter()
            .filter(|&(level, expand, _)| {
                if h2_count >= 2 {
                    level == 2 || (expand && level == 3)
                } else {
                    shallow < 2 || level <= 3
                }
            })
            .map(|(_, _, label)| label)
            .collect();

        Some(Self {
            content_bytes,
            heading_count: sections.len(),
            summary: format_label_list(
                display_labels.iter().map(|s| ["", "", s.as_str()]),
                sections.len(),
                MAX_SECTIONS_CUE_LIST_BYTES,
                "sections",
            ),
        })
    }

    fn format(&self, surface: Surface) -> String {
        let focus_arg = surface.setting("focus", "<query>");
        let (section_arg, outline_arg) = if surface.is_command_line() {
            (surface.setting("sections", "<heading>"), "--outline")
        } else {
            (r#"sections=["<heading>"]"#.to_string(), "outline=true")
        };
        format!(
            "Sections ({}, {} headings): {} — pass {section_arg}, {focus_arg}, or {outline_arg}",
            format_byte_size(self.content_bytes),
            self.heading_count,
            self.summary,
        )
    }

    pub(super) fn format_or_scan(
        summary: Option<&Self>,
        markdown: &str,
        surface: Surface,
    ) -> Option<String> {
        match summary {
            Some(summary) => Some(summary.format(surface)),
            None => format_sections_cue(markdown, markdown.len(), surface),
        }
    }
}

fn section_subtree_bytes(sections: &[SectionBlock<'_>], root_idx: usize) -> usize {
    sections[root_idx..=sections[root_idx].subtree_end]
        .iter()
        .enumerate()
        .map(|(offset, sec)| {
            usize::from(offset > 0) * 2
                + sec.heading.len()
                + usize::from(!sec.body.is_empty()) * (2 + sec.body.len())
        })
        .sum()
}

pub(super) fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

pub(super) fn extract_section_with_redaction(
    markdown: &str,
    selector: &str,
    pdf_pages: bool,
    redact_authenticated_misses: bool,
) -> SectionExtractResult {
    let (content, _, mut matches, available) = extract_sections_inner(
        markdown,
        std::slice::from_ref(&selector),
        None,
        pdf_pages,
        redact_authenticated_misses,
    );
    let matched = matches.remove(0);
    let content = if matched.matched {
        content
    } else if redact_authenticated_misses {
        section_miss_comment(AUTHENTICATED_SECTION_MISS)
    } else if let Some(available) = available {
        format!("<!-- Section {selector:?} not found. Available sections: {available} -->")
    } else {
        format!("<!-- Section {selector:?} not found (document has no headings). -->")
    };
    SectionExtractResult {
        content,
        matched: matched.matched,
        warning: matched.warning,
    }
}

pub(super) const AUTHENTICATED_SECTION_MISS: &str =
    "requested section was not found in authenticated document";

pub(super) fn section_miss_comment(warning: &str) -> String {
    format!("<!-- {} -->", warning.replace("--", "—"))
}

fn rank_section_part(label: &str, query: &str) -> u8 {
    if query.is_empty() {
        0
    } else if label == query {
        3
    } else if label.starts_with(query) {
        2
    } else if label.contains(query) {
        1
    } else {
        0
    }
}

fn breadcrumb_ancestors(levels: &[u8]) -> Vec<Vec<usize>> {
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut out = Vec::with_capacity(levels.len());
    for (idx, &lvl) in levels.iter().enumerate() {
        while stack.last().is_some_and(|&(top_lvl, _)| top_lvl >= lvl) {
            stack.pop();
        }
        out.push(stack.iter().map(|&(_, pos)| pos).collect());
        stack.push((lvl, idx));
    }
    out
}

fn rank_breadcrumb_selector(
    pos: usize,
    lowercase: &[String],
    ancestors: &[Vec<usize>],
    parts: &[String],
) -> u8 {
    let Some((leaf_q, anc_qs)) = parts.split_last() else {
        return 0;
    };
    let leaf_rank = rank_section_part(&lowercase[pos], leaf_q);
    if leaf_rank == 0 || anc_qs.len() > ancestors[pos].len() {
        return 0;
    }
    // Match each ancestor segment in order against this heading's ancestor chain.
    let mut start = 0usize;
    let mut min_rank = leaf_rank;
    for anc_q in anc_qs {
        let mut best: Option<(usize, u8)> = None;
        for (offset, &anc_pos) in ancestors[pos][start..].iter().enumerate() {
            let r = rank_section_part(&lowercase[anc_pos], anc_q);
            if r > 0 && best.is_none_or(|(_, br)| r > br) {
                best = Some((start + offset, r));
                if r == 3 {
                    break;
                }
            }
        }
        let Some((matched_idx, r)) = best else {
            return 0;
        };
        min_rank = min_rank.min(r);
        start = matched_idx + 1;
    }
    min_rank
}

pub(super) fn select_sections(
    headings: impl IntoIterator<Item = (impl AsRef<str>, u8)>,
    selectors: &[impl AsRef<str>],
    redact_authenticated_misses: bool,
) -> (Vec<u16>, Vec<SectionMatch>, Option<String>) {
    let (labels, levels): (Vec<_>, Vec<_>) = headings
        .into_iter()
        .map(|(heading, level)| (normalize_heading_label(heading.as_ref()), level))
        .unzip();
    let lowercase: Vec<_> = labels
        .iter()
        .map(|label| label.to_ascii_lowercase())
        .collect();
    let mut ancestors: Option<Vec<Vec<usize>>> = None;
    let mut membership = vec![0; labels.len()];
    let mut availability = None;
    let matches = selectors
        .iter()
        .enumerate()
        .map(|(index, selector)| {
            let selector = selector.as_ref();
            // Prefer a literal code identifier over a possible emphasis interpretation.
            let literal =
                markdown_inline_visible(selector.trim_start_matches('#').trim(), false, None)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase();
            let query = if lowercase.contains(&literal) {
                literal
            } else {
                normalize_heading_label(selector).to_ascii_lowercase()
            };
            let rank = |label: &String| rank_section_part(label, &query);
            let mut winning_rank = lowercase.iter().map(rank).max().unwrap_or(0);
            let mut breadcrumb_parts: Option<Vec<String>> = None;
            if winning_rank == 0 && selector.contains(" > ") {
                let parts: Vec<String> = selector
                    .split(" > ")
                    .map(|part| {
                        normalize_heading_label(part)
                            .trim_end_matches('…')
                            .trim_end_matches("...")
                            .trim()
                            .to_ascii_lowercase()
                    })
                    .filter(|part| !part.is_empty())
                    .collect();
                if parts.len() >= 2 {
                    let anc = ancestors.get_or_insert_with(|| breadcrumb_ancestors(&levels));
                    let bc_rank = (0..lowercase.len())
                        .map(|pos| rank_breadcrumb_selector(pos, &lowercase, anc, &parts))
                        .max()
                        .unwrap_or(0);
                    if bc_rank > 0 {
                        winning_rank = bc_rank;
                        breadcrumb_parts = Some(parts);
                    }
                }
            }
            let index_match = (winning_rank < 3)
                .then(|| parse_section_index_selector(selector, labels.len()))
                .flatten();
            let matched = winning_rank > 0 || index_match.is_some();
            let bit = 1u16.checked_shl(index as u32).unwrap_or(0);
            if let Some(target_pos) = index_match {
                let root_level = levels[target_pos];
                for (pos, &lvl) in levels.iter().enumerate().skip(target_pos) {
                    if pos > target_pos && lvl <= root_level {
                        break;
                    }
                    membership[pos] |= bit;
                }
            } else if winning_rank > 0 {
                let mut root_level = None;
                for (pos, (&lvl, label)) in levels.iter().zip(&lowercase).enumerate() {
                    if root_level.is_some_and(|root| lvl <= root) {
                        root_level = None;
                    }
                    let pos_rank = match (&breadcrumb_parts, &ancestors) {
                        (Some(parts), Some(anc)) => {
                            rank_breadcrumb_selector(pos, &lowercase, anc, parts)
                        }
                        _ => rank(label),
                    };
                    if root_level.is_none() && pos_rank == winning_rank {
                        root_level = Some(lvl);
                    }
                    if root_level.is_some() {
                        membership[pos] |= bit;
                    }
                }
            }
            let warning = (!matched).then(|| {
                if redact_authenticated_misses {
                    return AUTHENTICATED_SECTION_MISS.to_owned();
                }
                if labels.is_empty() {
                    return format!(
                        "requested section {selector:?} not found; document has no headings"
                    );
                }
                let available = availability.get_or_insert_with(|| {
                    format_label_list(
                        labels.iter().map(|s| ["", "", s.as_str()]),
                        labels.len(),
                        560,
                        "sections",
                    )
                });
                format!("requested section {selector:?} not found; available sections: {available}")
            });
            SectionMatch {
                selector: selector.to_owned(),
                matched,
                content_bytes: 0,
                truncated: false,
                warning,
                delivered_ranges: Vec::new(),
            }
        })
        .collect();
    (membership, matches, availability)
}

// Carry only the page label for nested matches. A directly selected page
// keeps its own prose and is already accounted for by select_sections.
// None skips the block. Some(0) spends output bytes on context only.
fn section_emission(
    sections: &mut [SectionBlock<'_>],
    membership: Vec<u16>,
    pdf_pages: bool,
) -> Vec<Option<u16>> {
    let mut emission: Vec<_> = membership
        .into_iter()
        .map(|m| (m != 0).then_some(m))
        .collect();
    if pdf_pages {
        let mut selected_child = false;
        for (section, mask) in sections.iter_mut().zip(&mut emission).rev() {
            if section.level > 2 {
                selected_child |= mask.is_some();
            } else {
                if selected_child && mask.is_none() && page_heading(section) {
                    section.body = Cow::Borrowed("");
                    *mask = Some(0);
                }
                selected_child = false;
            }
        }
    }
    emission
}

fn append_section(content: &mut String, section: &SectionBlock<'_>) -> std::ops::Range<usize> {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    let start = content.len();
    content.push_str(&section.heading);
    if !section.body.is_empty() {
        content.push_str("\n\n");
        content.push_str(&section.body);
    }
    start..content.len()
}

pub(super) fn account_section(
    matches: &mut [SectionMatch],
    membership: u16,
    delivered: std::ops::Range<usize>,
    truncated: bool,
) {
    for (index, section) in matches.iter_mut().enumerate() {
        if membership & (1u16.checked_shl(index as u32).unwrap_or(0)) != 0 {
            section.content_bytes += delivered.len();
            if !delivered.is_empty() {
                section.delivered_ranges.push(delivered.clone());
            }
            section.truncated |= truncated;
        }
    }
}

pub(super) fn extract_sections(
    markdown: &str,
    selectors: &[String],
    max_bytes: Option<usize>,
    pdf_pages: bool,
    redact_authenticated_misses: bool,
) -> (String, bool, Vec<SectionMatch>) {
    let (content, truncated, matches, _) = extract_sections_inner(
        markdown,
        selectors,
        max_bytes,
        pdf_pages,
        redact_authenticated_misses,
    );
    (content, truncated, matches)
}

fn extract_sections_inner(
    markdown: &str,
    selectors: &[impl AsRef<str>],
    max_bytes: Option<usize>,
    pdf_pages: bool,
    redact_authenticated_misses: bool,
) -> (String, bool, Vec<SectionMatch>, Option<String>) {
    let (_, mut sections) = split_sections(markdown);
    let (membership, mut matches, available) = select_sections(
        sections
            .iter()
            .map(|section| (section.heading.as_ref(), section.level)),
        selectors,
        redact_authenticated_misses,
    );
    let emission = section_emission(&mut sections, membership, pdf_pages);
    let mut union = String::new();
    let blocks: Vec<_> = sections
        .iter()
        .zip(emission)
        .filter_map(|(section, mask)| mask.map(|m| (m, append_section(&mut union, section))))
        .collect();
    let (content, truncated, _, delivered) =
        truncate_markdown_with_source(&union, max_bytes.unwrap_or(union.len()));
    for (mask, block) in blocks {
        account_section(
            &mut matches,
            mask,
            block.start..delivered.min(block.end).max(block.start),
            delivered < block.end,
        );
    }
    (content, truncated, matches, available)
}

/// Project a Markdown or plain-text document onto the query-relevant sections within `max_bytes`,
/// preserving intact headings, code blocks, tables, and a bounded collapsed-sections map.
///
/// Returns `(projected, truncated)` where `projected.len() <= max_bytes` always holds and
/// `truncated` is `true` whenever content was collapsed or trimmed.
pub fn focus_document(
    content: &str,
    query: &str,
    max_bytes: usize,
    is_markdown: bool,
) -> (String, bool) {
    match focused_projection(content, query, max_bytes, is_markdown) {
        Some((projected, truncated)) => {
            let changed = truncated || projected != content;
            (projected, changed)
        }
        None => truncate_for_mode(content, max_bytes, is_markdown),
    }
}

/// None requests an ordinary prefix slice with resumable source offsets. Unlike
/// the public helper's collapse flag, this flag reports loss of relevant content.
pub(super) fn focused_projection(
    content: &str,
    query: &str,
    max_bytes: usize,
    is_markdown: bool,
) -> Option<(String, bool)> {
    focused_projection_with_source(content, query, max_bytes, is_markdown, false)
}

fn interrogative(query: &str) -> bool {
    query.split_whitespace().next().is_some_and(|word| {
        matches!(
            word.to_ascii_lowercase().as_str(),
            "who"
                | "what"
                | "when"
                | "where"
                | "which"
                | "why"
                | "how"
                | "can"
                | "could"
                | "will"
                | "would"
                | "may"
                | "must"
                | "should"
                | "is"
                | "are"
                | "was"
                | "were"
                | "do"
                | "does"
                | "did"
                | "has"
                | "have"
        )
    })
}

fn question_clauses(query: &str) -> Option<(&str, &str)> {
    if query.contains('"') {
        return None;
    }
    let split = query.to_ascii_lowercase().find(" and ")?;
    let (first, second) = (&query[..split], &query[split + 5..]);
    (interrogative(first)
        && interrogative(second)
        && !second.to_ascii_lowercase().contains(" and "))
    .then_some((first, second))
}

// Only a question or a list of questions, optionally followed by a pointer.
// For a keyword lookup require an exact prompt. For a natural question the
// caller checks for shared terms in independent prose instead.
fn question_only(heading: &str, body: &str, exact: Option<&str>) -> bool {
    let body = body.trim();
    if body.len() > 2048 || (!body.contains(['?', '？']) && !heading.contains(['?', '？'])) {
        return false;
    }
    let pointer = |tail: &str| {
        if tail.len() > 96 {
            return false;
        }
        let text = tail.trim().trim_end_matches('.').to_ascii_lowercase();
        matches!(text.as_str(), "" | "read more")
            || (matches!(
                text.split_whitespace().next(),
                Some("read" | "see" | "consult")
            ) && text.ends_with(" below")
                && text.chars().all(|c| c.is_alphabetic() || c.is_whitespace()))
    };
    let matches_prompt = |text: &str| {
        let question = text
            .split_once(':')
            .and_then(|(label, rest)| {
                (label.eq_ignore_ascii_case("q") || label.eq_ignore_ascii_case("question"))
                    .then_some(rest.trim_start())
            })
            .unwrap_or(text);
        !question.is_empty()
            && exact.is_none_or(|prompt| question.trim_end().eq_ignore_ascii_case(prompt.trim()))
    };
    let body = markdown_visible_text_cow(body);
    if body.contains(['?', '？']) {
        // Only a list made entirely of questions is navigation. Keep the
        // whole block if even one item supplies an answer or a condition.
        let mut found = false;
        for line in body.lines().map(str::trim).filter(|s| !s.is_empty()) {
            let Some((question, tail)) = line.split_once(['?', '？']) else {
                // The link to an answer can occupy its own paragraph. A
                // substantive follow-up is evidence and keeps the section.
                if found && pointer(line) {
                    continue;
                }
                return false;
            };
            if !pointer(tail) {
                return false;
            }
            let question = question
                .split_once(' ')
                .and_then(|(marker, rest)| {
                    (matches!(marker, "-" | "*" | "+")
                        || marker
                            .strip_suffix(['.', ')'])
                            .is_some_and(|n| n.parse::<u32>().is_ok()))
                    .then_some(rest.trim_start())
                })
                .unwrap_or(question);
            if question.contains(". ") || question.contains("! ") {
                return false;
            }
            found |= matches_prompt(question);
        }
        return found;
    }
    let label = normalize_heading_label(heading);
    label.ends_with(['?', '？'])
        && matches_prompt(label.trim_end_matches(['?', '？']))
        && pointer(&body)
}

// A question cannot supply coverage for a fact it asks about. Before
// ranking by cost or pruning weaker hits, find the query terms actually
// supported by another passage. The entire query still scores the remaining
// sections, including an independently answered second clause in either order.
fn prefer_answers<'a>(
    parts: impl Iterator<Item = (&'a str, &'a str)> + Clone,
    query: &str,
    index: &QueryTermIndex<'_>,
    scores: &mut [f64],
) {
    let prompt = query.trim().trim_end_matches(['?', '？', '.']);
    let exact = (!query.ends_with(['?', '？']) && !interrogative(query)).then_some(prompt);
    let prompts: Vec<_> = parts
        .clone()
        .zip(scores.iter())
        .map(|((heading, body), score)| *score > 0. && question_only(heading, body, exact))
        .collect();
    if !prompts.contains(&true) {
        return;
    }

    let mut supported = vec![false; index.weights.len()];
    for (i, (_, body)) in parts.clone().enumerate() {
        if prompts[i] || scores[i] == 0. {
            continue;
        }
        for line in body
            .lines()
            .filter(|s| !s.trim_end().ends_with(['?', '？']))
        {
            for_each_term_span(&markdown_visible_text_cow(line), |_, _, term| {
                if let Some(id) = index.lookup(term) {
                    supported[id] = true;
                }
            });
        }
    }
    if !supported.contains(&true) {
        return;
    }
    for (i, (heading, body)) in parts.enumerate() {
        if !prompts[i] {
            continue;
        }
        let mut first = None;
        let mut shared = false;
        for text in [heading, body] {
            for_each_term_span(&markdown_visible_text_cow(text), |_, _, term| {
                if let Some(id) = index.lookup(term).filter(|&id| supported[id]) {
                    shared |= *first.get_or_insert(id) != id;
                }
            });
        }
        // A generic shared word alone does not justify dropping a different
        // question. Retain the original behavior for verbatim repetitions.
        if shared || question_only(heading, body, Some(prompt)) {
            scores[i] = 0.;
        }
    }
}

struct FocusQuery<'a> {
    raw: &'a str,
    terms: &'a [String],
    index: QueryTermIndex<'a>,
    section_phrase: Option<String>,
    block_phrase: Option<String>,
    literals: Vec<String>,
    markdown: bool,
    refs: Option<&'a HashSet<String>>,
}

pub(super) fn focused_projection_with_source(
    content: &str,
    query: &str,
    max_bytes: usize,
    is_markdown: bool,
    transcript: bool,
) -> Option<(String, bool)> {
    let query_terms = scoring_terms(query);
    if query_terms.is_empty() && !query.split_whitespace().any(atomic_identifier) {
        return None;
    }

    let analysis = is_markdown.then(|| MarkdownAnalysis::new(content));
    let (preamble, mut sections) = match analysis.as_ref() {
        Some(a) => split_sections_with(a),
        None => (Cow::Borrowed(""), Vec::new()),
    };
    let (quoted_literals, all_literals) = extract_query_literals(query);
    let block_phrase = priority_phrase(query);
    let index = QueryTermIndex::new(&query_terms);
    if content.len() > max_bytes && is_markdown && preamble.is_empty() && sections.len() == 1 {
        let heading = &sections[0].heading;
        let budget = max_bytes.saturating_sub(heading.len() + PART_SEPARATOR.len());
        if let Some(code) = focus_code(&sections[0].body, query, &index, budget) {
            return Some((format!("{heading}{PART_SEPARATOR}{code}"), true));
        }
    }
    let defined_refs = analysis.as_ref().and_then(MarkdownAnalysis::defined_refs);
    let ts_mode = if transcript {
        TimestampMode::Captions
    } else if sections.is_empty() {
        TimestampMode::Detect
    } else {
        TimestampMode::Disabled
    };
    let mut fq = FocusQuery {
        raw: query,
        terms: &query_terms,
        index,
        section_phrase: block_phrase.clone(),
        block_phrase,
        literals: all_literals,
        markdown: is_markdown,
        refs: defined_refs,
    };
    if sections.is_empty() {
        let candidate = compress_blocks(content, &fq, max_bytes, "", ts_mode)?;
        if candidate.trim() == content.trim() && fits_safely(content, max_bytes, is_markdown) {
            return Some((content.to_owned(), false));
        }
        let (text, truncated) = truncate_for_mode(&candidate, max_bytes, is_markdown);
        return Some((text, truncated || content.len() > max_bytes));
    }

    // Past the headingless early return, `sections` is non-empty, which only happens for Markdown.
    debug_assert!(is_markdown);
    // An FAQ can repeat the reader's question verbatim in a preface.
    // Keep the answer sections eligible unless the user quoted the question.
    let unquoted = query_terms.len() > 1 && quoted_literals.is_empty();
    let question_text = unquoted
        && (query.trim_end().ends_with(['?', '？'])
            || sections
                .iter()
                .any(|s| question_only(&s.heading, &s.body, Some(query))));
    if question_text {
        fq.section_phrase = None;
    }
    let phrase = fq.section_phrase.as_deref();
    let compress =
        |body: &str, budget, heading: &str| compress_blocks(body, &fq, budget, heading, ts_mode);
    // Score exact preamble hits alongside the headings before dropping context.
    let exact_intro = phrase_span_for_mode_with_refs(&preamble, phrase, true, defined_refs)
        .is_some()
        || quoted_literals.iter().any(|lit| {
            phrase_span_for_mode_with_refs(&preamble, Some(lit), true, defined_refs).is_some()
        });
    if exact_intro {
        // The headingless first block competes for bytes like any other
        // hit, but cannot become a parent of a real heading.
        for sec in &mut sections {
            sec.parent = sec.parent.map(|p| p + 1);
            sec.subtree_end += 1;
        }
        sections.insert(
            0,
            SectionBlock {
                heading: Cow::Borrowed(""),
                level: 1,
                body: Cow::Borrowed(&preamble),
                start: 0,
                parent: None,
                subtree_end: 0,
            },
        );
    }
    let heading_labels: Vec<String> = sections
        .iter()
        .map(|s| markdown_inline_visible(&s.heading, true, defined_refs))
        .collect();
    let (mut scores, section_terms) = bm25_scores_with_terms(
        sections
            .iter()
            .zip(&heading_labels)
            .map(|(s, heading)| (heading.as_str(), s.body.as_ref())),
        &fq.index,
        true,
    );
    let SectionAnchors {
        anchored,
        phrase_hits,
        missing_anchors,
        named,
    } = prioritize_and_prune_sections(
        &sections,
        &heading_labels,
        &mut scores,
        &fq,
        &quoted_literals,
    );
    // An omitted question mark must not change an already anchored lookup.
    if !anchored
        && (question_text || unquoted && interrogative(query))
        && content.contains(['?', '？'])
    {
        prefer_answers(
            sections
                .iter()
                .map(|s| (s.heading.as_ref(), s.body.as_ref())),
            query,
            &fq.index,
            &mut scores,
        );
    }
    // HTML listings before the first heading would otherwise be discarded
    // whenever a later heading mentions the same identifier.
    if preamble.len() > max_bytes && (preamble.contains("```") || preamble.contains("~~~")) {
        for block in split_subblocks(&preamble, TimestampMode::Disabled, true) {
            if block.len() > max_bytes
                && phrase.is_none_or(|p| {
                    phrase_span_for_mode_with_refs(&block, Some(p), true, defined_refs).is_some()
                })
            {
                if let Some(code) = focus_code(&block, query, &fq.index, max_bytes) {
                    return Some((code, true));
                }
            }
        }
    }
    if !scores.iter().any(|&score| score > 0.0) {
        return compress(&preamble, max_bytes, "")
            .map(|text| (truncate_for_mode(&text, max_bytes, true).0, true));
    }

    let toc_budget = (max_bytes / 10).clamp(120, 560);
    let omitted_preamble = !exact_intro && preamble.len() > max_bytes / 5;
    let mut lost_preamble = false;
    if omitted_preamble {
        for_each_term_span(&preamble, |_, _, term| {
            lost_preamble |= fq.index.lookup(term).is_some()
        });
    }
    let preamble = if exact_intro || omitted_preamble {
        ""
    } else {
        preamble.as_ref()
    };
    let mut selection = FocusSelection::new(&sections, preamble, toc_budget);
    let question = !anchored && (question_text || query.contains(['?', '？']));
    let rank_by_cost = fq.index.weights.len() > 1
        && quoted_literals.is_empty()
        && !phrase_hits.as_ref().is_some_and(|hits| hits.any)
        && (!anchored || fq.literals.len() > 1);
    let mut ranked = if rank_by_cost {
        // Rank by the cost of delivering the hit, including any breadcrumb. Keep
        // the original BM25 scores for the weak-tail and omission decisions.
        let mut utility = scores.clone();
        let grammar = fq.literals.is_empty() && query_terms.iter().any(|s| grammar_term(s));
        // Keep the strongest keyword hit first, for questions too. A long
        // section is delivered as an excerpt, so its whole size is not its
        // cost. Only a requested formal grammar may lead instead.
        let keep = if grammar {
            None
        } else {
            let best = scores.iter().copied().fold(0., f64::max);
            scores.iter().position(|&s| s == best)
        };
        for (i, value) in utility.iter_mut().enumerate() {
            if *value == 0.0 || keep == Some(i) {
                continue;
            }
            let meta = &selection.metadata[i];
            if fq.literals.is_empty() && section_terms[i].len() > 1 {
                if question
                    && meta.breadcrumb.is_none()
                    && first_hit(&heading_labels[i], &fq.index).is_some()
                {
                    *value *= HEADING_BOOST;
                }
                // A notation tag indicates form. Require independent topical
                // matches and price this hit as an excerpt, not the entire spec.
                if grammar && grammar_start(&sections[i].body, &query_terms).is_some() {
                    *value *= HEADING_BOOST;
                    continue;
                }
            }
            // A short paragraph is cheap. Longer sections still compete, with
            // a sublinear penalty so a terse mention needn't beat a definition.
            *value /= (1.0 + (meta.heading_bytes + meta.body_bytes) as f64 / 256.0).sqrt();
        }
        rank_indices(&utility)
    } else {
        rank_indices(&scores)
    };
    // A sample can mention several requested symbols in one line. Preserve
    // their definitions and related prose under each heading before spending
    // the budget on repeated mentions in code.
    let named_child = |meta: &FocusSection| {
        meta.breadcrumb
            .or(meta.parent)
            .is_some_and(|p| named.get(p) == Some(&true))
    };
    let matched_prose = |i: usize| {
        !section_terms[i].is_empty()
            && cmark::code_block_at(&cmark::code_block_ranges_in_slice(&sections[i].body), 0)
                .is_none()
    };
    if !named.is_empty() {
        ranked.sort_by_cached_key(|&i| {
            let meta = &selection.metadata[i];
            if scores[i] == 0.0 {
                3
            } else if named[i] {
                0
            } else if named_child(meta) && matched_prose(i) {
                1
            } else {
                2
            }
        });
    }
    let top = ranked[0];
    let primary = &sections[top];
    // One background word shared across a source is weak evidence when
    // all requested identifiers are missing. Keep the actual hit and lead.
    let mut hits = section_terms.iter().flatten();
    if missing_anchors
        && !anchored
        && !transcript
        && preamble.is_empty()
        && !omitted_preamble
        && hits
            .next()
            .is_some_and(|first| hits.all(|hit| hit == first))
        && heading_labels
            .iter()
            .all(|label| first_hit(label, &fq.index).is_none())
    {
        if let Some(context) = selection.lead_and_hit(&sections, top, &fq.index, max_bytes) {
            return Some(context);
        }
    }
    let body_phrase = phrase_span_for_mode_with_refs(&primary.body, phrase, true, defined_refs);
    let heading_phrase = phrase_hits
        .as_ref()
        .is_some_and(|hits| hits.in_heading[top]);
    let heading_hit = heading_phrase
        || (body_phrase.is_none() && first_hit(&heading_labels[top], &fq.index).is_some());
    let definition = heading_phrase
        || (phrase.is_none() && first_hit(&heading_labels[top], &fq.index).is_some())
        || body_phrase.is_some_and(|(start, _)| start < 128);
    let mut needed = if heading_phrase {
        0
    } else {
        excerpt_hit(&primary.body, &fq, phrase).map_or(0, |(start, end)| {
            let raw_len = end - start;
            if raw_len > max_bytes && !phrase.is_some_and(is_raw_target_query) {
                let mut scanner = LineBoundsScanner::new_slice(&primary.body, true);
                let (ls, le) = scanner.bounds_for((start, end));
                scanner
                    .visible_line_and_span(ls, le, start - ls, end - ls, defined_refs)
                    .map_or(raw_len, |(_, (vs, ve))| ve - vs)
            } else {
                raw_len
            }
        })
    };
    // Optional context must leave enough space for the winning block's
    // literal hit and, when later blocks are omitted, its omission marker.
    if needed > 0
        && !primary.heading.is_empty()
        && primary.body.len() + primary.heading.len() + PART_SEPARATOR.len() > max_bytes
    {
        let blocks = split_subblocks(&primary.body, ts_mode, true);
        let scores = block_scores(&blocks, &fq, phrase);
        if let Some((winner, _)) = scores
            .iter()
            .enumerate()
            .max_by(|(ia, a), (ib, b)| a.total_cmp(b).then_with(|| ib.cmp(ia)))
        {
            if winner + 1 < blocks.len() {
                needed += TRAILING.len();
            }
        }
    }
    let mut overrides = HashMap::new();

    // Empty parents provide context and may also match the query directly.
    let empty_parent = |idx: usize| {
        sections[idx].body.is_empty()
            && sections
                .get(idx + 1)
                .is_some_and(|next| next.level > sections[idx].level)
    };
    // Preserve the document title and short parent context for selected hits.
    // Keep only the title when a long intro has no additional query terms.
    // A separately anchored hit still gets to compete for its full body.
    let first = usize::from(exact_intro);
    if sections[first].level == 1 && !empty_parent(first) {
        let is_toc_intro = sections[first].body.len() > 512
            && is_link_heavy_markdown(&sections[first].body)
            && ranked.first().copied() != Some(first);
        let covered_intro = rank_by_cost
            && first != top
            && fq.literals.is_empty()
            && !section_terms[first].is_empty()
            && section_terms[first]
                .iter()
                .all(|id| section_terms[top].binary_search(id).is_ok());
        let redundant_intro =
            sections[first].body.len() > 300 && (scores[first] == 0.0 || covered_intro);
        if is_toc_intro || redundant_intro {
            if selection.try_add(&[first], Some(0), max_bytes / 3) {
                overrides.insert(first, String::new());
            }
        } else {
            selection.try_add(&[first], None, max_bytes / 3);
        }
    }
    let exceptions = if quoted_literals.is_empty() {
        super::exceptions::exception_ranges(
            sections
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.level, selection.metadata[i].label.as_str())),
            sections.len(),
        )
    } else {
        HashMap::new()
    };
    let top_term_count = section_terms[top].len();
    let top_score = scores[top];
    let mut covered_terms = BTreeSet::new();
    let mut selected_hits = 0usize;
    let mut noise_skipped = vec![false; sections.len()];
    for &idx in &ranked {
        if scores[idx] == 0.0 {
            break;
        }
        let accepted = if selection.selected[idx] {
            // A page inserted as a breadcrumb can later win on its own body.
            if page_heading(&sections[idx]) && overrides.get(&idx).is_some_and(String::is_empty) {
                let room =
                    max_bytes.saturating_sub(selection.rendered_len() + PART_SEPARATOR.len());
                let body = &sections[idx].body;
                let selected = if body.len() <= room {
                    Some(body.to_string())
                } else {
                    compress(body, room, "")
                };
                if let Some(text) = selected.filter(|s| {
                    !s.is_empty()
                        && s.len() <= room
                        && (idx == top || s == body || meaningful_excerpt(s))
                }) {
                    selection.part_bytes += PART_SEPARATOR.len() + text.len();
                    if text == *body {
                        overrides.remove(&idx);
                    } else {
                        overrides.insert(idx, text);
                    }
                }
            }
            overrides.get(&idx).is_none_or(|s| !s.is_empty())
        } else {
            if !anchored
                && selected_hits > 0
                && idx != top
                && !named_child(&selection.metadata[idx])
            {
                let adds_new_term = section_terms[idx]
                    .iter()
                    .any(|term_id| !covered_terms.contains(term_id));
                let fewer_terms = section_terms[idx].len() < top_term_count;
                let weak_partial = fewer_terms && scores[idx] < top_score * 0.25;
                let weak_tail = selected_hits >= 4 && scores[idx] < top_score * 0.25;
                if !adds_new_term && (weak_partial || weak_tail) {
                    noise_skipped[idx] = true;
                    continue;
                }
            }
            let parent = selection.metadata[idx].parent;
            let added = [idx, parent.unwrap_or(idx)];
            let added = &added[..1 + usize::from(parent.is_some())];
            let page = parent.filter(|&p| page_heading(&sections[p]) && !selection.selected[p]);
            if let Some(p) = page {
                selection.metadata[p].body_bytes = 0;
                overrides.insert(p, String::new());
            }
            let mut did_add = selection.try_add(added, None, max_bytes);
            if !did_add && (exact_intro || exceptions.contains_key(&idx)) {
                did_add = selection.try_add_dropping_marker(added, max_bytes);
            }
            if !did_add {
                let context = parent.filter(|&p| {
                    (empty_parent(p) || page_heading(&sections[p])) && !selection.selected[p]
                });
                let indices = &added[..1 + usize::from(context.is_some())];
                let mut room = selection.body_capacity(indices, max_bytes);
                // A long list of omitted headings can otherwise leave just a few
                // letters of the definition even when a complete sentence fits.
                if idx == top
                    && definition
                    && selection.show_marker
                    && room < primary.body.len().min(128)
                {
                    selection.show_marker = false;
                    room = selection.body_capacity(indices, max_bytes);
                    did_add = selection.try_add(indices, None, max_bytes);
                }
                if !did_add && room > 0 && (idx != top || room >= needed) {
                    if let Some(compressed) =
                        compress(&sections[idx].body, room, &sections[idx].heading)
                    {
                        if !compressed.is_empty()
                            && (idx == top || meaningful_excerpt(&compressed))
                            && compressed.len() < sections[idx].body.len()
                            && compressed.len() <= room
                            && selection.try_add(indices, Some(compressed.len()), max_bytes)
                        {
                            overrides.insert(idx, compressed);
                            did_add = true;
                        }
                    }
                }
            }
            if let Some(p) = page.filter(|&p| !selection.selected[p]) {
                overrides.remove(&p);
                selection.metadata[p].body_bytes = sections[p].body.len();
            }
            did_add
        };
        if accepted {
            // Reserve the whole qualifying subtree ahead of optional hits and
            // the collapsed-sections marker, even with intervening siblings.
            if let Some(ranges) = exceptions.get(&idx) {
                for range in ranges {
                    let group: Vec<_> = range.clone().collect();
                    if !selection.try_add(&group, None, max_bytes)
                        && !selection.try_add_dropping_marker(&group, max_bytes)
                    {
                        selection.show_marker = true;
                    }
                }
            }
            if !anchored {
                covered_terms.extend(section_terms[idx].iter().copied());
            }
            selected_hits += 1;
        }
    }

    // A whole first definition can crowd out a second definition or the
    // matching clause under it, even when a smaller budget recovered both.
    // Retry with the named evidence together before conceding an omission.
    if !named.is_empty() && !exact_intro && !sections.iter().any(page_heading) {
        let group: Vec<_> = ranked
            .iter()
            .copied()
            .filter(|&i| {
                scores[i] > 0.0
                    && (named[i]
                        || (selection.metadata[i].breadcrumb.is_some_and(|p| named[p])
                            && matched_prose(i)))
            })
            .collect();
        if group
            .iter()
            .any(|&i| !selection.selected[i] || (!named[i] && overrides.contains_key(&i)))
        {
            if let Some((joint, excerpts)) = FocusSelection::joint_definitions(
                &sections, &group, &named, preamble, toc_budget, max_bytes,
            ) {
                // An optional section can carry a requested identifier too.
                // Compare visible evidence, excluding links and collapsed labels
                // under the same rules used to report missing literals.
                let missing =
                    |plan: &FocusSelection, bodies: &HashMap<usize, String>, words: &[String]| {
                        let (text, _) = plan.render(preamble, &sections, bodies, true);
                        let visible = text.split(COLLAPSED_PREFIX).next().unwrap_or_default();
                        missing_literals(visible, words, true, defined_refs)
                    };
                let lost = missing(&joint, &excerpts, &fq.literals);
                if lost.is_empty() || missing(&selection, &overrides, &lost) == lost {
                    selection = joint;
                    overrides = excerpts;
                }
            }
        }
    }

    // Never spend the last bytes on context or the collapsed-sections cue
    // at the expense of the best match.
    if !selection.selected[top] {
        let section = &sections[top];
        let mut prefix = String::new();
        if let Some(parent) = selection.metadata[top]
            .parent
            .filter(|&p| empty_parent(p) || page_heading(&sections[p]))
        {
            prefix.push_str(&sections[parent].heading);
            prefix.push_str(PART_SEPARATOR);
        }
        if !section.heading.is_empty() {
            selection.metadata[top].push_heading(&mut prefix, &sections, top);
            prefix.push_str(PART_SEPARATOR);
        }
        if prefix.len().saturating_add(needed) > max_bytes {
            prefix.clear();
        }
        let budget = max_bytes - prefix.len();
        if prefix.is_empty() && heading_hit {
            return Some((
                matching_excerpt_with_index(&section.heading, &fq, budget, phrase),
                true,
            ));
        }
        if let Some(body) = compress(&section.body, budget, &section.heading) {
            prefix.push_str(&body);
        } else if prefix.is_empty() {
            prefix.push_str(&section.heading);
        } else {
            prefix.push_str(&section.body);
        }
        return Some((truncate_for_mode(&prefix, max_bytes, true).0, true));
    }

    // A retry for joint definitions may have replaced the original selection.
    let lost_exception = exceptions.iter().any(|(&owner, ranges)| {
        selection.selected[owner]
            && scores[owner] > 0.0
            && ranges.iter().any(|r| {
                r.clone()
                    .any(|i| !selection.selected[i] || overrides.contains_key(&i))
            })
    });

    // A deep match can include its immediate parent but lose the empty
    // article heading above it to anchor pruning. Restore that context
    // with leftover bytes, without displacing a match or its exceptions.
    if anchored
        && sections[first].level == 1
        && empty_parent(first)
        && !selection.selected[first]
        && top > first
        && sections[top].level > 2
        && sections[first + 1..=top].iter().all(|s| s.level > 1)
    {
        selection.try_add(&[first], None, max_bytes);
    }

    // Preserve the source layout when selection kept the entire document.
    if selection.selected.iter().all(|&selected| selected)
        && !omitted_preamble
        && overrides.is_empty()
        && selection
            .metadata
            .iter()
            .all(|section| section.breadcrumb.is_none())
        && fits_safely(content, max_bytes, is_markdown)
    {
        return Some((content.to_owned(), false));
    }
    let (rendered, repaired) = selection.render(preamble, &sections, &overrides, is_markdown);
    if fits_safely(&rendered, max_bytes, is_markdown) {
        let truncated = repaired
            || lost_exception
            || lost_preamble
            || scores.iter().enumerate().any(|(idx, &score)| {
                score > 0.0
                    && !noise_skipped[idx]
                    && (!selection.selected[idx] || overrides.contains_key(&idx))
            });
        return Some((rendered, truncated));
    }
    let (capped, _) = truncate_for_mode(&rendered, max_bytes, is_markdown);
    Some((capped, true))
}

fn meaningful_excerpt(text: &str) -> bool {
    // Secondary windows should stand on their own. Permit a short complete
    // sentence, or enough words (characters in CJK) for a clause.
    let prose = text.trim_matches(['…', ' ', '\n', '-']);
    let complete = prose.ends_with(['.', '!', '?', '。', '！', '？']);
    let words = if complete { 2 } else { 4 };
    let characters = if complete { 4 } else { 8 };
    prose
        .split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .take(words)
        .count()
        >= words
        || prose
            .chars()
            .filter(|&c| is_unsegmented_script(c))
            .take(characters)
            .count()
            >= characters
}

fn rank_indices(scores: &[f64]) -> Vec<usize> {
    let mut ranked: Vec<usize> = (0..scores.len()).collect();
    ranked.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));
    ranked
}

const COLLAPSED_PREFIX: &str = "<!-- Collapsed sections: ";
const COLLAPSED_SUFFIX: &str = " -->";

struct FocusSection {
    breadcrumb: Option<usize>,
    heading_bytes: usize,
    body_bytes: usize,
    parent: Option<usize>,
    label: String,
}

fn breadcrumb_label(s: &str) -> &str {
    atx_heading_label(s.trim_start()).map_or(s, |(_, label)| label)
}

impl FocusSection {
    fn push_heading(&self, out: &mut String, sections: &[SectionBlock<'_>], index: usize) {
        let section = &sections[index];
        if let Some(p) = self.breadcrumb {
            out.extend(std::iter::repeat_n('#', section.level.into()));
            out.push(' ');
            out.push_str(breadcrumb_label(&sections[p].heading));
            out.push_str(" > ");
            out.push_str(breadcrumb_label(&section.heading));
        } else {
            out.push_str(&section.heading);
        }
    }
}

struct FocusSelection {
    metadata: Vec<FocusSection>,
    selected: Vec<bool>,
    omitted: BTreeSet<usize>,
    // Include the separator after each part, then subtract the trailing separator once.
    part_bytes: usize,
    label_budget: usize,
    show_marker: bool,
}

impl FocusSelection {
    fn new(sections: &[SectionBlock<'_>], preamble: &str, toc_budget: usize) -> Self {
        let mut omitted = BTreeSet::new();
        let mut counts = HashMap::new();
        let labels: Vec<_> = sections
            .iter()
            .map(|s| normalize_heading_label(&s.heading))
            .collect();
        for label in &labels {
            *counts.entry(label.to_ascii_lowercase()).or_insert(0usize) += 1;
        }
        let label_bytes: Vec<_> = sections
            .iter()
            .map(|s| breadcrumb_label(&s.heading).len())
            .collect();
        let metadata = sections
            .iter()
            .zip(labels)
            .enumerate()
            .map(|(index, (section, label))| {
                let immediate = section.parent;
                let (mut page, mut cur) = (None, immediate);
                while let Some(p) = cur {
                    if page_heading(&sections[p]) {
                        page = Some(p);
                    }
                    cur = sections[p].parent;
                }
                let parent = page.or_else(|| immediate.filter(|&p| sections[p].body.len() < 300));
                let key = label.to_ascii_lowercase();
                let breadcrumb = immediate.filter(|&p| {
                    !page_heading(&sections[p])
                        && counts[&key] > 1
                        && matches!(
                            key.as_str(),
                            "options"
                                | "parameters"
                                | "examples"
                                | "usage"
                                | "arguments"
                                | "flags"
                                | "returns"
                                | "errors"
                                | "description"
                                | "syntax"
                                | "example"
                                | "notes"
                                | "see also"
                        )
                });
                if !label.is_empty() {
                    omitted.insert(index);
                }
                let parent = parent.filter(|p| Some(*p) != breadcrumb);
                FocusSection {
                    heading_bytes: breadcrumb.map_or(section.heading.len(), |p| {
                        usize::from(section.level) + 4 + label_bytes[p] + label_bytes[index]
                    }),
                    breadcrumb,
                    body_bytes: section.body.len(),
                    parent,
                    label,
                }
            })
            .collect();
        Self {
            metadata,
            selected: vec![false; sections.len()],
            omitted,
            part_bytes: if preamble.is_empty() {
                0
            } else {
                preamble.len() + PART_SEPARATOR.len()
            },
            show_marker: true,
            label_budget: toc_budget
                .saturating_sub(COLLAPSED_PREFIX.len() + COLLAPSED_SUFFIX.len()),
        }
    }

    // Reserve complete subordinate clauses and at least the opening block of
    // each definition. Expand only at Markdown block boundaries. Never
    // flatten two different parent scopes into a list of sibling methods.
    fn joint_definitions(
        sections: &[SectionBlock<'_>],
        group: &[usize],
        named: &[bool],
        preamble: &str,
        toc_budget: usize,
        limit: usize,
    ) -> Option<(Self, HashMap<usize, String>)> {
        let mut definitions = group.iter().copied().filter(|&i| named[i]);
        let first = definitions.next()?;
        let level = sections[first].level;
        let (mut lo, mut hi) = (first, first);
        for i in definitions {
            if sections[i].level != level {
                return None;
            }
            lo = lo.min(i);
            hi = hi.max(i);
        }
        if lo == hi || sections[lo..hi].iter().any(|s| s.level < level) {
            return None;
        }
        let mut joint = Self::new(sections, preamble, toc_budget);
        let mut excerpts = HashMap::new();
        if joint.try_add(group, None, limit) {
            return Some((joint, excerpts));
        }
        let mut openings = Vec::new();
        for &i in group.iter().filter(|&&i| named[i]) {
            let body = &sections[i].body;
            let ranges = split_subblock_ranges(body, TimestampMode::Disabled, true);
            if let Some(&(_, end)) = ranges.first() {
                if end + TRAILING.len() < body.len() {
                    joint.metadata[i].body_bytes = end + TRAILING.len();
                    openings.push((i, ranges));
                }
            }
        }
        if !joint.try_add(group, None, limit) {
            return None;
        }
        for (i, ranges) in openings {
            let body = &sections[i].body;
            let initial = joint.metadata[i].body_bytes;
            let room = initial + limit.saturating_sub(joint.rendered_len());
            let size = if body.len() <= room {
                body.len()
            } else {
                let (_, end) = ranges
                    .into_iter()
                    .rev()
                    .find(|&(_, end)| end + TRAILING.len() <= room)?;
                let prefix = &body[..end];
                let excerpt = format!("{prefix}{TRAILING}");
                let size = excerpt.len();
                excerpts.insert(i, excerpt);
                size
            };
            joint.part_bytes += size - initial;
            joint.metadata[i].body_bytes = size;
        }
        Some((joint, excerpts))
    }

    // Keep whole Markdown blocks. Fall back to the normal excerpt selection
    // when the introduction and the matching paragraph do not fit together.
    fn lead_and_hit(
        &mut self,
        sections: &[SectionBlock<'_>],
        top: usize,
        terms: &QueryTermIndex<'_>,
        limit: usize,
    ) -> Option<(String, bool)> {
        let lead = sections
            .iter()
            .position(|section| !section.body.is_empty())?;
        if lead == top || sections.iter().any(page_heading) {
            return None;
        }
        let body = &sections[top].body;
        let (start, end) = split_subblock_ranges(body, TimestampMode::Disabled, true)
            .into_iter()
            .find(|&(start, end)| first_hit(&body[start..end], terms).is_some())?;
        let passage = &body[start..end];
        let indices = [top, lead, 0];
        let with_title = lead != 0 && sections[0].level == 1;
        if !self.try_add(
            &indices[..2 + usize::from(with_title)],
            Some(passage.len()),
            limit,
        ) {
            return None;
        }
        let overrides = HashMap::from([(top, passage.to_owned())]);
        let (text, repaired) = self.render("", sections, &overrides, true);
        let omitted = !self.omitted.is_empty() || passage.len() != body.len();
        if text.len() > limit {
            // Closing an incomplete Markdown fence can cost extra bytes.
            return Some((truncate_for_mode(&text, limit, true).0, true));
        }
        Some((text, repaired || omitted))
    }

    fn try_add_dropping_marker(&mut self, indices: &[usize], limit: usize) -> bool {
        if !self.show_marker || self.omitted.is_empty() {
            return false;
        }
        self.show_marker = false;
        self.try_add(indices, None, limit)
    }

    fn restore_omitted(&mut self, indices: &[usize]) {
        for &index in indices {
            if !self.selected[index] && !self.metadata[index].label.is_empty() {
                self.omitted.insert(index);
            }
        }
    }

    // Price the exact headings, separators and remaining collapsed labels.
    // The only optional ancestor here is an empty parent or page breadcrumb.
    fn body_capacity(&mut self, indices: &[usize], limit: usize) -> usize {
        let mut bytes = self.part_bytes
            + usize::from(self.metadata[indices[0]].heading_bytes > 0) * PART_SEPARATOR.len();
        for &index in indices {
            debug_assert!(!self.selected[index]);
            bytes += self.metadata[index].heading_bytes + PART_SEPARATOR.len();
            self.omitted.remove(&index);
        }
        let room = limit.saturating_sub(self.len_with_parts(bytes));
        self.restore_omitted(indices);
        room
    }

    fn try_add(&mut self, indices: &[usize], body_override: Option<usize>, limit: usize) -> bool {
        let mut added_bytes = 0;
        for &index in indices.iter().filter(|&&index| !self.selected[index]) {
            let section = &self.metadata[index];
            let body = if index == indices[0] {
                body_override.unwrap_or(section.body_bytes)
            } else {
                section.body_bytes
            };
            added_bytes += section.heading_bytes + PART_SEPARATOR.len();
            if body != 0 {
                added_bytes += body + usize::from(section.heading_bytes > 0) * PART_SEPARATOR.len();
            }
            self.omitted.remove(&index);
        }
        if self.len_with_parts(self.part_bytes + added_bytes) <= limit {
            self.part_bytes += added_bytes;
            for &index in indices {
                self.selected[index] = true;
            }
            true
        } else {
            self.restore_omitted(indices);
            false
        }
    }

    fn omitted_labels(&self) -> impl Iterator<Item = [&str; 3]> + Clone {
        self.omitted.iter().map(|&index| {
            let section = &self.metadata[index];
            match section.breadcrumb {
                Some(p) => [
                    self.metadata[p].label.as_str(),
                    " > ",
                    section.label.as_str(),
                ],
                None => ["", "", section.label.as_str()],
            }
        })
    }

    fn rendered_len(&self) -> usize {
        self.len_with_parts(self.part_bytes)
    }

    fn len_with_parts(&self, part_bytes: usize) -> usize {
        let marker_bytes = if !self.show_marker || self.omitted.is_empty() {
            0
        } else {
            // Only visit the prefix that can fit in the fixed-size marker.
            let (_, bytes) = bounded_label_prefix(
                self.omitted_labels(),
                self.omitted.len(),
                self.label_budget,
                "omitted",
            );
            PART_SEPARATOR.len() + COLLAPSED_PREFIX.len() + bytes + COLLAPSED_SUFFIX.len()
        };
        (part_bytes + marker_bytes).saturating_sub(PART_SEPARATOR.len())
    }

    fn render(
        &self,
        preamble: &str,
        sections: &[SectionBlock<'_>],
        overrides: &HashMap<usize, String>,
        is_markdown: bool,
    ) -> (String, bool) {
        let mut content = String::with_capacity(self.rendered_len());
        content.push_str(preamble);
        for (index, section) in sections
            .iter()
            .enumerate()
            .filter(|(index, _)| self.selected[*index])
        {
            if !content.is_empty() {
                content.push_str(PART_SEPARATOR);
            }
            self.metadata[index].push_heading(&mut content, sections, index);
            let body = overrides
                .get(&index)
                .map(String::as_str)
                .unwrap_or(&section.body);
            if !body.is_empty() {
                if !section.heading.is_empty() {
                    content.push_str(PART_SEPARATOR);
                }
                content.push_str(body);
            }
        }
        let closure = if is_markdown {
            super::markdown::fence_closure(&content)
        } else {
            String::new()
        };
        content.push_str(&closure);
        if self.show_marker && !self.omitted.is_empty() {
            if !content.is_empty() {
                content.push_str(PART_SEPARATOR);
            }
            content.push_str(COLLAPSED_PREFIX);
            content.push_str(&format_label_list(
                self.omitted_labels(),
                self.omitted.len(),
                self.label_budget,
                "omitted",
            ));
            content.push_str(COLLAPSED_SUFFIX);
        }
        debug_assert_eq!(content.len(), self.rendered_len() + closure.len());
        (content, !closure.is_empty())
    }
}

fn sanitize_section_cue_label(raw: &str, max_bytes: usize) -> Option<String> {
    let cleaned = sanitize_collapsed_text(raw, usize::MAX).replace('"', "'");
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() <= max_bytes {
        return Some(cleaned);
    }
    let ellipsis = '…';
    let budget = max_bytes.saturating_sub(ellipsis.len_utf8());
    let cut = floor_char_boundary(&cleaned, budget);
    let prefix = &cleaned[..cut];
    let word_cut = prefix
        .rfind(' ')
        .filter(|&pos| pos >= budget / 2)
        .unwrap_or(cut);
    let trimmed = cleaned[..word_cut].trim_end();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("{trimmed}{ellipsis}"))
}

fn parse_section_index_selector(selector: &str, count: usize) -> Option<usize> {
    let digits = selector.trim().strip_prefix('#')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let one_based = digits.parse::<usize>().ok()?;
    (1..=count).contains(&one_based).then(|| one_based - 1)
}

fn is_link_heavy_markdown(body: &str) -> bool {
    let mut non_empty_lines = 0usize;
    let mut link_or_media_lines = 0usize;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty_lines += 1;
        let stripped = trimmed
            .trim_start_matches(['*', '-', '+', ' ', '\t'])
            .trim_start();
        if stripped.starts_with('[') || stripped.starts_with("![") {
            link_or_media_lines += 1;
        }
    }
    non_empty_lines >= 6 && link_or_media_lines * 100 >= non_empty_lines * 50
}

const LABEL_SEPARATOR: &str = " | ";

fn bounded_label_prefix<'a>(
    labels: impl Iterator<Item = [&'a str; 3]>,
    count: usize,
    budget: usize,
    fallback_noun: &str,
) -> (usize, usize) {
    let suffix_bytes = |remaining: usize| {
        if remaining == 0 {
            0
        } else {
            " | ... (+ more)".len() + remaining.ilog10() as usize + 1
        }
    };
    let mut kept_bytes = 0;
    let mut kept = 0;
    for (index, label) in labels.enumerate() {
        let next_bytes = kept_bytes
            + label.iter().map(|part| part.len()).sum::<usize>()
            + usize::from(index != 0) * LABEL_SEPARATOR.len();
        if next_bytes + suffix_bytes(count - index - 1) > budget {
            let bytes = if index == 0 {
                count.ilog10() as usize + 2 + fallback_noun.len()
            } else {
                kept_bytes + suffix_bytes(count - index)
            };
            return (index, bytes);
        }
        kept_bytes = next_bytes;
        kept += 1;
    }
    (kept, kept_bytes + suffix_bytes(count - kept))
}

fn format_label_list<'a>(
    labels: impl Iterator<Item = [&'a str; 3]> + Clone,
    count: usize,
    budget: usize,
    fallback_noun: &str,
) -> String {
    let (kept, _) = bounded_label_prefix(labels.clone(), count, budget, fallback_noun);
    if kept == 0 && count != 0 {
        return format!("{count} {fallback_noun}");
    }
    let mut summary = String::new();
    for (i, parts) in labels.take(kept).enumerate() {
        if i > 0 {
            summary.push_str(LABEL_SEPARATOR);
        }
        summary.extend(parts);
    }
    if kept < count {
        use std::fmt::Write;
        write!(summary, " | ... (+{} more)", count - kept).unwrap();
    }
    summary
}

fn page_heading(section: &SectionBlock<'_>) -> bool {
    section
        .heading
        .strip_prefix("## Page ")
        .is_some_and(|n| n.trim().parse::<usize>().is_ok())
}

fn is_declaration(line: &str) -> bool {
    let mut words = line.split_whitespace().skip_while(|w| {
        matches!(
            *w,
            "pub"
                | "async"
                | "export"
                | "default"
                | "unsafe"
                | "static"
                | "public"
                | "private"
                | "protected"
        ) || w.starts_with("pub(")
    });
    matches!(
        words.next(),
        Some("fn" | "struct" | "enum" | "trait" | "def" | "class" | "function" | "const" | "type")
    )
}

fn declaration_context(line: &str, previous: &std::collections::VecDeque<&str>) -> usize {
    if !is_declaration(line) {
        return 15;
    }
    let mut in_block = false;
    let mut count = 0;
    for text in previous.iter().rev() {
        let text = text.trim();
        in_block |= text.ends_with("*/");
        if !in_block
            && !["///", "//!", "/*", "#", "@"]
                .iter()
                .any(|prefix| text.starts_with(prefix))
        {
            break;
        }
        in_block &= !text.starts_with("/*");
        count += 1;
    }
    count.max(15)
}

/// Select whole source lines from a single fenced file. Prefer the full
/// identifier when available so common parts like "poison" cannot exhaust
/// the budget before "clear_poison". Keep only the last 48 lines in memory.
fn focus_code(
    body: &str,
    query: &str,
    index: &QueryTermIndex<'_>,
    budget: usize,
) -> Option<String> {
    use std::collections::VecDeque;
    use std::fmt::Write;

    let (span, code_body) = cmark::single_fenced_code(body.trim_end())?;
    let (opening, closing) = standalone_fence_lines(&span, &code_body);
    let capacity = budget.checked_sub(closing.len())?;
    let exact = query.trim().to_lowercase();
    let phrase = priority_phrase(query);
    let atomic_terms: Vec<&str> = atomic_phrase_terms(phrase.as_deref(), false).collect();
    let exact_hit = |line: &str| {
        if let Some(p) = &phrase {
            return literal_span(line, p).is_some();
        }
        try_for_each_term_span(line, |_, _, term| {
            if term == exact {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    };
    let atomic_hit = |line: &str| {
        atomic_terms
            .iter()
            .any(|term| literal_span(line, term).is_some())
    };
    // Priority rank: 2 = exact hit, 1 = atomic term hit, 0 = none.
    let mut best_tier = 0u8;
    let mut prefer_declaration = false;
    let mut line_count = 0usize;
    for line in code_body.lines() {
        line_count += 1;
        let tier = if exact_hit(line) {
            2
        } else if atomic_hit(line) {
            1
        } else {
            0
        };
        if tier > best_tier {
            best_tier = tier;
            prefer_declaration = is_declaration(line);
        } else if tier > 0 && tier == best_tier {
            prefer_declaration |= is_declaration(line);
        }
    }
    if best_tier < 2 && phrase.as_deref().is_some_and(atomic_identifier) {
        return None;
    }

    let short_gap = "// ...\n";
    let truncated_marker = "[... truncated]\n";
    let mut out = opening;
    let mut previous: VecDeque<&str> = VecDeque::with_capacity(48);
    let mut through = 0;
    let mut delivered = 0;
    let mut first_match = None;
    'windows: for (i, line) in code_body.lines().enumerate() {
        let number = i + 1;
        let capacity = if number < line_count {
            capacity.saturating_sub(truncated_marker.len())
        } else {
            capacity
        };
        let hit = match best_tier {
            2 => exact_hit(line),
            1 => atomic_hit(line),
            _ => first_hit(line, index).is_some(),
        };
        if hit {
            first_match.get_or_insert(number);
        }
        if hit && (!prefer_declaration || is_declaration(line)) {
            let context = declaration_context(line, &previous);
            previous.drain(..previous.len().saturating_sub(context));
            through = number + 15;
            loop {
                let start = number - previous.len();
                let context: usize = previous.iter().map(|text| text.len() + 1).sum();
                let gap = if start > delivered + 1 {
                    let note = if delivered == 0 && first_match.is_some_and(|n| n < start) {
                        " (earlier matches omitted)"
                    } else {
                        ""
                    };
                    format!("// ... lines {}..{} ...{note}\n", delivered + 1, start - 1)
                } else {
                    String::new()
                };
                if out.len() + gap.len() + context + line.len() < capacity {
                    out.push_str(&gap);
                    for text in previous.drain(..) {
                        writeln!(out, "{text}").unwrap();
                    }
                    break;
                }
                if previous.pop_front().is_none() {
                    if !gap.is_empty() && out.len() + short_gap.len() + line.len() < capacity {
                        out.push_str(short_gap);
                        break;
                    }
                    through = 0;
                    continue 'windows;
                }
            }
        }
        if number <= through {
            if out.len() + line.len() >= capacity {
                through = 0;
                continue;
            }
            writeln!(out, "{line}").unwrap();
            delivered = number;
        } else {
            if previous.len() == 48 {
                previous.pop_front();
            }
            previous.push_back(line);
        }
    }
    if delivered == 0 {
        return None;
    }
    if delivered < line_count {
        out.push_str(truncated_marker);
    }
    out.push_str(&closing);
    Some(out)
}

fn first_hit(content: &str, index: &QueryTermIndex<'_>) -> Option<(usize, usize)> {
    let mut hit = None;
    let _ = try_for_each_term_span(content, |start, end, term| {
        if index.lookup(term).is_some() {
            hit = Some((start, end));
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    hit
}

fn trim_literal_token(word: &str) -> &str {
    word.trim_matches(['`', ',', ';', ':', '(', ')', '[', ']', '?', '!'])
        .trim_end_matches('.')
}

// Extract explicit literal anchors shared by ranking and missing-literal annotation:
// double-quoted phrases, atomic identifiers (snake_case, camelCase, dotted), and `vN` versions.
fn extract_query_literals(query: &str) -> (Vec<String>, Vec<String>) {
    let mut quoted_phrases: Vec<String> = Vec::new();
    let mut literals: Vec<String> = Vec::new();
    for (i, part) in query.split('"').enumerate() {
        let quoted = i % 2 == 1;
        let mut push_literal = |word: &str, is_quoted: bool| {
            if !word.is_empty()
                && word.len() <= 128
                && !word.contains(char::is_control)
                && literals.len() < 8
                && !literals.iter().any(|s| s == word)
            {
                literals.push(word.to_owned());
                if is_quoted {
                    quoted_phrases.push(word.to_owned());
                }
            }
        };
        if quoted {
            push_literal(part.trim(), true);
        } else {
            for word in part.split_whitespace() {
                let token = trim_literal_token(word);
                if atomic_identifier(token) || numbered_version(token) {
                    push_literal(token, false);
                }
            }
        }
    }
    (quoted_phrases, literals)
}

const MAX_ANCHOR_TERMS: usize = 6;

// Count non-literal whitespace tokens that contribute at least one stopword-surviving
// scoring term, so subword expansion of compound tokens cannot silently disable anchoring.
fn unexpanded_scoring_term_count(query: &str, terms: &[String], literals: &[String]) -> usize {
    if terms.len() <= MAX_ANCHOR_TERMS {
        return terms.len();
    }
    let active: HashSet<&str> = terms.iter().map(String::as_str).collect();
    let mut count = 0usize;
    for (i, part) in query.split('"').enumerate() {
        let quoted = i % 2 == 1;
        for word in part.split_whitespace() {
            if !quoted {
                let token = trim_literal_token(word);
                if atomic_identifier(token)
                    || numbered_version(token)
                    || literals.iter().any(|lit| lit == token)
                {
                    continue;
                }
            }
            if tokenize_query_terms(word)
                .iter()
                .any(|tok| active.contains(tok.as_str()))
            {
                count += 1;
                if count > MAX_ANCHOR_TERMS {
                    return count;
                }
            }
        }
    }
    count
}

struct SectionPatternHits {
    any: bool,
    in_heading: Vec<bool>,
    in_section: Vec<bool>,
}

fn section_pattern_hit(
    section: &SectionBlock<'_>,
    heading_label: &str,
    pattern: &str,
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> (bool, bool) {
    let raw_target = is_markdown && is_raw_target_query(pattern);
    let h = literal_span(heading_label, pattern).is_some()
        || (raw_target && literal_span(&section.heading, pattern).is_some());
    let b = phrase_span_for_mode_with_refs(&section.body, Some(pattern), is_markdown, defined_refs)
        .is_some();
    (h, h || b)
}

fn scan_section_pattern(
    sections: &[SectionBlock<'_>],
    heading_labels: &[String],
    pattern: &str,
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> SectionPatternHits {
    let mut in_heading = vec![false; sections.len()];
    let mut in_section = vec![false; sections.len()];
    let mut any = false;
    for i in 0..sections.len() {
        let (h, s) = section_pattern_hit(
            &sections[i],
            &heading_labels[i],
            pattern,
            is_markdown,
            defined_refs,
        );
        in_heading[i] = h;
        in_section[i] = s;
        any |= s;
    }
    SectionPatternHits {
        any,
        in_heading,
        in_section,
    }
}

// Keep descendant subsections of a heading that matched an anchor or phrase so
// structured subtrees (e.g. `## Claude Code` -> `### Release history`) stay intact.
fn keep_matching_heading_descendants(
    sections: &[SectionBlock<'_>],
    heading_hits: &[bool],
    scores: &[f64],
    keep: &mut [bool],
) {
    for (i, &hit) in heading_hits.iter().enumerate() {
        if !hit || sections[i].heading.is_empty() {
            continue;
        }
        // When a document-root H1 matches one anchor (e.g. `# Product API Reference`)
        // while a child section already holds an anchor match (`## Migration v2.4`),
        // don't resurrect unrelated siblings that only matched a stray subword.
        if sections[i].level == 1
            && sections[i].subtree_end > i
            && keep[i + 1..=sections[i].subtree_end].iter().any(|&k| k)
        {
            continue;
        }
        for j in (i + 1)..=sections[i].subtree_end {
            if scores[j] > 0.0 {
                keep[j] = true;
            }
        }
    }
}

struct SectionAnchors {
    anchored: bool,
    phrase_hits: Option<SectionPatternHits>,
    missing_anchors: bool,
    named: Vec<bool>,
}

// A version can constrain just one of two questions. Keep the anchor and
// allow an independently answered sibling under the same parent. Never
// borrow a rule from a different edition, another branch, or an FAQ prompt.
fn independent_answer(
    sections: &[SectionBlock<'_>],
    query: &str,
    version: &str,
    heading_hits: &[bool],
) -> Option<usize> {
    let (first, second) = question_clauses(query)?;
    let independent = match (versions(first).next(), versions(second).next()) {
        (None, Some(_)) => first,
        (Some(_), None) => second,
        _ => return None,
    };
    let mut anchors = heading_hits.iter().enumerate().filter(|(_, h)| **h);
    let (anchor, _) = anchors.next()?;
    let level = sections[anchor].level;
    if level < 2
        || anchors.next().is_some()
        || sections.iter().any(|s| {
            versions(&s.heading)
                .chain(versions(&s.body))
                .any(|v| !v.eq_ignore_ascii_case(version))
                || super::edition::dates(&s.heading).next().is_some()
        })
    {
        return None;
    }
    let terms = scoring_terms(independent);
    let index = QueryTermIndex::new(&terms);
    if index.weights.len() < 2 {
        return None;
    }
    let parent = sections[..anchor].iter().rposition(|s| s.level < level)?;
    let siblings = sections
        .iter()
        .enumerate()
        .skip(parent + 1)
        .take_while(|(_, s)| s.level >= level)
        .filter(|(i, s)| *i != anchor && s.level == level);
    let mut hits = HashSet::new();
    let mut answers = siblings.filter(|(_, s)| {
        s.body.lines().any(|line| {
            if line.contains(['?', '？']) {
                return false;
            }
            hits.clear();
            for_each_term_span(&markdown_visible_text_cow(line), |_, _, term| {
                if let Some(id) = index.lookup(term) {
                    hits.insert(id);
                }
            });
            hits.len() == index.weights.len()
        })
    });
    let (answer, _) = answers.next()?;
    answers.next().is_none().then_some(answer)
}

// Prioritize contiguous phrase / literal matches and prune unanchored background
// sections in one shared scan per pattern (reusing hits across both phases).
fn prioritize_and_prune_sections(
    sections: &[SectionBlock<'_>],
    heading_labels: &[String],
    scores: &mut [f64],
    fq: &FocusQuery<'_>,
    quoted_literals: &[String],
) -> SectionAnchors {
    let phrase = fq.section_phrase.as_deref();
    let all_literals = fq.literals.as_slice();
    let (is_markdown, defined_refs) = (fq.markdown, fq.refs);
    let lit_hits: Vec<SectionPatternHits> = all_literals
        .iter()
        .map(|lit| scan_section_pattern(sections, heading_labels, lit, is_markdown, defined_refs))
        .collect();
    let phrase_lit_idx = phrase.and_then(|p| all_literals.iter().position(|lit| lit == p));
    let owned_phrase_hits = phrase
        .filter(|_| phrase_lit_idx.is_none())
        .map(|p| scan_section_pattern(sections, heading_labels, p, is_markdown, defined_refs));
    let phrase_hits = phrase_lit_idx
        .map(|idx| &lit_hits[idx])
        .or(owned_phrase_hits.as_ref());

    prioritize_matches(scores, phrase, all_literals, |i, pat| {
        if phrase == Some(pat) {
            return phrase_hits.is_some_and(|h| h.in_section[i]);
        }
        if let Some(idx) = all_literals.iter().position(|lit| lit == pat) {
            return lit_hits[idx].in_section[i];
        }
        section_pattern_hit(
            &sections[i],
            &heading_labels[i],
            pat,
            is_markdown,
            defined_refs,
        )
        .1
    });

    let mut anchored = false;
    let mut keep = vec![false; sections.len()];
    let mut heading_hits = vec![false; sections.len()];
    if let Some(p_hits) = phrase_hits.filter(|h| h.any) {
        keep.copy_from_slice(&p_hits.in_section);
        heading_hits.copy_from_slice(&p_hits.in_heading);
        anchored = true;
    } else if !quoted_literals.is_empty()
        || (!all_literals.is_empty()
            && unexpanded_scoring_term_count(fq.raw, fq.terms, all_literals) <= MAX_ANCHOR_TERMS)
    {
        let use_quoted_only = !quoted_literals.is_empty();
        for (lit, hits) in all_literals.iter().zip(&lit_hits) {
            if !hits.any || (use_quoted_only && !quoted_literals.iter().any(|q| q == lit)) {
                continue;
            }
            anchored = true;
            for i in 0..sections.len() {
                keep[i] |= hits.in_section[i];
                heading_hits[i] |= hits.in_heading[i];
            }
        }
    }
    if anchored {
        keep_matching_heading_descendants(sections, &heading_hits, scores, &mut keep);
        if quoted_literals.is_empty()
            && all_literals.len() == 1
            && numbered_version(&all_literals[0])
        {
            if let Some(answer) =
                independent_answer(sections, fq.raw, &all_literals[0], &heading_hits)
            {
                keep[answer] = true;
                for (i, section) in sections.iter().enumerate() {
                    if !heading_hits[i] && question_only(&section.heading, &section.body, None) {
                        keep[i] = false;
                    }
                }
            }
        }
        for (score, &k) in scores.iter_mut().zip(&keep) {
            if !k {
                *score = 0.;
            }
        }
    }

    let missing_anchors = lit_hits.len() > 1 && !lit_hits.iter().any(|hit| hit.any);
    let mut named = Vec::new();
    if lit_hits.len() > 1
        && quoted_literals.is_empty()
        && !phrase_hits.is_some_and(|hits| hits.any)
        && lit_hits
            .iter()
            .filter(|hit| hit.in_heading.contains(&true))
            .count()
            > 1
    {
        named = (0..sections.len())
            .map(|i| lit_hits.iter().any(|hit| hit.in_heading[i]))
            .collect();
        if named.iter().filter(|&&hit| hit).nth(1).is_none() {
            named.clear();
        }
    }
    let returned_phrase_hits = match (phrase_lit_idx, owned_phrase_hits) {
        (Some(idx), _) => lit_hits.into_iter().nth(idx),
        (None, hits) => hits,
    };
    SectionAnchors {
        anchored,
        phrase_hits: returned_phrase_hits,
        missing_anchors,
        named,
    }
}

// Rank contiguous hits against one another. A single atomic identifier
// requires a bounded match even if the individual terms scored highly.
fn prioritize_matches(
    scores: &mut [f64],
    phrase: Option<&str>,
    literals: &[String],
    matches: impl Fn(usize, &str) -> bool,
) {
    let base_max = scores.iter().copied().fold(0., f64::max);
    let literal_bonus = base_max + 1.;
    for lit in literals {
        if phrase.is_some_and(|p| p == lit) {
            continue;
        }
        let lit_hits: Vec<_> = (0..scores.len()).map(|i| matches(i, lit)).collect();
        if lit_hits.iter().any(|&h| h) {
            for (score, hit) in scores.iter_mut().zip(lit_hits) {
                if hit {
                    *score += literal_bonus;
                }
            }
        }
    }
    let Some(p) = phrase else { return };
    if literals.is_empty() && p.contains(' ') {
        for token in p.split_whitespace().filter(|t| atomic_identifier(t)) {
            for (i, score) in scores.iter_mut().enumerate() {
                if matches(i, token) {
                    *score += 1.;
                }
            }
        }
    }
    let exact: Vec<_> = scores
        .iter()
        .enumerate()
        .map(|(i, _)| matches(i, p))
        .collect();
    if !exact.iter().any(|&hit| hit) {
        if atomic_identifier(p) {
            scores.fill(0.);
        }
        return;
    }
    // Even a high-frequency heading cannot outrank a contiguous phrase.
    let bonus = scores.iter().copied().fold(0., f64::max) + 1.;
    for (score, hit) in scores.iter_mut().zip(exact) {
        if hit {
            *score += bonus;
        } else if !p.contains(' ') {
            *score = 0.;
        }
    }
}

pub(super) enum WholeDocLiteralCheck {
    /// Pre-projection extracted document was complete; holds requested focus
    /// literals confirmed absent from the entire visible extracted document.
    Complete { absent_from_doc: Vec<String> },
    /// Pre-projection document was already partial/pre-sliced or not checked.
    Unknown,
}

/// Only explicit literals warrant a warning. Never infer absence from the
/// source, or count a collapsed heading or hidden link destination as evidence.
#[cfg(test)]
pub(super) fn annotate(
    doc: &mut super::ExtractedDocument,
    options: &super::ExtractOptions,
    authenticated: bool,
) {
    annotate_with_whole_doc(
        doc,
        options,
        authenticated,
        None,
        false,
        options.format == super::OutputFormat::Markdown,
    );
}

fn missing_literals(
    target: &str,
    words: &[String],
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Vec<String> {
    let visible: Cow<'_, str> = if is_markdown {
        markdown_visible_text_cow_with_refs(target, defined_refs)
    } else {
        Cow::Borrowed(target)
    };
    let (vis_folded, vis_ascii) = fold_case_with_ascii(&visible);
    let mut raw_folded: Option<(Cow<'_, str>, bool)> = None;
    words
        .iter()
        .filter(|word| {
            if literal_span_in(&visible, &vis_folded, vis_ascii, word).is_some() {
                return false;
            }
            if is_markdown && is_raw_target_query(word) {
                let (rf, ra) = raw_folded.get_or_insert_with(|| fold_case_with_ascii(target));
                if literal_span_in(target, rf, *ra, word).is_some() {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect()
}

pub(super) fn annotate_with_whole_doc(
    doc: &mut super::ExtractedDocument,
    options: &super::ExtractOptions,
    authenticated: bool,
    pre_projection: Option<&str>,
    source_complete: bool,
    is_markdown: bool,
) {
    use super::FocusOutcome;
    doc.focus_section = None;
    let Some(query) = options.focus.as_deref() else {
        return;
    };
    if doc.focus_outcome == Some(FocusOutcome::NoMatch) {
        return;
    }
    doc.focus_outcome = Some(FocusOutcome::Ranked);
    let (_, literals) = extract_query_literals(query);
    if literals.is_empty() {
        return;
    }
    let excerpt = if is_markdown {
        doc.content
            .split_once(COLLAPSED_PREFIX)
            .map_or(doc.content.as_str(), |(before, _)| before)
    } else {
        doc.content.as_str()
    };
    let ref_source = pre_projection.unwrap_or(doc.content.as_str());
    let analysis = is_markdown.then(|| MarkdownAnalysis::new(ref_source));
    let defined_refs = analysis.as_ref().and_then(MarkdownAnalysis::defined_refs);
    let missing_in =
        |target: &str, words: &[String]| missing_literals(target, words, is_markdown, defined_refs);
    let literals = missing_in(excerpt, &literals);
    if literals.is_empty() {
        return;
    }
    doc.focus_outcome = Some(FocusOutcome::MissingLiteral);
    // Lazily verify missing literals against the complete pre-projection document
    // only after confirming at least one literal is absent from the excerpt.
    let whole_doc = if source_complete {
        WholeDocLiteralCheck::Complete {
            absent_from_doc: missing_in(ref_source, &literals),
        }
    } else {
        WholeDocLiteralCheck::Unknown
    };
    if let (Some(_), WholeDocLiteralCheck::Complete { absent_from_doc }) =
        (pre_projection, &whole_doc)
    {
        if let Some(a) = analysis.as_ref() {
            if !authenticated && source_complete {
                doc.focus_section = omitted_heading(a, &literals, absent_from_doc);
            }
        }
    }
    let warning = format_missing_literal_warning(
        &literals,
        &whole_doc,
        options.scope,
        authenticated,
        doc.focus_section.as_deref(),
    );
    doc.advise(&warning);
}

/// A title match can leave the entire body collapsed. Offer the sole
/// section as a place to inspect, without treating it as a matching passage.
/// Resolve the selector from the original parse, never the displayed label.
pub(super) fn suggest_only_child(doc: &mut super::ExtractedDocument, original: Option<&str>) {
    let Some((excerpt, _)) = doc.content.split_once(COLLAPSED_PREFIX) else {
        return;
    };
    let Some(original) = original else { return };
    let excerpt = excerpt.trim();
    if excerpt.lines().count() != 1 || !excerpt.starts_with("# ") {
        return;
    }
    let (preamble, sections) = split_sections(original);
    let [title, child] = sections.as_slice() else {
        return;
    };
    if !preamble.trim().is_empty()
        || title.level != 1
        || title.heading.trim() != excerpt
        || !title.body.trim().is_empty()
        || child.parent != Some(0)
        || child.body.trim().is_empty()
    {
        return;
    }
    let labels = [title, child].map(|s| normalize_heading_label(&s.heading));
    let selector = heading_selector(1, |n| labels.iter().any(|label| label == n));
    doc.advise(&format!(
        "Heading only. Inspect --section '{selector}' with the same digest before answering."
    ));
    doc.focus_section = Some(selector);
}

pub(super) fn format_missing_literal_warning(
    missing_from_excerpt: &[String],
    whole_doc: &WholeDocLiteralCheck,
    scope: super::ExtractionScope,
    authenticated: bool,
    section: Option<&str>,
) -> String {
    let fmt_list = |items: &[&str]| {
        if authenticated {
            String::new()
        } else {
            format!(": {items:?}")
        }
    };
    let outline_hint = "Remove --focus (MCP focus) and inspect --outline (outline=true).";
    let WholeDocLiteralCheck::Complete { absent_from_doc } = whole_doc else {
        let items: Vec<_> = missing_from_excerpt.iter().map(String::as_str).collect();
        return format!(
            "focus literal missing from excerpt{}. Verify before citing. {outline_hint}",
            fmt_list(&items)
        );
    };
    let (absent, elsewhere): (Vec<_>, Vec<_>) = missing_from_excerpt
        .iter()
        .map(String::as_str)
        .partition(|lit| absent_from_doc.iter().any(|w| w == lit));
    let next = match section {
        Some(id) => Cow::Owned(format!(
            "Remove --focus and use --section '{id}' (MCP sections=[\"{id}\"]) with the source digest."
        )),
        None => Cow::Borrowed(outline_hint),
    };
    match (absent.is_empty(), elsewhere.is_empty()) {
        (false, true) => {
            let scope_note = if scope == super::ExtractionScope::Full {
                ""
            } else {
                " (checked full extracted text; pass --scope full only if it may appear in pruned chrome or hidden markup)"
            };
            format!(
                "focus literal absent from entire extracted document{}. Verify before citing{scope_note}.",
                fmt_list(&absent)
            )
        }
        (true, false) => format!(
            "focus literal missing from excerpt{} (present elsewhere in extracted document). Verify before citing. {next}",
            fmt_list(&elsewhere)
        ),
        (false, false) => {
            let (sep, tail) = if authenticated {
                (" and ", outline_hint)
            } else {
                ("; ", next.as_ref())
            };
            format!(
                "focus literal absent from entire extracted document{}{sep}missing from excerpt (present elsewhere in extracted document){}. Verify before citing. {tail}",
                fmt_list(&absent),
                fmt_list(&elsewhere),
            )
        }
        (true, true) => unreachable!("missing_from_excerpt is non-empty"),
    }
}

pub(super) fn atomic_identifier(phrase: &str) -> bool {
    if !phrase.contains('.') {
        return phrase.chars().all(|c| c.is_alphanumeric() || c == '_')
            && (phrase.contains('_') || camel_case(phrase));
    }
    phrase
        .strip_prefix('.')
        .unwrap_or(phrase)
        .split('.')
        .all(|part| {
            part.chars().any(char::is_alphanumeric)
                && part
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        })
}

fn camel_case(query: &str) -> bool {
    query
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase())
}

pub(crate) fn priority_phrase(query: &str) -> Option<String> {
    let q = query.trim().trim_matches('"');
    (q.len() <= 512
        && (q.contains(['-', '_', '.', ' '])
            || is_raw_target_query(q)
            || atomic_identifier(q)
            || (q.chars().any(is_unsegmented_script) && q.chars().nth(1).is_some())))
    .then(|| q.to_owned())
}

// Move only context boundaries. Preserve a contiguous source slice containing the hit.
pub(crate) fn snap_window(
    text: &str,
    mut start: usize,
    mut end: usize,
    first: usize,
    last: usize,
    available: usize,
) -> (usize, usize) {
    let boundary = |i: usize| {
        let sep = |c: char| c.is_whitespace() || c.is_ascii_punctuation();
        text.is_char_boundary(i)
            && (text[..i].chars().next_back().is_none_or(sep)
                || text[i..].chars().next().is_none_or(sep))
    };
    start = (start..=first.min(start + 16))
        .find(|&i| boundary(i))
        .unwrap_or(start);
    end = (last.max(end.saturating_sub(16))..=end)
        .rev()
        .find(|&i| boundary(i))
        .unwrap_or(end);
    let mut cursor = text.ceil_char_boundary(start.saturating_sub(2048));
    let limit = text.floor_char_boundary((end + 2048).min(text.len()));
    while let Some(mid) = text[cursor..limit].find("](").map(|n| cursor + n) {
        let open = text[cursor..mid].rfind('[').map(|n| cursor + n);
        cursor = mid + 2;
        let Some(open) = open else {
            continue;
        };
        let mut depth = 1;
        for byte in text[cursor..limit].bytes() {
            cursor += 1;
            match byte {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
        // A winning term in the label can require moving the window to
        // include the destination. Keep every winning byte and the byte cap.
        if depth == 0
            && open <= first
            && last <= cursor
            && cursor - open <= available
            && (open < start || cursor > end)
        {
            return (open, cursor);
        }
        if open < start && start < cursor && cursor <= first {
            start = cursor;
        }
        if open < end && end < cursor && open >= last {
            end = open;
            break;
        }
    }
    (start, end)
}

fn atomic_phrase_terms(phrase: Option<&str>, allow_raw_target: bool) -> impl Iterator<Item = &str> {
    phrase
        .filter(|p| p.contains(' '))
        .into_iter()
        .flat_map(str::split_whitespace)
        .map(|t| t.trim_matches('"'))
        .filter(move |t| atomic_identifier(t) || (allow_raw_target && is_raw_target_query(t)))
}

fn excerpt_hit(text: &str, fq: &FocusQuery<'_>, phrase: Option<&str>) -> Option<(usize, usize)> {
    phrase_span_for_mode_with_refs(text, phrase, fq.markdown, fq.refs)
        .or_else(|| {
            atomic_phrase_terms(phrase, true)
                .find_map(|t| phrase_span_for_mode_with_refs(text, Some(t), fq.markdown, fq.refs))
        })
        .or_else(|| first_hit(text, &fq.index))
}

fn matching_excerpt_with_index(
    block: &str,
    fq: &FocusQuery<'_>,
    budget: usize,
    phrase: Option<&str>,
) -> String {
    let (markdown, defined_refs) = (fq.markdown, fq.refs);
    let Some((hit, hit_end)) = excerpt_hit(block, fq, phrase) else {
        return truncate_for_mode(block, budget, markdown).0;
    };
    if hit_end - hit > budget {
        return markdown
            .then(|| {
                try_visible_hit_excerpt(
                    block,
                    (hit, hit_end),
                    budget,
                    "",
                    false,
                    phrase.is_some_and(is_raw_target_query),
                    defined_refs,
                )
            })
            .flatten()
            .unwrap_or_else(|| {
                block[hit..hit + floor_char_boundary(&block[hit..hit_end], budget)].to_owned()
            });
    }
    if let Some(fence) = open_fence_body_at(block, hit, markdown) {
        let line_start = block[..hit]
            .rfind('\n')
            .map_or(fence.open_line_end, |i| i + 1);
        let tail = block[hit_end..].split('\n').next().unwrap_or_default();
        let (full_open, delimiter) =
            standalone_fence_lines(&fence, &block[line_start..hit_end + tail.len()]);
        let bare = format!("{delimiter}\n");
        let required = hit_end - hit + 1 + delimiter.len();
        let opening = if full_open.len() + required > budget {
            bare.as_str()
        } else {
            full_open.as_str()
        };
        if let Some(mut extra) = budget.checked_sub(opening.len() + required) {
            let marker = "[... truncated]\n";
            let cue = if extra >= marker.len() && block[hit_end..].lines().nth(2).is_some() {
                extra -= marker.len();
                marker
            } else {
                ""
            };
            let before = (extra / 2).max(extra.saturating_sub(tail.len()));
            let left = block.ceil_char_boundary(hit.saturating_sub(before).max(line_start));
            let right = hit_end + floor_char_boundary(tail, extra - (hit - left));
            for slice in [&block[left..right], &block[hit..hit_end]] {
                let excerpt = format!("{opening}{slice}\n{cue}{delimiter}");
                if open_fence_at(&excerpt, excerpt.len()).is_none()
                    && (slice.len() == hit_end - hit
                        || excerpt_hit(&excerpt[opening.len()..], fq, phrase).is_some())
                {
                    return excerpt;
                }
            }
        }
        return block[hit..hit + floor_char_boundary(&block[hit..hit_end], budget)].to_owned();
    }
    {
        // Reserve ellipses only when they leave the whole hit intact.
        let mark = block.len() > budget && hit_end - hit + 6 <= budget && (budget >= 64 || hit > 0);
        let room = if mark { budget - 6 } else { budget };
        let start = if hit_end <= room {
            0
        } else {
            block.ceil_char_boundary(hit.saturating_sub((room - (hit_end - hit)) / 4))
        };
        let end = floor_char_boundary(block, start.saturating_add(room));
        let (start, end) = snap_window(block, start, end, hit, hit_end, budget);
        let mut excerpt = truncate_for_mode(block[start..end].trim(), budget, markdown).0;
        if end < block.len() && !excerpt.ends_with("```") && !excerpt.ends_with("~~~") {
            // Discard only context after the winning hit, never the hit itself.
            let boundary = excerpt
                .rmatch_indices(['\n', '.', '!', '?', ';', '。', '！', '？'])
                .find_map(|(i, delimiter)| {
                    let end = i + delimiter.len();
                    (delimiter == "\n" || excerpt[end..].starts_with(char::is_whitespace))
                        .then_some(end)
                });
            if let Some(boundary) = boundary {
                let (prefix, tail) = excerpt.split_at(boundary);
                if !tail.trim().is_empty()
                    && prefix.len() >= hit_end - start
                    && meaningful_excerpt(prefix)
                    && !meaningful_excerpt(tail)
                {
                    let keep = prefix.trim_end().len();
                    excerpt.truncate(keep);
                    if keep + '…'.len_utf8() <= budget {
                        excerpt.push('…');
                    }
                    return excerpt;
                }
            }
        }
        if excerpt_hit(&excerpt, fq, phrase).is_some() {
            if mark && excerpt.len() + 6 <= budget {
                let excerpt = if end < block.len() {
                    excerpt.strip_suffix("\n-").unwrap_or(&excerpt).trim_end()
                } else {
                    &excerpt
                };
                let before = if start > 0 { "…" } else { "" };
                let after = if end < block.len() { "…" } else { "" };
                return format!("{before}{excerpt}{after}");
            }
            return excerpt;
        }
    }
    // A truncation marker can consume most of a tiny budget.
    let tail = &block[hit..];
    let cut = floor_char_boundary(tail, budget);
    truncate_for_mode(&tail[..cut], budget, markdown).0
}

const TRAILING: &str = "\n\n[...]";

fn definition_excerpt(text: &str, allowance: usize) -> Option<Cow<'_, str>> {
    if text.len() <= allowance {
        return Some(Cow::Borrowed(text));
    }
    let end = text.find(". ")? + 1;
    (end + '…'.len_utf8() <= allowance).then(|| Cow::Owned(format!("{}…", &text[..end])))
}

fn grammar_term(term: &str) -> bool {
    matches!(term, "grammar" | "syntax")
}

// Use the parsed opening fence, never a language name inside an example.
fn grammar_start_with(blocks: &[cmark::CodeBlockSpan], terms: &[String]) -> Option<usize> {
    let generic = terms.iter().any(|term| grammar_term(term));
    blocks.iter().find_map(|span| {
        let tag = span.lang.split_whitespace().next()?;
        (span.is_closed()
            && is_grammar_tag(tag)
            && (generic || terms.iter().any(|term| tag.eq_ignore_ascii_case(term))))
        .then_some(span.range.start)
    })
}

fn grammar_start(body: &str, terms: &[String]) -> Option<usize> {
    grammar_start_with(&cmark::code_block_ranges_in_slice(body), terms)
}

fn is_grammar_tag(tag: &str) -> bool {
    ["bnf", "abnf", "ebnf"]
        .iter()
        .any(|lang| tag.eq_ignore_ascii_case(lang))
}

// A list item can contain a condition, a number of intermediate paragraphs
// and nested exceptions. Reserve the whole matching step alongside a requested
// listing when both fit. Only inspect outer items so nested lists cost one pass.
fn prioritize_listing(
    body: &str,
    ranges: &[(usize, usize)],
    scores: &mut [f64],
    listing_start: usize,
    budget: usize,
) {
    use pulldown_cmark::{Event, Parser, Tag};
    let Some(listing) = ranges
        .iter()
        .position(|&(s, e)| s <= listing_start && listing_start < e)
    else {
        return;
    };
    let (start, end) = ranges[listing];
    let Some(room) = budget.checked_sub(end - start + 2 * TRAILING.len() + PART_SEPARATOR.len())
    else {
        return;
    };
    let high = scores.iter().copied().fold(0., f64::max) + 1.;
    scores[listing] += high * 2.;
    let mut cursor = end;
    for (event, span) in Parser::new_ext(body, cmark::options()).into_offset_iter() {
        if span.start < cursor {
            continue;
        }
        match event {
            Event::Start(Tag::CodeBlock(_)) => break,
            Event::Start(Tag::Item) => (),
            _ => continue,
        }
        cursor = span.end;
        let first = ranges.partition_point(|&(_, e)| e <= span.start);
        let last = ranges.partition_point(|&(s, _)| s < span.end);
        if last > first + 1
            && ranges[last - 1].1 - ranges[first].0 <= room
            && scores[first..last].iter().any(|&s| s > 0.)
        {
            scores[first..last].fill(high);
            break;
        }
    }
}

fn block_scores(blocks: &[Cow<'_, str>], fq: &FocusQuery<'_>, phrase: Option<&str>) -> Vec<f64> {
    let mut scores =
        bm25_scores_with_terms(blocks.iter().map(|s| ("", s.as_ref())), &fq.index, false).0;
    prioritize_matches(&mut scores, phrase, &fq.literals, |i, p| {
        phrase_span_for_mode_with_refs(blocks[i].as_ref(), Some(p), fq.markdown, fq.refs).is_some()
    });
    scores
}

fn compress_blocks(
    body: &str,
    fq: &FocusQuery<'_>,
    max_bytes: usize,
    heading: &str,
    timestamps: TimestampMode,
) -> Option<String> {
    let (query_terms, query, index) = (fq.terms, fq.raw, &fq.index);
    let (markdown, defined_refs) = (fq.markdown, fq.refs);
    let phrase = fq.block_phrase.as_deref();
    let literals = fq.literals.as_slice();
    let body_analysis = markdown.then(|| MarkdownAnalysis::new_slice(body));
    let ranges = split_subblock_ranges_with(
        body,
        timestamps,
        body_analysis.as_ref().map(|a| (a.code_blocks(), 0)),
    );
    let mut blocks = subblock_text(body, &ranges);
    let mut scores = block_scores(&blocks, fq, phrase);

    if markdown
        && query_terms.len() > 1
        && literals.is_empty()
        && (query.ends_with(['?', '？']) || interrogative(query))
        && body.contains(['?', '？'])
    {
        prefer_answers(
            blocks.iter().map(|s| ("", s.as_ref())),
            query,
            index,
            &mut scores,
        );
    }
    if let Some(a) = body_analysis.as_ref().filter(|_| {
        !heading.is_empty()
            && literals.is_empty()
            && query_terms
                .iter()
                .any(|t| grammar_term(t) || is_grammar_tag(t))
    }) {
        if let Some(start) = grammar_start_with(a.code_blocks(), query_terms).filter(|_| {
            phrase_span_for_mode_with_refs(body, phrase, markdown, defined_refs).is_none()
        }) {
            prioritize_listing(body, &ranges, &mut scores, start, max_bytes);
        }
    }
    // Reserve the strongest match before
    // allocating space to a definition or signature at the start.
    let mut ranked = rank_indices(&scores);

    let mut definition_body = None;
    if !heading.is_empty() && !blocks.is_empty() {
        let hit = |s: &str| match phrase {
            Some(p) => phrase_span_for_mode_with_refs(s, Some(p), markdown, defined_refs),
            None => first_hit(s, index),
        };
        let top = ranked[0];
        let heading_hit = if markdown {
            match phrase {
                Some(p) => {
                    phrase_span_for_mode_with_refs(heading, Some(p), true, defined_refs).is_some()
                }
                None => first_hit(&markdown_inline_visible(heading, true, defined_refs), index)
                    .is_some(),
            }
        } else {
            hit(heading).is_some()
        };
        let signature = blocks[0].len() < 256
            && blocks
                .iter()
                .take(2)
                .any(|s| hit(s).is_some_and(|(start, _)| start < 128));
        // Sphinx renders a <dt> as a bold signature, often after a
        // one-paragraph introduction. Keep the following <dd> with it.
        let dt = blocks
            .iter()
            .position(|block| {
                block
                    .strip_prefix("**")
                    .and_then(|s| s.split_once("**"))
                    .is_some_and(|(signature, _)| hit(signature).is_some())
            })
            .filter(|&i| i + 1 < blocks.len());
        if heading_hit || signature || dt.is_some() {
            let first = dt.filter(|&i| i < top).unwrap_or(0);
            let opening = &blocks[first];
            let trailing = if top + 1 < blocks.len() { TRAILING } else { "" };
            let available = max_bytes.saturating_sub(trailing.len());
            if scores[top] > 0.
                && blocks[top].len() > available
                && !opening.starts_with("```")
                && !opening.starts_with("~~~")
            {
                if let Some((start, end)) = hit(&blocks[top]) {
                    // Keep a short signature and explanation together when
                    // they fit. Otherwise use just the opening sentence.
                    let gap = "\n\n[...]\n\n";
                    let reserved = available.saturating_sub(gap.len() + end - start);
                    let allowance = if dt == Some(first) {
                        reserved
                    } else {
                        (available / 2).min(256).min(reserved)
                    };
                    let intro_pair = ((signature || dt == Some(first)) && top >= first + 2)
                        .then(|| {
                            let sep = if top == first + 2 {
                                PART_SEPARATOR
                            } else {
                                gap
                            };
                            let room = available.saturating_sub(
                                opening.len() + PART_SEPARATOR.len() + sep.len() + end - start,
                            );
                            definition_excerpt(&blocks[first + 1], room)
                                .map(|b| (format!("{opening}{PART_SEPARATOR}{b}"), sep))
                        })
                        .flatten()
                        .or_else(|| {
                            let len = opening.find(". ").map_or(opening.len(), |i| i + 1);
                            ((top != 0 || end > max_bytes) && len <= allowance).then(|| {
                                let sep = if top == first + 1 {
                                    PART_SEPARATOR
                                } else {
                                    gap
                                };
                                (opening[..len].to_owned(), sep)
                            })
                        });
                    if let Some((intro, sep)) = intro_pair {
                        let excerpt = matching_excerpt_with_index(
                            &blocks[top],
                            fq,
                            available - intro.len() - sep.len(),
                            phrase,
                        );
                        return Some(format!("{intro}{sep}{excerpt}{trailing}"));
                    }
                }
            }
            let winner = (scores[top] > 0.).then_some(top);
            scores[0] = scores[0].max(1.);
            if signature && blocks.len() > 1 {
                scores[1] = scores[1].max(1.);
            }
            if let Some(i) = dt {
                scores[i] = scores[i].max(1.);
                scores[i + 1] = scores[i + 1].max(1.);
                definition_body = Some(i + 1);
            }
            ranked.sort_by_key(|&i| {
                if Some(i) == winner {
                    0
                } else if dt == Some(i) {
                    1
                } else if definition_body == Some(i) {
                    2
                } else if i == 0 || (signature && i == 1) {
                    3
                } else {
                    4
                }
            });
        }
    }
    // A scope label and its adjacent exception qualify the winning passage.
    // Price the complete group before allocating bytes to weaker matches.
    if let Some(&winner) = ranked.first().filter(|&&i| scores[i] > 0.) {
        let previous = winner
            .checked_sub(1)
            .filter(|&i| super::exceptions::scope_label(&blocks[i]));
        let next = (winner + 1 < blocks.len() && super::exceptions::caveat(&blocks[winner + 1]))
            .then_some(winner + 1);
        if previous.is_some() || next.is_some() {
            let first = previous.unwrap_or(winner);
            let last = next.unwrap_or(winner);
            let span = &blocks[first..=last];
            let tail = !heading.is_empty() && last + 1 < blocks.len();
            let cost = span.iter().map(|s| s.len()).sum::<usize>()
                + (last - first) * PART_SEPARATOR.len()
                + usize::from(tail) * TRAILING.len();
            if cost <= max_bytes {
                ranked.retain(|&i| i < first || i > last);
                ranked.splice(..0, first..=last);
                scores[first..=last].fill(1.);
            }
        }
    }
    let mut chosen = BTreeSet::new();
    let mut bytes = 0;
    let gap_bytes = "[...]\n\n".len();
    for index_id in ranked {
        if scores[index_id] == 0.0 {
            break;
        }
        let previous = chosen.range(..index_id).next_back().copied();
        let next = chosen.range(index_id..).next().copied();
        let old_gap = previous
            .zip(next)
            .is_some_and(|(left, right)| right > left + 1);
        let new_gaps = usize::from(previous.is_some_and(|left| index_id > left + 1))
            + usize::from(next.is_some_and(|right| right > index_id + 1));
        let overhead =
            bytes + usize::from(!chosen.is_empty()) * PART_SEPARATOR.len() + new_gaps * gap_bytes
                - usize::from(old_gap) * gap_bytes;
        // Price the tail marker until the final block actually fits.
        let trailing = if !heading.is_empty()
            && index_id + 1 < blocks.len()
            && !chosen.contains(&(blocks.len() - 1))
        {
            TRAILING
        } else {
            ""
        };
        let limit = max_bytes.saturating_sub(trailing.len());
        // A long definition can still supply its first complete sentence.
        // Never shorten the winner here, even if it is the definition itself.
        if definition_body == Some(index_id)
            && chosen.contains(&(index_id - 1))
            && overhead + blocks[index_id].len() > limit
        {
            if let Some(short) =
                definition_excerpt(&blocks[index_id], limit.saturating_sub(overhead))
            {
                blocks[index_id] = Cow::Owned(short.into_owned());
            }
        }
        if overhead + blocks[index_id].len() > limit {
            let Some(code) = markdown.then_some(query).and_then(|query| {
                focus_code(
                    &blocks[index_id],
                    query,
                    index,
                    limit.saturating_sub(overhead),
                )
            }) else {
                if chosen.is_empty() {
                    let hit = excerpt_hit(&blocks[index_id], fq, phrase);
                    let keep_marker = limit > 0 && hit.is_none_or(|(a, b)| b - a <= limit);
                    let mut excerpt = matching_excerpt_with_index(
                        &blocks[index_id],
                        fq,
                        if keep_marker { limit } else { max_bytes },
                        phrase,
                    );
                    if keep_marker {
                        excerpt.push_str(trailing);
                    }
                    return Some(excerpt);
                }
                continue;
            };
            blocks[index_id] = Cow::Owned(code);
        }
        bytes = overhead + blocks[index_id].len();
        chosen.insert(index_id);
    }
    (!chosen.is_empty()).then(|| join_subblocks(&blocks, &chosen, !heading.is_empty()))
}

fn join_subblocks(blocks: &[Cow<'_, str>], chosen: &BTreeSet<usize>, mark_tail: bool) -> String {
    join_gapped_parts(
        chosen.iter().map(|&idx| (idx, blocks[idx].as_ref())),
        blocks.len(),
        mark_tail,
    )
}

fn split_sections(markdown: &str) -> (Cow<'_, str>, Vec<SectionBlock<'_>>) {
    let analysis = MarkdownAnalysis::new(markdown);
    split_sections_with(&analysis)
}

fn split_sections_with<'a>(
    analysis: &MarkdownAnalysis<'a>,
) -> (Cow<'a, str>, Vec<SectionBlock<'a>>) {
    let (headings, comments) = (analysis.headings(), analysis.comments());
    let source = analysis.source();
    let preamble_end = headings.first().map_or(source.len(), |h| h.start);
    let mut sections = Vec::with_capacity(headings.len());
    for (idx, heading) in headings.iter().enumerate() {
        let end = headings
            .get(idx + 1)
            .map_or(source.len(), |next| next.start);
        let display = if heading.setext {
            Cow::Owned(format!(
                "{} {}",
                "#".repeat(heading.level.into()),
                cmark::collapse_ws(&heading.label)
            ))
        } else {
            heading.source.clone()
        };
        let local_comments = slice_comment_ranges(comments, heading.end, end);
        sections.push(SectionBlock {
            heading: display,
            level: heading.level,
            body: section_text_with_comments(&source[heading.end..end], &local_comments),
            start: heading.start,
            parent: heading.parent,
            subtree_end: heading.subtree_end,
        });
    }
    let pre_comments = slice_comment_ranges(comments, 0, preamble_end);
    (
        section_text_with_comments(&source[..preamble_end], &pre_comments),
        sections,
    )
}

fn normalize_lines<'a>(text: &'a str, trim_lead: bool) -> Cow<'a, str> {
    if !text.contains('\r') {
        if !trim_lead {
            return Cow::Borrowed(text);
        }
        let mut start = 0usize;
        for line in text.split('\n') {
            if !line.trim().is_empty() {
                return Cow::Borrowed(text[start..].trim_end());
            }
            start += line.len() + 1;
        }
        return Cow::Borrowed("");
    }
    let iter = text.lines();
    let lines: Vec<&str> = if trim_lead {
        iter.skip_while(|l| l.trim().is_empty()).collect()
    } else {
        iter.collect()
    };
    let joined = lines.join("\n");
    Cow::Owned(if trim_lead {
        joined.trim_end().to_owned()
    } else {
        joined
    })
}

fn section_text_with_comments<'a>(
    text: &'a str,
    comments: &[std::ops::Range<usize>],
) -> Cow<'a, str> {
    if comments.is_empty() {
        return normalize_lines(text, true);
    }
    Cow::Owned(normalize_lines(&cmark::strip_ranges(text, comments), true).into_owned())
}

fn split_subblocks<'a>(
    body: &'a str,
    timestamps: TimestampMode,
    is_markdown: bool,
) -> Vec<Cow<'a, str>> {
    subblock_text(body, &split_subblock_ranges(body, timestamps, is_markdown))
}

fn subblock_text<'a>(body: &'a str, ranges: &[(usize, usize)]) -> Vec<Cow<'a, str>> {
    ranges
        .iter()
        .map(|&(s, e)| normalize_lines(&body[s..e], false))
        .collect()
}

const MAX_UNSEGMENTED_TERM_CHARS: usize = 4;

const ENGLISH_STOPWORDS: &[&str] = &[
    "a", "am", "an", "and", "are", "as", "at", "be", "because", "been", "being", "but", "by",
    "can", "could", "did", "do", "does", "for", "from", "get", "give", "had", "has", "have", "he",
    "her", "hers", "him", "his", "how", "i", "if", "in", "into", "is", "it", "its", "let", "may",
    "me", "might", "more", "most", "must", "my", "no", "nor", "not", "of", "on", "or", "our",
    "out", "own", "shall", "she", "should", "so", "some", "such", "than", "that", "the", "their",
    "them", "then", "there", "these", "they", "this", "those", "to", "too", "us", "very", "was",
    "we", "were", "what", "when", "where", "which", "who", "whom", "why", "will", "with", "would",
    "you", "your",
];

fn is_english_stopword(term: &str) -> bool {
    ENGLISH_STOPWORDS.binary_search(&term).is_ok()
}

pub(crate) fn filter_query_stopwords(query: &str, terms: Vec<String>) -> Vec<String> {
    if terms.len() <= 1 || !terms.iter().any(|t| !is_english_stopword(t)) {
        return terms;
    }
    if !query.contains('"') {
        return terms
            .into_iter()
            .filter(|t| !is_english_stopword(t))
            .collect();
    }
    let mut quoted_terms = HashSet::new();
    for (idx, part) in query.split('"').enumerate() {
        if idx % 2 == 1 {
            for t in tokenize_query_terms(part) {
                quoted_terms.insert(t);
            }
        }
    }
    let filtered: Vec<String> = terms
        .iter()
        .filter(|t| !is_english_stopword(t) || quoted_terms.contains(t.as_str()))
        .cloned()
        .collect();
    if filtered.is_empty() {
        terms
    } else {
        filtered
    }
}

// Light English inflectional stemmer for pure-ASCII lowercase words (len >= 4).
// Never touches identifiers containing digits, underscores, hyphens, or dots.
enum Stemmed<'a> {
    Slice(&'a str),
    Ies(&'a str),
}

impl<'a> Stemmed<'a> {
    fn into_cow(self) -> Cow<'a, str> {
        match self {
            Self::Slice(s) => Cow::Borrowed(s),
            Self::Ies(prefix) => {
                let mut owned = String::with_capacity(prefix.len() + 1);
                owned.push_str(prefix);
                owned.push('y');
                Cow::Owned(owned)
            }
        }
    }
}

fn light_stem(term: &str) -> Stemmed<'_> {
    let bytes = term.as_bytes();
    if bytes.len() < 4 || !bytes.iter().all(u8::is_ascii_lowercase) {
        return Stemmed::Slice(term);
    }
    fn undouble(base: &str) -> &str {
        let b = base.as_bytes();
        let last = b.len().checked_sub(1).map(|i| b[i]);
        let dup = b.len() >= 3
            && last == Some(b[b.len() - 2])
            && !matches!(
                last,
                Some(b'a' | b'e' | b'i' | b'o' | b'u' | b'l' | b's' | b'z')
            );
        if dup {
            &base[..b.len() - 1]
        } else {
            base
        }
    }
    if let Some(stem) = term.strip_suffix("cked").filter(|_| bytes.len() > 5) {
        return Stemmed::Slice(&term[..stem.len() + 1]);
    }
    if let Some(stem) = term.strip_suffix("cking").filter(|_| bytes.len() > 6) {
        return Stemmed::Slice(&term[..stem.len() + 1]);
    }
    if let Some(stem) = term.strip_suffix("ies").filter(|_| bytes.len() > 4) {
        return Stemmed::Ies(stem);
    }
    if let Some(stem) = term.strip_suffix("ing").filter(|_| bytes.len() > 5) {
        return Stemmed::Slice(undouble(stem));
    }
    if let Some(stem) = term.strip_suffix("ed").filter(|_| bytes.len() > 4) {
        return Stemmed::Slice(undouble(stem));
    }
    if let Some(stem) = term.strip_suffix("es").filter(|s| {
        bytes.len() > 4
            && (s.ends_with("ss")
                || s.ends_with("ch")
                || s.ends_with("sh")
                || matches!(s.as_bytes().last(), Some(b'x' | b'z' | b'o')))
    }) {
        return Stemmed::Slice(stem);
    }
    if let Some(stem) = term
        .strip_suffix('s')
        .filter(|s| !matches!(s.as_bytes().last(), Some(b's' | b'u' | b'i')))
    {
        return Stemmed::Slice(stem);
    }
    Stemmed::Slice(term)
}

// In mixed queries score identifiers only through bounded literal matches.
// BM25 also indexes components of longer identifiers in the source.
pub(super) fn scoring_terms(query: &str) -> Vec<String> {
    let raw = if let Some(p) = priority_phrase(query)
        .filter(|p| p.contains(' ') && p.split_whitespace().any(atomic_identifier))
    {
        p.split_whitespace()
            .filter(|word| !atomic_identifier(word))
            .flat_map(tokenize_query_terms)
            .collect()
    } else {
        tokenize_query_terms(query)
    };
    filter_query_stopwords(query, raw)
}

pub(crate) fn tokenize_query_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let _ = scan_term_spans(text, true, |_, _, term| {
        terms.push(term.to_owned());
        ControlFlow::Continue(())
    });
    terms
}

#[cfg(test)]
pub(crate) fn tokenize_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for_each_term_span(text, |_, _, term| terms.push(term.to_owned()));
    terms
}

pub(crate) fn for_each_term_span(text: &str, mut emit: impl FnMut(usize, usize, &str)) {
    let _ = scan_term_spans(text, false, |s, e, term| {
        emit(s, e, term);
        ControlFlow::Continue(())
    });
}

fn try_for_each_term_span(
    text: &str,
    emit: impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    scan_term_spans(text, false, emit)
}

struct WordScanner<F> {
    query: bool,
    lower_buf: String,
    emit: F,
}

impl<F: FnMut(usize, usize, &str) -> ControlFlow<()>> WordScanner<F> {
    fn emit_lowercased(&mut self, start: usize, end: usize, slice: &str) -> ControlFlow<()> {
        if slice.is_ascii() {
            if !slice.bytes().any(|b| b.is_ascii_uppercase()) {
                return (self.emit)(start, end, slice);
            }
            self.lower_buf.clear();
            self.lower_buf
                .extend(slice.bytes().map(|b| b.to_ascii_lowercase() as char));
        } else {
            if !slice.chars().any(char::is_uppercase) {
                return (self.emit)(start, end, slice);
            }
            self.lower_buf.clear();
            self.lower_buf
                .extend(slice.chars().flat_map(char::to_lowercase));
        }
        (self.emit)(start, end, self.lower_buf.as_str())
    }

    fn scan_words(&mut self, text: &str, offset: usize) -> ControlFlow<()> {
        let mut start = None;
        if text.is_ascii() {
            for (i, &b) in text.as_bytes().iter().enumerate() {
                if b.is_ascii_alphanumeric()
                    || matches!(b, b'_' | b'-' | b'.' | b':' | b'/' | b'+' | b'=')
                {
                    start.get_or_insert(i);
                } else if let Some(begin) = start.take() {
                    self.emit_identifier_tokens(&text[begin..i], offset + begin)?;
                }
            }
        } else {
            for (i, ch) in text.char_indices() {
                if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '+' | '=') {
                    start.get_or_insert(i);
                } else if let Some(begin) = start.take() {
                    self.emit_identifier_tokens(&text[begin..i], offset + begin)?;
                }
            }
        }
        if let Some(begin) = start {
            self.emit_identifier_tokens(&text[begin..], offset + begin)?;
        }
        ControlFlow::Continue(())
    }

    fn emit_identifier_tokens(&mut self, raw: &str, offset: usize) -> ControlFlow<()> {
        let leading = raw.trim_start_matches(|ch: char| !ch.is_alphanumeric());
        // Retain the dot in hidden filenames, including "./.config" paths.
        let prefix = raw.len() - leading.len();
        let leading = if prefix > 0 && raw[..prefix].ends_with('.') {
            &raw[prefix - 1..]
        } else {
            leading
        };
        let identifier = leading.trim_end_matches(|ch: char| !ch.is_alphanumeric());
        if identifier.is_empty() {
            return ControlFlow::Continue(());
        }
        let offset = offset + raw.len() - leading.len();
        if !self.query || !identifier.chars().all(is_unsegmented_script) {
            self.emit_lowercased(offset, offset + identifier.len(), identifier)?;
        }
        // A version is one anchor. Giving v3.1 partial credit for v3.2 would
        // put a known different edition ahead of a link with no edition label.
        if identifier.contains('.') && numbered_version(identifier) {
            return ControlFlow::Continue(());
        }
        // Keep dotted components intact even when all numeric parts are short.
        if identifier.contains('.') && identifier.contains(['/', '=', ':']) {
            let mut start = offset;
            for component in identifier.split(['/', '=', ':']) {
                if component.contains('.') && component.chars().any(char::is_alphanumeric) {
                    self.emit_lowercased(start, start + component.len(), component)?;
                }
                start += component.len() + 1;
            }
        }
        // Every connector is one ASCII byte. Emit the original range before normalizing.
        let mut segment_start = offset;
        for segment in identifier.split(|ch: char| !ch.is_alphanumeric()) {
            if segment.len() >= 2
                && segment.len() < identifier.len()
                && (!self.query || !segment.chars().all(is_unsegmented_script))
            {
                self.emit_lowercased(segment_start, segment_start + segment.len(), segment)?;
            }
            let (mut start, mut previous) = (0, None);
            for (index, ch) in segment.char_indices() {
                if ch.is_uppercase() && previous.is_some_and(char::is_lowercase) {
                    self.emit_word_part(segment, start, index, segment_start)?;
                    start = index;
                }
                previous = Some(ch);
            }
            self.emit_word_part(segment, start, segment.len(), segment_start)?;
            segment_start += segment.len() + 1;
        }
        ControlFlow::Continue(())
    }

    fn emit_word_part(
        &mut self,
        segment: &str,
        start: usize,
        end: usize,
        offset: usize,
    ) -> ControlFlow<()> {
        let part = &segment[start..end];
        if part.len() >= 2
            && part.len() < segment.len()
            && (!self.query || !part.chars().all(is_unsegmented_script))
        {
            self.emit_lowercased(offset + start, offset + end, part)?;
        }
        if part.is_ascii() {
            return ControlFlow::Continue(());
        }
        let mut chars = part.char_indices().peekable();
        while let Some((run_start, ch)) = chars.next() {
            let unsegmented = is_unsegmented_script(ch);
            while chars
                .peek()
                .is_some_and(|&(_, next)| is_unsegmented_script(next) == unsegmented)
            {
                chars.next();
            }
            let run_end = chars.peek().map_or(part.len(), |&(index, _)| index);
            let run = &part[run_start..run_end];
            let run_offset = offset + start + run_start;
            if !unsegmented {
                if run.len() != part.len() {
                    self.emit_lowercased(run_offset, run_offset + run.len(), run)?;
                }
                continue;
            }
            if self.query {
                if run.chars().take(MAX_UNSEGMENTED_TERM_CHARS + 1).count()
                    <= MAX_UNSEGMENTED_TERM_CHARS
                {
                    (self.emit)(run_offset, run_offset + run.len(), run)?;
                } else {
                    let mut indices = run.char_indices();
                    let mut previous = indices.next().unwrap().0;
                    for (index, ch) in indices {
                        let end = index + ch.len_utf8();
                        (self.emit)(run_offset + previous, run_offset + end, &run[previous..end])?;
                        previous = index;
                    }
                }
                continue;
            }
            if run.len() != part.len() {
                (self.emit)(run_offset, run_offset + run.len(), run)?;
            }
            for (index, _) in run.char_indices() {
                for (relative, ch) in run[index..].char_indices().take(MAX_UNSEGMENTED_TERM_CHARS) {
                    let end = index + relative + ch.len_utf8();
                    if end - index < run.len() {
                        (self.emit)(run_offset + index, run_offset + end, &run[index..end])?;
                    }
                }
            }
        }
        ControlFlow::Continue(())
    }
}

fn scan_term_spans(
    text: &str,
    query: bool,
    emit: impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut scanner = WordScanner {
        query,
        lower_buf: String::new(),
        emit,
    };
    // Canonical dates participate in ranking only. Preserve original byte
    // spans for snippets and keep --find and quoted literals exact.
    let mut offset = 0;
    if text
        .as_bytes()
        .windows(4)
        .any(|w| w.iter().all(u8::is_ascii_digit))
    {
        for (span, key) in super::edition::dates(text) {
            scanner.scan_words(&text[offset..span.start], offset)?;
            (scanner.emit)(span.start, span.end, &key)?;
            offset = span.end;
        }
    }
    scanner.scan_words(&text[offset..], offset)
}

#[cfg(test)]
fn scan_words(
    text: &str,
    offset: usize,
    query: bool,
    lower_buf: &mut String,
    emit: &mut impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut scanner = WordScanner {
        query,
        lower_buf: std::mem::take(lower_buf),
        emit,
    };
    let res = scanner.scan_words(text, offset);
    *lower_buf = scanner.lower_buf;
    res
}

#[cfg(test)]
fn emit_identifier_tokens(
    raw: &str,
    offset: usize,
    query: bool,
    lower_buf: &mut String,
    emit: &mut impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut scanner = WordScanner {
        query,
        lower_buf: std::mem::take(lower_buf),
        emit,
    };
    let res = scanner.emit_identifier_tokens(raw, offset);
    *lower_buf = scanner.lower_buf;
    res
}

pub(crate) fn bm25_idf(document_count: usize, document_frequency: usize) -> f64 {
    let frequency = document_frequency as f64;
    (1.0 + (document_count as f64 - frequency + 0.5) / (frequency + 0.5)).ln()
}

pub(crate) fn bm25_term_score(
    idf: f64,
    frequency: usize,
    length: usize,
    average_length: f64,
) -> f64 {
    let (saturation, length_weight) = (1.5, 0.75);
    let frequency = frequency as f64;
    let normalization =
        saturation * (1.0 - length_weight + length_weight * length as f64 / average_length);
    idf * (frequency * (saturation + 1.0)) / (frequency + normalization)
}

pub(super) struct QueryTermIndex<'a> {
    map: HashMap<Cow<'a, str>, usize>,
    weights: Vec<usize>,
}

impl<'a> QueryTermIndex<'a> {
    pub(super) fn new(query_terms: &'a [String]) -> Self {
        let mut map = HashMap::with_capacity(query_terms.len());
        let mut weights = Vec::with_capacity(query_terms.len());
        for term in query_terms {
            let key = light_stem(term.as_str()).into_cow();
            if let Some(&idx) = map.get(key.as_ref()) {
                weights[idx] += 1;
            } else {
                let idx = weights.len();
                map.insert(key, idx);
                // A question can name a release as "2.4" where the page labels
                // it "v2.4". Another number or another version earns no credit.
                if term.contains('.') {
                    let label = format!("v{term}");
                    if numbered_version(&label) {
                        map.entry(Cow::Owned(label)).or_insert(idx);
                    }
                }
                // The tokenizer also emits the parts. Prefer the literal header or flag.
                weights.push(if term.contains(['-', '_', '.']) {
                    12
                } else {
                    1
                });
            }
        }
        Self { map, weights }
    }

    pub(super) fn lookup(&self, term: &str) -> Option<usize> {
        match light_stem(term) {
            Stemmed::Slice(s) => self.map.get(s).copied(),
            Stemmed::Ies(prefix) => {
                if prefix.len() < 63 {
                    let mut buf = [0u8; 64];
                    buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
                    buf[prefix.len()] = b'y';
                    let key = std::str::from_utf8(&buf[..prefix.len() + 1]).ok()?;
                    self.map.get(key).copied()
                } else {
                    let mut owned = String::with_capacity(prefix.len() + 1);
                    owned.push_str(prefix);
                    owned.push('y');
                    self.map.get(owned.as_str()).copied()
                }
            }
        }
    }
}

const HEADING_BOOST: f64 = 1.6;

#[cfg(test)]
fn bm25_block_scores(blocks: &[String], query_terms: &[String]) -> Vec<f64> {
    let index = QueryTermIndex::new(query_terms);
    bm25_scores_with_terms(blocks.iter().map(|s| ("", s.as_str())), &index, false).0
}

// Store only observed (document, query term) pairs. Sorting each sparse row
// keeps floating point accumulation in the original query order.
fn bm25_scores_with_terms<'a>(
    documents: impl Iterator<Item = (&'a str, &'a str)>,
    index: &QueryTermIndex<'_>,
    collect_terms: bool,
) -> (Vec<f64>, Vec<Vec<usize>>) {
    let mut df = vec![0; index.weights.len()];
    let mut rows = Vec::new();
    let mut total = 0;
    for (heading, body) in documents {
        let mut len = 0;
        let mut counts = std::collections::BTreeMap::new();
        for (text, in_heading) in [(heading, true), (body, false)] {
            for_each_term_span(text, |_, _, term| {
                len += 1;
                if let Some(id) = index.lookup(term) {
                    let (freq, boost) = counts.entry(id).or_insert_with(|| {
                        df[id] += 1;
                        (0, false)
                    });
                    *freq += 1;
                    *boost |= in_heading;
                }
            });
        }
        total += len;
        rows.push((len, counts));
    }
    let n = rows.len();
    let average = (total as f64 / n.max(1) as f64).max(1.0);
    let idfs: Vec<_> = df.into_iter().map(|d| bm25_idf(n, d)).collect();
    let mut scores = Vec::with_capacity(n);
    let mut term_sets = Vec::with_capacity(if collect_terms { n } else { 0 });
    for (len, counts) in rows {
        if collect_terms {
            term_sets.push(counts.keys().copied().collect());
        }
        let score = counts
            .into_iter()
            .map(|(id, (freq, heading))| {
                let s = bm25_term_score(idfs[id], freq, len, average);
                s * if heading { HEADING_BOOST } else { 1.0 } * index.weights[id] as f64
            })
            .sum();
        scores.push(score);
    }
    (scores, term_sets)
}

#[cfg(test)]
#[path = "focus_tests.rs"]
mod tests;
