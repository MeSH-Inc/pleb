use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;

use super::cmark::{self, VisiblePiece as SearchPiece};
use super::edition::{numbered_version, versions};
use super::markdown::{
    is_empty_atx_heading, open_fence_at, open_fence_info_at, split_atx_heading,
    standalone_fence_lines, truncate_markdown_with_source,
};
use super::{floor_char_boundary, sanitize_collapsed_text, SectionMatch};
use crate::arguments::Surface;

/// Default byte budget (~2,000 tokens) when `--focus` is used without explicit `--max-bytes`.
pub const DEFAULT_FOCUS_MAX_BYTES: usize = 8_000;

/// Default byte budget (~2,000 tokens) when CLI-only `--find` is used without explicit `--max-bytes`.
pub const DEFAULT_FIND_MAX_BYTES: usize = 8 * 1024;

const MAX_FIND_SNIPPET_BYTES: usize = 240;
const MAX_FIND_RESULT_MATCHES: usize = 64;
const MAX_FIND_SECTION_CHARS: usize = 256;

/// Minimum extracted Markdown byte length before emitting a compact `Sections:` navigation cue.
pub const SECTIONS_CUE_MIN_BYTES: usize = 12_000;

const MAX_SECTIONS_CUE_LIST_BYTES: usize = 420;
const MAX_SECTION_CUE_LABEL_BYTES: usize = 80;

struct SectionBlock<'a> {
    heading: Cow<'a, str>,
    level: u8,
    body: Cow<'a, str>,
    start: usize,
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
fn omitted_heading(markdown: &str, missing: &[String], absent: &[String]) -> Option<String> {
    let mut elsewhere = missing.iter().filter(|lit| !absent.contains(lit));
    let literal = elsewhere.next()?;
    if elsewhere.next().is_some() {
        return None;
    }
    let (_, sections) = split_sections(markdown);
    let mut numeric = BTreeSet::new();
    let mut found = None;
    for (index, section) in sections.iter().enumerate() {
        let label = normalize_heading_label(&section.heading);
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
        let subtree_bytes = section_subtree_bytes(&sections, *idx);
        let indent = "  ".repeat(usize::from(level.saturating_sub(min_level)));
        let hashes = "#".repeat(usize::from(*level));
        let size = format_byte_size(subtree_bytes);
        match notes.get(start).filter(|n| !n.is_empty()) {
            Some(note) => {
                lines.push(format!(
                    "{indent}- {hashes} {label} — {note} ({size}) [{selector}]"
                ));
            }
            None => {
                lines.push(format!("{indent}- {hashes} {label} ({size}) [{selector}]"));
            }
        }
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
    let root_level = sections[root_idx].level;
    let mut total = 0usize;
    for (offset, sec) in sections[root_idx..].iter().enumerate() {
        if offset > 0 && sec.level <= root_level {
            break;
        }
        if offset > 0 {
            total += 2; // "\n\n" between sections
        }
        total += sec.heading.len();
        if !sec.body.is_empty() {
            total += 2 + sec.body.len();
        }
    }
    total
}

pub(super) fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

/// Extract exact Markdown section(s) matching `selector` (exact -> prefix -> substring,
/// case-insensitive after link/backslash/whitespace normalization), including nested subsections.
pub(super) fn extract_section_with_redaction(
    markdown: &str,
    selector: &str,
    pdf_pages: bool,
    redact_authenticated_misses: bool,
) -> SectionExtractResult {
    let (_, mut sections) = split_sections(markdown);
    let (membership, mut matches, available) = select_sections(
        sections
            .iter()
            .map(|section| (section.heading.as_ref(), section.level)),
        std::slice::from_ref(&selector),
        redact_authenticated_misses,
    );
    let emission = section_emission(&mut sections, membership, pdf_pages);
    let matched = matches.remove(0);
    let mut content = String::new();
    if matched.matched {
        for (section, mask) in sections.iter().zip(emission) {
            if mask.is_some() {
                append_section(&mut content, section);
            }
        }
    } else {
        content = if redact_authenticated_misses {
            section_miss_comment(AUTHENTICATED_SECTION_MISS)
        } else if let Some(available) = available {
            format!("<!-- Section {selector:?} not found. Available sections: {available} -->")
        } else {
            format!("<!-- Section {selector:?} not found (document has no headings). -->")
        };
    }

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
            let rank = |label: &String| {
                if query.is_empty() {
                    0
                } else if *label == query {
                    3
                } else if label.starts_with(&query) {
                    2
                } else if label.contains(&query) {
                    1
                } else {
                    0
                }
            };
            let winning_rank = lowercase.iter().map(rank).max().unwrap_or(0);
            let index_match = (winning_rank < 3)
                .then(|| parse_section_index_selector(selector, labels.len()))
                .flatten();
            let matched = winning_rank > 0 || index_match.is_some();
            if let Some(target_pos) = index_match {
                let root_level = levels[target_pos];
                for (position, level) in levels.iter().enumerate().skip(target_pos) {
                    if position > target_pos && *level <= root_level {
                        break;
                    }
                    membership[position] |= 1u16.checked_shl(index as u32).unwrap_or(0);
                }
            } else if winning_rank > 0 {
                let mut root_level = None;
                for (position, (level, label)) in levels.iter().zip(&lowercase).enumerate() {
                    if root_level.is_some_and(|root| *level <= root) {
                        root_level = None;
                    }
                    if root_level.is_none() && rank(label) == winning_rank {
                        root_level = Some(*level);
                    }
                    if root_level.is_some() {
                        membership[position] |= 1u16.checked_shl(index as u32).unwrap_or(0);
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
                let available = availability
                    .get_or_insert_with(|| format_bounded_label_list(&labels, 560, "sections"));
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

#[test]
fn page_context_does_not_credit_child_sections() {
    let md = "## Page 1\n\nintro\n\n### Alpha\n\nA\n\n### Beta\n\nB";
    let selectors = ["Alpha".into(), "Beta".into()];
    let (out, cut, hits) = extract_sections(md, &selectors, Some(9), true, false);
    assert_eq!(out, "## Page 1");
    assert!(
        cut && hits.iter().all(|h| h.matched
            && h.truncated
            && h.content_bytes == 0
            && h.delivered_ranges.is_empty())
    );
    let (out, cut, hits) = extract_sections(md, &selectors, None, true, false);
    assert_eq!(out, md.replace("intro\n\n", ""));
    assert!(!cut);
    assert_eq!(hits[0].content_bytes, "### Alpha\n\nA".len());
    assert_eq!(hits[1].content_bytes, "### Beta\n\nB".len());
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
    let (_, mut sections) = split_sections(markdown);
    let (membership, mut matches, _) = select_sections(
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
    (content, truncated, matches)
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

    let (preamble, mut sections) = if is_markdown {
        split_sections(content)
    } else {
        (Cow::Borrowed(""), Vec::new())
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
    let defined_refs = is_markdown
        .then(|| collect_doc_ref_labels(content))
        .flatten();
    let defined_refs = defined_refs.as_ref();
    let no_sections = sections.is_empty();
    if sections.is_empty() {
        let fq = FocusQuery {
            raw: query,
            terms: &query_terms,
            index,
            section_phrase: block_phrase.clone(),
            block_phrase,
            literals: all_literals,
        };
        let candidate = compress_blocks(
            content,
            &fq,
            is_markdown,
            max_bytes,
            "",
            if transcript {
                TimestampMode::Captions
            } else {
                TimestampMode::Detect
            },
            defined_refs,
        )?;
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
    let fq = FocusQuery {
        raw: query,
        terms: &query_terms,
        index,
        section_phrase: if question_text {
            None
        } else {
            block_phrase.clone()
        },
        block_phrase,
        literals: all_literals,
    };
    let phrase = fq.section_phrase.as_deref();
    let compress = |body: &str, budget, heading: &str| {
        compress_blocks(
            body,
            &fq,
            true,
            budget,
            heading,
            if transcript {
                TimestampMode::Captions
            } else if no_sections {
                TimestampMode::Detect
            } else {
                TimestampMode::Disabled
            },
            defined_refs,
        )
    };
    // Score exact preamble hits alongside the headings before dropping context.
    let exact_intro = phrase_span_for_mode_with_refs(&preamble, phrase, true, defined_refs)
        .is_some()
        || quoted_literals.iter().any(|lit| {
            phrase_span_for_mode_with_refs(&preamble, Some(lit), true, defined_refs).is_some()
        });
    if exact_intro {
        // The headingless first block competes for bytes like any other
        // hit, but cannot become a parent of a real heading.
        sections.insert(
            0,
            SectionBlock {
                heading: Cow::Borrowed(""),
                level: 1,
                body: Cow::Borrowed(&preamble),
                start: 0,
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
        query,
        phrase,
        &quoted_literals,
        &fq.literals,
        query_terms.len(),
        true,
        defined_refs,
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
    let definition = heading_phrase
        || (phrase.is_none() && first_hit(&heading_labels[top], &fq.index).is_some())
        || body_phrase.is_some_and(|(start, _)| start < 128);
    let mut needed = if heading_phrase {
        0
    } else {
        excerpt_hit(&primary.body, phrase, &fq.index, true, defined_refs).map_or(
            0,
            |(start, end)| {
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
            },
        )
    };
    // Optional context must leave enough space for the winning block's
    // literal hit and, when later blocks are omitted, its omission marker.
    if needed > 0
        && !primary.heading.is_empty()
        && primary.body.len() + primary.heading.len() + PART_SEPARATOR.len() > max_bytes
    {
        let blocks = split_subblocks(
            &primary.body,
            if transcript {
                TimestampMode::Captions
            } else {
                TimestampMode::Disabled
            },
            true,
        );
        let scores = block_scores(
            &blocks,
            &fq.index,
            fq.section_phrase.as_deref(),
            &fq.literals,
            true,
            defined_refs,
        );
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
            // Do not let the optional collapsed-section cue crowd out a
            // matching preamble or a rule with its own exception section.
            if !did_add
                && (exact_intro || exceptions.contains_key(&idx))
                && selection.show_marker
                && !selection.omitted.is_empty()
            {
                selection.show_marker = false;
                did_add = selection.try_add(added, None, max_bytes);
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
                    if !selection.try_add(&group, None, max_bytes) && selection.show_marker {
                        selection.show_marker = false;
                        if !selection.try_add(&group, None, max_bytes) {
                            selection.show_marker = true;
                        }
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
        if prefix.is_empty()
            && (heading_phrase
                || (body_phrase.is_none() && first_hit(&heading_labels[top], &fq.index).is_some()))
        {
            return Some((
                matching_excerpt_with_index(
                    &section.heading,
                    &fq.index,
                    budget,
                    true,
                    phrase,
                    defined_refs,
                ),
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

fn truncate_for_mode_with_source(
    content: &str,
    max_bytes: usize,
    is_markdown: bool,
) -> (String, bool, usize) {
    if is_markdown {
        let (out, truncated, _, copied) =
            super::markdown::truncate_focused_markdown(content, max_bytes);
        (out, truncated, copied)
    } else {
        let (out, truncated, _, copied) = super::truncate_utf8_with_source(content, max_bytes);
        (out, truncated, copied)
    }
}

fn truncate_for_mode(content: &str, max_bytes: usize, is_markdown: bool) -> (String, bool) {
    let (out, truncated, _) = truncate_for_mode_with_source(content, max_bytes, is_markdown);
    (out, truncated)
}

fn fits_safely(content: &str, max_bytes: usize, is_markdown: bool) -> bool {
    content.len() <= max_bytes && (!is_markdown || open_fence_at(content, content.len()).is_none())
}

fn rank_indices(scores: &[f64]) -> Vec<usize> {
    let mut ranked: Vec<usize> = (0..scores.len()).collect();
    ranked.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));
    ranked
}

const PART_SEPARATOR: &str = "\n\n";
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
        let mut ancestors: Vec<usize> = Vec::new();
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
                while ancestors
                    .last()
                    .is_some_and(|&parent| sections[parent].level >= section.level)
                {
                    ancestors.pop();
                }
                let parent = ancestors
                    .iter()
                    .copied()
                    .find(|&p| page_heading(&sections[p]))
                    .or_else(|| {
                        ancestors
                            .last()
                            .copied()
                            .filter(|&parent| sections[parent].body.len() < 300)
                    });
                let key = label.to_ascii_lowercase();
                let breadcrumb = ancestors.last().copied().filter(|&p| {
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
                if !section.heading.is_empty() {
                    ancestors.push(index);
                }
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
        for &index in indices {
            if !self.metadata[index].label.is_empty() {
                self.omitted.insert(index);
            }
        }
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
                added_bytes += body;
                if section.heading_bytes > 0 {
                    added_bytes += PART_SEPARATOR.len();
                }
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
            for &index in indices {
                if !self.selected[index] && !self.metadata[index].label.is_empty() {
                    self.omitted.insert(index);
                }
            }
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

pub(crate) fn normalize_heading_label(raw_heading: &str) -> String {
    let trimmed = raw_heading.trim_start_matches('#').trim();
    let visible = markdown_inline_visible(trimmed, true, None);
    visible.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn heading_label_only_removes_paired_formatting() {
    assert_eq!(
        normalize_heading_label(r"**A** *B* __C__ a__b__c char\*"),
        "A B C a__b__c char*"
    );
    assert_eq!(
        normalize_heading_label(r"``a`b\* __init__ [c](d)``"),
        r"a`b\* __init__ [c](d)"
    );
    assert_eq!(
        normalize_heading_label(r"a*b *open `literal"),
        "a*b *open `literal"
    );
}

fn format_bounded_label_list(labels: &[String], budget: usize, fallback_noun: &str) -> String {
    format_label_list(
        labels.iter().map(|s| ["", "", s.as_str()]),
        labels.len(),
        budget,
        fallback_noun,
    )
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
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    use std::collections::VecDeque;
    use std::fmt::Write;

    let trimmed = body.trim_end();
    let spans = cmark::code_block_ranges_in_slice(trimmed);
    let span = spans.first().filter(|s| {
        spans.len() == 1
            && s.is_fenced
            && s.open_line_start == 0
            && s.is_closed()
            && s.range.end >= trimmed.len()
    })?;
    let mut code_body = String::new();
    let mut in_code = false;
    for ev in Parser::new_ext(trimmed, cmark::options()) {
        match ev {
            Event::Start(Tag::CodeBlock(_)) => in_code = true,
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Text(t) if in_code => code_body.push_str(&t),
            _ => {}
        }
    }
    let (opening, closing) = standalone_fence_lines(span, &code_body);
    let capacity = budget.checked_sub(closing.len())?;
    let exact = query.trim().to_lowercase();
    let phrase = priority_phrase(query);
    let atomic_terms: Vec<&str> = phrase
        .as_deref()
        .filter(|p| p.contains(' '))
        .into_iter()
        .flat_map(|p| p.split_whitespace())
        .filter(|word| atomic_identifier(word))
        .collect();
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
    let mut prefer_exact = false;
    let mut prefer_atomic = false;
    let mut prefer_declaration = false;
    let mut line_count = 0usize;
    for line in code_body.lines() {
        line_count += 1;
        let declaration = is_declaration(line);
        if exact_hit(line) {
            if !prefer_exact {
                prefer_exact = true;
                prefer_declaration = declaration;
            } else {
                prefer_declaration |= declaration;
            }
        } else if !prefer_exact && atomic_hit(line) {
            if !prefer_atomic {
                prefer_atomic = true;
                prefer_declaration = declaration;
            } else {
                prefer_declaration |= declaration;
            }
        }
    }
    if !prefer_exact && phrase.as_deref().is_some_and(atomic_identifier) {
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
        let hit = if prefer_exact {
            exact_hit(line)
        } else if prefer_atomic {
            atomic_hit(line)
        } else {
            first_hit(line, index).is_some()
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
                let token = word
                    .trim_matches(['`', ',', ';', ':', '(', ')', '[', ']', '?', '!'])
                    .trim_end_matches('.');
                if atomic_identifier(token) || numbered_version(token) {
                    push_literal(token, false);
                }
            }
        }
    }
    (quoted_phrases, literals)
}

struct SectionPatternHits {
    any: bool,
    in_heading: Vec<bool>,
    in_section: Vec<bool>,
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
    let raw_target = is_markdown && is_raw_target_query(pattern);
    for i in 0..sections.len() {
        let h = literal_span(&heading_labels[i], pattern).is_some()
            || (raw_target && literal_span(&sections[i].heading, pattern).is_some());
        let b = phrase_span_for_mode_with_refs(
            &sections[i].body,
            Some(pattern),
            is_markdown,
            defined_refs,
        )
        .is_some();
        in_heading[i] = h;
        in_section[i] = h || b;
        any |= h || b;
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
        let parent_level = sections[i].level;
        for j in (i + 1)..sections.len() {
            if sections[j].level <= parent_level {
                break;
            }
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
#[allow(clippy::too_many_arguments)]
fn prioritize_and_prune_sections(
    sections: &[SectionBlock<'_>],
    heading_labels: &[String],
    scores: &mut [f64],
    query: &str,
    phrase: Option<&str>,
    quoted_literals: &[String],
    all_literals: &[String],
    query_term_count: usize,
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> SectionAnchors {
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
        literal_span(&heading_labels[i], pat).is_some()
            || (is_markdown
                && is_raw_target_query(pat)
                && literal_span(&sections[i].heading, pat).is_some())
            || phrase_span_for_mode_with_refs(
                &sections[i].body,
                Some(pat),
                is_markdown,
                defined_refs,
            )
            .is_some()
    });

    let mut anchored = false;
    let mut keep = vec![false; sections.len()];
    let mut heading_hits = vec![false; sections.len()];
    if let Some(p_hits) = phrase_hits.filter(|h| h.any) {
        keep.copy_from_slice(&p_hits.in_section);
        heading_hits.copy_from_slice(&p_hits.in_heading);
        anchored = true;
    } else if !quoted_literals.is_empty() || (query_term_count <= 6 && !all_literals.is_empty()) {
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
                independent_answer(sections, query, &all_literals[0], &heading_hits)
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
    let defined_refs = is_markdown
        .then(|| collect_doc_ref_labels(pre_projection.unwrap_or(doc.content.as_str())))
        .flatten();
    let missing_in = |target: &str, words: &[String]| {
        missing_literals(target, words, is_markdown, defined_refs.as_ref())
    };
    let literals = missing_in(excerpt, &literals);
    if literals.is_empty() {
        return;
    }
    doc.focus_outcome = Some(FocusOutcome::MissingLiteral);
    // Lazily verify missing literals against the complete pre-projection document
    // only after confirming at least one literal is absent from the excerpt.
    let whole_doc = if source_complete {
        WholeDocLiteralCheck::Complete {
            absent_from_doc: missing_in(pre_projection.unwrap_or(doc.content.as_str()), &literals),
        }
    } else {
        WholeDocLiteralCheck::Unknown
    };
    if let (Some(source), WholeDocLiteralCheck::Complete { absent_from_doc }) =
        (pre_projection, &whole_doc)
    {
        if is_markdown && !authenticated && !doc.is_source_incomplete() {
            doc.focus_section = omitted_heading(source, &literals, absent_from_doc);
        }
    }
    let warning = format_missing_literal_warning(
        &literals,
        &whole_doc,
        options.scope,
        authenticated,
        doc.focus_section.as_deref(),
    );
    if matches!(whole_doc, WholeDocLiteralCheck::Complete { .. }) {
        doc.whole_doc_focus_absent = Some(super::WholeDocFocusSnapshot {
            emitted_warning: warning.clone(),
            missing_from_excerpt: literals,
            scope: options.scope,
            authenticated,
        });
    }
    doc.warning = Some(match doc.warning.take() {
        Some(prev) => format!("{prev}; {warning}"),
        None => warning,
    });
}

pub(super) fn format_missing_literal_warning(
    missing_from_excerpt: &[String],
    whole_doc: &WholeDocLiteralCheck,
    scope: super::ExtractionScope,
    authenticated: bool,
    section: Option<&str>,
) -> String {
    match whole_doc {
        WholeDocLiteralCheck::Unknown => {
            let missing = if authenticated {
                String::new()
            } else {
                format!(": {:?}", missing_from_excerpt)
            };
            format!("focus literal missing from excerpt{missing}. Verify before citing. Remove --focus (MCP focus) and inspect --outline (outline=true).")
        }
        WholeDocLiteralCheck::Complete { absent_from_doc } => {
            let mut absent = Vec::new();
            let mut elsewhere = Vec::new();
            for literal in missing_from_excerpt {
                if absent_from_doc.iter().any(|w| w == literal) {
                    absent.push(literal.as_str());
                } else {
                    elsewhere.push(literal.as_str());
                }
            }
            let next = match section {
                Some(id) => Cow::Owned(format!(
                    "Remove --focus and use --section '{id}' (MCP sections=[\"{id}\"]) with the source digest."
                )),
                None => Cow::Borrowed("Remove --focus (MCP focus) and inspect --outline (outline=true)."),
            };
            match (absent.is_empty(), elsewhere.is_empty()) {
                (false, true) => {
                    let missing = if authenticated {
                        String::new()
                    } else {
                        format!(": {:?}", absent)
                    };
                    if scope == super::ExtractionScope::Full {
                        format!(
                            "focus literal absent from entire extracted document{missing}. Verify before citing."
                        )
                    } else {
                        format!(
                            "focus literal absent from entire extracted document{missing}. Verify before citing (checked full extracted text; pass --scope full only if it may appear in pruned chrome or hidden markup)."
                        )
                    }
                }
                (true, false) => {
                    let missing = if authenticated {
                        String::new()
                    } else {
                        format!(": {:?}", elsewhere)
                    };
                    format!("focus literal missing from excerpt{missing} (present elsewhere in extracted document). Verify before citing. {next}")
                }
                (false, false) => {
                    if authenticated {
                        "focus literal absent from entire extracted document and missing from excerpt (present elsewhere in extracted document). Verify before citing. Remove --focus (MCP focus) and inspect --outline (outline=true).".to_string()
                    } else {
                        format!("focus literal absent from entire extracted document: {absent:?}; missing from excerpt (present elsewhere in extracted document): {elsewhere:?}. Verify before citing. {next}")
                    }
                }
                (true, true) => unreachable!("missing_from_excerpt is non-empty"),
            }
        }
    }
}

pub(super) struct FindOutcome {
    pub content: String,
    pub truncated: bool,
    pub result: super::FindResult,
}

fn is_raw_target_query(q: &str) -> bool {
    q.contains("://")
        || ((q.starts_with('/') || q.starts_with('#'))
            && !q.bytes().all(|b| b == b'/' || b == b'#'))
        || q.contains("](")
}

fn collect_doc_ref_labels(text: &str) -> Option<HashSet<String>> {
    let refs = cmark::collect_defined_ref_labels(text);
    (!refs.is_empty()).then_some(refs)
}

pub(super) fn is_md_emphasis_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(
            c,
            '\u{2010}'..='\u{2027}'
                | '\u{2030}'..='\u{205E}'
                | '\u{3001}'..='\u{301F}'
                | '\u{FF01}'..='\u{FF0F}'
                | '\u{FF1A}'..='\u{FF20}'
                | '\u{FF3B}'..='\u{FF40}'
                | '\u{FF5B}'..='\u{FF65}'
        )
}

fn markdown_inline_visible(
    line: &str,
    strip_emphasis: bool,
    defined_refs: Option<&HashSet<String>>,
) -> String {
    if !line.contains(['\\', '[', '*', '_', '`']) {
        return line.to_string();
    }
    cmark::visible_text_with_pieces(line, defined_refs, strip_emphasis, None)
}

fn build_markdown_searchable_with_refs(
    text: &str,
    defined_refs: Option<&HashSet<String>>,
) -> (String, Vec<SearchPiece>) {
    let mut pieces = Vec::new();
    let visible = cmark::visible_text_with_pieces(text, defined_refs, true, Some(&mut pieces));
    (visible, pieces)
}

fn markdown_visible_text_cow_with_refs<'a>(
    text: &'a str,
    defined_refs: Option<&HashSet<String>>,
) -> Cow<'a, str> {
    if !text.contains(['\\', '[', '*', '_', '`']) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(cmark::visible_text_with_pieces(
        text,
        defined_refs,
        true,
        None,
    ))
}

pub(super) fn markdown_visible_text_cow(text: &str) -> Cow<'_, str> {
    if !text.contains(['\\', '[', '*', '_', '`']) {
        return Cow::Borrowed(text);
    }
    let defined_refs = collect_doc_ref_labels(text);
    markdown_visible_text_cow_with_refs(text, defined_refs.as_ref())
}

fn fold_case_with_ascii(text: &str) -> (Cow<'_, str>, bool) {
    let ascii = text.is_ascii();
    let folded = if ascii {
        if text.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(text.to_ascii_lowercase())
        } else {
            Cow::Borrowed(text)
        }
    } else {
        Cow::Owned(unicase::UniCase::new(text).to_folded_case())
    };
    (folded, ascii)
}

struct FoldedSourceCursor<'a> {
    ascii: bool,
    folded: &'a str,
    chars: std::str::Chars<'a>,
    src_byte: usize,
    folded_byte: usize,
}

impl<'a> FoldedSourceCursor<'a> {
    fn new(text: &'a str, folded: &'a str, ascii: bool) -> Self {
        Self {
            ascii,
            folded,
            chars: text.chars(),
            src_byte: 0,
            folded_byte: 0,
        }
    }

    fn advance_to(&mut self, target_folded: usize) -> Option<usize> {
        if self.ascii {
            return Some(target_folded);
        }
        let mut utf8_buf = [0u8; 4];
        while self.folded_byte < target_folded {
            let c = self.chars.next()?;
            let clen = c.len_utf8();
            self.src_byte += clen;
            // Full Unicode case folding is idempotent and non-erasing, so when `folded`
            // starts with the exact UTF-8 bytes of `c`, `fold(c) == c` with zero allocation.
            self.folded_byte += if c.is_ascii() {
                1
            } else if self.folded[self.folded_byte..].starts_with(c) {
                clen
            } else {
                unicase::UniCase::new(c.encode_utf8(&mut utf8_buf) as &str)
                    .to_folded_case()
                    .len()
            };
        }
        (self.folded_byte == target_folded).then_some(self.src_byte)
    }
}

enum FoldedStep {
    Break,
    AdvanceEnd,
    AdvanceOne,
}

/// Walk aligned Unicode case-folded matches of `phrase` in `text` via a linear KMP matcher
/// and two monotonic source cursors (strict O(N + M) worst-case even under boundary rejection).
fn for_each_folded_span_in(
    text: &str,
    folded: &str,
    ascii: bool,
    phrase: &str,
    mut on_span: impl FnMut(usize, usize) -> FoldedStep,
) {
    if phrase.is_empty() || text.is_empty() {
        return;
    }
    let (needle, _) = fold_case_with_ascii(phrase);
    let hay = folded.as_bytes();
    let pat = needle.as_bytes();
    if pat.is_empty() || pat.len() > hay.len() {
        return;
    }
    let mut lps = vec![0usize; pat.len()];
    let mut lps_len = 0usize;
    for k in 1..pat.len() {
        while lps_len > 0 && pat[k] != pat[lps_len] {
            lps_len = lps[lps_len - 1];
        }
        if pat[k] == pat[lps_len] {
            lps_len += 1;
            lps[k] = lps_len;
        }
    }
    let mut start_cursor = FoldedSourceCursor::new(text, folded, ascii);
    let mut end_cursor = FoldedSourceCursor::new(text, folded, ascii);
    let first = pat[0];
    let mut i = 0usize;
    let mut j = 0usize;
    while i < hay.len() {
        if j == 0 {
            let Some(rel) = hay[i..].iter().position(|&b| b == first) else {
                break;
            };
            i += rel;
        }
        if hay[i] == pat[j] {
            i += 1;
            j += 1;
            if j == pat.len() {
                let pos = i - pat.len();
                let end_pos = i;
                let (Some(src_start), Some(src_end)) =
                    (start_cursor.advance_to(pos), end_cursor.advance_to(end_pos))
                else {
                    j = lps[j - 1];
                    continue;
                };
                match on_span(src_start, src_end) {
                    FoldedStep::Break => break,
                    FoldedStep::AdvanceEnd => j = 0,
                    FoldedStep::AdvanceOne => j = lps[j - 1],
                }
            }
        } else if j > 0 {
            j = lps[j - 1];
        } else {
            i += 1;
        }
    }
}

fn for_each_folded_span(text: &str, phrase: &str, on_span: impl FnMut(usize, usize) -> FoldedStep) {
    if phrase.is_empty() || text.is_empty() {
        return;
    }
    let (folded, ascii) = fold_case_with_ascii(text);
    for_each_folded_span_in(text, &folded, ascii, phrase, on_span);
}

pub(super) fn contains_folded(text: &str, phrase: &str) -> bool {
    !collect_folded_spans(text, phrase, true).is_empty()
}

fn collect_folded_spans(text: &str, phrase: &str, stop_after_first: bool) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for_each_folded_span(text, phrase, |s, e| {
        spans.push((s, e));
        if stop_after_first {
            FoldedStep::Break
        } else {
            FoldedStep::AdvanceEnd
        }
    });
    spans
}

#[cfg(test)]
fn find_all_folded_spans(text: &str, phrase: &str) -> Vec<(usize, usize)> {
    collect_folded_spans(text, phrase, false)
}

fn map_visible_span_to_source(
    pieces: &[SearchPiece],
    text: &str,
    vs: usize,
    ve: usize,
) -> Option<(usize, usize)> {
    if vs >= ve || pieces.is_empty() {
        return None;
    }
    let s_idx = pieces
        .partition_point(|p| p.vis_start <= vs)
        .saturating_sub(1);
    let e_idx = pieces
        .partition_point(|p| p.vis_start < ve)
        .saturating_sub(1);
    let sp = &pieces[s_idx];
    let ep = &pieces[e_idx];
    let src_start = sp.src_start + (vs - sp.vis_start);
    let src_end = ep.src_start + (ve - ep.vis_start);
    (src_start < src_end
        && src_end <= text.len()
        && text.is_char_boundary(src_start)
        && text.is_char_boundary(src_end))
    .then_some((src_start, src_end))
}

pub(super) struct SearchText<'a> {
    source: &'a str,
    is_markdown: bool,
    provided_refs: Option<&'a HashSet<String>>,
    owned_refs: OnceCell<Option<HashSet<String>>>,
    visible: OnceCell<Option<(String, Vec<SearchPiece>)>>,
    folded_raw: OnceCell<(String, bool)>,
    folded_vis: OnceCell<(String, bool)>,
    lower_vis: OnceCell<String>,
}

impl<'a> SearchText<'a> {
    pub(super) fn new(
        source: &'a str,
        is_markdown: bool,
        provided_refs: Option<&'a HashSet<String>>,
    ) -> Self {
        Self {
            source,
            is_markdown,
            provided_refs,
            owned_refs: OnceCell::new(),
            visible: OnceCell::new(),
            folded_raw: OnceCell::new(),
            folded_vis: OnceCell::new(),
            lower_vis: OnceCell::new(),
        }
    }

    pub(super) fn is_markdown(&self) -> bool {
        self.is_markdown
    }

    fn refs(&self) -> Option<&HashSet<String>> {
        if let Some(r) = self.provided_refs {
            return Some(r);
        }
        if !self.is_markdown || !self.source.contains(['\\', '[', '*', '_', '`']) {
            return None;
        }
        self.owned_refs
            .get_or_init(|| collect_doc_ref_labels(self.source))
            .as_ref()
    }

    fn visible_data(&self) -> Option<&(String, Vec<SearchPiece>)> {
        self.visible
            .get_or_init(|| {
                if !self.is_markdown || !self.source.contains(['\\', '[', '*', '_', '`']) {
                    return None;
                }
                let (vis, pieces) = build_markdown_searchable_with_refs(self.source, self.refs());
                (vis.len() != self.source.len()).then_some((vis, pieces))
            })
            .as_ref()
    }

    fn folded_raw(&self) -> (&str, bool) {
        let (s, ascii) = self.folded_raw.get_or_init(|| {
            let (folded, ascii) = fold_case_with_ascii(self.source);
            (folded.into_owned(), ascii)
        });
        (s.as_str(), *ascii)
    }

    fn folded_visible(&self) -> (&str, bool) {
        if let Some((vis, _)) = self.visible_data() {
            let (s, ascii) = self.folded_vis.get_or_init(|| {
                let (folded, ascii) = fold_case_with_ascii(vis);
                (folded.into_owned(), ascii)
            });
            (s.as_str(), *ascii)
        } else {
            self.folded_raw()
        }
    }

    pub(super) fn lower_visible(&self) -> &str {
        self.lower_vis.get_or_init(|| match self.visible_data() {
            Some((vis, _)) => vis.to_lowercase(),
            None => self.source.to_lowercase(),
        })
    }

    pub(super) fn contains_raw_folded(&self, phrase: &str) -> bool {
        if phrase.is_empty() || self.source.is_empty() {
            return false;
        }
        let (folded, ascii) = self.folded_raw();
        let mut found = false;
        for_each_folded_span_in(self.source, folded, ascii, phrase, |_, _| {
            found = true;
            FoldedStep::Break
        });
        found
    }

    fn collect_raw_spans(&self, phrase: &str, stop_after_first: bool) -> Vec<(usize, usize)> {
        let (folded, ascii) = self.folded_raw();
        let mut spans = Vec::new();
        for_each_folded_span_in(self.source, folded, ascii, phrase, |s, e| {
            spans.push((s, e));
            if stop_after_first {
                FoldedStep::Break
            } else {
                FoldedStep::AdvanceEnd
            }
        });
        spans
    }

    fn find_spans(&self, phrase: &str, stop_after_first: bool) -> Vec<(usize, usize)> {
        if phrase.is_empty() || self.source.is_empty() {
            return Vec::new();
        }
        let Some((visible, pieces)) = self.visible_data() else {
            return self.collect_raw_spans(phrase, stop_after_first);
        };
        let mut out = Vec::new();
        if !pieces.is_empty() {
            let (folded, ascii) = self.folded_visible();
            for_each_folded_span_in(visible, folded, ascii, phrase, |vs, ve| {
                if let Some(span) = map_visible_span_to_source(pieces, self.source, vs, ve) {
                    out.push(span);
                    if stop_after_first {
                        return FoldedStep::Break;
                    }
                }
                FoldedStep::AdvanceEnd
            });
        }
        if stop_after_first && !out.is_empty() {
            return out;
        }
        if is_raw_target_query(phrase) {
            let raw_spans = self.collect_raw_spans(phrase, stop_after_first);
            if raw_spans.is_empty() {
                return out;
            }
            if out.is_empty() {
                return raw_spans;
            }
            out.extend(raw_spans);
            out.sort_unstable();
            out.dedup_by(|next, prev| next.0 < prev.1);
        }
        out
    }

    pub(super) fn find_all(&self, phrase: &str) -> Vec<(usize, usize)> {
        self.find_spans(phrase, false)
    }

    pub(super) fn has_match(&self, query: &str) -> bool {
        let phrase = query.trim();
        !phrase.is_empty() && !self.source.is_empty() && !self.find_spans(phrase, true).is_empty()
    }
}

pub(super) fn has_find_match(text: &str, query: &str, is_markdown: bool) -> bool {
    SearchText::new(text, is_markdown, None).has_match(query)
}

struct CachedVisibleLine {
    line_start: usize,
    line_end: usize,
    visible: Option<(String, Vec<SearchPiece>)>,
}

struct CachedInlineCodeLine {
    line_start: usize,
    line_end: usize,
    spans: Vec<cmark::InlineCodeSpan>,
}

/// Monotonic line-bounds lookup for sorted non-overlapping byte spans, backed by
/// precomputed `pulldown-cmark` code block spans for O(log C) code classification.
struct LineBoundsScanner<'a> {
    text: &'a str,
    fm_end: usize,
    last_line_start: usize,
    last_line_end: usize,
    code_blocks: Vec<cmark::CodeBlockSpan>,
    visible_cache: Option<CachedVisibleLine>,
    inline_code_cache: Option<CachedInlineCodeLine>,
}

impl<'a> LineBoundsScanner<'a> {
    fn new(text: &'a str, is_markdown: bool) -> Self {
        Self::new_inner(text, is_markdown, true)
    }

    fn new_slice(text: &'a str, is_markdown: bool) -> Self {
        Self::new_inner(text, is_markdown, false)
    }

    fn new_inner(text: &'a str, is_markdown: bool, allow_frontmatter: bool) -> Self {
        let (fm_end, code_blocks) = if is_markdown {
            if allow_frontmatter {
                (cmark::frontmatter_end(text), cmark::code_block_ranges(text))
            } else {
                (0, cmark::code_block_ranges_in_slice(text))
            }
        } else {
            (0, Vec::new())
        };
        Self {
            text,
            fm_end,
            last_line_start: 0,
            last_line_end: 0,
            code_blocks,
            visible_cache: None,
            inline_code_cache: None,
        }
    }

    fn bounds_for(&mut self, (hit_start, hit_end): (usize, usize)) -> (usize, usize) {
        if self.last_line_end > 0
            && hit_start >= self.last_line_start
            && hit_end <= self.last_line_end
        {
            return (self.last_line_start, self.last_line_end);
        }
        let line_start = if self.last_line_end > 0
            && hit_start >= self.last_line_start
            && hit_start <= self.last_line_end
        {
            self.last_line_start
        } else {
            let from = (self.last_line_end
                + usize::from(self.text.as_bytes().get(self.last_line_end) == Some(&b'\n')))
            .min(hit_start);
            self.text[from..hit_start]
                .rfind('\n')
                .map_or(from, |rel| from + rel + 1)
        };
        let line_end = self.text[hit_end..]
            .find('\n')
            .map_or(self.text.len(), |rel| hit_end + rel);
        self.last_line_start = self.text[hit_start..hit_end]
            .rfind('\n')
            .map_or(line_start, |rel| hit_start + rel + 1);
        self.last_line_end = line_end;
        (line_start, line_end.max(hit_end).min(self.text.len()))
    }

    fn is_code_line_at(&self, line_start: usize) -> bool {
        line_start >= self.fm_end && cmark::code_block_at(&self.code_blocks, line_start).is_some()
    }

    fn inline_code_spans_at(
        &mut self,
        line_start: usize,
        line_end: usize,
    ) -> &[cmark::InlineCodeSpan] {
        let hit = self
            .inline_code_cache
            .as_ref()
            .is_some_and(|c| c.line_start == line_start && c.line_end == line_end);
        if !hit {
            let raw_line = &self.text[line_start..line_end];
            let spans = if raw_line.contains('`') {
                cmark::inline_code_spans(raw_line)
            } else {
                Vec::new()
            };
            self.inline_code_cache = Some(CachedInlineCodeLine {
                line_start,
                line_end,
                spans,
            });
        }
        self.inline_code_cache
            .as_ref()
            .map_or(&[], |c| c.spans.as_slice())
    }

    fn visible_line_and_span(
        &mut self,
        line_start: usize,
        line_end: usize,
        rel_s: usize,
        rel_e: usize,
        defined_refs: Option<&HashSet<String>>,
    ) -> Option<(&str, (usize, usize))> {
        if line_start < self.fm_end || self.is_code_line_at(line_start) {
            return None;
        }
        let hit = self
            .visible_cache
            .as_ref()
            .is_some_and(|c| c.line_start == line_start && c.line_end == line_end);
        if !hit {
            let visible = visible_single_line(&self.text[line_start..line_end], defined_refs);
            self.visible_cache = Some(CachedVisibleLine {
                line_start,
                line_end,
                visible,
            });
        }
        let (visible, pieces) = self.visible_cache.as_ref()?.visible.as_ref()?;
        let vis_span = map_source_span_to_visible(pieces, visible, rel_s, rel_e)?;
        Some((visible.as_str(), vis_span))
    }
}

fn visible_single_line(
    raw_line: &str,
    defined_refs: Option<&HashSet<String>>,
) -> Option<(String, Vec<SearchPiece>)> {
    if !raw_line.contains(['\\', '[', '*', '_', '`']) {
        return None;
    }
    let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
    let mut pieces = Vec::new();
    let body_vis =
        cmark::visible_text_with_pieces(&raw_line[indent..], defined_refs, true, Some(&mut pieces));
    let mut vis = String::with_capacity(indent + body_vis.len());
    vis.push_str(&raw_line[..indent]);
    vis.push_str(&body_vis);
    if indent > 0 {
        for p in &mut pieces {
            p.vis_start += indent;
            p.src_start += indent;
        }
        pieces.insert(
            0,
            SearchPiece {
                vis_start: 0,
                src_start: 0,
                len: indent,
            },
        );
    }
    (vis.len() < raw_line.len() && !pieces.is_empty()).then_some((vis, pieces))
}

fn map_source_span_to_visible(
    pieces: &[SearchPiece],
    visible: &str,
    rel_s: usize,
    rel_e: usize,
) -> Option<(usize, usize)> {
    if pieces.is_empty() {
        return None;
    }
    let p_s = pieces.partition_point(|p| p.src_start + p.len <= rel_s);
    let p_e = pieces
        .partition_point(|p| p.src_start < rel_e)
        .checked_sub(1)?;
    if p_s > p_e || p_s >= pieces.len() {
        return None;
    }
    let sp = &pieces[p_s];
    let ep = &pieces[p_e];
    let vis_s = sp.vis_start + rel_s.saturating_sub(sp.src_start);
    let vis_e = ep.vis_start + rel_e.saturating_sub(ep.src_start).min(ep.len);
    (vis_s < vis_e
        && vis_e <= visible.len()
        && visible.is_char_boundary(vis_s)
        && visible.is_char_boundary(vis_e)
        && vis_e - vis_s < rel_e.saturating_sub(rel_s))
    .then_some((vis_s, vis_e))
}

fn visible_markdown_hit_excerpt(
    text: &str,
    hit: (usize, usize),
    budget: usize,
    heading: &str,
    append_truncated: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Option<String> {
    let mut scanner = LineBoundsScanner::new_slice(text, true);
    let (line_start, line_end) = scanner.bounds_for(hit);
    let (vis_line, (vis_s, vis_e)) = scanner.visible_line_and_span(
        line_start,
        line_end,
        hit.0 - line_start,
        hit.1 - line_start,
        defined_refs,
    )?;
    let mut out = String::new();
    if !heading.is_empty()
        && line_start > heading.len()
        && heading.len() + "\n\n[...]\n\n".len() + (vis_e - vis_s) <= budget
    {
        out.push_str(heading);
        out.push_str("\n\n[...]\n\n");
    }
    let rem = budget.saturating_sub(out.len());
    let (excerpt, _, _) = window_snippet_in_line(vis_line, vis_s, vis_e, rem);
    out.push_str(&excerpt);
    if append_truncated {
        let trailing_marker = "\n\n[... truncated]";
        if line_end < text.len() && out.len() + trailing_marker.len() <= budget {
            out.push_str(trailing_marker);
        }
    }
    Some(out)
}

fn window_snippet_in_line(
    raw_line: &str,
    rel_start: usize,
    rel_end: usize,
    max_bytes: usize,
) -> (String, usize, usize) {
    if raw_line.len() <= max_bytes + 64 {
        let line = raw_line.trim();
        if !line.is_empty() && line.len() <= max_bytes {
            return (line.to_string(), 0, raw_line.len());
        }
    }
    let hit_len = rel_end.saturating_sub(rel_start);
    if hit_len >= max_bytes {
        let end = rel_start + raw_line[rel_start..].floor_char_boundary(max_bytes);
        return (raw_line[rel_start..end].trim().to_string(), rel_start, end);
    }
    let ellipsis_budget = 6; // two UTF-8 `…`
    let room = max_bytes.saturating_sub(ellipsis_budget).max(hit_len);
    let before = (room.saturating_sub(hit_len)) / 2;
    let mut win_start = raw_line.ceil_char_boundary(rel_start.saturating_sub(before));
    let mut win_end = raw_line.floor_char_boundary(win_start.saturating_add(room));
    if win_end < rel_end {
        win_end = rel_end;
        win_start = raw_line.ceil_char_boundary(win_end.saturating_sub(room));
    }
    if win_start > 0 {
        if let Some(ws) = raw_line[win_start..rel_start].find(char::is_whitespace) {
            if ws <= 24 {
                win_start = raw_line.ceil_char_boundary(win_start + ws + 1);
            }
        }
    }
    if win_end < raw_line.len() {
        if let Some(ws) = raw_line[rel_end..win_end].rfind(char::is_whitespace) {
            if win_end - (rel_end + ws) <= 24 {
                win_end = rel_end + ws;
            }
        }
    }
    let core = raw_line[win_start..win_end].trim();
    let need_prefix = win_start > 0;
    let need_suffix = win_end < raw_line.len();
    let ellipses_len = (usize::from(need_prefix) + usize::from(need_suffix)) * '…'.len_utf8();
    let (prefix, suffix) = if core.len() + ellipses_len <= max_bytes {
        (
            if need_prefix { "…" } else { "" },
            if need_suffix { "…" } else { "" },
        )
    } else {
        ("", "")
    };
    (format!("{prefix}{core}{suffix}"), win_start, win_end)
}

/// Find the matched inline code span containing `rel_start..rel_end` and whether
/// `win_start` straddles any earlier matched inline code span on `line`.
fn inspect_inline_code_for_window(
    spans: &[cmark::InlineCodeSpan],
    rel_start: usize,
    rel_end: usize,
    win_start: usize,
) -> (Option<cmark::InlineCodeSpan>, bool) {
    let s_idx = spans.partition_point(|cs| cs.close_end <= win_start);
    let straddles_win_start = spans.get(s_idx).is_some_and(|cs| cs.open_start < win_start);
    let c_idx = spans.partition_point(|cs| cs.inner_end < rel_end);
    let containing = spans
        .get(c_idx)
        .copied()
        .filter(|cs| rel_start >= cs.inner_start && rel_end <= cs.inner_end);
    (containing, straddles_win_start)
}

/// Collapse whitespace runs to a single space outside matched inline code spans while
/// preserving interior spaces inside inline code spans.
fn collapse_ws_outside_inline_code(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !trimmed.contains('`') {
        return trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    let spans = cmark::inline_code_spans(trimmed);
    if spans.is_empty() {
        return trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut cursor = 0usize;
    let push_collapsed = |seg: &str, dst: &mut String, need_leading: bool, need_trailing: bool| {
        let mut first = true;
        for word in seg.split_whitespace() {
            if !first || (need_leading && !dst.is_empty() && !dst.ends_with(' ')) {
                dst.push(' ');
            }
            dst.push_str(word);
            first = false;
        }
        if need_trailing
            && seg.ends_with(char::is_whitespace)
            && !dst.is_empty()
            && !dst.ends_with(' ')
        {
            dst.push(' ');
        }
    };
    for cs in spans {
        let seg = &trimmed[cursor..cs.open_start];
        let had_leading = seg.starts_with(char::is_whitespace);
        push_collapsed(seg, &mut out, had_leading, true);
        out.push_str(&trimmed[cs.open_start..cs.close_end]);
        cursor = cs.close_end;
    }
    let tail = &trimmed[cursor..];
    let had_leading = tail.starts_with(char::is_whitespace);
    push_collapsed(tail, &mut out, had_leading, false);
    out
}

fn format_find_snippet_line(
    section: Option<&str>,
    snippet: &str,
    is_markdown: bool,
    is_literal: bool,
) -> String {
    let rendered_snippet = if is_literal {
        super::format_markdown_inline_code(snippet.trim())
    } else if !is_markdown {
        snippet
            .replace("\r\n", " ")
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string()
    } else {
        collapse_ws_outside_inline_code(snippet)
    };
    match (section, is_markdown) {
        (Some(sec), true) => format!("\n- **{sec}**: {rendered_snippet}"),
        (None, true) => format!("\n- {rendered_snippet}"),
        (Some(sec), false) => format!("\n[{sec}] {rendered_snippet}"),
        (None, false) => format!("\n- {rendered_snippet}"),
    }
}

fn make_find_snippet(
    scanner: &mut LineBoundsScanner<'_>,
    span: (usize, usize),
    max_bytes: usize,
    is_markdown: bool,
    raw_target_query: bool,
    defined_refs: Option<&HashSet<String>>,
) -> (String, usize, bool) {
    let (hit_start, hit_end) = span;
    let (line_start, line_end) = scanner.bounds_for(span);
    if line_start == line_end {
        return (String::new(), line_end, false);
    }
    let rel_start = hit_start.saturating_sub(line_start);
    let rel_end = hit_end
        .saturating_sub(line_start)
        .min(line_end - line_start);
    let is_literal =
        is_markdown && (line_start < scanner.fm_end || scanner.is_code_line_at(line_start));
    if is_markdown
        && !raw_target_query
        && rel_end.saturating_sub(rel_start) >= max_bytes
        && !is_literal
    {
        if let Some((vis_line, (vis_s, vis_e))) =
            scanner.visible_line_and_span(line_start, line_end, rel_start, rel_end, defined_refs)
        {
            let (snippet, _, vis_covered) =
                window_snippet_in_line(vis_line, vis_s, vis_e, max_bytes);
            let covered_end = if vis_covered >= vis_line.len() {
                line_end
            } else {
                hit_end
            };
            return (snippet, covered_end, false);
        }
    }
    let raw_line = &scanner.text[line_start..line_end];
    let (snippet, win_start, rel_covered) =
        window_snippet_in_line(raw_line, rel_start, rel_end, max_bytes);
    if is_markdown && !is_literal && raw_line.contains('`') {
        let spans = scanner.inline_code_spans_at(line_start, line_end);
        let (containing, straddles_win_start) =
            inspect_inline_code_for_window(spans, rel_start, rel_end, win_start);
        if let Some(cs) = containing {
            if win_start > cs.open_start || rel_covered < cs.close_end || straddles_win_start {
                let raw_line = &scanner.text[line_start..line_end];
                let code_inner = &raw_line[cs.inner_start..cs.inner_end];
                let (inner_snippet, _, inner_covered) = window_snippet_in_line(
                    code_inner,
                    rel_start - cs.inner_start,
                    rel_end - cs.inner_start,
                    max_bytes,
                );
                return (
                    inner_snippet,
                    line_start + cs.inner_start + inner_covered,
                    true,
                );
            }
        }
    }
    (snippet, line_start + rel_covered, is_literal)
}

fn bounded_single_match_region(
    heading: &str,
    full_text: &str,
    span: (usize, usize),
    budget: usize,
    is_markdown: bool,
    raw_target_query: bool,
    defined_refs: Option<&HashSet<String>>,
) -> String {
    let (prefix, _, copied) = truncate_for_mode_with_source(full_text, budget, is_markdown);
    if copied >= span.1 {
        return prefix;
    }
    let (hit_start, hit_end) = span;
    let hit_len = hit_end.saturating_sub(hit_start);
    // When a visible Markdown match spans a hidden URL/markup sequence wider than `budget`,
    // emit a bounded excerpt from the visible line so complete match evidence fits in budget.
    if is_markdown && !raw_target_query && hit_len > budget {
        if let Some(out) =
            visible_markdown_hit_excerpt(full_text, span, budget, heading, true, defined_refs)
        {
            return out;
        }
    }
    // Only treat the match as inside a fenced block when `hit_start >= open_end`
    // (a hit on the fence opener line itself is outside the fence body).
    let open_fence_info = is_markdown
        .then(|| open_fence_info_at(full_text, hit_start))
        .flatten()
        .filter(|f| hit_start >= f.open_line_end);
    let standalone_fence = open_fence_info.as_ref().map(|f| {
        let body = &full_text[f.open_line_end..f.close_line_start.max(f.open_line_end)];
        standalone_fence_lines(f, body)
    });
    let fence_overhead = standalone_fence
        .as_ref()
        .map(|(open, close)| open.len() + 1 + close.len());
    let mut header_prefix = String::new();
    let header_reserve = fence_overhead
        .filter(|&ov| ov + hit_len <= budget)
        .unwrap_or(0);
    if !heading.is_empty()
        && heading.len() + "\n\n[...]\n\n".len() + header_reserve + hit_len < budget
    {
        header_prefix.push_str(heading);
        header_prefix.push_str("\n\n[...]\n\n");
    }
    let rem_budget = budget.saturating_sub(header_prefix.len());
    let (use_open_fence, fence_reserve) = match fence_overhead {
        Some(overhead) if overhead + hit_len <= rem_budget => (true, overhead),
        _ => (false, 0),
    };
    let body_budget = rem_budget.saturating_sub(fence_reserve);
    let trailing_marker = "\n\n[... truncated]";
    let core_budget = if body_budget > trailing_marker.len() + hit_len + 16 {
        body_budget - trailing_marker.len()
    } else {
        body_budget
    };
    let (min_start, max_end) = match open_fence_info.as_ref().filter(|_| use_open_fence) {
        Some(f) => (f.open_line_end, f.close_line_start.max(hit_end)),
        None => (0, full_text.len()),
    };
    let before = core_budget.saturating_sub(hit_len) / 3;
    let mut start = full_text.ceil_char_boundary(hit_start.saturating_sub(before).max(min_start));
    if let Some(nl) = full_text[start..hit_start]
        .find('\n')
        .filter(|&nl| start > 0 && nl <= 80)
    {
        start += nl + 1;
    }
    let mut end = full_text.floor_char_boundary(start.saturating_add(core_budget).min(max_end));
    if end < hit_end {
        end = hit_end;
        start = full_text.ceil_char_boundary(end.saturating_sub(core_budget).max(min_start));
    }
    let snap_floor = hit_end.max(start);
    if end < max_end && end > snap_floor {
        if let Some(nl) = full_text[snap_floor..end].rfind('\n').filter(|&nl| nl > 0) {
            end = snap_floor + nl;
        }
    }
    let end = end.max(start);
    let mut out = String::with_capacity(budget.min(full_text.len() + 32));
    out.push_str(&header_prefix);
    if let Some((open_line, _)) = standalone_fence.as_ref().filter(|_| use_open_fence) {
        out.push_str(open_line);
    }
    let body_offset = out.len();
    out.push_str(&full_text[start..end]);

    let mut rewound = false;
    if is_markdown {
        let out_hit_end = body_offset + hit_end.saturating_sub(start).min(end - start);
        if let Some((_, _, f_open_start, _)) = open_fence_at(&out, out.len()) {
            if f_open_start >= out_hit_end {
                out.truncate(f_open_start);
                let trimmed_len = out.trim_end_matches(['\n', ' ']).len();
                out.truncate(trimmed_len);
                rewound = true;
            } else {
                let closure = super::markdown::fence_closure(&out);
                if out.len() + closure.len() <= budget {
                    out.push_str(&closure);
                } else {
                    let worst_closure = if closure.starts_with('\n') {
                        closure.len()
                    } else {
                        closure.len() + 1
                    };
                    let max_prefix = budget.saturating_sub(worst_closure);
                    if max_prefix >= out_hit_end {
                        let cut = out.floor_char_boundary(max_prefix);
                        out.truncate(cut);
                        let new_closure = super::markdown::fence_closure(&out);
                        if out.len() + new_closure.len() <= budget {
                            out.push_str(&new_closure);
                        }
                        rewound = true;
                    }
                }
            }
        }
    }
    if (end < full_text.len() || rewound) && out.len() + trailing_marker.len() <= budget {
        out.push_str(trailing_marker);
    }
    if out.len() > budget || (is_markdown && open_fence_at(&out, out.len()).is_some()) {
        truncate_for_mode(&out, budget, is_markdown).0
    } else {
        out
    }
}

struct FindRegion<'a> {
    raw_label: Option<Cow<'a, str>>,
    heading: &'a str,
    body: &'a str,
    body_start: usize,
    start: usize,
    end: usize,
    level: u8,
    is_heading: bool,
    span_range: std::ops::Range<usize>,
}

impl<'a> FindRegion<'a> {
    fn plain(body: &'a str, body_start: usize, start: usize, end: usize) -> Self {
        Self {
            raw_label: None,
            heading: "",
            body,
            body_start,
            start,
            end,
            level: 0,
            is_heading: false,
            span_range: 0..0,
        }
    }
}

fn trimmed_slice_with_start(content: &str, start: usize, end: usize) -> (&str, usize) {
    let raw = &content[start..end];
    let mut lead = 0usize;
    let mut found = false;
    for line in raw.split_inclusive('\n') {
        if !line.trim().is_empty() {
            found = true;
            break;
        }
        lead += line.len();
    }
    if !found {
        return ("", end);
    }
    let trimmed = raw[lead..].trim_end();
    (trimmed, start + lead)
}

/// Compute each heading's subtree end index and immediate enclosing heading index
/// in O(R) using a monotonic heading-level stack.
fn compute_heading_hierarchy(regions: &[FindRegion<'_>]) -> (Vec<usize>, Vec<Option<usize>>) {
    let mut subtree_end: Vec<usize> = (0..regions.len()).collect();
    let mut parent: Vec<Option<usize>> = vec![None; regions.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (idx, region) in regions.iter().enumerate() {
        if !region.is_heading {
            while let Some(open) = stack.pop() {
                subtree_end[open] = idx - 1;
            }
            continue;
        }
        while stack
            .last()
            .is_some_and(|&open| regions[open].level >= region.level)
        {
            let open = stack.pop().unwrap();
            subtree_end[open] = idx - 1;
        }
        parent[idx] = stack.last().copied();
        stack.push(idx);
    }
    if let Some(last_idx) = regions.len().checked_sub(1) {
        while let Some(open) = stack.pop() {
            subtree_end[open] = last_idx;
        }
    }
    (subtree_end, parent)
}

fn enclosing_context_heading(
    regions: &[FindRegion<'_>],
    parents: &[Option<usize>],
    r_idx: usize,
) -> Option<usize> {
    let r = regions.get(r_idx)?;
    if !r.is_heading {
        return None;
    }
    let p_idx = parents.get(r_idx).copied().flatten()?;
    (regions[p_idx].is_heading && regions[p_idx].level >= 2 && !regions[p_idx].heading.is_empty())
        .then_some(p_idx)
}

fn truncate_find_label(label: &str, max_chars: usize) -> String {
    if let Some((byte_idx, _)) = label.char_indices().nth(max_chars) {
        let cut = label[..byte_idx].trim_end().len();
        let mut out = label[..cut].to_string();
        out.push('…');
        out
    } else {
        label.to_string()
    }
}

struct CachedHeadingLabel {
    label: String,
    chars: usize,
    short_parent: String,
}

fn cached_heading_label<'c>(
    regions: &[FindRegion<'_>],
    cache: &'c mut HashMap<usize, Option<CachedHeadingLabel>>,
    idx: usize,
) -> Option<&'c CachedHeadingLabel> {
    cache
        .entry(idx)
        .or_insert_with(|| {
            let raw = regions[idx].raw_label.as_deref()?;
            let label = normalize_heading_label(raw);
            if label.is_empty() {
                return None;
            }
            let chars = label.chars().count();
            let sep_len = 3; // " > "
            let parent_budget = (MAX_FIND_SECTION_CHARS / 2).saturating_sub(sep_len);
            let short_parent = if chars > parent_budget {
                truncate_find_label(&label, parent_budget)
            } else {
                String::new()
            };
            Some(CachedHeadingLabel {
                label,
                chars,
                short_parent,
            })
        })
        .as_ref()
}

fn find_section_label_with_parent(
    regions: &[FindRegion<'_>],
    parents: &[Option<usize>],
    cache: &mut HashMap<usize, Option<CachedHeadingLabel>>,
    r_idx: usize,
) -> Option<String> {
    let leaf_raw = regions[r_idx].raw_label.as_deref()?;
    let leaf = normalize_heading_label(leaf_raw);
    if leaf.is_empty() {
        return None;
    }
    let leaf_chars = leaf.chars().count();
    if let Some(p_idx) = enclosing_context_heading(regions, parents, r_idx) {
        if let Some(parent_entry) = cached_heading_label(regions, cache, p_idx) {
            if !leaf.starts_with(&parent_entry.label) {
                let sep = " > ";
                if parent_entry.chars + sep.len() + leaf_chars <= MAX_FIND_SECTION_CHARS {
                    return Some(format!("{}{sep}{leaf}", parent_entry.label));
                }
                let p_short = if parent_entry.short_parent.is_empty() {
                    parent_entry.label.as_str()
                } else {
                    parent_entry.short_parent.as_str()
                };
                let p_short_chars = if parent_entry.short_parent.is_empty() {
                    parent_entry.chars
                } else {
                    p_short.chars().count()
                };
                let leaf_budget = MAX_FIND_SECTION_CHARS
                    .saturating_sub(p_short_chars + sep.len())
                    .max(12);
                let l_short = truncate_find_label(&leaf, leaf_budget);
                return Some(format!("{p_short}{sep}{l_short}"));
            }
        }
    }
    Some(truncate_find_label(&leaf, MAX_FIND_SECTION_CHARS))
}

fn join_with_optional_parents<'a>(
    parts: impl Iterator<Item = (usize, usize, &'a str)> + Clone,
    cap: usize,
    regions: &[FindRegion<'_>],
    parents: &[Option<usize>],
    budget: usize,
    is_markdown: bool,
) -> Option<String> {
    let mut with_parents: Vec<&str> = Vec::with_capacity(cap * 2);
    let mut emitted_parents: HashSet<usize> = HashSet::new();
    let mut added_parent = false;
    for (first_r, last_r, part) in parts.clone() {
        if let Some(p_idx) = enclosing_context_heading(regions, parents, first_r) {
            if emitted_parents.insert(p_idx) {
                with_parents.push(regions[p_idx].heading);
                added_parent = true;
            }
        }
        for covered in first_r..=last_r {
            emitted_parents.insert(covered);
        }
        with_parents.push(part);
    }
    let joined_with_parents = with_parents.join("\n\n");
    if fits_safely(&joined_with_parents, budget, is_markdown) {
        return Some(joined_with_parents);
    }
    if !added_parent {
        return None;
    }
    let joined = parts
        .map(|(_, _, part)| part)
        .collect::<Vec<_>>()
        .join("\n\n");
    fits_safely(&joined, budget, is_markdown).then_some(joined)
}

/// Whole-document case-insensitive exact phrase search (`--find`).
#[cfg(test)]
pub(super) fn apply_find(
    content: &str,
    query: &str,
    scope: super::ExtractionScope,
    is_markdown: bool,
    max_bytes: Option<usize>,
    source_truncated: bool,
) -> FindOutcome {
    find_terms(
        content,
        &query.into(),
        &[],
        scope,
        is_markdown,
        max_bytes,
        source_truncated,
    )
}

/// A stretch of text that matched one or more terms.
struct FindHit {
    span: (usize, usize),
    /// Bit `i` is set when term `i` matched here.
    terms: u64,
}

/// One rendered excerpt and the terms it shows.
struct FindExcerpt {
    section: usize,
    snippet: String,
    line: String,
    terms: u64,
}

/// Excerpt indices in the order they earn space: first one for each term, then the rest in
/// document order. The second value is how many lead excerpts there are.
fn excerpt_priority(excerpts: &[FindExcerpt]) -> (Vec<usize>, usize) {
    let mut shown = 0u64;
    let (mut lead, rest): (Vec<usize>, Vec<usize>) = (0..excerpts.len()).partition(|&idx| {
        let adds = excerpts[idx].terms & !shown != 0;
        shown |= excerpts[idx].terms;
        adds
    });
    let leads = lead.len();
    lead.extend(rest);
    (lead, leads)
}

/// Finds every term in `content`. `elsewhere` lists terms the page source holds outside it.
pub(super) fn find_terms(
    content: &str,
    queries: &super::FindTerms,
    elsewhere: &[String],
    scope: super::ExtractionScope,
    is_markdown: bool,
    max_bytes: Option<usize>,
    source_truncated: bool,
) -> FindOutcome {
    let full_budget = max_bytes.unwrap_or(DEFAULT_FIND_MAX_BYTES);
    let defined_refs = is_markdown
        .then(|| collect_doc_ref_labels(content))
        .flatten();
    let defined_refs = defined_refs.as_ref();
    let search = SearchText::new(content, is_markdown, defined_refs);

    // Search original `content` directly so exact newline semantics are preserved
    // (no synthetic `\n\n` reconstruction between heading and body).
    let mut found: Vec<FindHit> = Vec::new();
    let mut result = super::FindResult {
        digest: None,
        checked_scope: scope.as_str().to_string(),
        complete: !source_truncated,
        certified_absent: false,
        total_matches: 0,
        expanded: false,
        matches: Vec::new(),
        terms: Vec::with_capacity(queries.count()),
    };
    for (idx, phrase) in queries.iter().enumerate() {
        let spans = search.find_all(phrase);
        let caution = if !spans.is_empty() {
            None
        } else if super::find::may_match_as_pattern_in(phrase, &search) {
            Some(super::FindCaution::PatternSyntax)
        } else {
            elsewhere
                .iter()
                .any(|term| term == phrase)
                .then_some(super::FindCaution::OutsideScope)
        };
        result.total_matches += spans.len();
        result.terms.push(super::FindTerm {
            query: phrase.to_string(),
            total_matches: spans.len(),
            certified_absent: false,
            caution,
        });
        let terms = 1u64 << idx.min(63);
        found.extend(spans.into_iter().map(|span| FindHit { span, terms }));
    }
    result.certify();
    found.sort_by_key(|hit| hit.span);
    // Terms can overlap (`list price`, `price`). Each stretch of text is shown once.
    found.dedup_by(|next, kept| {
        let overlaps = next.span.0 < kept.span.1;
        if overlaps {
            kept.span.1 = kept.span.1.max(next.span.1);
            kept.terms |= next.terms;
        }
        overlaps
    });
    let raw_target = |terms: u64| {
        queries
            .iter()
            .enumerate()
            .any(|(idx, phrase)| terms & (1 << idx.min(63)) != 0 && is_raw_target_query(phrase))
    };
    let total_matches = result.total_matches;
    let absence = result.absence_message();

    if found.is_empty() {
        let msg = absence.unwrap_or_default();
        let cut = msg.floor_char_boundary(full_budget.min(msg.len()));
        return FindOutcome {
            truncated: cut < msg.len(),
            content: msg[..cut].to_string(),
            result,
        };
    }

    // Misses lead the reply, where a reader of its first lines sees them. They may use up to
    // half of the budget. Past that the reply only counts them.
    let absent = result.terms.iter().filter(|t| t.total_matches == 0).count();
    let preamble = absence.map(|full| {
        let short = format!("No matches for {absent} of {} phrases.", queries.count());
        [full, short, String::new()]
            .into_iter()
            .map(|text| if text.is_empty() { text } else { text + "\n\n" })
            .find(|text| text.len() <= full_budget / 2)
            .unwrap_or_default()
    });
    let misses_unstated = preamble.as_ref().is_some_and(String::is_empty);
    let preamble = preamble.unwrap_or_default();
    let budget = full_budget - preamble.len();
    let matched_terms: Vec<String> = result
        .terms
        .iter()
        .filter(|term| term.total_matches > 0)
        .map(|term| match queries.count() {
            1 => format!("\"{}\"", term.query),
            _ => format!("\"{}\" ({})", term.query, term.total_matches),
        })
        .collect();
    let matched_terms = match matched_terms.join(", ") {
        long if matched_terms.len() > 1 && long.len() > budget / 4 => {
            format!("{} phrases", matched_terms.len())
        }
        all => all,
    };
    let outcome = |content: String, truncated: bool, expanded: bool, matches| FindOutcome {
        content: if preamble.is_empty() {
            content
        } else {
            format!("{preamble}{content}")
        },
        truncated: truncated || misses_unstated,
        result: super::FindResult {
            expanded,
            matches,
            ..result
        },
    };
    let mut regions: Vec<FindRegion<'_>> = Vec::new();
    if is_markdown {
        let boundaries = heading_boundaries_with_comments(content).0;
        if boundaries.is_empty() {
            let (body, body_start) = trimmed_slice_with_start(content, 0, content.len());
            regions.push(FindRegion::plain(body, body_start, 0, content.len()));
        } else {
            if boundaries[0].start > 0 {
                let pre_end = boundaries[0].start;
                let (body, body_start) = trimmed_slice_with_start(content, 0, pre_end);
                regions.push(FindRegion::plain(body, body_start, 0, pre_end));
            }
            let mut iter = boundaries.into_iter().peekable();
            while let Some(hb) = iter.next() {
                let sec_end = iter.peek().map_or(content.len(), |next| next.start);
                let raw_label = Some(if hb.setext { hb.label } else { hb.source });
                let heading = content[hb.start..hb.end].trim_end_matches(['\r', '\n']);
                let (body, body_start) = trimmed_slice_with_start(content, hb.end, sec_end);
                regions.push(FindRegion {
                    raw_label,
                    heading,
                    body,
                    body_start,
                    start: hb.start,
                    end: sec_end,
                    level: hb.level,
                    is_heading: true,
                    span_range: 0..0,
                });
            }
        }
    } else {
        regions.push(FindRegion::plain(content, 0, 0, content.len()));
    }

    // Map each hit's index into its enclosing region in O(M + R) without per-region Vecs.
    let mut r_cursor = 0usize;
    for (s_idx, hit) in found.iter().enumerate() {
        let hit_start = hit.span.0;
        while r_cursor + 1 < regions.len() && regions[r_cursor + 1].start <= hit_start {
            r_cursor += 1;
        }
        if regions[r_cursor].span_range.is_empty() {
            regions[r_cursor].span_range = s_idx..s_idx + 1;
        } else {
            regions[r_cursor].span_range.end = s_idx + 1;
        }
    }

    let region_slice = |r_start: usize, r_end: usize, min_end: usize| -> &str {
        let raw = &content[r_start..r_end];
        let trimmed_len = raw
            .trim_end()
            .len()
            .max(min_end.saturating_sub(r_start))
            .min(raw.len());
        &raw[..trimmed_len]
    };

    let (subtree_ends, parents) = compute_heading_hierarchy(&regions);
    let mut label_cache: HashMap<usize, Option<CachedHeadingLabel>> = HashMap::new();

    if let [only] = found.as_slice() {
        let raw_target_query = raw_target(only.terms);
        let r_idx = regions
            .iter()
            .position(|r| !r.span_range.is_empty())
            .expect("one hit guarantees a matching region");
        let span = found[regions[r_idx].span_range.start].span;
        let mut scanner = LineBoundsScanner::new(content, is_markdown);
        let (snippet, _, _) = make_find_snippet(
            &mut scanner,
            span,
            MAX_FIND_SNIPPET_BYTES,
            is_markdown,
            raw_target_query,
            defined_refs,
        );
        let single_match = super::FindMatch {
            section: find_section_label_with_parent(&regions, &parents, &mut label_cache, r_idx),
            snippet,
        };
        let mut last_r = if regions[r_idx].is_heading && regions[r_idx].body.is_empty() {
            subtree_ends[r_idx]
        } else {
            r_idx
        };
        while regions[last_r].end < span.1 && last_r + 1 < regions.len() {
            last_r += 1;
        }
        let slice_start = regions[r_idx].start;
        let expanded_text = region_slice(slice_start, regions[last_r].end, span.1);
        let rel_span = (span.0 - slice_start, span.1 - slice_start);
        let (out_content, expanded, out_truncated) =
            if fits_safely(expanded_text, budget, is_markdown) {
                let with_parent = enclosing_context_heading(&regions, &parents, r_idx)
                    .map(|p_idx| format!("{}\n\n{expanded_text}", regions[p_idx].heading))
                    .filter(|candidate| fits_safely(candidate, budget, is_markdown));
                (
                    with_parent.unwrap_or_else(|| expanded_text.to_string()),
                    true,
                    false,
                )
            } else {
                let trimmed = bounded_single_match_region(
                    regions[r_idx].heading,
                    expanded_text,
                    rel_span,
                    budget,
                    is_markdown,
                    raw_target_query,
                    defined_refs,
                );
                (trimmed, false, true)
            };
        return outcome(out_content, out_truncated, expanded, vec![single_match]);
    }

    // Several hits: build bounded deduplicated section-anchored snippets in document order.
    let matching_region_indices: Vec<usize> = regions
        .iter()
        .enumerate()
        .filter_map(|(idx, r)| (!r.span_range.is_empty()).then_some(idx))
        .collect();
    // Normalize heading labels lazily ONLY for matching regions.
    let matching_sections: Vec<Option<String>> = matching_region_indices
        .iter()
        .map(|&idx| find_section_label_with_parent(&regions, &parents, &mut label_cache, idx))
        .collect();

    // Count matching named sections by region index so duplicate heading names count distinctly.
    let named_section_count = matching_sections.iter().filter(|s| s.is_some()).count();
    let header = if named_section_count > 0 {
        format!(
            "Found {total_matches} matches for {matched_terms} across {named_section_count} section(s):"
        )
    } else {
        format!("Found {total_matches} matches for {matched_terms}:")
    };

    let mut scanner = LineBoundsScanner::new(content, is_markdown);
    let mut excerpts: Vec<FindExcerpt> = Vec::new();
    // Deduplicate by region index (not normalized heading string) so duplicate heading names
    // (e.g. two `## Details` sections) preserve distinct snippets.
    let mut seen_snippets: HashMap<(usize, String, bool), usize> = HashMap::new();
    let mut unseen_terms = found.iter().fold(0u64, |all, hit| all | hit.terms);
    let mut est_snippet_bytes = header.len().saturating_add(1);
    let mut snippets_capped = false;
    'snippet_build: for (m_pos, (&r_idx, section_label)) in matching_region_indices
        .iter()
        .zip(&matching_sections)
        .enumerate()
    {
        let mut last_covered_end = 0usize;
        let mut covering = 0usize;
        for &FindHit { span, terms } in &found[regions[r_idx].span_range.clone()] {
            if span.1 <= last_covered_end {
                excerpts[covering].terms |= terms;
                unseen_terms &= !terms;
                continue;
            }
            if excerpts.len() >= MAX_FIND_RESULT_MATCHES && est_snippet_bytes > budget {
                snippets_capped = true;
                if unseen_terms == 0 {
                    break 'snippet_build;
                }
                if terms & unseen_terms == 0 {
                    continue;
                }
            }
            unseen_terms &= !terms;
            let (snippet, covered_end, is_literal) = make_find_snippet(
                &mut scanner,
                span,
                MAX_FIND_SNIPPET_BYTES,
                is_markdown,
                raw_target(terms),
                defined_refs,
            );
            last_covered_end = last_covered_end.max(covered_end);
            covering = *seen_snippets
                .entry((r_idx, snippet.clone(), is_literal))
                .or_insert(excerpts.len());
            if covering < excerpts.len() {
                excerpts[covering].terms |= terms;
                continue;
            }
            let line = format_find_snippet_line(
                section_label.as_deref(),
                &snippet,
                is_markdown,
                is_literal,
            );
            est_snippet_bytes = est_snippet_bytes.saturating_add(line.len());
            excerpts.push(FindExcerpt {
                section: m_pos,
                snippet,
                line,
                terms,
            });
        }
    }

    // 1) Try returning all unique matching sections in document order in O(R + M),
    //    merging overlapping/cross-section intervals and extending the running end
    //    for every hit whose start falls inside the covered range.
    let mut section_intervals: Vec<(usize, usize, &str)> = Vec::new();
    let mut section_bytes = 0usize;
    let mut sections_fit = true;
    let mut current_interval: Option<(usize, usize, usize)> = None;
    let mut flush_interval = |first_r: usize, last_r: usize, min_end: usize| -> bool {
        let part = region_slice(regions[first_r].start, regions[last_r].end, min_end);
        let sep = if section_intervals.is_empty() { 0 } else { 2 };
        section_bytes = section_bytes.saturating_add(sep + part.len());
        if section_bytes > budget {
            return false;
        }
        section_intervals.push((first_r, last_r, part));
        true
    };
    for (m_pos, &r_idx) in matching_region_indices.iter().enumerate() {
        let region = &regions[r_idx];
        let max_hit_end = found[region.span_range.end - 1].span.1;
        let mut last_r = r_idx;
        if region.is_heading && region.body.is_empty() {
            let has_matching_descendant = matching_region_indices
                .get(m_pos + 1)
                .is_some_and(|&next_r| next_r <= subtree_ends[r_idx]);
            if !has_matching_descendant {
                last_r = subtree_ends[r_idx];
            }
        }
        if regions[last_r].end < max_hit_end {
            last_r = regions
                .partition_point(|r| r.end < max_hit_end)
                .min(regions.len() - 1);
        }
        match current_interval {
            Some((_, ref mut cur_last, ref mut cur_min_end)) if r_idx <= *cur_last => {
                *cur_last = (*cur_last).max(last_r);
                *cur_min_end = (*cur_min_end).max(max_hit_end);
            }
            Some((cur_first, cur_last, cur_min_end)) => {
                if !flush_interval(cur_first, cur_last, cur_min_end) {
                    sections_fit = false;
                    current_interval = None;
                    break;
                }
                current_interval = Some((r_idx, last_r, max_hit_end));
            }
            None => {
                current_interval = Some((r_idx, last_r, max_hit_end));
            }
        }
    }
    if sections_fit {
        if let Some((cur_first, cur_last, cur_min_end)) = current_interval {
            if !flush_interval(cur_first, cur_last, cur_min_end) {
                sections_fit = false;
            }
        }
    }
    let (priority, leads) = excerpt_priority(&excerpts);
    let as_matches = |chosen: &[usize]| -> Vec<super::FindMatch> {
        let mut listed: Vec<usize> = chosen
            .iter()
            .copied()
            .take(MAX_FIND_RESULT_MATCHES)
            .collect();
        listed.sort_unstable();
        listed
            .into_iter()
            .map(|idx| super::FindMatch {
                section: matching_sections[excerpts[idx].section].clone(),
                snippet: excerpts[idx].snippet.clone(),
            })
            .collect()
    };

    if sections_fit {
        if let Some(joined_sections) = join_with_optional_parents(
            section_intervals.iter().copied(),
            section_intervals.len(),
            &regions,
            &parents,
            budget,
            is_markdown,
        ) {
            return outcome(joined_sections, false, true, as_matches(&priority));
        }
    }

    // 2) Try returning all unique matching subblocks in O(blocks + spans) by intersecting
    //    subblock byte ranges against the already-computed global `found` slice.
    let mut block_parts: Vec<(usize, String)> = Vec::new();
    let mut block_bytes = 0usize;
    let mut blocks_fit = true;
    for &r_idx in &matching_region_indices {
        let region = &regions[r_idx];
        let mut part = String::new();
        if !region.heading.is_empty() {
            part.push_str(region.heading);
        }
        let heading_end = region.start + region.heading.len();
        let ranges = if region.body.is_empty() {
            Vec::new()
        } else {
            split_subblock_ranges(region.body, TimestampMode::Detect, is_markdown)
        };
        let mut chosen: Vec<usize> = Vec::new();
        let mut b_idx = 0usize;
        for hit in &found[region.span_range.clone()] {
            let (hs, he) = hit.span;
            if he <= heading_end {
                continue;
            }
            while b_idx < ranges.len() && region.body_start + ranges[b_idx].1 <= hs {
                b_idx += 1;
            }
            if b_idx < ranges.len() {
                let abs_s = region.body_start + ranges[b_idx].0;
                let abs_e = region.body_start + ranges[b_idx].1;
                if hs >= abs_s && he <= abs_e {
                    if chosen.last().copied() != Some(b_idx) {
                        chosen.push(b_idx);
                    }
                    continue;
                }
            }
            blocks_fit = false;
            break;
        }
        if !blocks_fit {
            break;
        }
        if !chosen.is_empty() {
            if !part.is_empty() {
                part.push_str(PART_SEPARATOR);
            }
            let mut prev: Option<usize> = None;
            for &idx in &chosen {
                if let Some(p) = prev {
                    part.push_str(PART_SEPARATOR);
                    if idx > p + 1 {
                        part.push_str("[...]");
                        part.push_str(PART_SEPARATOR);
                    }
                }
                let (bs, be) = ranges[idx];
                part.push_str(&region.body[bs..be]);
                prev = Some(idx);
            }
        }
        if !part.is_empty() {
            let sep = if block_parts.is_empty() { 0 } else { 2 };
            block_bytes = block_bytes.saturating_add(sep + part.len());
            if block_bytes > budget {
                blocks_fit = false;
                break;
            }
            block_parts.push((r_idx, part));
        }
    }
    if blocks_fit && !block_parts.is_empty() {
        if let Some(joined_blocks) = join_with_optional_parents(
            block_parts
                .iter()
                .map(|(r_idx, part)| (*r_idx, *r_idx, part.as_str())),
            block_parts.len(),
            &regions,
            &parents,
            budget,
            is_markdown,
        ) {
            return outcome(joined_blocks, false, true, as_matches(&priority));
        }
    }

    // 3) Snippet fallback bounded by budget with exact total_matches header.
    let total_dedup = excerpts.len();

    if header.len() >= budget {
        let cut = floor_char_boundary(&header, budget);
        return outcome(header[..cut].to_string(), true, false, Vec::new());
    }

    let mut out = header;
    out.push('\n');
    let header_end = out.len();

    let mut truncated = snippets_capped;
    let total_dedup_label = if snippets_capped {
        format!("{total_dedup}+")
    } else {
        total_dedup.to_string()
    };
    let footer_for = |shown: usize| -> String {
        if is_markdown {
            format!(
                "\n_Showing {shown} of {total_dedup_label} snippets ({total_matches} total matches; truncated to {full_budget} bytes)._"
            )
        } else {
            format!(
                "\n[Showing {shown} of {total_dedup_label} snippets ({total_matches} total matches; truncated to {full_budget} bytes)]"
            )
        }
    };

    let mut chosen: Vec<usize> = Vec::new();
    let mut used = header_end;
    for (rank, &idx) in priority.iter().enumerate() {
        let len = excerpts[idx].line.len();
        if used + len > budget {
            truncated = true;
            // A long excerpt for one term leaves room to try the next term's.
            if leads > 1 && rank < leads {
                continue;
            }
            break;
        }
        used += len;
        chosen.push(idx);
    }

    // With several terms, one excerpt for each is worth more than the footer.
    let kept = if leads > 1 { leads } else { 0 };
    let mut footer = String::new();
    if truncated && header_end + footer_for(0).len() <= budget {
        footer = footer_for(chosen.len());
        while used + footer.len() > budget && chosen.len() > kept {
            let Some(idx) = chosen.pop() else {
                break;
            };
            used -= excerpts[idx].line.len();
            footer = footer_for(chosen.len());
        }
        if used + footer.len() > budget {
            footer.clear();
        }
    }
    let matches = as_matches(&chosen);
    chosen.sort_unstable();
    for idx in chosen {
        out.push_str(&excerpts[idx].line);
    }
    out.push_str(&footer);
    outcome(out, truncated, false, matches)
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

pub(crate) fn find_phrase_span(
    text: &str,
    phrase: &str,
    mut accept: impl FnMut(usize, usize) -> bool,
) -> Option<(usize, usize)> {
    if phrase.is_empty() || text.is_empty() {
        return None;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let unsegmented = !phrase.contains('.') && phrase.chars().any(is_unsegmented_script);
    let raw_target = is_raw_target_query(phrase);
    let check_left = !raw_target || phrase.starts_with(word);
    let check_right = !raw_target || phrase.ends_with(word);
    let scan_literal = |haystack: &str, on_hit: &mut dyn FnMut(usize, usize) -> bool| {
        let (folded, ascii) = fold_case_with_ascii(haystack);
        let mut found = None;
        for_each_folded_span_in(haystack, &folded, ascii, phrase, |start, end| {
            let valid = if unsegmented {
                true
            } else {
                let before = &haystack[..start];
                let after = &haystack[end..];
                let dotted_neighbor = (phrase.contains('.') || numbered_version(phrase))
                    && ((phrase.starts_with(|c: char| c.is_ascii_digit())
                        && before.ends_with(['-', '+']))
                        || (check_left
                            && before
                                .strip_suffix(['.', '-'])
                                .is_some_and(|s| s.ends_with(word)))
                        || (check_right
                            && after
                                .strip_prefix(['.', '-'])
                                .is_some_and(|s| s.starts_with(word))));
                (!check_left || !before.ends_with(word))
                    && (!check_right || !after.ends_with(word))
                    && !dotted_neighbor
            };
            if valid && on_hit(start, end) {
                found = Some((start, end));
                FoldedStep::Break
            } else {
                FoldedStep::AdvanceOne
            }
        });
        found
    };

    if !text.contains(['\\', '[', '*', '_', '`']) {
        return scan_literal(text, &mut accept);
    }
    let defined_refs = collect_doc_ref_labels(text);
    let (visible, pieces) = build_markdown_searchable_with_refs(text, defined_refs.as_ref());
    if visible.len() == text.len() {
        return scan_literal(text, &mut accept);
    }
    let mut saw_vis = false;
    let mut mapped_hit = None;
    let mut map_accept = |vs: usize, ve: usize| {
        if let Some((start, end)) = map_visible_span_to_source(&pieces, text, vs, ve) {
            saw_vis = true;
            if accept(start, end) {
                mapped_hit = Some((start, end));
                return true;
            }
        }
        false
    };
    let _ = scan_literal(&visible, &mut map_accept);
    if mapped_hit.is_some() || saw_vis || !is_raw_target_query(phrase) {
        return mapped_hit;
    }
    scan_literal(text, &mut accept)
}

#[cfg(test)]
pub(crate) fn phrase_span(text: &str, phrase: Option<&str>) -> Option<(usize, usize)> {
    phrase_span_for_mode(text, phrase, true)
}

pub(super) fn phrase_span_for_mode(
    text: &str,
    phrase: Option<&str>,
    is_markdown: bool,
) -> Option<(usize, usize)> {
    let defined_refs = is_markdown.then(|| collect_doc_ref_labels(text)).flatten();
    phrase_span_for_mode_with_refs(text, phrase, is_markdown, defined_refs.as_ref())
}

fn phrase_span_for_mode_with_refs(
    text: &str,
    phrase: Option<&str>,
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Option<(usize, usize)> {
    let phrase = phrase?;
    if !is_markdown || !text.contains(['\\', '[', '*', '_', '`']) {
        return literal_span(text, phrase);
    }
    let (visible, pieces) = build_markdown_searchable_with_refs(text, defined_refs);
    if visible.len() == text.len() {
        return literal_span(text, phrase);
    }
    let vis_hit = literal_span(&visible, phrase)
        .and_then(|(vs, ve)| map_visible_span_to_source(&pieces, text, vs, ve));
    if vis_hit.is_some() || !is_raw_target_query(phrase) {
        return vis_hit;
    }
    literal_span(text, phrase)
}

fn literal_span_in(text: &str, folded: &str, ascii: bool, phrase: &str) -> Option<(usize, usize)> {
    let unsegmented = !phrase.contains('.') && phrase.chars().any(is_unsegmented_script);
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let raw_target = is_raw_target_query(phrase);
    let check_left = !raw_target || phrase.starts_with(word);
    let check_right = !raw_target || phrase.ends_with(word);
    let mut found = None;
    for_each_folded_span_in(text, folded, ascii, phrase, |start, end| {
        if unsegmented {
            found = Some((start, end));
            return FoldedStep::Break;
        }
        let before = &text[..start];
        let after = &text[end..];
        let dotted_neighbor = (phrase.contains('.') || numbered_version(phrase))
            && ((phrase.starts_with(|c: char| c.is_ascii_digit()) && before.ends_with(['-', '+']))
                || (check_left
                    && before
                        .strip_suffix(['.', '-'])
                        .is_some_and(|s| s.ends_with(word)))
                || (check_right
                    && after
                        .strip_prefix(['.', '-'])
                        .is_some_and(|s| s.starts_with(word))));
        if (!check_left || !before.ends_with(word))
            && (!check_right || !after.starts_with(word))
            && !dotted_neighbor
        {
            found = Some((start, end));
            FoldedStep::Break
        } else {
            FoldedStep::AdvanceOne
        }
    });
    found
}

pub(super) fn literal_span(text: &str, phrase: &str) -> Option<(usize, usize)> {
    if phrase.is_empty() || text.is_empty() {
        return None;
    }
    let (folded, ascii) = fold_case_with_ascii(text);
    literal_span_in(text, &folded, ascii, phrase)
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

fn excerpt_hit(
    text: &str,
    phrase: Option<&str>,
    index: &QueryTermIndex<'_>,
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Option<(usize, usize)> {
    phrase_span_for_mode_with_refs(text, phrase, is_markdown, defined_refs)
        .or_else(|| {
            phrase
                .filter(|p| p.contains(' '))?
                .split_whitespace()
                .map(|t| t.trim_matches('"'))
                .filter(|t| atomic_identifier(t) || is_raw_target_query(t))
                .find_map(|t| {
                    phrase_span_for_mode_with_refs(text, Some(t), is_markdown, defined_refs)
                })
        })
        .or_else(|| first_hit(text, index))
}

fn matching_excerpt_with_index(
    block: &str,
    index: &QueryTermIndex<'_>,
    budget: usize,
    markdown: bool,
    phrase: Option<&str>,
    defined_refs: Option<&HashSet<String>>,
) -> String {
    let Some((hit, hit_end)) = excerpt_hit(block, phrase, index, markdown, defined_refs) else {
        return truncate_for_mode(block, budget, markdown).0;
    };
    if hit_end - hit > budget {
        if markdown && !phrase.is_some_and(is_raw_target_query) {
            if let Some(excerpt) =
                visible_markdown_hit_excerpt(block, (hit, hit_end), budget, "", false, defined_refs)
            {
                return excerpt;
            }
        }
        return block[hit..hit + floor_char_boundary(&block[hit..hit_end], budget)].to_owned();
    }
    if let Some(fence) = markdown.then(|| open_fence_info_at(block, hit)).flatten() {
        if hit >= fence.open_line_end {
            let line_start = block[..hit]
                .rfind('\n')
                .map_or(fence.open_line_end, |i| i + 1);
            let tail = block[hit_end..].split('\n').next().unwrap_or_default();
            let line_slice = &block[line_start..hit_end + tail.len()];
            let (full_open, delimiter) = standalone_fence_lines(&fence, line_slice);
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
                let excerpt = format!("{opening}{}\n{cue}{delimiter}", &block[left..right]);
                if excerpt_hit(
                    &excerpt[opening.len()..],
                    phrase,
                    index,
                    markdown,
                    defined_refs,
                )
                .is_some()
                    && open_fence_at(&excerpt, excerpt.len()).is_none()
                {
                    return excerpt;
                }
                let minimal = format!("{opening}{}\n{cue}{delimiter}", &block[hit..hit_end]);
                if open_fence_at(&minimal, minimal.len()).is_none() {
                    return minimal;
                }
            }
            return block[hit..hit + floor_char_boundary(&block[hit..hit_end], budget)].to_owned();
        }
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
        if excerpt_hit(&excerpt, phrase, index, markdown, defined_refs).is_some() {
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
fn grammar_start(body: &str, terms: &[String]) -> Option<usize> {
    let generic = terms.iter().any(|term| grammar_term(term));
    cmark::code_block_ranges_in_slice(body)
        .into_iter()
        .find_map(|span| {
            let tag = span.lang.split_whitespace().next()?;
            (span.is_closed()
                && is_grammar_tag(tag)
                && (generic || terms.iter().any(|term| tag.eq_ignore_ascii_case(term))))
            .then_some(span.range.start)
        })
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

fn block_scores(
    blocks: &[Cow<'_, str>],
    index: &QueryTermIndex<'_>,
    phrase: Option<&str>,
    literals: &[String],
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Vec<f64> {
    let mut scores =
        bm25_scores_with_terms(blocks.iter().map(|s| ("", s.as_ref())), index, false).0;
    prioritize_matches(&mut scores, phrase, literals, |i, p| {
        phrase_span_for_mode_with_refs(blocks[i].as_ref(), Some(p), is_markdown, defined_refs)
            .is_some()
    });
    scores
}

fn compress_blocks(
    body: &str,
    fq: &FocusQuery<'_>,
    markdown: bool,
    max_bytes: usize,
    heading: &str,
    timestamps: TimestampMode,
    defined_refs: Option<&HashSet<String>>,
) -> Option<String> {
    let query_terms = fq.terms;
    let query = fq.raw;
    let index = &fq.index;
    let phrase = fq.block_phrase.as_deref();
    let literals = fq.literals.as_slice();
    let ranges = split_subblock_ranges(body, timestamps, markdown);
    let mut blocks = subblock_text(body, &ranges);
    let mut scores = block_scores(&blocks, index, phrase, literals, markdown, defined_refs);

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
    if markdown
        && !heading.is_empty()
        && literals.is_empty()
        && query_terms
            .iter()
            .any(|t| grammar_term(t) || is_grammar_tag(t))
    {
        if let Some(start) = grammar_start(body, query_terms).filter(|_| {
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
                    if (signature || dt == Some(first)) && top >= first + 2 {
                        let sep = if top == first + 2 {
                            PART_SEPARATOR
                        } else {
                            gap
                        };
                        let room = available.saturating_sub(
                            opening.len() + PART_SEPARATOR.len() + sep.len() + end - start,
                        );
                        if let Some(body) = definition_excerpt(&blocks[first + 1], room) {
                            let intro = format!("{opening}{PART_SEPARATOR}{body}");
                            let excerpt = matching_excerpt_with_index(
                                &blocks[top],
                                index,
                                available - intro.len() - sep.len(),
                                markdown,
                                phrase,
                                defined_refs,
                            );
                            return Some(format!("{intro}{sep}{excerpt}{trailing}"));
                        }
                    }
                    let length = opening.find(". ").map_or(opening.len(), |i| i + 1);
                    if (top != 0 || end > max_bytes) && length <= allowance {
                        let intro = &opening[..length];
                        let intro_end = first + 1;
                        let sep = if top == intro_end {
                            PART_SEPARATOR
                        } else {
                            gap
                        };
                        let excerpt = matching_excerpt_with_index(
                            &blocks[top],
                            index,
                            available - intro.len() - sep.len(),
                            markdown,
                            phrase,
                            defined_refs,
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
                    let hit = excerpt_hit(&blocks[index_id], phrase, index, markdown, defined_refs);
                    let keep_marker = limit > 0 && hit.is_none_or(|(a, b)| b - a <= limit);
                    let mut excerpt = matching_excerpt_with_index(
                        &blocks[index_id],
                        index,
                        if keep_marker { limit } else { max_bytes },
                        markdown,
                        phrase,
                        defined_refs,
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
    let mut parts: Vec<&str> = Vec::with_capacity(chosen.len() * 2);
    let mut prev: Option<usize> = None;
    for &idx in chosen {
        if prev.is_some_and(|p| idx > p + 1) {
            parts.push("[...]");
        }
        parts.push(blocks[idx].as_ref());
        prev = Some(idx);
    }
    if mark_tail && prev.is_some_and(|i| i + 1 < blocks.len()) {
        parts.push("[...]");
    }
    parts.join(PART_SEPARATOR)
}

fn slice_comment_ranges(
    comments: &[std::ops::Range<usize>],
    start: usize,
    end: usize,
) -> Vec<std::ops::Range<usize>> {
    if comments.is_empty() || start >= end {
        return Vec::new();
    }
    let first = comments.partition_point(|c| c.end <= start);
    comments[first..]
        .iter()
        .take_while(|c| c.start < end)
        .filter_map(|c| {
            let cs = c.start.max(start) - start;
            let ce = c.end.min(end) - start;
            (cs < ce).then_some(cs..ce)
        })
        .collect()
}

fn split_sections(markdown: &str) -> (Cow<'_, str>, Vec<SectionBlock<'_>>) {
    let (boundaries, comments) = heading_boundaries_with_comments(markdown);
    let mut headings = boundaries.into_iter().peekable();
    let preamble_end = headings
        .peek()
        .map_or(markdown.len(), |heading| heading.start);
    let mut sections = Vec::new();
    while let Some(heading) = headings.next() {
        let end = headings.peek().map_or(markdown.len(), |next| next.start);
        let display = if heading.setext {
            let label = heading
                .label
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(" ");
            Cow::Owned(format!("{} {label}", "#".repeat(heading.level.into())))
        } else {
            heading.source
        };
        let local_comments = slice_comment_ranges(&comments, heading.end, end);
        sections.push(SectionBlock {
            heading: display,
            level: heading.level,
            body: section_text_with_comments(&markdown[heading.end..end], &local_comments),
            start: heading.start,
        });
    }
    let pre_comments = slice_comment_ranges(&comments, 0, preamble_end);
    (
        section_text_with_comments(&markdown[..preamble_end], &pre_comments),
        sections,
    )
}

fn section_text_with_comments<'a>(
    text: &'a str,
    comments: &[std::ops::Range<usize>],
) -> Cow<'a, str> {
    if comments.is_empty() && !text.contains('\r') {
        let mut start = 0usize;
        for line in text.split('\n') {
            if !line.trim().is_empty() {
                return Cow::Borrowed(text[start..].trim_end());
            }
            start += line.len() + 1;
        }
        return Cow::Borrowed("");
    }
    let stripped = cmark::strip_ranges(text, comments);
    let lines: Vec<&str> = stripped
        .lines()
        .skip_while(|l| l.trim().is_empty())
        .collect();
    Cow::Owned(lines.join("\n").trim_end().to_string())
}

pub(crate) struct HeadingBoundary<'a> {
    pub start: usize,
    end: usize,
    pub level: u8,
    pub label: Cow<'a, str>,
    source: Cow<'a, str>,
    setext: bool,
}

pub(crate) fn heading_boundaries(markdown: &str) -> impl Iterator<Item = HeadingBoundary<'_>> {
    heading_boundaries_with_comments(markdown).0.into_iter()
}

fn heading_boundaries_with_comments(
    markdown: &str,
) -> (Vec<HeadingBoundary<'_>>, Vec<std::ops::Range<usize>>) {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    let fm_end = cmark::frontmatter_end(markdown);
    let body = &markdown[fm_end..];
    let comments = cmark::html_comment_ranges(markdown);
    let bytes = markdown.as_bytes();
    let mut out: Vec<HeadingBoundary<'_>> = Vec::new();
    let mut container_depth = 0usize;
    let mut c_idx = 0usize;

    for (ev, range) in Parser::new_ext(body, cmark::options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::BlockQuote(_) | Tag::List(_) | Tag::Item) => container_depth += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item) => {
                container_depth = container_depth.saturating_sub(1);
            }
            Event::Start(Tag::Heading { level, .. }) if container_depth == 0 => {
                let abs_start = fm_end + range.start;
                let start = cmark::line_start_at(markdown, abs_start);
                if out.last().is_some_and(|prev| start < prev.end) {
                    continue;
                }
                while c_idx < comments.len() && comments[c_idx].end <= start {
                    c_idx += 1;
                }
                if comments.get(c_idx).is_some_and(|c| start >= c.start) {
                    continue;
                }
                let mut end = fm_end + range.end;
                if bytes.get(end) == Some(&b'\r') {
                    end += 1;
                }
                if bytes.get(end) == Some(&b'\n') {
                    end += 1;
                }
                let raw_no_nl = markdown[start..end].trim_end_matches(['\r', '\n']);
                let raw_end = start + raw_no_nl.len();
                let mut local_comments = Vec::new();
                let mut j = c_idx;
                while let Some(c) = comments.get(j).filter(|c| c.start < end) {
                    let cs = c.start.max(start) - start;
                    let ce = c.end.min(raw_end).saturating_sub(start);
                    if cs < ce {
                        local_comments.push(cs..ce);
                    }
                    j += 1;
                }
                let has_comment = !local_comments.is_empty();
                let visible = cmark::strip_ranges(raw_no_nl, &local_comments);
                let lvl = level as u8;
                let trimmed_block = visible.trim_start_matches(' ');
                let is_atx = !visible.contains(['\n', '\r'])
                    && visible.len() - trimmed_block.len() <= 3
                    && trimmed_block.starts_with('#');
                let (label, source, setext) = if is_atx {
                    let Some((_, raw_label)) = atx_heading_label(trimmed_block) else {
                        continue;
                    };
                    if has_comment {
                        let collapsed = raw_label.split_whitespace().collect::<Vec<_>>().join(" ");
                        let src = format!("{} {collapsed}", "#".repeat(lvl.into()));
                        (Cow::Owned(collapsed), Cow::Owned(src), false)
                    } else {
                        let raw_block = raw_no_nl.trim_start_matches(' ');
                        let (_, lbl) = atx_heading_label(raw_block).unwrap_or((lvl, ""));
                        (Cow::Borrowed(lbl), Cow::Borrowed(raw_block), false)
                    }
                } else {
                    let text_part = visible
                        .rsplit_once(['\n', '\r'])
                        .map_or(visible.as_ref(), |(head, _)| head)
                        .trim();
                    if text_part
                        .strip_prefix('|')
                        .or_else(|| text_part.strip_suffix('|'))
                        .is_some_and(|row| row.contains('|'))
                    {
                        continue;
                    }
                    let label = if has_comment {
                        Cow::Owned(text_part.split_whitespace().collect::<Vec<_>>().join(" "))
                    } else {
                        Cow::Borrowed(
                            raw_no_nl
                                .rsplit_once(['\n', '\r'])
                                .map_or(raw_no_nl, |(head, _)| head)
                                .trim(),
                        )
                    };
                    (label, Cow::Borrowed(""), true)
                };
                out.push(HeadingBoundary {
                    start,
                    end,
                    level: lvl,
                    label,
                    source,
                    setext,
                });
            }
            _ => {}
        }
    }
    (out, comments)
}

fn atx_heading_label(block: &str) -> Option<(u8, &str)> {
    if let Some((level, _, label)) = split_atx_heading(block) {
        let prefix = label.trim_end_matches('#');
        let label = if prefix.is_empty() || prefix.ends_with([' ', '\t']) {
            prefix.trim_end()
        } else {
            label
        };
        Some((level, label))
    } else {
        is_empty_atx_heading(block).then(|| (block.trim_end().len() as u8, ""))
    }
}

#[derive(Clone, Copy)]
enum TimestampMode {
    Disabled,
    Detect,
    Captions,
}

fn split_subblock_ranges(
    body: &str,
    timestamps: TimestampMode,
    is_markdown: bool,
) -> Vec<(usize, usize)> {
    let timestamp = |line: &str| {
        line.strip_prefix('[')
            .and_then(|s| s.split_once("] "))
            .and_then(|(time, _)| time.split_once(':'))
            .is_some_and(|(m, s)| {
                m.len() >= 2
                    && s.len() == 2
                    && m.bytes().chain(s.bytes()).all(|b| b.is_ascii_digit())
                    && s.as_bytes()[0] < b'6'
            })
    };
    let mut cues = 0;
    let transcript = matches!(timestamps, TimestampMode::Captions)
        || matches!(timestamps, TimestampMode::Detect)
            && body.lines().filter(|l| !l.trim().is_empty()).all(|l| {
                cues += 1;
                timestamp(l)
            })
            && cues >= 2;
    let code_blocks = if is_markdown {
        cmark::code_block_ranges_in_slice(body)
    } else {
        Vec::new()
    };
    let mut ranges = Vec::new();
    let mut cur: Option<(usize, usize, bool)> = None;
    let flush = |cur: &mut Option<(usize, usize, bool)>, ranges: &mut Vec<(usize, usize)>| {
        if let Some((s, e, is_indented_code)) = cur.take() {
            let slice = &body[s..e];
            let trimmed_start = if is_indented_code {
                slice.trim_start_matches(['\r', '\n'])
            } else {
                slice.trim_start()
            };
            let lead = slice.len() - trimmed_start.len();
            let trimmed = trimmed_start.trim_end();
            if !trimmed.is_empty() {
                let ts = s + lead;
                ranges.push((ts, ts + trimmed.len()));
            }
        }
    };
    let push_line = |cur: &mut Option<(usize, usize, bool)>,
                     start: usize,
                     end: usize,
                     indented: bool| match cur {
        Some((_, ref mut cur_end, _)) => *cur_end = end,
        None => *cur = Some((start, end, indented)),
    };

    let mut offset = 0usize;
    for raw_line in body.split_inclusive('\n') {
        let line = raw_line
            .strip_suffix('\n')
            .map_or(raw_line, |l| l.strip_suffix('\r').unwrap_or(l));
        let line_start = offset;
        let line_end = offset + line.len();
        offset += raw_line.len();
        let span = is_markdown
            .then(|| cmark::code_block_at(&code_blocks, line_start))
            .flatten();
        if let Some(span) = span {
            if span.is_fenced {
                if line_start == span.open_line_start {
                    flush(&mut cur, &mut ranges);
                }
                push_line(&mut cur, line_start, line_end, false);
                if span.is_closed() && line_start == span.close_line_start {
                    flush(&mut cur, &mut ranges);
                }
            } else {
                push_line(&mut cur, line_start, line_end, true);
            }
        } else if line.trim().is_empty() {
            flush(&mut cur, &mut ranges);
        } else {
            if transcript && timestamp(line) {
                flush(&mut cur, &mut ranges);
            }
            push_line(&mut cur, line_start, line_end, false);
        }
    }
    flush(&mut cur, &mut ranges);
    ranges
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
        .map(|&(s, e)| {
            let slice = &body[s..e];
            if slice.contains('\r') {
                Cow::Owned(slice.lines().collect::<Vec<_>>().join("\n"))
            } else {
                Cow::Borrowed(slice)
            }
        })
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
    if bytes.len() > 5 && term.ends_with("cked") {
        return Stemmed::Slice(&term[..bytes.len() - 3]);
    }
    if bytes.len() > 6 && term.ends_with("cking") {
        return Stemmed::Slice(&term[..bytes.len() - 4]);
    }
    if bytes.len() > 4 && term.ends_with("ies") {
        return Stemmed::Ies(&term[..bytes.len() - 3]);
    }
    fn undouble(base: &str) -> &str {
        let b = base.as_bytes();
        if b.len() >= 3
            && b[b.len() - 1] == b[b.len() - 2]
            && !matches!(
                b[b.len() - 1],
                b'a' | b'e' | b'i' | b'o' | b'u' | b'l' | b's' | b'z'
            )
        {
            &base[..b.len() - 1]
        } else {
            base
        }
    }
    if bytes.len() > 5 && term.ends_with("ing") {
        return Stemmed::Slice(undouble(&term[..bytes.len() - 3]));
    }
    if bytes.len() > 4 && term.ends_with("ed") {
        return Stemmed::Slice(undouble(&term[..bytes.len() - 2]));
    }
    if bytes.len() > 4 && term.ends_with("es") {
        let stem = &term[..bytes.len() - 2];
        if stem.ends_with("ss")
            || stem.ends_with("ch")
            || stem.ends_with("sh")
            || matches!(stem.as_bytes().last(), Some(b'x' | b'z' | b'o'))
        {
            return Stemmed::Slice(stem);
        }
    }
    if bytes.len() > 3
        && bytes[bytes.len() - 1] == b's'
        && !matches!(bytes[bytes.len() - 2], b's' | b'u' | b'i')
    {
        return Stemmed::Slice(&term[..bytes.len() - 1]);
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

fn emit_lowercased(
    start: usize,
    end: usize,
    slice: &str,
    lower_buf: &mut String,
    emit: &mut impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    if slice.is_ascii() {
        if !slice.bytes().any(|b| b.is_ascii_uppercase()) {
            return emit(start, end, slice);
        }
        lower_buf.clear();
        lower_buf.reserve(slice.len());
        for b in slice.bytes() {
            lower_buf.push(b.to_ascii_lowercase() as char);
        }
        return emit(start, end, lower_buf.as_str());
    }
    if !slice.chars().any(char::is_uppercase) {
        return emit(start, end, slice);
    }
    lower_buf.clear();
    lower_buf.reserve(slice.len());
    for ch in slice.chars() {
        for lc in ch.to_lowercase() {
            lower_buf.push(lc);
        }
    }
    emit(start, end, lower_buf.as_str())
}

fn scan_term_spans(
    text: &str,
    query: bool,
    mut emit: impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut lower_buf = String::new();
    // Canonical dates participate in ranking only. Preserve original byte
    // spans for snippets and keep --find and quoted literals exact.
    let mut offset = 0;
    if text
        .as_bytes()
        .windows(4)
        .any(|w| w.iter().all(u8::is_ascii_digit))
    {
        for (span, key) in super::edition::dates(text) {
            scan_words(
                &text[offset..span.start],
                offset,
                query,
                &mut lower_buf,
                &mut emit,
            )?;
            emit(span.start, span.end, &key)?;
            offset = span.end;
        }
    }
    scan_words(&text[offset..], offset, query, &mut lower_buf, &mut emit)
}

fn scan_words(
    text: &str,
    offset: usize,
    query: bool,
    lower_buf: &mut String,
    emit: &mut impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut start = None;
    if text.is_ascii() {
        for (index, &b) in text.as_bytes().iter().enumerate() {
            if b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'-' | b'.' | b':' | b'/' | b'+' | b'=')
            {
                start.get_or_insert(index);
            } else if let Some(begin) = start.take() {
                emit_identifier_tokens(
                    &text[begin..index],
                    offset + begin,
                    query,
                    lower_buf,
                    emit,
                )?;
            }
        }
    } else {
        for (index, ch) in text.char_indices() {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '+' | '=') {
                start.get_or_insert(index);
            } else if let Some(begin) = start.take() {
                emit_identifier_tokens(
                    &text[begin..index],
                    offset + begin,
                    query,
                    lower_buf,
                    emit,
                )?;
            }
        }
    }
    if let Some(begin) = start {
        emit_identifier_tokens(&text[begin..], offset + begin, query, lower_buf, emit)?;
    }
    ControlFlow::Continue(())
}

fn emit_identifier_tokens(
    raw: &str,
    offset: usize,
    query: bool,
    lower_buf: &mut String,
    emit: &mut impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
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
    if !query || !identifier.chars().all(is_unsegmented_script) {
        emit_lowercased(
            offset,
            offset + identifier.len(),
            identifier,
            lower_buf,
            emit,
        )?;
    }

    // A version is one anchor. Giving v3.1 partial credit for v3.2 would
    // put a known different edition ahead of a link with no edition label.
    if identifier.contains('.') && numbered_version(identifier) {
        return ControlFlow::Continue(());
    }
    // Keep dotted components intact even when all of their numeric parts
    // are too short to index independently.
    if identifier.contains('.') && identifier.contains(['/', '=', ':']) {
        let mut start = offset;
        for component in identifier.split(['/', '=', ':']) {
            if component.contains('.') && component.chars().any(char::is_alphanumeric) {
                emit_lowercased(start, start + component.len(), component, lower_buf, emit)?;
            }
            start += component.len() + 1;
        }
    }
    // Every connector is one ASCII byte. Emit the original range before normalizing.
    let mut segment_start = offset;
    for segment in identifier.split(|ch: char| !ch.is_alphanumeric()) {
        if segment.len() >= 2
            && segment.len() < identifier.len()
            && (!query || !segment.chars().all(is_unsegmented_script))
        {
            emit_lowercased(
                segment_start,
                segment_start + segment.len(),
                segment,
                lower_buf,
                emit,
            )?;
        }
        let mut start = 0;
        let mut previous = None;
        for (index, ch) in segment.char_indices() {
            if ch.is_uppercase() && previous.is_some_and(char::is_lowercase) {
                emit_word_part(segment, start, index, segment_start, query, lower_buf, emit)?;
                start = index;
            }
            previous = Some(ch);
        }
        emit_word_part(
            segment,
            start,
            segment.len(),
            segment_start,
            query,
            lower_buf,
            emit,
        )?;
        segment_start += segment.len() + 1;
    }
    ControlFlow::Continue(())
}

#[allow(clippy::too_many_arguments)]
fn emit_word_part(
    segment: &str,
    start: usize,
    end: usize,
    offset: usize,
    query: bool,
    lower_buf: &mut String,
    emit: &mut impl FnMut(usize, usize, &str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let part = &segment[start..end];
    if part.len() >= 2
        && part.len() < segment.len()
        && (!query || !part.chars().all(is_unsegmented_script))
    {
        emit_lowercased(offset + start, offset + end, part, lower_buf, emit)?;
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
                emit_lowercased(run_offset, run_offset + run.len(), run, lower_buf, emit)?;
            }
            continue;
        }
        if query {
            if run.chars().take(MAX_UNSEGMENTED_TERM_CHARS + 1).count()
                <= MAX_UNSEGMENTED_TERM_CHARS
            {
                emit(run_offset, run_offset + run.len(), run)?;
            } else {
                let mut indices = run.char_indices();
                let mut previous = indices.next().unwrap().0;
                for (index, ch) in indices {
                    let end = index + ch.len_utf8();
                    emit(run_offset + previous, run_offset + end, &run[previous..end])?;
                    previous = index;
                }
            }
            continue;
        }
        if run.len() != part.len() {
            emit(run_offset, run_offset + run.len(), run)?;
        }
        for (index, _) in run.char_indices() {
            for (relative, ch) in run[index..].char_indices().take(MAX_UNSEGMENTED_TERM_CHARS) {
                let end = index + relative + ch.len_utf8();
                if end - index < run.len() {
                    emit(run_offset + index, run_offset + end, &run[index..end])?;
                }
            }
        }
    }
    ControlFlow::Continue(())
}

fn is_unsegmented_script(ch: char) -> bool {
    matches!(ch, '\u{1100}'..='\u{11ff}' | '\u{3041}'..='\u{30ff}'
        | '\u{3131}'..='\u{318e}' | '\u{31f0}'..='\u{31ff}'
        | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{a960}'..='\u{a97f}' | '\u{ac00}'..='\u{d7ff}'
        | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9d}'
        | '\u{20000}'..='\u{2fa1f}' | '\u{30000}'..='\u{323af}')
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

#[test]
fn bare_version_in_a_query_matches_only_its_own_label() {
    let terms = ["pool".to_string(), "3.2".to_string()];
    let index = QueryTermIndex::new(&terms);
    let version = index.lookup("3.2");
    assert_eq!(version, Some(1));
    assert_eq!(index.lookup("v3.2"), version);
    for other in [
        "v3.1", "v3.20", "v13.2", "v3.2.1", "3.2.1", "v3", "3", "vpool",
    ] {
        assert_eq!(index.lookup(other), None, "{other}");
    }

    // An explicit label stays exact. A dotted name is not a version.
    let terms = ["v3.2".to_string(), "node.js".to_string()];
    let index = QueryTermIndex::new(&terms);
    assert_eq!(index.lookup("v3.2"), Some(0));
    for other in ["3.2", "vv3.2", "vnode.js"] {
        assert_eq!(index.lookup(other), None, "{other}");
    }

    // Naming the release both ways counts it once.
    let terms = ["3.2".to_string(), "v3.2".to_string()];
    let index = QueryTermIndex::new(&terms);
    assert_eq!(index.lookup("3.2"), index.lookup("v3.2"));
    assert_eq!(index.weights.len(), 1);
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

#[test]
fn sparse_scores_scale_with_actual_matches() {
    let terms: Vec<_> = (0..5000).map(|i| format!("term{i}")).collect();
    let mut blocks = vec![String::from("other"); 50000];
    blocks[49999] = terms[4999].clone();
    let scores = bm25_block_scores(&blocks, &terms);
    assert_eq!(scores.iter().filter(|&&v| v > 0.).count(), 1);
    assert!(scores[49999] > 0.);
    let sections: Vec<_> = blocks
        .iter()
        .map(|heading| SectionBlock {
            heading: Cow::Borrowed(heading),
            level: 1,
            body: Cow::Borrowed(""),
            start: 0,
        })
        .collect();
    let index = QueryTermIndex::new(&terms);
    let (boosted, term_sets) = bm25_scores_with_terms(
        sections
            .iter()
            .zip(&blocks)
            .map(|(s, heading)| (heading.as_str(), s.body.as_ref())),
        &index,
        true,
    );
    assert_eq!(boosted[49999], scores[49999] * 1.6);
    assert_eq!(term_sets[49999], vec![4999]);
}

#[test]
fn heading_destinations_are_not_focus_hits() {
    for budget in [32, 500] {
        assert!(focused_projection(
            "# [Title](https://example.org/needle)\n\nordinary words",
            "needle",
            budget,
            true
        )
        .is_none());
    }
}

#[test]
fn focus_keeps_empty_page_headings_only_with_selected_children() {
    let input = format!("## Page 1\n\n### Background\n\n{}\n\n## Page 2\n\n### Results\n\nBLEU improved.\n\n## Page 3\n\n### Appendix\n\n{}", "history ".repeat(200), "extra ".repeat(200));
    let (text, _) = focus_document(&input, "BLEU", 300, true);
    assert!(text.contains("## Page 2\n\n### Results"), "{text}");
    assert!(
        !text.contains("## Page 1") && !text.contains("## Page 3"),
        "{text}"
    );
}

#[test]
fn compressed_and_fallback_focus_keep_page_attribution() {
    let input = format!(
        "## Page 1\n\n### Background\n\n{}\n\n## Page 2\n\n### Results\n\nBLEU improved.\n\n{}",
        "history ".repeat(200),
        "extra ".repeat(200)
    );
    for budget in [660, 180] {
        let (text, truncated) = focus_document(&input, "BLEU", budget, true);
        assert!(
            truncated
                && text.len() <= budget
                && text.contains("## Page 2\n\n### Results\n\nBLEU improved."),
            "{text}"
        );
    }
}

#[test]
fn focus_code_finds_late_identifiers_and_merges_overlapping_windows() {
    let mut md = String::from("# mutex.rs\n\n````rust\n");
    for n in 1..=900 {
        if matches!(n, 700 | 710 | 800) {
            md.push_str("pub fn clear_poison() {}\n");
        } else {
            md.push_str(&format!("// poison λ {n}\n"));
        }
    }
    md.push_str("````");
    let (text, truncated) = focus_document(&md, "clear_poison", 1600, true);
    assert!(truncated && text.len() <= 1600);
    assert!(text.starts_with("# mutex.rs\n\n````rust\n// ... lines 1..684 ...\n"));
    assert_eq!(text.matches("pub fn clear_poison").count(), 3);
    assert_eq!(text.matches("// poison λ 705\n").count(), 1);
    assert!(text.contains("// poison λ 725\n// ... lines 726..784 ...\n// poison λ 785"));
    assert!(text.ends_with("// poison λ 815\n[... truncated]\n````"));
    for budget in [80, 125, 500] {
        let (text, _) = focus_document(&md, "clear_poison", budget, true);
        assert!(text.len() <= budget && text.contains("pub fn clear_poison"));
        assert!(open_fence_at(&text, text.len()).is_none());
    }
}

#[test]
fn focus_projection_distinguishes_omissions_from_resumable_prefixes() {
    use super::{apply_projection_or_slice, ExtractOptions};
    let md = format!(
        "## Background\n\n{}\n\n## Repair\n\nRestore state.\n\n## Appendix\n\nUnrelated paragraph.",
        "filler ".repeat(100)
    );
    let mut options = ExtractOptions {
        focus: Some("restore".into()),
        max_bytes: Some(300),
        ..Default::default()
    };
    let hit = apply_projection_or_slice(&md, &options);
    assert!(!hit.truncated && hit.next_offset.is_none());
    assert!(hit.content.contains("Restore state."));
    assert!(hit
        .content
        .contains("Collapsed sections: Background | Appendix"));
    assert!(!hit.content.contains("Unrelated paragraph."));
    options.focus = Some("absent".into());
    for input in [md, format!("```rust\n{}```", "let n = 42;\n".repeat(100))] {
        let miss = apply_projection_or_slice(&input, &options);
        let prefix = apply_projection_or_slice(
            &input,
            &ExtractOptions {
                focus: None,
                ..options.clone()
            },
        );
        assert!(miss.truncated && miss.next_offset.is_some());
        assert!(miss.warning.unwrap().contains("matched no sections"));
        let stub = apply_projection_or_slice(
            &input,
            &ExtractOptions {
                condense_focus_misses: true,
                ..options.clone()
            },
        );
        assert_eq!(stub.content, "[No focus matches]");
        assert!(stub.next_offset.is_none() && stub.warning.is_none());
        assert_eq!(miss.content, prefix.content);
        assert_eq!(miss.next_offset, prefix.next_offset);
    }
}

#[test]
fn focus_windows_oversized_code_between_prose_and_headings() {
    let body = format!(
        "First paragraph.\n~~~rust\n{}pub fn clear_poison() {{}}\n{}~~~\nLast paragraph.",
        "let x = 0;\n".repeat(700),
        "let y = 1;\n".repeat(200)
    );
    for input in [
        body.clone(),
        format!("# Guide\n\n## Source\n\n{body}\n\n## More\n\nAppendix."),
    ] {
        let (text, _) = focus_document(&input, "clear_poison", 650, true);
        assert!(
            text.len() <= 650 && text.contains("pub fn clear_poison"),
            "{text}"
        );
        assert!(text.contains("~~~rust\n// ... lines"));
        assert!(open_fence_at(&text, text.len()).is_none());
    }
    let code = "~~~\nvery long previous line\nneedle\n~~~";
    let terms = tokenize_query_terms("needle");
    let index = QueryTermIndex::new(&terms);
    assert_eq!(
        focus_code(code, "needle", &index, 21).as_deref(),
        Some("~~~\n// ...\nneedle\n~~~")
    );
    assert!(focus_code(code, "needle", &index, 20).is_none());
}

#[test]
fn focus_repairs_unclosed_fences_before_collapsed_sections() {
    for fence in ["```", "~~~"] {
        let md = format!(
            "## Background\n\n{}\n\n## Target\n\n{fence}rust\nneedle",
            "x ".repeat(200)
        );
        let (text, _) = focused_projection(&md, "needle", 200, true).unwrap();
        assert!(
            text.contains(&format!("needle\n{fence}\n\n<!-- Collapsed sections:")),
            "{text}"
        );
        assert!(fits_safely(&text, 200, true));
    }
}
#[test]
fn focus_skips_long_hits_and_tracks_relevant_omissions() {
    let code = format!(
        "# main.rs\n\n```rust\n{}needle {}\nneedle short\n{}\nneedle last\n```",
        "x\n".repeat(150),
        "a".repeat(400),
        "b".repeat(500)
    );
    let (text, _) = focused_projection(&code, "needle", 150, true).unwrap();
    assert!(
        text.contains("needle short") && text.contains("needle last"),
        "{text}"
    );
    assert!(focused_projection(
        &code
            .replace("needle short", "short")
            .replace("needle last", "last"),
        "needle",
        150,
        true
    )
    .unwrap()
    .0
    .contains("needle"));
    let preamble = format!("needle {}\n\n## Section\n\nneedle", "x ".repeat(200));
    assert!(
        focused_projection(&preamble, "needle", 150, true)
            .unwrap()
            .1
    );
    let parent = format!(
        "## Unrelated\n\n{}\n\n## Needle\n\n### Child\n\nOther",
        "x ".repeat(200)
    );
    assert!(focused_projection(&parent, "needle", 150, true)
        .unwrap()
        .0
        .starts_with("## Needle"));
    let brackets = "[".repeat(100000);
    assert_eq!(markdown_visible_text_cow(&brackets), brackets);
}

#[test]
fn oversized_matches_keep_late_unicode_and_compound_terms() {
    let md = format!(
        "# Overview\n\n![logo](logo)\n\n## Details\n\n{}雪山{}\n\n- spare",
        "説明".repeat(600),
        "本文".repeat(600)
    );
    for budget in [20, 80, 800] {
        let (text, _) = focus_document(&md, "雪山", budget, true);
        assert!(text.len() <= budget && text.contains("雪山"), "{text}");
    }
    let blocks = vec!["markdown tokens ".repeat(8), "X-Markdown-Tokens: 20".into()];
    let scores = bm25_block_scores(&blocks, &tokenize_query_terms("x-markdown-tokens"));
    assert!(scores[1] > scores[0]);
}

#[test]
fn declarations_keep_contiguous_docs_and_attributes_up_to_48_lines() {
    let md = format!(
        "```rust\n{}/// earliest\n{}/// repair();\n#[inline]\npub fn repair() {{}}\n```",
        "let x = 0;\n".repeat(150),
        "/// example\n".repeat(40)
    );
    let (text, _) = focus_document(&md, "repair", 600, true);
    assert!(
        text.contains("/// earliest") && text.contains("#[inline]"),
        "{text}"
    );
    assert!(fits_safely(&text, 600, true));
}

#[test]
fn phrases_and_identifiers_beat_scattered_words_in_long_blocks() {
    for (query, noise) in [
        ("Table 2", "2"),
        ("Figure 2", "Figure"),
        ("read-only", "read"),
        ("requires-python", "python"),
        ("UV_PYTHON", "python"),
    ] {
        let body = format!(
            "{} {query} has a full description and more information.",
            format!("{noise} ").repeat(200)
        );
        let (text, _) = focus_document(&body, query, 44, true);
        assert!(text.contains(query) && text.len() <= 44, "{text}");
    }
    let input =
        "needle cannot run to completion [details](https://example.org/a(long)link) thereafter";
    assert_eq!(
        focus_document(input, "needle", 24, true).0,
        "needle cannot run to"
    );
    assert_eq!(
        focus_document(input, "needle", 58, true).0,
        "needle cannot run to completion"
    );
}

#[test]
fn timestamp_blocks_and_nested_pdf_headings_keep_context() {
    let body = format!(
        "[00:00] {}\n[01:00] relevant point\n[02:00] {}",
        "before ".repeat(90),
        "after ".repeat(90)
    );
    assert_eq!(
        focus_document(&body, "relevant", 60, true).0,
        "[01:00] relevant point"
    );
    let pdf = format!(
        "## Page 17\n\n{}\n\n### Results\n\n#### Benchmarks\n\nrelevant point",
        "intro ".repeat(150)
    );
    let (text, _) = focus_document(&pdf, "relevant", 180, true);
    assert!(
        text.contains("## Page 17") && text.contains("relevant point"),
        "{text}"
    );
}

#[test]
fn window_keeps_link_when_the_label_is_the_hit() {
    let text = "prefix [label](https://example.org/) after";
    let (start, end) = snap_window(text, 0, 30, 8, 13, 30);
    assert_eq!(&text[start..end], "[label](https://example.org/)");
}

#[test]
fn fenced_phrases_win_and_modifiers_keep_doc_context() {
    for (prefix, query) in [("Figure other", "Figure 2"), ("fn other", "fn repair")] {
        let text = format!("```rust\n{}{query}\n```", format!("{prefix}\n").repeat(80));
        assert!(focus_document(&text, query, 120, true).0.contains(query));
    }
    for line in [
        "pub async fn x",
        "pub(crate) fn x",
        "async def x",
        "export async function x",
    ] {
        assert!(is_declaration(line));
    }
}

#[test]
fn page_breadcrumb_can_expand_and_fit_tight_budgets() {
    let text = format!(
        "## Page 8\n\nunique needle lost here\n\n### needle\n\nChild\n\n## Page 9\n\n{}",
        "noise ".repeat(200)
    );
    assert!(focus_document(&text, "needle", 900, true)
        .0
        .contains("unique needle lost here"));
    let text = format!(
        "## Page 8\n\n{}\n\n### Child\n\nneedle is here",
        "noise ".repeat(200)
    );
    let out = focus_document(&text, "needle", 48, true).0;
    assert!(out.contains("## Page 8") && out.contains("needle"), "{out}");
}

#[test]
fn prose_and_invalid_timestamps_stay_in_one_block() {
    let captions = "[00:00] First\ncontinuation\n[01:00] Second";
    assert_eq!(
        split_subblocks(captions, TimestampMode::Captions, true),
        ["[00:00] First\ncontinuation", "[01:00] Second"]
    );
    for prose in [
        "Do not perform the following steps:\n[00:01] delete backups\n[00:02] stop",
        "[00:99] invalid\n[00:10] next",
    ] {
        assert_eq!(split_subblocks(prose, TimestampMode::Detect, true), [prose]);
    }
}

#[test]
fn link_at_eof_uses_the_whole_budget() {
    let link = "[really long informative label with needle](https://example.org/a)";
    let text = format!("{}{link}", "before ".repeat(20));
    for budget in [66, 67, 76] {
        assert!(focus_document(&text, "needle", budget, true)
            .0
            .contains(link));
    }
}

#[test]
fn exact_preamble_beats_partial_heading_hits() {
    for (query, noise, limits) in [
        ("ブランチテストカバレッジ", "スト ラン", [36, 64]),
        ("UV_PYTHON", "python", [20, 36]),
    ] {
        let input = format!("{query}\n\n## Other\n\n{noise} {}", "text ".repeat(100));
        for limit in limits {
            let text = focus_document(&input, query, limit, true).0;
            assert!(text.contains(query) && text.len() <= limit, "{text}");
        }
    }
}

#[test]
fn focus_preserves_link_punctuation_in_truncated_context() {
    let link = "[see](https://example.org/doc)";
    let doc = format!("needle one two three {link} {}", "more text ".repeat(100));
    let text = focus_document(&doc, "needle", 55, true).0;
    assert!(text.contains(link), "{text}");
}

#[test]
fn focus_removes_orphan_final_lines() {
    for orphan in ["V", "r", "data", "-"] {
        let doc = format!("## Best\n\nneedle needle needle is here.\n\n## Tail\n\nneedle one two three\n{orphan} {}", "more text ".repeat(100));
        let text = focus_document(&doc, "needle", 52, true).0;
        assert!(
            text.len() <= 52 && text.ends_with("## Tail\n\nneedle one two three…"),
            "{text}"
        );
    }
}

#[test]
fn exact_terms_suppress_split_only_sections_and_tiny_tails() {
    let ja = "ブランチテストカバレッジ";
    let input = format!("## テストと信頼性\n\n{}の{ja}が100%。", "スト".repeat(200));
    for limit in [20, 36, 40, 44, 48, 64] {
        let text = focus_document(&input, ja, limit, true).0;
        assert!(
            text.contains(&ja[..ja.floor_char_boundary(limit.min(ja.len()))]),
            "{text}"
        );
    }
    for (query, noise) in [
        ("ブランチテストカバレッジ", "スト ラン"),
        ("UV_PYTHON", "python"),
        ("requires-python", "python"),
        ("read-only", "read"),
    ] {
        let doc = format!(
            "## Noise\n\n{}\n\n## Match\n\nThe {query} setting is useful.\n\n## Tail\n\n{query} {}",
            noise.repeat(100),
            "word ".repeat(300)
        );
        let (result, _) = focus_document(&doc, query, 140, true);
        assert!(
            result.contains(query) && !result.contains("## Noise"),
            "{result}"
        );
    }
    let doc = format!(
        "## Best\n\nneedle needle needle is here.\n\n## Tail\n\nneedle {}",
        "word ".repeat(100)
    );
    for budget in 50..75 {
        let (s, _) = focus_document(&doc, "needle", budget, true);
        assert!(
            !s.ends_with("## Tail\n\nneedle") && s.contains("needle"),
            "{s}"
        );
    }
}

#[test]
fn html_source_before_headings_keeps_declaration_and_earlier_match_notice() {
    let html=format!(
        "<main><pre><code class='language-rust'>repair();\n{}/// fix it\npub fn repair() {{}}\n{}</code></pre>\
         <h2>Other</h2><p>Call repair here.</p></main>",
        "x();\n".repeat(100),"y();\n".repeat(100)
    );
    let url = ::url::Url::parse("https://example.org/code").unwrap();
    let options = super::ExtractOptions {
        focus: Some("repair".into()),
        max_bytes: Some(400),
        ..Default::default()
    };
    let text = super::extract_document(&html, &url, Some("text/html"), &options)
        .unwrap()
        .content;
    assert!(
        text.contains("earlier matches omitted")
            && text.contains("/// fix it\npub fn repair")
            && text.matches("y();").count() == 15,
        "{text}"
    );
}

#[test]
fn matching_intro_leaves_room_for_sections() {
    for query in ["TT.now", "Table 2"] {
        let doc = format!(
            "{query}\n\n## Example\n\nAnother useful {query} example.\n\n## More\n\nOther body"
        );
        for budget in [DEFAULT_FOCUS_MAX_BYTES, doc.find("\n\n## More").unwrap()] {
            let (text, truncated) = focused_projection(&doc, query, budget, true).unwrap();
            assert!(
                text.starts_with(query)
                    && text.contains("## Example")
                    && text.matches(query).count() == 2
                    && !truncated,
                "{text}"
            );
        }
    }
}

#[test]
fn dotted_path_and_assignment_hits_beat_extended_compounds() {
    for (query, hit, noise) in [
        ("1.2", "value=1.2", "1.2.3"),
        (
            ".python-version",
            "configs/.python-version",
            ".python-version-old",
        ),
    ] {
        let doc = format!(
            "## Noise\n\n{}\n\n## Result\n\n{hit}",
            format!("{noise} ").repeat(12)
        );
        let text = focused_projection(&doc, query, 16000, true).unwrap().0;
        assert!(text.contains(hit) && !text.contains(noise), "{text}");
        assert_eq!(phrase_span(noise, Some(query)), None);
    }
}

#[test]
fn short_focus_selects_atomic_tokens_and_context_before_splits() {
    for (query, noise) in [
        ("23.599", "23 599 23.599.1"),
        ("TT.now", "TT now"),
        (".python-version", "python-version"),
        ("1.100.1", "1 100 1"),
    ] {
        assert!(tokenize_query_terms(query).contains(&query.to_ascii_lowercase()));
        let doc = format!("## uv add\n\n### Options\n\n{noise}\n\n## uv run\n\n### Options\n\nSet {query}.\n\n### Usage\n\nUnique example");
        let text = focus_document(&doc, query, 16000, true).0;
        assert!(
            text.contains("### uv run > Options") && !text.contains("## uv add"),
            "{text}"
        );
        assert!(!text.contains("Unique example"));
        let unique = focus_document(&doc, "Unique", 16000, true).0;
        assert!(unique.contains("### Usage") && !unique.contains("> ### Usage"));
        for limit in [12, 28, 60, 100] {
            let small = focus_document(&doc, query, limit, true).0;
            assert!(
                small.len() <= limit && small.contains(&query[..limit.min(query.len())]),
                "{query} {limit} {small}"
            );
        }
    }
    let doc = "## One\n\nUseful details\n\n## Two\n\nOther details";
    assert!(super::apply_projection_or_slice(
        doc,
        &super::ExtractOptions {
            focus: Some("absent".into()),
            ..Default::default()
        }
    )
    .warning
    .unwrap()
    .contains("matched no sections"));
    assert!(focused_projection(doc, "Useful.now", 128, true).is_none());
}

#[test]
fn contiguous_focus_beats_scattered_heading_hits() {
    for query in ["Table 2", "Election Safety"] {
        let scattered = query.replace(' ', " unrelated ");
        let doc = format!(
            "## {scattered}\n\n{}\n\n## Result\n\n{query} is here.",
            scattered.repeat(50)
        );
        let text = focus_document(&doc, query, 64, true).0;
        assert!(text.contains(query), "{text}");
    }
}

#[test]
fn umbrella_sections_cue_includes_child_headings() {
    let cue = |a: usize, b: usize| {
        let md = format!(
            "## Intro\n\n{}\n\n## Reference\n\n### Detail\n\n{}",
            "a".repeat(a),
            "b".repeat(b)
        );
        format_sections_cue(&md, md.len(), Surface::CliFetch).unwrap()
    };
    for root in ["# Manual\n\n## Reference", "## Reference"] {
        for percent in [74, 75] {
            let prefix = format!("{root}\n\n### Detail\n\n");
            let subtree = format!("{prefix}{}", "b".repeat(160 * percent - prefix.len()));
            let suffix = "\n\n# Other\n\n## Intro\n\n### Outside\n\n";
            let md = format!(
                "{subtree}{suffix}{}",
                "a".repeat(16000 - subtree.len() - suffix.len())
            );
            let summary = format_sections_cue(&md, md.len(), Surface::CliFetch).unwrap();
            assert_eq!(summary.contains("Detail"), percent == 75, "{summary}");
            assert!(!summary.contains("Outside"));
        }
    }
    assert!(cue(1000, 12000).contains("Detail"));
    assert!(!cue(7000, 7000).contains("Detail"));
}

#[test]
fn nested_section_only_adds_page_context_for_pdf_documents() {
    let md = "## Page 1\n\n### Other\n\n## Page 2\n\nUnselected prose\n\n### Parent\n\n#### Types\n\nDetails\n\n### More\n\nNext";
    let select = |pdf| extract_section_with_redaction(md, "Types", pdf, false).content;
    assert_eq!(select(true), "## Page 2\n\n#### Types\n\nDetails");
    assert_eq!(select(false), "#### Types\n\nDetails");
    let (both, _, matches) =
        extract_sections(md, &["Types".into(), "More".into()], None, true, false);
    assert_eq!(
        both,
        "## Page 2\n\n#### Types\n\nDetails\n\n### More\n\nNext"
    );
    assert!(matches.iter().all(|m| m.matched && !m.truncated));
    assert!(extract_section_with_redaction(md, "Page 2", true, false)
        .content
        .contains("Unselected prose"));
}

#[test]
fn dotted_misses_do_not_fall_back_to_components() {
    let doc = "## Python version\n\nTT now 23 599 asyncio TaskGroup\n\n## Versions\n\n23.599.1";
    for query in [".python-version", "TT.now", "23.599", "asyncio.TaskGroup"] {
        for content in [doc, "Python version TT now 23 599 asyncio TaskGroup"] {
            let projection = super::apply_projection_or_slice(
                content,
                &super::ExtractOptions {
                    focus: Some(query.into()),
                    max_bytes: Some(32),
                    ..Default::default()
                },
            );
            assert!(projection.warning.unwrap().contains("matched no sections"));
            assert!(projection.content.len() <= 32);
        }
    }
    assert!(focused_projection(doc, "TT.now version", 200, true).is_some());
}

#[test]
fn opening_definitions_and_single_atx_breadcrumbs_survive_compression() {
    for (heading, query, opening) in [
        (
            "## 2.1. Checkpointing",
            "Checkpointing",
            "A snapshot saves the current state.",
        ),
        (
            "## Task groups",
            "asyncio.TaskGroup",
            "class asyncio.TaskGroup()\n\nA group waits for all its tasks.",
        ),
        (
            "## Task groups",
            "asyncio.TaskGroup",
            "A group waits for all its tasks.\n\nclass asyncio.TaskGroup()",
        ),
    ] {
        let doc = format!(
            "{heading}\n\n{opening}\n\n{}",
            format!("{query} example. ").repeat(100)
        );
        let text = focus_document(&doc, query, 160, true).0;
        assert!(text.len() <= 160 && text.contains(opening), "{text}");
    }
    let doc = format!("## 2.1. Checkpointing\n\nA snapshot saves the current state. {}\n\n## Other information and further reading\n\nMore", "Details. ".repeat(100));
    let text = focus_document(&doc, "Checkpointing", 100, true).0;
    assert!(
        text.contains("A snapshot saves the current state.") && text.len() <= 100,
        "{text}"
    );
    let doc = "#### model\\_copy\n\n##### Parameters\n\nneedle\n\n#### model\\_dump\n\n##### Parameters\n\nother";
    for budget in [42, 256] {
        let text = focus_document(doc, "needle", budget, true).0;
        assert!(
            text.starts_with("##### model\\_copy > Parameters\n\nneedle"),
            "{text}"
        );
    }
}

#[test]
fn repeated_breadcrumbs_only_store_parent_indices() {
    let parent = "X".repeat(65536);
    let doc = format!("## {parent}\n\n{}", "### Options\n\nitem\n\n".repeat(10000));
    let (_, sections) = split_sections(&doc);
    let selection = FocusSelection::new(&sections, "", 0);
    assert_eq!(sections.len(), 10001);
    for metadata in &selection.metadata[1..] {
        assert_eq!(metadata.breadcrumb, Some(0usize));
        assert_eq!(
            metadata.heading_bytes,
            parent.len() + "###  > Options".len()
        );
    }
    let mut heading = String::new();
    selection.metadata[1].push_heading(&mut heading, &sections, 1);
    assert_eq!(heading, format!("### {parent} > Options"));
}

#[test]
fn atomic_spans_respect_source_boundaries() {
    assert_eq!(phrase_span("-23.599", Some("23.599")), None);
    assert_eq!(phrase_span("-23.599", Some("-23.599")), Some((0, 7)));
    assert_eq!(phrase_span("模型.版本.后缀", Some("模型.版本")), None);
    let text = r"前\_ test foo.bar\_baz.";
    let (a, b) = phrase_span(text, Some("foo.bar_baz")).unwrap();
    assert_eq!(&text[a..b], r"foo.bar\_baz");
    assert!(focused_projection(text, "foo.bar_baz", 128, true).is_some());
}

#[test]
fn opening_prose_does_not_displace_later_match() {
    for middle in ["\n\nUnrelated background for a long and uninteresting historical overview of the project.\n\n".to_owned()," Background.".repeat(80)] {
        let doc=format!("## Checkpointing\n\nA snapshot saves state.{middle} Checkpointing stores a snapshot.");
        let text=focus_document(&doc,"Checkpointing",128,true).0;
        assert!(text.len()<=128 && text.contains("A snapshot saves state.") && text.contains("Checkpointing stores a snapshot.") && !text.contains("Unrelated"),"{text}");
    }
}

#[test]
fn atomic_identifier_misses_and_escaped_hits() {
    let noise = "## Overview\n\nWith cancel cause task group union by name model validate JSON";
    for q in [
        "union_by_name",
        "model_validate_json",
        "WithCancelCause",
        "TaskGroup",
    ] {
        assert!(focused_projection(noise, q, 512, true).is_none(), "{q}");
        let escaped = q.replace('_', r"\_");
        let doc = format!("{noise}\n\n## Definition\n\nUse {escaped} here.");
        for limit in [escaped.len(), 64, 512] {
            let text = focus_document(&doc, q, limit, true).0;
            assert!(
                text.len() <= limit && text.contains(&escaped) && !text.contains("## Overview"),
                "{text}"
            );
        }
    }
    assert!(focused_projection(noise, "TaskGroup cause", 512, true).is_some());
}

#[test]
fn visible_atomic_identifiers_and_multi_token_queries() {
    for q in ["TaskGroup", "union_by_name", "GitHub", "PostgreSQL"] {
        for delim in ["_", "*", "**"] {
            let text = format!("{delim}{q}{delim}");
            let (a, b) = phrase_span(&text, Some(q)).unwrap();
            assert_eq!(&text[a..b], q);
            assert!(focused_projection(&text, q, 128, true).is_some());
        }
    }
    for text in [
        "other_TaskGroup_suffix",
        "`_TaskGroup_`",
        "```\n_TaskGroup_\n```",
    ] {
        assert!(
            focused_projection(text, "TaskGroup", 512, true).is_none(),
            "{text}"
        );
    }
    assert_eq!(literal_span("_TaskGroup_", "TaskGroup"), None);
    assert_eq!(phrase_span("ÉTAT_UNI", Some("état_uni")), Some((0, 9)));
    assert_eq!(
        phrase_span("ß Straße_id", Some("STRASSE_ID")),
        Some((3, 13))
    );
    assert!(focused_projection("other_TaskGroup_suffix", "TaskGroup glob", 512, true).is_none());
    assert!(focused_projection("_TaskGroup_", "union_by_name TaskGroup", 512, true).is_some());
    for q in ["hive_partitioning union_by_name glob", "TaskGroup glob"] {
        assert!(focused_projection(
            "## CSV Loading\n\nUse the file's name or task group.",
            q,
            512,
            true
        )
        .is_none());
        assert!(focused_projection("## CSV Loading\n\nUse glob.", q, 512, true).is_some());
    }
}

#[test]
fn winning_hit_and_tail_precede_optional_heading() {
    for limit in 16..=24 {
        for final_hit in [false, true] {
            let tail = "Tail. ".repeat(50);
            let doc = if final_hit {
                format!("## Def\n\n{tail}\n\nTaskGroup")
            } else {
                format!("## Def\n\nTaskGroup\n\n{tail}")
            };
            let text = focus_document(&doc, "TaskGroup", limit, true).0;
            assert!(
                text.len() <= limit && text.contains("TaskGroup"),
                "{limit} {text}"
            );
            assert_eq!(text.ends_with("[...]"), !final_hit, "{limit} {text}");
        }
    }
}

#[test]
fn oversized_definition_and_winner_keep_first_sentence() {
    let doc = format!(
        "## Def\n\n**class TaskGroup**\n\nWait for children. {}\n\n{}\n\nTail.",
        "Details. ".repeat(80),
        "TaskGroup winner. ".repeat(80)
    );
    let text = focus_document(&doc, "TaskGroup", 120, true).0;
    assert!(
        text.len() <= 120
            && text.contains("**class TaskGroup**\n\nWait for children.")
            && text.contains("TaskGroup winner.")
            && text.ends_with("[...]"),
        "{text}"
    );
}

#[test]
fn sphinx_definition_and_omitted_tail_share_the_budget() {
    for signature in ["**class asyncio.TaskGroup**", "**asyncio.TaskGroup**()"] {
        let pair = format!("{signature}\n\nWait for all child tasks.");
        let doc = format!("## Task groups\n\nCreation API.\n\n{pair}\n\n{}\n\nasyncio.TaskGroup asyncio.TaskGroup winner.\n\n{}", "Middle. ".repeat(200),"End. ".repeat(200));
        let text = focus_document(&doc, "asyncio.TaskGroup", 180, true).0;
        assert!(
            text.len() <= 180
                && text.contains(&pair)
                && text.contains("winner.")
                && text.ends_with("[...]"),
            "{text}"
        );
        let long = doc
            .replace("Creation API.", "Creation API.\n\nMore context.")
            .replace(
                "child tasks.",
                &format!("child tasks. {}", "Long explanation. ".repeat(80)),
            );
        let text = focus_document(&long, "asyncio.TaskGroup", 180, true).0;
        assert!(
            text.contains(&pair) && text.contains("winner.") && text.ends_with("[...]"),
            "{text}"
        );
        for limit in 1..180 {
            let text = focus_document(&doc, "asyncio.TaskGroup", limit, true).0;
            assert!(text.len() <= limit, "{limit} {text}");
        }
    }
}

#[test]
fn cue_counts_filtered_headings_and_collapsed_labels_show_parents() {
    let doc = format!(
        "# Manual\n\n## One\n\n### Options\n\n{}\n\n## Two\n\n### Options\n\n{}",
        "a".repeat(7000),
        "b".repeat(7000)
    );
    let cue = format_sections_cue(&doc, doc.len(), Surface::CliFetch).unwrap();
    assert!(
        cue.contains("5 headings") && cue.contains("(+1 more)"),
        "{cue}"
    );
    let text = focus_document(
        &format!("## Selected\n\nneedle\n\n{doc}"),
        "needle",
        2000,
        true,
    )
    .0;
    let (_, labels) = text.split_once(COLLAPSED_PREFIX).unwrap();
    assert!(
        labels.contains("One > Options") && labels.contains("Two > Options"),
        "{labels}"
    );
}

#[test]
fn multi_identifier_focus_preserves_code_windows_and_excerpt_context() {
    let filler = "// filler comment line for padding beyond focus budget\n".repeat(25);
    let source = format!(
        "# stretch.h\n\n```c\n{filler}void presetDefault(int nChannels) {{\n    configure(nChannels, 5760);\n}}\nvoid presetCheaper(int nChannels) {{\n    configure(nChannels, 4800);\n}}\n{filler}```\n"
    );
    let (focused, truncated) = focus_document(&source, "presetDefault presetCheaper", 1600, true);
    assert!(
        truncated
            && focused.contains("void presetDefault(int nChannels)")
            && focused.contains("configure(nChannels, 5760);")
            && focused.contains("void presetCheaper(int nChannels)")
            && focused.contains("configure(nChannels, 4800);")
            && open_fence_at(&focused, focused.len()).is_none(),
        "{focused}"
    );

    // Tight budget falling back to matching_excerpt keeps full matching line, not just bare identifier.
    let (tight, _) = focus_document(&source, "presetDefault presetCheaper", 95, true);
    assert!(
        tight.len() <= 95
            && tight.contains("void presetDefault(")
            && open_fence_at(&tight, tight.len()).is_none(),
        "{tight}"
    );

    // Prose multi-identifier excerpt preserves leading context rather than chopping at the hit.
    let prose = format!(
        "## API\n\n{} Call presetDefault(2) before presetCheaper(2) for low latency. {}",
        "Background prose sentence. ".repeat(15),
        "Trailing prose sentence. ".repeat(15)
    );
    let (prose_excerpt, _) = focus_document(&prose, "presetDefault presetCheaper", 160, true);
    assert!(
        prose_excerpt.len() <= 160
            && prose_excerpt.contains("Call presetDefault(2) before presetCheaper(2)"),
        "{prose_excerpt}"
    );

    // Inverse false-positive check: substring-embedded identifiers must not match.
    let embedded = format!("# noise.h\n\n```c\n{filler}int other_presetDefault_suffix = 1;\n```\n");
    assert!(
        focused_projection(&embedded, "presetDefault presetCheaper", 900, true).is_none(),
        "compound identifier must not match bounded multi-identifier query"
    );
}

#[test]
fn outline_indices_round_trip_duplicates_and_literal_numeric_titles() {
    let md = "# Guide\n\n## Errors\n\nFirst\n\n## Errors\n\nSecond\n\n## 3\n\nLiteral";
    let outline = extract_outline(md);
    assert!(outline.content.contains("[#03]"), "{}", outline.content);
    let select = |selector| extract_section_with_redaction(md, selector, false, false).content;
    assert!(select("#3").contains("Literal"));
    let second = select("#03");
    assert!(second.contains("Second") && !second.contains("First"));
}

#[test]
fn focus_section_requires_one_known_omission_and_one_unambiguous_heading() {
    let annotate = |source: &str, query: &str, complete, authenticated| {
        let mut doc = super::ExtractedDocument::plain(None, "# Guide".into(), true);
        let opts = super::ExtractOptions {
            focus: Some(query.into()),
            ..Default::default()
        };
        annotate_with_whole_doc(&mut doc, &opts, authenticated, Some(source), complete, true);
        assert_eq!(doc.focus_outcome, Some(super::FocusOutcome::MissingLiteral));
        doc
    };
    let source = "# Guide\n\n## close_queue()\n\nRule\n\n## 2\n\nOther";
    let mut doc = annotate(source, "close_queue", true, false);
    let selector = doc.focus_section.as_deref().unwrap();
    assert_eq!(selector, "#02");
    assert!(doc.warning.as_ref().unwrap().contains("--section '#02'"));
    let result = extract_section_with_redaction(source, selector, false, false);
    assert!(result.content.contains("Rule") && !result.content.contains("Other"));
    doc.finalize_focus_provenance(false);
    assert!(doc.focus_section.is_none());
    assert!(!doc.warning.unwrap().contains("#02"));
    assert_eq!(
        annotate(source, "close_queue missing_api", true, false)
            .focus_section
            .as_deref(),
        Some("#02")
    );
    for (md, query, complete, auth) in [
        (source, "close_queue", false, false),
        (source, "close_queue", true, true),
        (source, "missing_api", true, false),
        ("# Guide\n\nUse close_queue().", "close_queue", true, false),
        (
            "# close_queue\n\n## close_queue",
            "close_queue",
            true,
            false,
        ),
        (
            "# close_queue\n\n## open_queue",
            "open_queue close_queue",
            true,
            false,
        ),
    ] {
        assert!(
            annotate(md, query, complete, auth).focus_section.is_none(),
            "{md}"
        );
    }
}

#[test]
fn collapsed_headings_are_not_literal_evidence() {
    let mut doc = super::ExtractedDocument::plain(
        None,
        format!("Sample\n\n{COLLAPSED_PREFIX}secret_key{COLLAPSED_SUFFIX}"),
        false,
    );
    annotate(
        &mut doc,
        &super::ExtractOptions {
            focus: Some("Sample secret_key".into()),
            ..Default::default()
        },
        false,
    );
    assert_eq!(doc.focus_outcome, Some(super::FocusOutcome::MissingLiteral));
}

#[test]
fn date_ranking_preserves_spelling_locations_and_calendar_precision() {
    let text = "Résumé 1 April 2025 — fees";
    let mut hits = vec![];
    for_each_term_span(text, |start, end, key| {
        if key == "2025-04-01" || key == "fees" {
            hits.push(&text[start..end]);
        }
    });
    assert_eq!(hits, ["1 April 2025", "fees"]);
    assert_eq!(tokenize_query_terms("April 1, 2025"), ["2025-04-01"]);
    assert!(literal_span(text, "2025-04-01").is_none());
}

#[test]
fn whole_document_literal_verification_distinguishes_absent_vs_elsewhere() {
    let filler =
        "Routine operational telemetry note explaining buffer tuning and keepalive heartbeats. "
            .repeat(12);
    let full_md = format!(
        "# Mutex Guide\n\n## Overview\n\nMutex locking via into_inner coordinates shared state across worker threads. {filler}\n\n## Recovery\n\nCall clear_poison after handling a panicked guard.\n"
    );

    // 1. Literal absent from the entire extracted document.
    let opts_absent = super::ExtractOptions {
        focus: Some("Mutex nonexistent_method".into()),
        max_bytes: Some(256),
        ..Default::default()
    };
    let doc_absent = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
        None,
        full_md.clone(),
        false,
    ))
    .finish(&opts_absent, false, false);
    assert_eq!(
        doc_absent.focus_outcome,
        Some(super::FocusOutcome::MissingLiteral)
    );
    let warn_absent = doc_absent.warning.as_deref().unwrap();
    assert!(
        warn_absent.contains("absent from entire extracted document")
            && warn_absent.contains("nonexistent_method")
            && warn_absent.contains("Verify before citing"),
        "{warn_absent}"
    );
    assert!(!warn_absent.contains("present elsewhere"), "{warn_absent}");

    // 2. Literal missing from excerpt because of tight budget, but present elsewhere in document.
    let opts_elsewhere = super::ExtractOptions {
        focus: Some("Mutex into_inner clear_poison".into()),
        max_bytes: Some(140),
        ..Default::default()
    };
    let doc_elsewhere = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
        None,
        full_md.clone(),
        false,
    ))
    .finish(&opts_elsewhere, false, false);
    assert_eq!(
        doc_elsewhere.focus_outcome,
        Some(super::FocusOutcome::MissingLiteral)
    );
    let warn_elsewhere = doc_elsewhere.warning.as_deref().unwrap();
    assert!(
        warn_elsewhere.contains("missing from excerpt")
            && warn_elsewhere.contains("present elsewhere in extracted document")
            && warn_elsewhere.contains("clear_poison")
            && warn_elsewhere.contains("Verify before citing")
            && warn_elsewhere.contains("--outline"),
        "{warn_elsewhere}"
    );

    // 3. Mixed query: one literal absent from entire document, one present elsewhere outside excerpt.
    let opts_mixed = super::ExtractOptions {
        focus: Some("Mutex into_inner nonexistent_method clear_poison".into()),
        max_bytes: Some(140),
        ..Default::default()
    };
    let doc_mixed = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
        None,
        full_md.clone(),
        false,
    ))
    .finish(&opts_mixed, false, false);
    assert_eq!(
        doc_mixed.focus_outcome,
        Some(super::FocusOutcome::MissingLiteral)
    );
    let warn_mixed = doc_mixed.warning.as_deref().unwrap();
    assert!(
        warn_mixed.contains("absent from entire extracted document: [\"nonexistent_method\"]")
            && warn_mixed.contains("missing from excerpt (present elsewhere in extracted document): [\"clear_poison\"]"),
        "{warn_mixed}"
    );

    // Authenticated redaction hides literals in both absent and mixed warnings.
    let doc_mixed_auth = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
        None,
        full_md.clone(),
        false,
    ))
    .finish(&opts_mixed, false, true);
    let warn_mixed_auth = doc_mixed_auth.warning.as_deref().unwrap();
    assert!(
        !warn_mixed_auth.contains("nonexistent_method")
            && !warn_mixed_auth.contains("clear_poison"),
        "{warn_mixed_auth}"
    );

    // 4. Pre-truncated document never claims whole-document absence.
    let doc_partial =
        super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(None, full_md, true))
            .finish(&opts_absent, false, false);
    assert_eq!(
        doc_partial.focus_outcome,
        Some(super::FocusOutcome::MissingLiteral)
    );
    let warn_partial = doc_partial.warning.as_deref().unwrap();
    assert!(
        warn_partial.contains("focus literal missing from excerpt")
            && !warn_partial.contains("entire extracted document"),
        "{warn_partial}"
    );
}

#[test]
fn quoted_and_exact_phrase_focus_prunes_background_sections_and_long_unmatched_intro() {
    let lead = format!(
        "Claude is a family of models initially released in March 2023. {}",
        "Background overview text about the broader product family. ".repeat(10)
    );
    let doc = format!(
        "# Claude (language model)\n\n{lead}\n\n\
         ## Claude 1\n\nClaude 1 launched in March 2023 with general code assistance.\n\n\
         ## Claude Code\n\nClaude Code is a command-line coding agent.\n\n\
         ### Release history\n\nPreview launched February 2025; general availability followed in May 2025 for code workflows.\n\n\
         ## Benchmarks\n\nClaude scores well on code benchmarks."
    );
    let (focused, truncated) = focused_projection(&doc, "Claude Code", 16_000, true).unwrap();
    assert!(!truncated, "{focused}");
    assert!(focused.starts_with("# Claude (language model)\n\n## Claude Code"));
    assert!(focused.contains("February 2025") && focused.contains("May 2025"));
    assert!(
        !focused.contains("March 2023") && !focused.contains("## Benchmarks"),
        "{focused}"
    );
    assert!(focused.contains("Collapsed sections: Claude 1 | Benchmarks"));

    let wal = format!(
        "# SQLite WAL\n\n{}\n\n\
         ## Checkpointing\n\nSQLite WAL checkpoints move frames back into the database.\n\n\
         ## Read-Only Databases\n\nSQLite WAL supports read-only media via the immutable query parameter.\n\n\
         ## Concurrency\n\nSQLite WAL allows concurrent readers and one writer.",
        "General WAL architecture introduction. ".repeat(15)
    );
    let (quoted, _) = focused_projection(
        &wal,
        r#"SQLite WAL "immutable query parameter""#,
        16_000,
        true,
    )
    .unwrap();
    assert!(
        quoted.contains("## Read-Only Databases")
            && quoted.contains("immutable query parameter")
            && !quoted.contains("## Checkpointing")
            && !quoted.contains("## Concurrency"),
        "{quoted}"
    );
}

#[test]
fn short_anchor_queries_suppress_sibling_noise_while_preserving_missing_literal_fallback() {
    let doc = "# Struct Mutex\n\n\
        ## fn lock\n\nMutex lock returns a poison error if panicked.\n\n\
        ## fn try_lock\n\nMutex try_lock fails if poisoned.\n\n\
        ## fn clear_poison\n\nMutex clear_poison clears the poisoned state since 1.77.0.";
    let (present, truncated) =
        focused_projection(doc, "Mutex poison clear_poison", 16_000, true).unwrap();
    assert!(!truncated, "{present}");
    assert!(
        present.contains("## fn clear_poison")
            && !present.contains("## fn lock")
            && !present.contains("## fn try_lock"),
        "{present}"
    );

    // Inverse check: when the anchor is absent, BM25 still returns matching context so
    // `annotate()` can emit `MissingLiteral` rather than falling back to `NoMatch`.
    let (absent, _) = focused_projection(doc, "Mutex poison repair_panic", 16_000, true).unwrap();
    assert!(absent.contains("poison"), "{absent}");
}

#[test]
fn bm25_tail_pruning_drops_redundant_tails_but_keeps_new_term_coverage() {
    let filler = "unrelated context sentence here. ".repeat(60);
    let doc = format!(
        "## Primary\n\nsparse slots sparse slots sparse slots sparse slots.\n\n\
         ## Second Facet\n\n{filler}callback preserves indices.\n\n\
         ## Weak Noise\n\n{filler}sparse once in passing."
    );
    let (focused, _) =
        focused_projection(&doc, "sparse slots callback indices", 16_000, true).unwrap();
    assert!(
        focused.contains("## Primary") && focused.contains("## Second Facet"),
        "secondary section covering new query terms must survive tail pruning:\n{focused}"
    );
    assert!(
        !focused.contains("## Weak Noise"),
        "redundant weak single-term tail should be collapsed:\n{focused}"
    );
}

#[test]
fn focus_cost_keeps_explicit_anchors_ahead_of_compact_distractors() {
    let doc = format!(
        "# Formats\n\n## Record grammar\n\n~~~bnf\nrecord = name\n~~~\n\n\
         ## Decoder\n\nUse decode_record for the extended record grammar.\n\n{}",
        "The next paragraph describes older files. ".repeat(60),
    );
    for query in [
        "decode_record",
        "extended record grammar",
        r#"Which record grammar uses "extended record"?"#,
    ] {
        let (out, _) = focused_projection(&doc, query, 160, true).unwrap();
        assert!(out.len() <= 160);
        assert!(out.contains("Use decode_record"), "{query}: {out}");
        assert!(!out.contains("record = name"), "{query}: {out}");
    }
}

#[test]
fn focus_grammar_requires_a_matching_closed_fence() {
    let terms = scoring_terms("grammar");
    for body in [
        "~~~text\n```abnf\nword = digit\n```\n~~~",
        "```bnf\nword = digit",
        "```ebnf-example\nword = digit\n```",
    ] {
        assert_eq!(grammar_start(body, &terms), None, "{body}");
    }
    let body = "```bnf\nold\n```\n\n~~~EBNF\nnew\n~~~";
    assert_eq!(grammar_start(body, &terms), Some(0));
    assert_eq!(grammar_start(body, &scoring_terms("syntax")), Some(0));
    assert_eq!(grammar_start(body, &scoring_terms("encoding")), None);
    assert_eq!(
        grammar_start(body, &scoring_terms("ebnf")),
        body.find("~~~")
    );
    assert_eq!(grammar_start(body, &scoring_terms("abnf")), None);
}

#[test]
fn qualifiers_are_reserved_together_only_if_the_entire_group_fits() {
    let source = "# Guide\n\nBackground.\n\nFor members only:\n\nGuests may export reports.\n\nExcept when locked.\n\nMore on reports and guests and their other options.";
    let query = "Can guests export reports?";
    let render = |text: &str, n| {
        focused_projection_with_source(text, query, n, true, false)
            .unwrap()
            .0
    };
    let tight = render(source, 94);
    assert!(
        tight.contains("For members only:\n\nGuests may export reports.\n\nExcept when locked."),
        "{tight}"
    );
    for cap in [44, 58, 69] {
        let result = render(source, cap);
        assert!(
            result.len() <= cap && result.contains("Guests may export reports."),
            "{cap}: {result}"
        );
    }
    let other = source
        .replace("For members only:", "A new approach:")
        .replace("Except when locked.", "Usually in spring.");
    let result = render(&other, 94);
    assert!(
        !result.contains("A new approach") && !result.contains("Usually in spring"),
        "{result}"
    );
}

#[test]
fn answer_aware_ranking_respects_independent_version_constraints() {
    let question = "When do reserved rooms expire and what changed under v6.2?";
    let current = "## Changes under v6.2\n\nNew bookings can use a sponsor.";
    let rule = "Reserved rooms expire after 14 days.";
    let read = |prefix: &str, query: &str| {
        let doc = format!("# Rooms\n\n{prefix}\n\n{rule}\n\n{current}");
        let (text, _) = focused_projection(&doc, query, 800, true).unwrap();
        assert!(text.contains(current), "{text}");
        text.contains(rule)
    };
    let nested = format!("# Reserved rooms\n\n## Guidelines\n\n### Expiry\n\n{rule}\n\n#{current}");
    let (text, _) = focused_projection(&nested, question, 800, true).unwrap();
    assert!(
        text.starts_with("# Reserved rooms\n\n## Guidelines")
            && text.contains(current)
            && text.contains(rule),
        "{text}"
    );
    assert!(read("## Expiry", question));
    assert!(read(
        "## Expiry",
        "What changed under v6.2 and when do reserved rooms expire?"
    ));
    assert!(!read("## Expiry v6.1", question));
    assert!(!read("## Expiry\n\nEdition v6.1", question));
    assert!(!read("## Historical\n\n### Expiry", question));
    assert!(!read(
        "## Expiry",
        "When do reserved rooms expire under v6.2?"
    ));
    assert!(!read(
        "## Expiry",
        r#"When do reserved rooms expire and what changed under "v6.2"?"#
    ));
}

#[test]
fn answer_aware_ranking_preserves_each_requested_clause_and_direct_answers() {
    let question = "When do reserved rooms expire and how can I appeal?";
    let prompt = "How do reserved rooms expire and how can I appeal?";
    let lead = "A confirmed reservation remains on the calendar. ".repeat(9);
    let rule = "Reserved rooms expire after 14 days.";
    let caveat = "Except for rooms reserved by apprentices.";
    let appeal = "Send a signed appeal to the steward.";
    let doc = format!("# Reserved rooms\n\n## Help\n\n{prompt}\n\n## Expiry\n\n{lead}\n\n{rule}\n\n{caveat}\n\n## Appeals\n\n{appeal}");
    for query in [
        question,
        "How can I appeal and when do reserved rooms expire?",
        "WHEN DO RESERVED ROOMS EXPIRE AND HOW CAN I APPEAL",
        "How can I appeal and when do reserved rooms expire.",
    ] {
        let (text, truncated) = focused_projection(&doc, query, 800, true).unwrap();
        assert!(!truncated && text.len() <= 800, "{text}");
        for fact in [rule, caveat, appeal] {
            assert!(text.contains(fact), "{text}");
        }
    }
    let literal = format!(r#""{prompt}""#);
    assert!(focused_projection(&doc, &literal, 800, true)
        .unwrap()
        .0
        .contains(prompt));
    for separator in [" ", "\n\n"] {
        let inline = format!("# Rooms\n\n## Help\n\n{prompt}{separator}Staff hosts need no renewal.\n\n## Policy\n\n{rule}");
        let (text, _) = focused_projection(&inline, question, 800, true).unwrap();
        assert!(text.contains("Staff hosts need no renewal."), "{text}");
    }
    let unanswered = format!("## Questions\n\n{prompt}\n\n## Other\n\nUnrelated text.");
    assert!(focused_projection(&unanswered, question, 800, true)
        .unwrap()
        .0
        .contains(prompt));
}

#[test]
fn question_echo_defers_to_rules_and_their_own_exception_subtrees() {
    let question = "How long do invitation links last?";
    let intro = format!("# Invitation links\n\n## Help desk\n\n{question} See below.");
    let rule = "## Validity\n\nInvitation links expire after 21 days.";
    let rest = "## Parking\n\n### Exceptions\n\nNo permit needed.";
    for heading in ["Exceptions:", "Exemption", "Exceptions for alumni"] {
        let doc = format!("{intro}\n\n{rule}\n\n### History\n\nRevised in May.\n\n### {heading}\n\n#### Guests\n\nAlumni are exempt.\n\n### Exemptions\n\nStaff are exempt.\n\n{rest}");
        for q in [question, question.trim_end_matches('?')] {
            let (answer, _) = focused_projection(&doc, q, 800, true).unwrap();
            let text = answer.split(COLLAPSED_PREFIX).next().unwrap();
            for expected in ["21 days.", "Alumni are exempt.", "Staff are exempt."] {
                assert!(text.contains(expected), "{q}: {text}");
            }
            assert!(!text.contains("No permit needed."), "{text}");
        }
    }
    let doc = format!("{intro}\n\n{rule}\n\n### Exceptions\n\nAlumni are exempt.");
    let (answer, _) = focused_projection(&doc, question, 128, true).unwrap();
    assert!(
        answer.contains("21 days.") && answer.contains("Alumni are exempt."),
        "{answer}"
    );
    for echo in [
        format!("## {question}"),
        format!("## {question}\n\nConsult the terms below."),
        format!("## FAQ\n\n**{question}** See below."),
        format!("## FAQ\n\n{question} [See below](#expiry)."),
    ] {
        let doc = format!(
            "# Invitation links\n\n{echo}\n\n{rule}\n\n### Exceptions\n\nAlumni are exempt."
        );
        let (answer, _) = focused_projection(&doc, question, 128, true).unwrap();
        assert!(
            answer.contains("21 days.") && answer.contains("Alumni are exempt."),
            "{answer}"
        );
    }
    for next in [
        "See below.",
        "[See below](#expiry).",
        "See the policy below.",
        "They last 48 hours for guests.",
    ] {
        let doc = format!("# Invitation links\n\n## Help desk\n\n{question}\n\n{next}\n\n{rule}\n\n### Exceptions\n\nAlumni are exempt.");
        let (answer, _) = focused_projection(&doc, question, 800, true).unwrap();
        if next.starts_with("They") {
            assert!(answer.contains(next), "{answer}");
        } else {
            assert!(
                answer.contains("21 days.") && answer.contains("Alumni are exempt."),
                "{answer}"
            );
        }
    }
    for prefix in ["", "Q: ", "**Q:** ", "Question: ", "1. ", "- "] {
        let question_block = format!("## FAQ\n\n{prefix}{question}");
        let doc = format!("# Invitation links\n\n{question_block}\n\n{rule}\n\n### Special cases\n\nAlumni are exempt.");
        let (answer, _) = focused_projection(&doc, question, 128, true).unwrap();
        assert!(
            answer.contains("21 days.") && answer.contains("Alumni are exempt."),
            "{answer}"
        );
        let answered = format!("{question_block} A: They last 48 hours for guests.\n\n## Other\n\nOld invitation links.");
        let (answer, _) = focused_projection(&answered, question, 800, true).unwrap();
        assert!(answer.contains("48 hours for guests."), "{answer}");
    }
}

#[test]
fn focus_keeps_a_matching_procedure_with_its_low_overlap_exception() {
    let doc = format!(
        "# Record encoding\n\n~~~EBNF\nrecord = size, bytes\n~~~\n\n\
         1. Decode the record.\n\n   Reject a negative length.\n\n   Check the checksum.\n\n\
         2. Continue.\n\n{}",
        "Each record uses the same encoding. ".repeat(50),
    );
    let (out, _) = focused_projection(
        &doc,
        "How do I decode a record? Give its grammar.",
        190,
        true,
    )
    .unwrap();
    assert!(out.len() <= 190);
    assert!(out.contains("~~~EBNF\nrecord = size, bytes\n~~~"), "{out}");
    assert!(out.contains("Reject a negative length."), "{out}");
    assert!(out.contains("Check the checksum."), "{out}");
}

#[test]
fn focus_stopwords_and_light_stemming_lift_natural_questions_without_corrupting_literals() {
    // 1. Stopwords in natural-language questions must not let filler sections beat content matches.
    let doc = "# API Reference\n\n\
        ## Filler Section\n\n\
        Let the caller pass a value and give how it runs when invoked.\n\n\
        ## Recovery\n\n\
        ### Errors\n\n\
        If another worker panicked while holding the lock, an error is returned.\n\n\
        ## Unrelated\n\n\
        Status updates focus on class layouts and cached entries.";
    let (focused, _) = focused_projection(
        doc,
        "Which method handles a panic and let me inspect the error condition?",
        260,
        true,
    )
    .unwrap();
    assert!(
        focused.contains("### Errors") && focused.contains("panicked"),
        "inflected panic/error section should outrank stopword-dense filler:\n{focused}"
    );
    assert!(
        !focused.contains("## Filler Section"),
        "stopword filler must not crowd out the real match:\n{focused}"
    );

    // 2. Stemmer handles common English inflections while preserving -us/-ss/-is and identifiers.
    assert_eq!(light_stem("panicked").into_cow(), "panic");
    assert_eq!(light_stem("panicking").into_cow(), "panic");
    assert_eq!(light_stem("errors").into_cow(), "error");
    assert_eq!(light_stem("entries").into_cow(), "entry");
    assert_eq!(light_stem("dropped").into_cow(), "drop");
    assert_eq!(light_stem("calling").into_cow(), "call");
    assert_eq!(light_stem("matches").into_cow(), "match");
    assert_eq!(light_stem("status").into_cow(), "status");
    assert_eq!(light_stem("focus").into_cow(), "focus");
    assert_eq!(light_stem("class").into_cow(), "class");
    assert_eq!(light_stem("clear_poison").into_cow(), "clear_poison");
    assert_eq!(light_stem("v2.4").into_cow(), "v2.4");

    // 3. Inverse guards: all-stopword queries keep their terms, and quoted stopwords survive.
    assert_eq!(scoring_terms("to be or not to be").len(), 6);
    assert!(scoring_terms(r#"check "to be" status"#).contains(&String::from("to")));
    assert!(!scoring_terms("check the status").contains(&String::from("the")));
}

#[test]
fn whole_document_find_absence_single_expand_multi_and_incomplete_honesty() {
    let md = "# Struct Mutex\n\n\
        ## Overview\n\n\
        Mutex protects shared data across threads. See [docs](https://example.com/repair_panic).\n\n\
        ## Recovery\n\n\
        #### pub fn [clear\\_poison](#method.clear_poison)(&self)\n\n\
        Clears the poisoned state since 1.77.0.\n\n\
        ## Caveats\n\n\
        Always guard panics carefully; clear_poison resets the flag on recovery.";

    // 1. Complete 0-match absence check: ignores hidden link URL, no all_terms fallback, tiny output.
    let absent = apply_find(
        md,
        "repair_panic",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(absent.result.total_matches, 0);
    assert!(absent.result.complete);
    assert!(absent.result.certified_absent);
    assert!(!absent.result.expanded);
    assert!(absent.result.matches.is_empty());
    assert!(!absent.truncated);
    assert_eq!(
        absent.content,
        "No matches for \"repair_panic\" (certified absent across complete clean document)."
    );

    // No all_terms fallback: "Mutex" and "1.77.0" both appear, but not as an exact phrase.
    let no_fallback = apply_find(
        md,
        "Mutex 1.77.0",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(no_fallback.result.total_matches, 0);
    assert!(no_fallback.result.certified_absent);

    // 2. Incomplete 0-match check: refuses to certify absence.
    let incomplete = apply_find(
        md,
        "repair_panic",
        super::ExtractionScope::Clean,
        true,
        None,
        true,
    );
    assert_eq!(incomplete.result.total_matches, 0);
    assert!(!incomplete.result.complete);
    assert!(!incomplete.result.certified_absent);
    assert_eq!(
        incomplete.content,
        "No matches for \"repair_panic\" (document incomplete; absence not certified)."
    );

    // 3. Single match auto-expands enclosing section cleanly.
    let single = apply_find(
        md,
        "1.77.0",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(single.result.total_matches, 1);
    assert!(single.result.expanded);
    assert!(!single.truncated);
    assert!(!single.result.certified_absent);
    assert_eq!(single.result.matches.len(), 1);
    assert!(
        single
            .content
            .contains("Clears the poisoned state since 1.77.0.")
            && !single.content.contains("## Overview")
            && !single.content.contains("## Caveats"),
        "{}",
        single.content
    );

    // 4. Single match inside a section larger than max_bytes trims cleanly and keeps match visible.
    let big_section = format!(
        "## Large Section\n\n{}\n\nTarget needle_token appears deep inside.\n\n{}",
        "Filler prose line for padding.\n".repeat(120),
        "Trailing text line.\n".repeat(40),
    );
    let bounded_single = apply_find(
        &big_section,
        "NEEDLE_TOKEN",
        super::ExtractionScope::Clean,
        true,
        Some(512),
        false,
    );
    assert_eq!(bounded_single.result.total_matches, 1);
    assert!(bounded_single.truncated);
    assert!(!bounded_single.result.expanded);
    assert!(
        bounded_single.content.len() <= 512,
        "{}",
        bounded_single.content.len()
    );
    assert!(
        bounded_single.content.contains("needle_token"),
        "{}",
        bounded_single.content
    );

    // 5. Markdown-escaped identifier `clear\_poison` matches once per visible occurrence (not twice via link dest).
    let multi = apply_find(
        md,
        "CLEAR_POISON",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(multi.result.total_matches, 2);
    assert!(multi.result.expanded);
    assert!(!multi.truncated);
    assert!(
        multi.content.contains("clear\\_poison")
            && multi.content.contains("## Caveats")
            && !multi.content.contains("## Overview"),
        "{}",
        multi.content
    );

    // 6. Many matches exceeding budget drop to deduplicated section-anchored snippets with exact count.
    let mut many = String::from("# Big Manual\n\n");
    for i in 1..=25 {
        many.push_str(&format!(
            "## Section {i}\n\n{}Match target_phrase in section {i}.\n\n",
            "Long background paragraph to exceed section expansion budget. ".repeat(12)
        ));
    }
    let snippets = apply_find(
        &many,
        "target_phrase",
        super::ExtractionScope::Clean,
        true,
        Some(600),
        false,
    );
    assert_eq!(snippets.result.total_matches, 25);
    assert!(!snippets.result.expanded);
    assert!(snippets.truncated);
    assert!(snippets.content.len() <= 600, "{}", snippets.content.len());
    assert!(
        snippets
            .content
            .starts_with("Found 25 matches for \"target_phrase\" across 25 section(s):"),
        "{}",
        snippets.content
    );
    assert!(!snippets.result.matches.is_empty());
    assert_eq!(
        snippets.result.matches[0].section.as_deref(),
        Some("Section 1")
    );
}

#[test]
fn find_single_match_fence_opener_and_trailing_unclosed_fence_never_panic_or_leak() {
    // C1 reproducer: hit lands inside a Markdown fence opener line (`~~~rust extra`).
    let doc = format!(
        "{}\n\n~~~rust extra\n{}\n~~~",
        "a".repeat(200),
        "b".repeat(200)
    );
    for budget in [12, 24, 48, 64, 96, 128] {
        let out = apply_find(
            &doc,
            "rust",
            super::ExtractionScope::Clean,
            true,
            Some(budget),
            false,
        );
        assert_eq!(out.result.total_matches, 1);
        assert!(
            out.content.len() <= budget,
            "budget={budget}: len={}",
            out.content.len()
        );
        assert!(
            open_fence_at(&out.content, out.content.len()).is_none(),
            "budget={budget}: unclosed fence in {:?}",
            out.content
        );
    }

    // Astra M4 / Opus L1: window ends after a subsequent opening fence without reaching its closer.
    let trailing_fence = format!(
        "{}\n\nTarget marker_before_fence appears here.\n\n~~~python\n{}\n~~~",
        "Intro prose line.\n".repeat(30),
        "print('code line')\n".repeat(40),
    );
    for budget in [80, 120, 160, 220] {
        let out = apply_find(
            &trailing_fence,
            "marker_before_fence",
            super::ExtractionScope::Clean,
            true,
            Some(budget),
            false,
        );
        assert_eq!(out.result.total_matches, 1);
        assert!(
            out.content.len() <= budget,
            "budget={budget}: {}",
            out.content
        );
        assert!(
            out.content.contains("marker_before_fence"),
            "budget={budget}: {}",
            out.content
        );
        assert!(
            open_fence_at(&out.content, out.content.len()).is_none(),
            "budget={budget}: unclosed fence in {:?}",
            out.content
        );
    }
}

#[test]
fn find_markdown_unescaping_visible_emphasis_code_spans_and_raw_targets() {
    // Escaped paths, preprocessor `#` lines, inline emphasis, and inline code spans all match!
    let md = "# Config\n\n\
        Path: /etc/my\\_app/config\\_file.toml\n\n\
        Macro: \\#define MAX\\_SIZE 1024\n\n\
        Read the **important** note and *subtle* detail and __bold__ word and _italic_ cue.\n\n\
        Run `cargo` build on `my_var` and `` `quoted` ``.\n\n\
        Identifiers my_app and clear_poison keep underscores intact.\n\n\
        Link: [API Guide](https://docs.example.org/v2/my_endpoint) and [Local](/var/log/app.log).\n";

    for query in [
        "/etc/my_app/config_file.toml",
        "#define MAX_SIZE",
        "important note",
        "subtle detail",
        "bold word",
        "italic cue",
        "cargo build",
        "my_var",
        "my_app and clear_poison",
        "https://docs.example.org/v2/my_endpoint",
        "/var/log/app.log",
    ] {
        let out = apply_find(md, query, super::ExtractionScope::Clean, true, None, false);
        assert_eq!(
            out.result.total_matches, 1,
            "query={query:?} got {}",
            out.result.total_matches
        );
    }

    // Hidden link destination still does NOT match ordinary non-URL identifier queries.
    let hidden = apply_find(
        md,
        "my_endpoint",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(hidden.result.total_matches, 0);
    assert!(hidden.result.certified_absent);

    // URL query appearing in BOTH visible text and raw text deduplicates to 1 match.
    let url_md = "Visit https://example.com/status today.";
    let url_out = apply_find(
        url_md,
        "https://example.com/status",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(url_out.result.total_matches, 1);

    // End-to-end HTML rendering for escaped path, strong, and code tags.
    let url = ::url::Url::parse("https://example.org/docs").unwrap();
    let html = r#"<html><body><main>
        <p>/etc/my_app/config_file.toml</p>
        <p>#define MAX_SIZE 64</p>
        <p><strong>important</strong> note</p>
        <p>Run <code>cargo</code> build</p>
    </main></body></html>"#;
    for q in [
        "/etc/my_app/config_file.toml",
        "#define MAX_SIZE",
        "important note",
        "cargo build",
    ] {
        let doc = super::extract_document(
            html,
            &url,
            Some("text/html"),
            &super::ExtractOptions {
                find: Some(q.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            doc.find_result.as_ref().unwrap().total_matches,
            1,
            "html query={q:?} content={:?}",
            doc.content
        );
    }
}

#[test]
fn find_unicode_case_fold_expansion_does_not_skip_aligned_match() {
    // `"sß"` folds to `"sss"`: `0..2` ends mid-`ß` and must advance by 1 char to find `1..3` (`"ß"`).
    assert_eq!(find_all_folded_spans("sß", "ss"), vec![(1, 3)]);
    assert_eq!(find_all_folded_spans("sß", "ß"), vec![(1, 3)]);
    assert_eq!(find_all_folded_spans("sß", "s"), vec![(0, 1)]);
    assert_eq!(find_all_folded_spans("ßs", "ss"), vec![(0, 2)]);
    assert_eq!(find_all_folded_spans("ßß", "ss"), vec![(0, 2), (2, 4)]);
    assert_eq!(find_all_folded_spans("fﬁ", "fi"), vec![(1, 4)]);

    let out = apply_find(
        "Prefix sß suffix",
        "ss",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(out.result.total_matches, 1);
    assert!(out.content.contains("sß"));
}

#[test]
fn find_exact_newlines_duplicate_sections_default_budget_and_plain_text_focus() {
    // M3: exact newline semantics (no synthetic `\n\n` injected between heading and body).
    let single_nl = "# Alpha\nBeta line";
    assert_eq!(
        apply_find(
            single_nl,
            "# Alpha\nBeta",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );
    assert_eq!(
        apply_find(
            single_nl,
            "# Alpha\n\nBeta",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        0
    );

    // L2: duplicate section names (`## Details` twice) count as 2 sections and keep both snippets.
    let filler = "Padding prose to push output into snippet fallback mode. ".repeat(10);
    let dup_sections = format!(
        "# Guide\n\n## Details\n\n{filler}\nretry_limit = 3\n\n## Details\n\n{filler}\nretry_limit = 3"
    );
    let dup_out = apply_find(
        &dup_sections,
        "retry_limit",
        super::ExtractionScope::Clean,
        true,
        Some(400),
        false,
    );
    assert_eq!(dup_out.result.total_matches, 2);
    assert!(
        dup_out
            .content
            .starts_with("Found 2 matches for \"retry_limit\" across 2 section(s):"),
        "{}",
        dup_out.content
    );
    assert_eq!(dup_out.result.matches.len(), 2);

    // L3: default 8 KiB budget applies even on huge absence queries when `max_bytes` is `None`.
    let huge_query = "x".repeat(DEFAULT_FIND_MAX_BYTES + 2048);
    let huge_absent = apply_find(
        "Short doc",
        &huge_query,
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(huge_absent.result.total_matches, 0);
    assert!(huge_absent.truncated);
    assert!(huge_absent.content.len() <= DEFAULT_FIND_MAX_BYTES);

    // H11: single gigantic line with thousands of hits stays fast (O(N)) with exact total_matches.
    let mega_line = "foo ".repeat(25_000);
    let mega_out = apply_find(
        &mega_line,
        "foo",
        super::ExtractionScope::Clean,
        false,
        Some(512),
        false,
    );
    assert_eq!(mega_out.result.total_matches, 25_000);
    assert!(mega_out.content.len() <= 512);

    // M2: plain-text `--focus` must NOT strip Markdown `[text](url)` destinations.
    let plain = "Call matrix[idx](foo_bar) to inspect values.";
    let plain_opts = super::ExtractOptions {
        format: super::OutputFormat::Text,
        focus: Some("matrix foo_bar".into()),
        ..Default::default()
    };
    let plain_doc = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
        None,
        plain.to_string(),
        false,
    ))
    .finish(&plain_opts, false, false);
    assert_eq!(plain_doc.focus_outcome, Some(super::FocusOutcome::Ranked));
    assert!(plain_doc.warning.is_none(), "{:?}", plain_doc.warning);
}

#[test]
fn find_and_focus_handle_literal_backslashes_without_hanging() {
    let md = "# Paths\n\nWindows path C:\\Users\\alice and TeX \\alpha and trailing \\";
    for query in [r"C:\Users\alice", r"\alpha", r"trailing \"] {
        let out = apply_find(md, query, super::ExtractionScope::Clean, true, None, false);
        assert_eq!(
            out.result.total_matches, 1,
            "query={query:?} content={:?}",
            out.content
        );
    }
    let focus_doc = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
        None,
        md.to_string(),
        false,
    ))
    .finish(
        &super::ExtractOptions {
            focus: Some(r#""C:\Users\alice" "\alpha""#.into()),
            ..Default::default()
        },
        false,
        false,
    );
    assert_eq!(focus_doc.focus_outcome, Some(super::FocusOutcome::Ranked));
    assert!(focus_doc.warning.is_none(), "{:?}", focus_doc.warning);
}

#[test]
fn find_single_match_does_not_match_synthetic_truncated_suffix() {
    let doc = format!(
        "## Long Section\n\n{}\n\nReal truncated marker is past max_bytes.\n",
        "Routine filler prose line for budget padding.\n".repeat(40),
    );
    for is_markdown in [true, false] {
        let out = apply_find(
            &doc,
            "truncated",
            super::ExtractionScope::Clean,
            is_markdown,
            Some(180),
            false,
        );
        assert_eq!(out.result.total_matches, 1);
        assert!(out.truncated && !out.result.expanded);
        assert!(out.content.len() <= 180, "{}", out.content.len());
        assert!(
            out.content.contains("Real truncated marker"),
            "is_markdown={is_markdown}: {:?}",
            out.content
        );
    }
}

#[test]
fn find_multi_match_cross_section_extends_running_range() {
    let md = "# a\nb\n# a\nb\n# a";
    let out = apply_find(
        md,
        "b\n# a",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(out.result.total_matches, 2);
    assert!(out.result.expanded && !out.truncated);
    assert_eq!(out.content, md);
}

#[test]
fn focus_visible_markdown_matches_emphasis_and_escaped_links() {
    let md = "# Notes\n\nRead **important** note and literal \\[x\\](foo\\_bar) plus [guide](https://example.org/hidden_dest) and `_TaskGroup_`.";
    let hit = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
        None,
        md.to_string(),
        false,
    ))
    .finish(
        &super::ExtractOptions {
            focus: Some(r#"Read "important note" foo_bar"#.into()),
            ..Default::default()
        },
        false,
        false,
    );
    assert_eq!(hit.focus_outcome, Some(super::FocusOutcome::Ranked));
    assert!(hit.warning.is_none(), "{:?}", hit.warning);

    // Inverse false-positive checks: link destination and code-span `_TaskGroup_` must NOT match.
    for absent_lit in ["hidden_dest", "TaskGroup"] {
        let miss = super::ExtractedDocumentDraft::from(super::ExtractedDocument::plain(
            None,
            md.to_string(),
            false,
        ))
        .finish(
            &super::ExtractOptions {
                focus: Some(format!("Read {absent_lit}")),
                ..Default::default()
            },
            false,
            false,
        );
        assert_eq!(
            miss.focus_outcome,
            Some(super::FocusOutcome::MissingLiteral),
            "absent_lit={absent_lit}: {:?}",
            miss.warning
        );
    }
}

#[test]
fn find_pathological_unmatched_brackets_and_nested_links_stay_linear() {
    let unmatched = format!("{}]( needle", "[".repeat(20_000));
    let out = apply_find(
        &unmatched,
        "needle",
        super::ExtractionScope::Clean,
        true,
        Some(512),
        false,
    );
    assert_eq!(out.result.total_matches, 1);

    let nested = format!(
        "{}deep_needle{}",
        "[".repeat(40),
        "](https://e.co)".repeat(40)
    );
    let nested_out = apply_find(
        &nested,
        "deep_needle",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(nested_out.result.total_matches, 1);
    assert!(nested_out.content.contains("deep_needle"));
}

#[test]
fn find_round2_linear_pathologies_and_unicode_cursor() {
    // 1. Dense single-line hits stay O(N) via `LineBoundsScanner` fast path.
    let single_line = "x".repeat(500_000);
    let dense = apply_find(
        &single_line,
        "x",
        super::ExtractionScope::Clean,
        false,
        Some(4096),
        false,
    );
    assert_eq!(dense.result.total_matches, 500_000);
    assert!(!dense.result.expanded && dense.content.len() <= 4096);

    let unique_single_line: String = (0..20_000).map(|i| format!("x{i:05} ")).collect();
    let dense_unique = apply_find(
        &unique_single_line,
        "x",
        super::ExtractionScope::Clean,
        false,
        Some(1024),
        false,
    );
    assert_eq!(dense_unique.result.total_matches, 20_000);
    assert!(dense_unique.truncated && !dense_unique.result.expanded);

    // Multiline spans still track exact single-line cache boundaries.
    let multi = "aa\nbb\ncc\ndd";
    let mut scanner = LineBoundsScanner::new(multi, true);
    assert_eq!(scanner.bounds_for((1, 4)), (0, 5)); // spans "a\nb" -> lines 0..1
    assert_eq!(scanner.bounds_for((4, 5)), (3, 5)); // second "b" on line 1 (O(1) cache hit)
    assert_eq!(scanner.bounds_for((6, 8)), (6, 8)); // "cc" on line 2

    // 2. KMP linear Unicode folded matcher handles overlapping boundary rejection in O(N + M).
    let eszett_text = "ß".repeat(4_000);
    let eszett_needle = "s".repeat(4_001);
    assert!(find_all_folded_spans(&eszett_text, &eszett_needle).is_empty());

    // Zero-alloc `FoldedSourceCursor` handles multi-script text (`İ`, `ß`, `ﬀ`, Japanese, Cyrillic, accented Latin).
    let multi_script = "日本語 テスト Привет мир Äpfel Straße ﬀ İstan";
    assert_eq!(find_all_folded_spans(multi_script, "テスト").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "привет мир").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "äpfel").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "strasse").len(), 1);
    assert_eq!(find_all_folded_spans(multi_script, "ff").len(), 1);
    let istan = find_all_folded_spans(multi_script, "i\u{0307}stan");
    assert_eq!(istan.len(), 1);
    assert_eq!(&multi_script[istan[0].0..istan[0].1], "İstan");
    assert!(find_all_folded_spans("İ", "i").is_empty());

    // 3. Unmatched backtick runs `1..=k` stay linear via `LineBacktickIndex`.
    let mut backticks = String::new();
    for k in 1..=250 {
        for _ in 0..k {
            backticks.push('`');
        }
        backticks.push(' ');
    }
    backticks.push_str("needle");
    let bt_out = apply_find(
        &backticks,
        "needle",
        super::ExtractionScope::Clean,
        true,
        Some(512),
        false,
    );
    assert_eq!(bt_out.result.total_matches, 1);
    assert!(bt_out.content.contains("needle"));

    // 4. Pathological unclosed quotes/angles/parens in link destinations stay linear.
    for prefix in [
        "[a]( \"".repeat(10_000),
        format!("{} )x ", "[a](u (".repeat(10_000)),
        format!("{}>x ", "[a](<".repeat(10_000)),
        "[a]((".repeat(10_000),
    ] {
        let doc = format!("{prefix} needle");
        let out = apply_find(
            &doc,
            "needle",
            super::ExtractionScope::Clean,
            true,
            Some(512),
            false,
        );
        assert_eq!(out.result.total_matches, 1);
    }
}

#[test]
fn find_round2_link_grammar_cross_heading_long_url_and_heading_cap() {
    // Quoted link title containing unmatched `(` is recognized as a valid link; URL is hidden.
    let quoted_link = r#"Read [docs](https://example.org/abc "chapter (one") now"#;
    let found = apply_find(
        quoted_link,
        "docs now",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(found.result.total_matches, 1);
    let hidden_url = apply_find(
        quoted_link,
        "abc",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(hidden_url.result.total_matches, 0);
    assert!(hidden_url.result.certified_absent);

    // Non-link `[one](not a link)` is NOT treated as a link, so its text remains searchable.
    let non_link = "Just [one](not a link) here.";
    let non_link_out = apply_find(
        non_link,
        "not a link",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(non_link_out.result.total_matches, 1);

    // Cross-heading multi-match with empty heading body rejects block expansion and preserves evidence.
    let cross_md = format!(
        "# token\n## More\n{}\n\n# token\n## More\n{}\n",
        "x".repeat(150),
        "x".repeat(150)
    );
    let cross_tight = apply_find(
        &cross_md,
        "token\n## More",
        super::ExtractionScope::Clean,
        true,
        Some(100),
        false,
    );
    assert_eq!(cross_tight.result.total_matches, 2);
    assert!(!cross_tight.result.expanded && cross_tight.truncated);
    assert!(cross_tight.content.len() <= 100);
    assert!(!cross_tight.content.contains("# token\n\n# token"));

    let cross_fit = apply_find(
        &cross_md,
        "token\n## More",
        super::ExtractionScope::Clean,
        true,
        Some(128),
        false,
    );
    assert_eq!(cross_fit.result.total_matches, 2);
    assert!(!cross_fit.result.expanded && !cross_fit.truncated);
    assert!(cross_fit.content.len() <= 128);
    assert!(!cross_fit.content.contains("# token\n\n# token"));
    assert_eq!(cross_fit.result.matches.len(), 2);

    let cross_out = apply_find(
        &cross_md,
        "token\n## More",
        super::ExtractionScope::Clean,
        true,
        Some(200),
        false,
    );
    assert_eq!(cross_out.result.total_matches, 2);
    assert!(!cross_out.result.expanded);
    assert!(cross_out.content.len() <= 200);
    assert_eq!(cross_out.result.matches.len(), 2);
    assert!(
        cross_out
            .result
            .matches
            .iter()
            .all(|m| m.snippet.contains("token") && m.snippet.contains("## More")),
        "{:?}",
        cross_out.result.matches
    );

    // Short visible match spanning a 500-byte URL delivers complete visible phrase within budget.
    let long_url_md = format!("Read [alpha](https://example.org/{}) beta", "x".repeat(500));
    let long_url_out = apply_find(
        &long_url_md,
        "alpha beta",
        super::ExtractionScope::Clean,
        true,
        Some(64),
        false,
    );
    assert_eq!(long_url_out.result.total_matches, 1);
    assert!(long_url_out.content.len() <= 64, "{}", long_url_out.content);
    assert!(
        long_url_out.content.contains("alpha beta"),
        "content={:?}",
        long_url_out.content
    );
    assert!(
        long_url_out.result.matches[0]
            .snippet
            .contains("alpha beta"),
        "snippet={:?}",
        long_url_out.result.matches[0].snippet
    );

    // Oversized 70 KB heading is capped in `FindMatch.section`.
    let huge_heading_md = format!("# {}\n\nfirst needle\n\nsecond needle", "H".repeat(70_000));
    let cap_out = apply_find(
        &huge_heading_md,
        "needle",
        super::ExtractionScope::Clean,
        true,
        Some(1024),
        false,
    );
    assert_eq!(cap_out.result.total_matches, 2);
    assert!(!cap_out.result.matches.is_empty());
    for m in &cap_out.result.matches {
        let sec = m.section.as_deref().unwrap();
        assert!(sec.chars().count() <= MAX_FIND_SECTION_CHARS + 1);
        assert!(sec.ends_with('…'));
    }
}

#[test]
fn focus_round2_unified_visible_phrase_span_and_plain_text_bypass() {
    // Intraword emphasis `foo**Bar**` matches `--focus fooBar`.
    let emphasis_doc = "## Intro\n\nBackground text.\n\n## Test\n\nThis is foo**Bar** in prose.";
    let (focused, _) = focus_document(emphasis_doc, "fooBar", 512, true);
    assert!(
        focused.contains("## Test") && focused.contains("foo**Bar**"),
        "{focused}"
    );

    // Hidden URL identifier `foo_bar` does NOT select that section as a literal hit in Markdown.
    let url_only = "## Wrong\n\nSee [the docs](https://example.com/foo_bar) for details.\n\n## Other\n\nUnrelated prose.";
    assert!(focused_projection(url_only, "foo_bar", 512, true).is_none());

    // Plain text (`is_markdown = false`) bypasses Markdown link stripping.
    assert!(phrase_span_for_mode(
        "See [the docs](https://example.com/foo_bar)",
        Some("foo_bar"),
        false
    )
    .is_some());
    assert!(phrase_span_for_mode(
        "See [the docs](https://example.com/foo_bar)",
        Some("foo_bar"),
        true
    )
    .is_none());
}

#[test]
fn find_round3_wide_markdown_matches_stay_linear_and_cache_line_projection() {
    let unit = format!("[alpha](https://example.org/{}) beta", "x".repeat(256));

    // 1. 2,000 wide Markdown lines stay linear (monotonic fence tracking instead of O(N^2) rescans).
    let multiline = format!("{unit}\n").repeat(2_000);
    let out = apply_find(
        &multiline,
        "alpha beta",
        super::ExtractionScope::Clean,
        true,
        Some(1024),
        false,
    );
    assert_eq!(out.result.total_matches, 2_000);
    assert!(!out.result.matches.is_empty());
    assert!(
        out.result.matches[0].snippet.contains("alpha beta"),
        "{:?}",
        out.result.matches
    );

    // 2. Repeated wide hits on a single huge line reuse cached visible projection.
    let single_line = format!("{unit} ").repeat(1_000);
    let single = apply_find(
        &single_line,
        "alpha beta",
        super::ExtractionScope::Clean,
        true,
        Some(1024),
        false,
    );
    assert_eq!(single.result.total_matches, 1_000);
    assert!(
        single.result.matches[0].snippet.contains("alpha beta"),
        "{:?}",
        single.result.matches
    );

    // 3. Monotonic fence tracking respects open/closed code blocks accurately.
    let fenced_mix = format!("```md\n{unit}\n```\n{unit}\n");
    let fenced_out = apply_find(
        &fenced_mix,
        "alpha beta",
        super::ExtractionScope::Clean,
        true,
        Some(256),
        false,
    );
    assert_eq!(fenced_out.result.total_matches, 1);
    assert!(fenced_out.result.matches[0].snippet.contains("alpha beta"));

    // 4. Per-line paren parsing stays bounded to each line (no cross-line rescan to EOF).
    let unclosed_quotes = format!("{}needle\n", "[a](x \"\n".repeat(10_000));
    let unclosed_out = apply_find(
        &unclosed_quotes,
        "needle",
        super::ExtractionScope::Clean,
        true,
        Some(256),
        false,
    );
    assert_eq!(unclosed_out.result.total_matches, 1);
}

#[test]
fn find_and_focus_round3_reference_style_markdown_links() {
    use super::{extract_document, ExtractOptions, FocusOutcome};

    let url = ::url::Url::parse("https://example.org/page.md").unwrap();
    let full_ref = "Read [the docs][d] now.\n\n[d]: https://example.org/guide";

    let found = apply_find(
        full_ref,
        "the docs now",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(found.result.total_matches, 1);

    let hidden = apply_find(
        full_ref,
        "guide",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(hidden.result.total_matches, 0);
    assert!(hidden.result.certified_absent);

    let raw_url = apply_find(
        full_ref,
        "https://example.org/guide",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(raw_url.result.total_matches, 1);

    // Collapsed `[the docs][]` and shortcut `[the docs]` reference links.
    for md in [
        "Read [the docs][] now.\n\n[THE DOCS]: https://example.org/guide",
        "Read [the docs] now.\n\n[the docs]: https://example.org/guide",
    ] {
        let hit = apply_find(
            md,
            "the docs now",
            super::ExtractionScope::Clean,
            true,
            None,
            false,
        );
        assert_eq!(hit.result.total_matches, 1, "{md}");
        let miss = apply_find(
            md,
            "guide",
            super::ExtractionScope::Clean,
            true,
            None,
            false,
        );
        assert_eq!(miss.result.total_matches, 0, "{md}");
        assert!(miss.result.certified_absent, "{md}");
    }

    // Unresolved `[unknown][missing]` stays visible prose.
    let unresolved = "Keep [unknown][missing] visible.\n\n[d]: https://example.org/guide";
    let unres_hit = apply_find(
        unresolved,
        "[unknown][missing]",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(unres_hit.result.total_matches, 1);

    // Reference definition inside a fenced code block remains literal code, not a hidden definition.
    let fenced_def = "Read [the docs][d] now.\n\n```md\n[d]: https://example.org/guide\n```";
    assert_eq!(
        apply_find(
            fenced_def,
            "guide",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );

    // Cross-section `--focus` resolves reference links without false missing-literal warnings.
    let cross_section = "## Intro\n\nUnrelated.\n\n## Guide\n\nRead [the docs][d] now.\n\n## Refs\n\n[d]: https://example.org/guide";
    let focused = extract_document(
        cross_section,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            focus: Some("\"the docs now\"".into()),
            max_bytes: Some(128),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(focused.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(focused.warning.is_none(), "{:?}", focused.warning);
    assert!(
        focused.content.contains("[the docs][d]"),
        "{}",
        focused.content
    );
}

#[test]
fn focus_round3_url_literal_parity_with_find() {
    use super::{extract_document, ExtractOptions, FocusOutcome};

    let url = ::url::Url::parse("https://example.com/docs.md").unwrap();
    let md = "Read the [install docs](https://example.com/guide/install) before starting.";

    let doc = extract_document(
        md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            focus: Some("\"https://example.com/guide/install\"".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(doc.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(doc.warning.is_none(), "{:?}", doc.warning);
    assert!(doc.content.contains("https://example.com/guide/install"));

    // Multi-section URL literal selects the right section and avoids missing-literal warnings.
    let multi = "## Intro\n\nBackground text.\n\n## Links\n\nSee [install docs](https://example.com/guide/install) and [anchor](#setup-steps) and [api](/v1/items).";
    for query in [
        "\"https://example.com/guide/install\"",
        "\"#setup-steps\"",
        "\"/v1/items\"",
    ] {
        let out = extract_document(
            multi,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                focus: Some(query.into()),
                max_bytes: Some(256),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.focus_outcome, Some(FocusOutcome::Ranked), "{query}");
        assert!(out.warning.is_none(), "{query}: {:?}", out.warning);
        assert!(out.content.contains("## Links"), "{query}: {}", out.content);
    }
}

#[test]
fn focus_round3_tight_budget_preserves_phrase_spanning_hidden_url() {
    use super::{extract_document, ExtractOptions, FocusOutcome};

    let url = ::url::Url::parse("https://example.org/doc.md").unwrap();
    let long_url = "x".repeat(500);
    for md in [
        format!("Read [alpha](https://example.org/{long_url}) beta now."),
        format!("## Guide\n\nRead [alpha](https://example.org/{long_url}) beta now."),
    ] {
        let doc = extract_document(
            &md,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                focus: Some("\"alpha beta\"".into()),
                max_bytes: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            doc.content.len() <= 64,
            "len={} content={:?}",
            doc.content.len(),
            doc.content
        );
        assert!(
            doc.content.contains("alpha beta"),
            "content={:?}",
            doc.content
        );
        assert_eq!(
            doc.focus_outcome,
            Some(FocusOutcome::Ranked),
            "{:?}",
            doc.warning
        );
        assert!(doc.warning.is_none(), "{:?}", doc.warning);
    }
}

#[test]
fn round4_linear_comments_nested_brackets_indented_code_and_raw_target_priority() {
    use super::{extract_document, ExtractOptions, FocusOutcome};
    use std::time::{Duration, Instant};

    let url = ::url::Url::parse("https://example.org/doc.md").unwrap();

    // 1. O(N) inline comment scanning with trailing or interleaved backticks.
    let many_comments = format!("Title\n\n{} tail `code`", "a<!--x-->".repeat(20_000));
    let many_ranges = cmark::html_comment_ranges(&many_comments);
    let t0 = Instant::now();
    let stripped = section_text_with_comments(&many_comments, &many_ranges);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "many_comments took {:?}",
        t0.elapsed()
    );
    assert!(stripped.ends_with(" tail `code`"));

    let interleaved = format!("Title\n\n{}", "word<!-- ref -->`code` ".repeat(2_000));
    let interleaved_ranges = cmark::html_comment_ranges(&interleaved);
    let t1 = Instant::now();
    let stripped_inter = section_text_with_comments(&interleaved, &interleaved_ranges);
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "interleaved took {:?}",
        t1.elapsed()
    );
    assert!(!stripped_inter.contains("<!--"));
    assert!(stripped_inter.contains("word`code`"));

    // 2. O(N) nested brackets with defined ref, plus preserved nested display text `[![alt](img)][d]`.
    let nested = format!(
        "{}inner{}\n\n[d]: /ref",
        "[".repeat(8_000),
        "]".repeat(8_000)
    );
    let t2 = Instant::now();
    let nested_find = apply_find(
        &nested,
        "inner",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert!(
        t2.elapsed() < Duration::from_secs(2),
        "nested brackets took {:?}",
        t2.elapsed()
    );
    assert_eq!(nested_find.result.total_matches, 1);

    let badge = "See [![alt](/pic.png)][d] now.\n\n[d]: https://example.org/secret";
    assert_eq!(
        apply_find(
            badge,
            "alt",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );
    let badge_hidden = apply_find(
        badge,
        "secret",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(badge_hidden.result.total_matches, 0);
    assert!(badge_hidden.result.certified_absent);

    // 3. Indented Markdown code blocks preserve literal search content; paragraph continuations do not.
    let indented_inline = "A guide\n\n    callbacks[i](payload)";
    let hit_inline = apply_find(
        indented_inline,
        "payload",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(hit_inline.result.total_matches, 1);

    let indented_ref = "A guide\n\n    [queue][pending]\n\n[pending]: /ok";
    let hit_ref = apply_find(
        indented_ref,
        "pending",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(hit_ref.result.total_matches, 1);

    let tab_code = "A guide\n\n\tcallbacks[i](tabpayload)";
    assert_eq!(
        apply_find(
            tab_code,
            "tabpayload",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );

    // Inverse false-positive: 4-space continuation line inside a paragraph is NOT indented code.
    let continuation = "Read the docs\n    [click here](https://example.org/hidden_target)";
    let cont_miss = apply_find(
        continuation,
        "hidden_target",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(cont_miss.result.total_matches, 0);
    assert!(cont_miss.result.certified_absent);

    // 4. Raw-target `priority_phrase` parity under tight focus budgets.
    let endpoints = format!(
        "## Endpoints\n\nv1 routes. {}[inventory](/v1/items)",
        "words ".repeat(32)
    );
    let (direct_focused, _) = focus_document(&endpoints, "\"/v1/items\"", 64, true);
    assert!(
        direct_focused.len() <= 64 && direct_focused.contains("[inventory](/v1/items)"),
        "direct_focused={direct_focused:?}"
    );
    for query in ["\"/v1/items\"", "endpoints \"/v1/items\""] {
        let focused = extract_document(
            &endpoints,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                focus: Some(query.into()),
                max_bytes: Some(64),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            focused.content.len() <= 64,
            "{query}: len={} content={:?}",
            focused.content.len(),
            focused.content
        );
        assert!(
            focused
                .content
                .contains("[inventory](https://example.org/v1/items)"),
            "{query}: content={:?}",
            focused.content
        );
        assert_eq!(
            focused.focus_outcome,
            Some(FocusOutcome::Ranked),
            "{query}: {:?}",
            focused.warning
        );
        assert!(focused.warning.is_none(), "{query}: {:?}", focused.warning);
    }
}

#[test]
fn round5_list_aware_indented_code_and_wide_line_code_cache() {
    use super::{extract_document, ExtractOptions};
    use std::time::{Duration, Instant};

    let url = ::url::Url::parse("https://example.org/guide").unwrap();

    // 1. HTML `<ol>` with 11 multi-paragraph items: 4-space continuation under `10. ` / `11. `
    //    is a list paragraph (NOT indented code), so visible text matches and link URLs stay hidden.
    let mut ol_html = String::from("<html><body><main><h1>Setup</h1><ol>");
    for k in 1..=11 {
        ol_html.push_str(&format!(
            "<li><p>Step {k} intro.</p><p>Then open the <a href=\"/s{k}\">settings panel{k}</a> now.</p></li>"
        ));
    }
    ol_html.push_str("</ol></main></body></html>");

    let panel10 = extract_document(
        &ol_html,
        &url,
        Some("text/html; charset=utf-8"),
        &ExtractOptions {
            find: Some("open the settings panel10".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let fr10 = panel10.find_result.as_ref().unwrap();
    assert_eq!(fr10.total_matches, 1, "{panel10:?}");
    assert!(fr10.complete && !fr10.certified_absent);

    let all_steps = extract_document(
        &ol_html,
        &url,
        Some("text/html; charset=utf-8"),
        &ExtractOptions {
            find: Some("Then open the settings".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(all_steps.find_result.as_ref().unwrap().total_matches, 11);

    let hidden_url = extract_document(
        &ol_html,
        &url,
        Some("text/html; charset=utf-8"),
        &ExtractOptions {
            find: Some("example.org/s10".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let fr_url = hidden_url.find_result.as_ref().unwrap();
    assert_eq!(fr_url.total_matches, 0);
    assert!(fr_url.complete && fr_url.certified_absent);

    // 2. Native Markdown list continuation under `- ` (content indent 2, line indent 4 < 2 + 4).
    let list_md = "- Install the tool.\n\n    Then run *quick start* with [the wizard](https://example.org/hidden_wiz) today.";
    let wiz_hit = apply_find(
        list_md,
        "with the wizard today",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(wiz_hit.result.total_matches, 1);
    let wiz_hidden = apply_find(
        list_md,
        "hidden_wiz",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(wiz_hidden.result.total_matches, 0);
    assert!(wiz_hidden.result.certified_absent);

    // Inverse guards: 6 spaces under `- `, 8 spaces under `10. `, and 4 spaces after exiting list
    // ARE genuine indented code blocks.
    for code_md in [
        "- Install the tool.\n\n      callbacks[i](payload)",
        "10. Step ten.\n\n        callbacks[i](payload)",
        "10. Step ten.\n\nOutside.\n\n    callbacks[i](payload)",
        "10. Step ten.\n# Next\n    callbacks[i](payload)",
    ] {
        let hit = apply_find(
            code_md,
            "payload",
            super::ExtractionScope::Clean,
            true,
            None,
            false,
        );
        assert_eq!(hit.result.total_matches, 1, "code_md={code_md:?}");
    }

    // Link-ref-shaped line inside an active paragraph does not end the paragraph, and inline
    // triple-backtick spans (` ```code``` `) are not fenced code openers.
    let ref_in_para =
        "Read this\n[note]: https://example.org/a\n    [click](https://example.org/hidden_ref)";
    let ref_miss = apply_find(
        ref_in_para,
        "hidden_ref",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(ref_miss.result.total_matches, 0);
    assert!(ref_miss.result.certified_absent);

    let inline_bt = "```code``` [click](https://example.org/hidden_bt)";
    assert_eq!(
        apply_find(
            inline_bt,
            "code click",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );
    assert_eq!(
        apply_find(
            inline_bt,
            "hidden_bt",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        0
    );

    // Section starting with indented code preserves its 4-space indent in subblock fallback,
    // whereas list continuation subblocks do not retain spurious 4-space code indentation.
    let code_sec = format!(
        "## Code\n\n    callbacks[i](payload)\n\n{}\n\n    other[j](payload)",
        "filler ".repeat(400)
    );
    let subblock_code = apply_find(
        &code_sec,
        "payload",
        super::ExtractionScope::Clean,
        true,
        Some(512),
        false,
    );
    assert_eq!(subblock_code.result.total_matches, 2);
    assert!(
        subblock_code.content.contains("    callbacks[i](payload)"),
        "{}",
        subblock_code.content
    );

    // Oversized URL inside a list continuation still renders a visible snippet using full list state.
    let long_list_url = format!(
        "10. Step ten.\n\n    Open [settings panel](https://example.org/{}) now.",
        "x".repeat(300)
    );
    let long_list_out = apply_find(
        &long_list_url,
        "Open settings panel now",
        super::ExtractionScope::Clean,
        true,
        Some(120),
        false,
    );
    assert_eq!(long_list_out.result.total_matches, 1);
    assert!(
        long_list_out.content.contains("Open settings panel now"),
        "{}",
        long_list_out.content
    );

    // 3. Wide single-line regression (Astra P0-1): 4,000 wide matches on a single 1.16 MB line
    //    must cache code classification per `line_start` and finish well under 2s.
    let unit = format!("[alpha](https://example.org/{}) beta ", "x".repeat(256));
    let huge_line = unit.repeat(4_000);
    let t0 = Instant::now();
    let wide_out = apply_find(
        &huge_line,
        "alpha beta",
        super::ExtractionScope::Clean,
        true,
        Some(1024),
        false,
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "wide single-line --find took {:?}",
        t0.elapsed()
    );
    assert_eq!(wide_out.result.total_matches, 4_000);
    assert!(wide_out.content.len() <= 1024);
    assert!(wide_out.content.contains("alpha beta"));

    // Also exercise cached `in_code == true` on a single huge indented code line.
    let huge_code_line = format!("    {}", unit.repeat(4_000));
    let t1 = Instant::now();
    let wide_code_out = apply_find(
        &huge_code_line,
        &unit,
        super::ExtractionScope::Clean,
        true,
        Some(1024),
        false,
    );
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "wide indented code single-line --find took {:?}",
        t1.elapsed()
    );
    assert_eq!(wide_code_out.result.total_matches, 4_000);
}

#[test]
fn round6_blockquote_code_unified_fences_and_literal_focus() {
    use super::{extract_document, truncate_markdown, ExtractOptions, FocusOutcome};
    use std::time::{Duration, Instant};

    let url = ::url::Url::parse("https://example.org/docs").unwrap();

    // 1. HTML `<blockquote><pre><code>` preserves literal code identifiers, underscores, and
    //    `[name](arg)` expressions for `--find`.
    let bq_py = "<html><body><main><blockquote><pre><code>class Foo:\n    def __init__(self, *args, **kwargs):\n        cb = handlers[name](self)</code></pre></blockquote></main></body></html>";
    for query in ["__init__", "(self)"] {
        let out = extract_document(
            bq_py,
            &url,
            Some("text/html; charset=utf-8"),
            &ExtractOptions {
                find: Some(query.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = out.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "query={query:?} out={out:?}");
        assert!(fr.complete && !fr.certified_absent);
    }

    let bq_js = "<html><body><main><blockquote><pre><code class=\"language-js\">callbacks[i](payload)</code></pre></blockquote></main></body></html>";
    let js_out = extract_document(
        bq_js,
        &url,
        Some("text/html; charset=utf-8"),
        &ExtractOptions {
            find: Some("payload".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(js_out.find_result.as_ref().unwrap().total_matches, 1);

    // Inverse guard: prose link URLs inside blockquotes remain hidden, and non-`>` lines close
    // an unclosed blockquote fence.
    let bq_prose =
        "<blockquote><p>Read <a href=\"https://example.org/hidden_q\">docs</a></p></blockquote>";
    let prose_miss = extract_document(
        bq_prose,
        &url,
        Some("text/html; charset=utf-8"),
        &ExtractOptions {
            find: Some("hidden_q".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(prose_miss.find_result.as_ref().unwrap().total_matches, 0);
    assert!(prose_miss.find_result.as_ref().unwrap().certified_absent);

    let bq_indented = ">     callbacks[i](payload)";
    assert_eq!(
        apply_find(
            bq_indented,
            "payload",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );

    let bq_unclosed_then_prose =
        "> ```js\n> callbacks[i](payload)\nOutside [link](https://example.org/hidden_out)";
    assert_eq!(
        apply_find(
            bq_unclosed_then_prose,
            "payload",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );
    let outside_miss = apply_find(
        bq_unclosed_then_prose,
        "hidden_out",
        super::ExtractionScope::Clean,
        true,
        None,
        false,
    );
    assert_eq!(outside_miss.result.total_matches, 0);
    assert!(outside_miss.result.certified_absent);
    assert!(open_fence_at(bq_unclosed_then_prose, bq_unclosed_then_prose.len()).is_none());

    // Astra P2: deeply nested list and quote markers stay strictly linear once depth limit hits.
    let deep_lists = format!("{}end", "- ".repeat(20_000));
    let deep_quotes = format!("{}end", "> ".repeat(20_000));
    let t0 = Instant::now();
    assert_eq!(
        apply_find(
            &deep_lists,
            "end",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );
    assert_eq!(
        apply_find(
            &deep_quotes,
            "end",
            super::ExtractionScope::Clean,
            true,
            None,
            false
        )
        .result
        .total_matches,
        1
    );
    assert!(open_fence_at(&deep_lists, deep_lists.len()).is_none());
    assert!(open_fence_at(&deep_quotes, deep_quotes.len()).is_none());
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "deep marker scan took {:?}",
        t0.elapsed()
    );

    // 2. Unified CommonMark fence grammar: list-nested fence closes cleanly on `--find --max-bytes 85`,
    //    inline triple-backticks and 4-space indented backticks never open fences.
    let list_fence = "- ```js\n  callbacks[i](payload)\n  ```\n\nDone.";
    let list_find = extract_document(
        list_fence,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("payload".into()),
            max_bytes: Some(85),
            ..Default::default()
        },
    )
    .unwrap();
    let lfr = list_find.find_result.as_ref().unwrap();
    assert_eq!(lfr.total_matches, 1, "{list_find:?}");
    assert!(!list_find.truncated, "{list_find:?}");
    assert_eq!(list_find.content.matches("```").count(), 2, "{list_find:?}");
    assert!(open_fence_at(&list_find.content, list_find.content.len()).is_none());

    let inline_bt_doc = format!(
        "# Guide\n\n```npm install pleb``` is the install command.\n\n## Usage\n\n{}\n\n## Config\n\nSet the config value here.",
        "Run the command with standard flags to inspect pages cleanly. ".repeat(14)
    );
    let sliced = extract_document(
        &inline_bt_doc,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            max_bytes: Some(600),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(sliced.truncated);
    assert_eq!(
        sliced.content.matches("```").count(),
        2,
        "{}",
        sliced.content
    );
    assert!(!sliced.content.contains("\n```\n"), "{}", sliced.content);
    assert!(open_fence_at(&sliced.content, sliced.content.len()).is_none());

    let resumed = extract_document(
        &inline_bt_doc,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            offset: sliced.next_offset.unwrap(),
            max_bytes: Some(600),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!resumed.content.starts_with("```"), "{}", resumed.content);
    assert!(!resumed.content.contains("\n```"), "{}", resumed.content);
    assert!(open_fence_at(&resumed.content, resumed.content.len()).is_none());

    // Mid-line offset inside inline triple-backtick code span never reopens a bogus fence.
    let mid_inline = inline_bt_doc.find("install pleb").unwrap();
    let mid_resumed = extract_document(
        &inline_bt_doc,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            offset: mid_inline,
            max_bytes: Some(200),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        mid_resumed.content.starts_with("install pleb"),
        "{}",
        mid_resumed.content
    );
    assert!(open_fence_at(&mid_resumed.content, mid_resumed.content.len()).is_none());

    let focused_inline = extract_document(
        &inline_bt_doc,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            focus: Some("config value".into()),
            max_bytes: Some(400),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(focused_inline.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(
        focused_inline
            .content
            .contains("Set the config value here."),
        "{}",
        focused_inline.content
    );
    assert_eq!(
        focused_inline.content.matches("```").count(),
        2,
        "{}",
        focused_inline.content
    );
    assert!(
        !focused_inline.content.contains("\n```\n"),
        "{}",
        focused_inline.content
    );
    assert!(open_fence_at(&focused_inline.content, focused_inline.content.len()).is_none());

    // 4-space indented triple backticks are indented code, not a fence opener.
    let indented_bt = "Intro\n\n    ```\n    code\n\nAfter.";
    assert!(open_fence_at(indented_bt, indented_bt.len()).is_none());

    // Exhaustive byte sweep over blockquote, list-nested, and list+blockquote fenced code blocks.
    for container_md in [
        "> ```js\n> callbacks[i](payload)\n> ```\n\nAfter.",
        "- ```js\n  callbacks[i](payload)\n  ```\n\nDone.",
        "- > ```js\n  > callbacks[i](payload)\n  > ```\n\nDone.",
    ] {
        for max_bytes in 0..=container_md.len() {
            let (out, truncated) = truncate_markdown(container_md, max_bytes);
            assert!(
                out.len() <= max_bytes,
                "max_bytes={max_bytes}: len={} out={out:?}",
                out.len()
            );
            assert_eq!(truncated, max_bytes < container_md.len());
            assert!(
                open_fence_at(&out, out.len()).is_none(),
                "unclosed fence at max_bytes={max_bytes} for {container_md:?}: {out:?}"
            );
        }
    }

    // 6. Literal-source (`text/plain`) `--focus` preserves HTML comments just like `--find`,
    //    and preserves transcript timestamp splitting.
    let plain_cfg = "# Config\ncfg = '<!-- needle -->'\n\n# Next\nsomething";
    let plain_find = extract_document(
        plain_cfg,
        &url,
        Some("text/plain"),
        &ExtractOptions {
            find: Some("needle".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(plain_find.find_result.as_ref().unwrap().total_matches, 1);

    let plain_focus = extract_document(
        plain_cfg,
        &url,
        Some("text/plain"),
        &ExtractOptions {
            focus: Some("needle".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        plain_focus.focus_outcome,
        Some(FocusOutcome::Ranked),
        "{plain_focus:?}"
    );
    assert!(plain_focus.warning.is_none(), "{:?}", plain_focus.warning);
    assert!(
        plain_focus.content.contains("<!-- needle -->"),
        "{}",
        plain_focus.content
    );

    let vtt_doc = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n# Opening intro\n\n00:00:05.000 --> 00:00:08.000\ncfg = '<!-- cue_needle -->'\n\n00:00:10.000 --> 00:00:12.000\nclosing words\n";
    let vtt_focus = extract_document(
        vtt_doc,
        &::url::Url::parse("https://example.org/talk.vtt").unwrap(),
        Some("text/vtt"),
        &ExtractOptions {
            focus: Some("cue_needle".into()),
            max_bytes: Some(120),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(vtt_focus.focus_outcome, Some(FocusOutcome::Ranked));
    assert!(
        vtt_focus.content.contains("cue_needle"),
        "{}",
        vtt_focus.content
    );
}

#[test]
fn round7_container_fences_and_list_underindent_termination() {
    use super::{extract_document, ExtractOptions};
    use crate::extract::markdown::open_fence_at;

    let url = ::url::Url::parse("https://example.org/doc.md").unwrap();

    // 1. Quoted fence `--focus payload --max-bytes 160` preserves `> ` on every synthetic marker,
    //    keeps fences balanced, and keeps `callbacks[i](payload)` code-protected.
    let mut quoted_focus_md = String::from("# Guide\n\n> ~~~js\n");
    for i in 0..24 {
        quoted_focus_md.push_str(&format!("> const before_{i} = {i};\n"));
    }
    quoted_focus_md.push_str("> callbacks[i](payload);\n");
    for i in 0..24 {
        quoted_focus_md.push_str(&format!("> const after_{i} = {i};\n"));
    }
    quoted_focus_md.push_str("> ~~~");

    let focused = extract_document(
        &quoted_focus_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            focus: Some("payload".into()),
            max_bytes: Some(160),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        focused.content.len() <= 160,
        "len={} content={:?}",
        focused.content.len(),
        focused.content
    );
    assert!(
        open_fence_at(&focused.content, focused.content.len()).is_none(),
        "unbalanced fence: {:?}",
        focused.content
    );
    assert!(
        focused.content.contains("callbacks[i](payload)"),
        "expected code match in standalone top-level fence: {:?}",
        focused.content
    );
    assert!(
        markdown_visible_text_cow(&focused.content).contains("callbacks[i](payload)"),
        "code protection lost: {:?}",
        focused.content
    );

    // 2. Quoted fence `--find payload --max-bytes 400` on a long code line emits a balanced
    //    standalone top-level fence and preserves code protection.
    let quoted_long_md = format!(
        "# Guide\n\n> ```js\n> const pad = \"{}\"; callbacks[i](payload); const tail = \"{}\";\n> ```",
        "a".repeat(500),
        "b".repeat(500),
    );
    let found = extract_document(
        &quoted_long_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("payload".into()),
            max_bytes: Some(400),
            ..Default::default()
        },
    )
    .unwrap();
    let fr = found.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1, "{found:?}");
    assert!(found.content.len() <= 400, "{}", found.content.len());
    assert!(
        open_fence_at(&found.content, found.content.len()).is_none(),
        "unbalanced fence: {:?}",
        found.content
    );
    assert!(
        found.content.contains("```js\n"),
        "missing standalone top-level fence: {:?}",
        found.content
    );
    assert!(
        markdown_visible_text_cow(&found.content).contains("callbacks[i](payload)"),
        "code protection lost: {:?}",
        found.content
    );

    // 3. Ordered and unordered list-item fences paginated mid-line via `--offset` emit
    //    standalone top-level fences and balance closing fences cleanly.
    for list_md in [
        format!(
            "- ```js\n  const pad = \"{}\"; callbacks[i](payload);\n  ```\n\nDone.",
            "x".repeat(80)
        ),
        format!(
            "1. ```js\n   const pad = \"{}\"; callbacks[i](payload);\n   ```\n\nDone.",
            "x".repeat(80)
        ),
    ] {
        let mid = list_md.find("callbacks[i](payload)").unwrap();
        let page = extract_document(
            &list_md,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: mid,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            page.content.starts_with("```js\n"),
            "expected standalone top-level fence, got {:?}",
            page.content
        );
        assert!(
            open_fence_at(&page.content, page.content.len()).is_none(),
            "unbalanced list fence: {:?}",
            page.content
        );
        assert!(
            markdown_visible_text_cow(&page.content).contains("callbacks[i](payload)"),
            "code protection lost: {:?}",
            page.content
        );

        let paged = extract_document(
            &list_md,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: mid,
                max_bytes: Some(55),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(paged.content.len() <= 55, "{:?}", paged.content);
        assert!(
            open_fence_at(&paged.content, paged.content.len()).is_none(),
            "unbalanced truncated list fence: {:?}",
            paged.content
        );
    }

    // 4. List-scoped fence terminates on non-blank underindent (Astra P1-1) so subsequent
    //    headings and top-level fences are recognized properly, while blank lines remain inside
    //    valid list-owned fences.
    let underindent_md = "- ~~~js\n  a\n\n## Next\n\n~~~\nhandlers[i](payload)\n~~~";
    let ui_find = extract_document(
        underindent_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("payload".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let ui_fr = ui_find.find_result.as_ref().unwrap();
    assert_eq!(ui_fr.total_matches, 1, "{ui_find:?}");
    assert!(!ui_fr.certified_absent, "{ui_fr:?}");

    let ui_nolinks = extract_document(
        underindent_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        ui_nolinks.content.contains("handlers[i](payload)"),
        "{:?}",
        ui_nolinks.content
    );
    assert!(open_fence_at(&ui_nolinks.content, ui_nolinks.content.len()).is_none());

    let valid_blank_in_list_fence = "- ~~~js\n  a\n\n  handlers[i](payload)\n  ~~~";
    let blank_find = extract_document(
        valid_blank_in_list_fence,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("payload".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(blank_find.find_result.as_ref().unwrap().total_matches, 1);
    let blank_nolinks = extract_document(
        valid_blank_in_list_fence,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        blank_nolinks.content.contains("handlers[i](payload)"),
        "{:?}",
        blank_nolinks.content
    );
}

#[test]
fn round8_list_continuation_fence_reopen_preserves_code_container() {
    use super::{extract_document, ExtractOptions};
    use ::url::Url;
    let url = Url::parse("https://example.org/guide.md").unwrap();
    let list_cont = "1. Install\n\n    ~~~js\n    doSetup();\n    callbacks[i](payload);\n    ~~~";

    // 1. Astra P1-1 via `--offset 41` (mid-line inside list-continuation fence).
    let by_offset = extract_document(
        list_cont,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            offset: 41,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        open_fence_at(&by_offset.content, by_offset.content.len()).is_none(),
        "unbalanced reopened list-continuation fence: {:?}",
        by_offset.content
    );
    let offset_reextracted = extract_document(
        &by_offset.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        offset_reextracted.content.contains("callbacks[i](payload)"),
        "code protection lost after --offset 41:\nraw={:?}\nreextracted={:?}",
        by_offset.content,
        offset_reextracted.content
    );

    // 2. Astra P1-1 via `--find payload --max-bytes 45`.
    let by_find = extract_document(
        list_cont,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("payload".into()),
            max_bytes: Some(45),
            ..Default::default()
        },
    )
    .unwrap();
    let fr = by_find.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 1, "{by_find:?}");
    assert!(by_find.content.len() <= 45, "{:?}", by_find.content);
    assert!(
        open_fence_at(&by_find.content, by_find.content.len()).is_none(),
        "unbalanced reopened find fence: {:?}",
        by_find.content
    );
    let find_reextracted = extract_document(
        &by_find.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        find_reextracted.content.contains("payload"),
        "code protection lost after --find --max-bytes 45:\nraw={:?}\nreextracted={:?}",
        by_find.content,
        find_reextracted.content
    );
    assert!(
        markdown_visible_text_cow(&by_find.content).contains("payload"),
        "visible text lost payload: {:?}",
        by_find.content
    );

    // 3. Blockquote-nested list-continuation fence (`> 1. Install\n>\n>     ~~~js\n...`).
    let quoted_list_cont =
        "> 1. Install\n>\n>     ~~~js\n>     doSetup();\n>     callbacks[i](payload);\n>     ~~~";
    let mid = quoted_list_cont.find("callbacks[i](payload)").unwrap();
    let q_offset = extract_document(
        quoted_list_cont,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            offset: mid,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        open_fence_at(&q_offset.content, q_offset.content.len()).is_none(),
        "unbalanced quoted list-continuation fence: {:?}",
        q_offset.content
    );
    let q_reextracted = extract_document(
        &q_offset.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        q_reextracted.content.contains("callbacks[i](payload)"),
        "code protection lost in quoted list-continuation fence:\nraw={:?}\nreextracted={:?}",
        q_offset.content,
        q_reextracted.content
    );

    let q_find = extract_document(
        quoted_list_cont,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("payload".into()),
            max_bytes: Some(70),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(q_find.content.len() <= 70, "{:?}", q_find.content);
    assert!(
        open_fence_at(&q_find.content, q_find.content.len()).is_none(),
        "{:?}",
        q_find.content
    );
    let q_find_reextracted = extract_document(
        &q_find.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        q_find_reextracted.content.contains("[i](payload)"),
        "raw={:?}\nreextracted={:?}",
        q_find.content,
        q_find_reextracted.content
    );
    assert_eq!(q_find_reextracted.content, q_find.content);
}

#[test]
fn round8_multi_match_find_snippets_preserve_code_protection() {
    use super::{extract_document, ExtractOptions};
    use ::url::Url;
    let url = Url::parse("https://example.org/code.md").unwrap();
    let mut md = String::from("```js\ncallbacks[i](payload);\n");
    for _ in 0..30 {
        md.push_str("let p = 1;\n");
    }
    md.push_str("handlers[i](payload);\n```");

    let doc = extract_document(
        &md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(250),
            ..Default::default()
        },
    )
    .unwrap();
    let fr = doc.find_result.as_ref().unwrap();
    assert_eq!(fr.total_matches, 2, "{doc:?}");
    assert!(!fr.expanded, "{doc:?}");
    assert!(
        doc.content.contains("`callbacks[i](payload);`"),
        "expected inline code wrapping for first snippet:\n{}",
        doc.content
    );
    assert!(
        doc.content.contains("`handlers[i](payload);`"),
        "expected inline code wrapping for second snippet:\n{}",
        doc.content
    );

    // Re-extracting the Markdown snippet output with `--no-links` must preserve both occurrences.
    let reextracted = extract_document(
        &doc.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        reextracted.content.contains("callbacks[i](payload);")
            && reextracted.content.contains("handlers[i](payload);"),
        "code snippets stripped as links on re-extraction:\n{}",
        reextracted.content
    );

    // CommonMark §6.1 backtick-containing snippets use longer delimiters + boundary space padding.
    assert_eq!(
        super::format_markdown_inline_code("`payload`"),
        "`` `payload` ``"
    );
    assert_eq!(
        super::format_markdown_inline_code("let s = `a ${payload}`;"),
        "``let s = `a ${payload}`;``"
    );
}

#[test]
fn round8_full_scope_yaml_frontmatter_is_literal_for_markdown_search() {
    use super::{extract_document, ExtractOptions, ExtractionScope, OutputFormat};
    use ::url::Url;
    let url = Url::parse("https://example.org/post.md").unwrap();

    let md = "---\ntitle: 'Using callbacks[i](payload)'\n---\n\nBody instructions.";

    // Clean Markdown (promotes title to escaped `# Using callbacks\[i\](payload)`).
    let clean = extract_document(
        md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            scope: ExtractionScope::Clean,
            find: Some("payload".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(clean.find_result.as_ref().unwrap().total_matches, 1);

    // Full-scope text mode.
    let full_text = extract_document(
        md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            format: OutputFormat::Text,
            find: Some("payload".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(full_text.find_result.as_ref().unwrap().total_matches, 1);

    // Full-scope Markdown mode (unbounded AND bounded `--max-bytes 120`).
    for max_bytes in [None, Some(120)] {
        let full_md = extract_document(
            md,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                scope: ExtractionScope::Full,
                find: Some("payload".into()),
                max_bytes,
                ..Default::default()
            },
        )
        .unwrap();
        let fr = full_md.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "max_bytes={max_bytes:?} {full_md:?}");
        assert!(!fr.certified_absent, "max_bytes={max_bytes:?} {fr:?}");
        assert!(
            full_md.content.contains("callbacks[i](payload)"),
            "max_bytes={max_bytes:?} {:?}",
            full_md.content
        );
    }

    // Long body forcing bounded windowing (`--max-bytes 120`) + YAML literal fence-like line
    // must not poison body code tracking or strip frontmatter links.
    let long_md = format!(
        "---\ntitle: 'Using callbacks[i](payload)'\nnote: |\n    ```\n---\n\n{}",
        "Body instructions with [docs](https://example.org/docs). ".repeat(20)
    );
    let bounded = extract_document(
        &long_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            find: Some("payload".into()),
            max_bytes: Some(120),
            ..Default::default()
        },
    )
    .unwrap();
    let bfr = bounded.find_result.as_ref().unwrap();
    assert_eq!(bfr.total_matches, 1, "{bounded:?}");
    assert!(!bfr.certified_absent, "{bfr:?}");
    assert!(bounded.content.len() <= 120, "{:?}", bounded.content);
    assert!(
        bounded.content.contains("callbacks[i](payload)"),
        "{:?}",
        bounded.content
    );
    // Body link destination is still hidden from visible search even after frontmatter with ```.
    let body_url = extract_document(
        &long_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            find: Some("example.org".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        body_url.find_result.as_ref().unwrap().total_matches,
        0,
        "YAML frontmatter triple backticks must not open a Markdown code fence: {body_url:?}"
    );
}

#[test]
fn round9_optimistic_snippet_packing_frontmatter_protection_and_literal_spaces() {
    use super::{extract_document, ExtractOptions, ExtractionScope};
    use ::url::Url;
    let url = Url::parse("https://example.org/code.md").unwrap();

    // 1. Astra P1-3: Round 8 2-match code fixture fits completely inside `--max-bytes 100`
    //    without false footer truncation.
    let mut two_match_md = String::from("```js\ncallbacks[i](payload);\n");
    for _ in 0..30 {
        two_match_md.push_str("let p = 1;\n");
    }
    two_match_md.push_str("handlers[i](payload);\n```");
    let tight = extract_document(
        &two_match_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    let tight_fr = tight.find_result.as_ref().unwrap();
    assert_eq!(tight_fr.total_matches, 2, "{tight:?}");
    assert!(!tight_fr.expanded, "{tight:?}");
    assert!(
        !tight.truncated,
        "84-byte result must not falsely truncate under 100-byte budget:\n{}",
        tight.content
    );
    assert!(tight.content.len() <= 100, "len={}", tight.content.len());
    assert!(
        tight.content.contains("`callbacks[i](payload);`")
            && tight.content.contains("`handlers[i](payload);`"),
        "{}",
        tight.content
    );
    assert_eq!(tight_fr.matches.len(), 2, "{tight_fr:?}");

    // When a 3rd match genuinely overflows budget, rollback trims just enough lines so the
    // accurate truncation footer fits within budget.
    let mut three_match_md = String::from("```js\ncallbacks[i](payload);\n");
    for _ in 0..20 {
        three_match_md.push_str("let p = 1;\n");
    }
    three_match_md.push_str("handlers[i](payload);\n");
    for _ in 0..20 {
        three_match_md.push_str("let q = 2;\n");
    }
    three_match_md.push_str(&format!(
        "const long_handler_{} = handlers[j](payload);\n```",
        "x".repeat(60)
    ));
    let rolled = extract_document(
        &three_match_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(140),
            ..Default::default()
        },
    )
    .unwrap();
    let rolled_fr = rolled.find_result.as_ref().unwrap();
    assert!(rolled.truncated, "{rolled:?}");
    assert!(
        rolled.content.len() <= 140,
        "len={}: {}",
        rolled.content.len(),
        rolled.content
    );
    assert!(
        rolled
            .content
            .contains("_Showing 1 of 3 snippets (3 total matches; truncated to 140 bytes)._"),
        "expected rollback to 1 snippet + accurate footer:\n{}",
        rolled.content
    );
    assert_eq!(rolled_fr.matches.len(), 1, "{rolled_fr:?}");

    // 2. Astra P1-4: Multi-field YAML frontmatter snippets are protected as inline code so
    //    re-extracting with `--no-links` retains both `payload` occurrences.
    let fm_md = format!(
        "---\ntitle: \"Using callbacks[i](payload)\"\ndescription: \"Try handlers[j](payload)\"\nnotes: \"{}\"\n---\n\nBody text.",
        "n".repeat(500)
    );
    let fm_doc = extract_document(
        &fm_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            scope: ExtractionScope::Full,
            find: Some("payload".into()),
            max_bytes: Some(220),
            ..Default::default()
        },
    )
    .unwrap();
    let fm_fr = fm_doc.find_result.as_ref().unwrap();
    assert_eq!(fm_fr.total_matches, 2, "{fm_doc:?}");
    assert!(!fm_fr.expanded, "{fm_doc:?}");
    assert!(!fm_doc.truncated, "{fm_doc:?}");
    assert!(
        fm_doc
            .content
            .contains("`title: \"Using callbacks[i](payload)\"`")
            && fm_doc
                .content
                .contains("`description: \"Try handlers[j](payload)\"`"),
        "YAML frontmatter snippets must be protected in backticks:\n{}",
        fm_doc.content
    );
    let fm_reextracted = extract_document(
        &fm_doc.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        fm_reextracted.content.contains("callbacks[i](payload)")
            && fm_reextracted.content.contains("handlers[j](payload)"),
        "re-extracting YAML frontmatter snippets under --no-links lost payload:\n{}",
        fm_reextracted.content
    );

    // 3. Astra P2-1: Code snippets matching `"two  spaces"` preserve consecutive spaces.
    let mut spaces_md = String::from("```txt\nalpha two  spaces one\n");
    for _ in 0..30 {
        spaces_md.push_str("filler line\n");
    }
    spaces_md.push_str("beta two  spaces two\n```");
    let spaces_doc = extract_document(
        &spaces_md,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("two  spaces".into()),
            max_bytes: Some(150),
            ..Default::default()
        },
    )
    .unwrap();
    let spaces_fr = spaces_doc.find_result.as_ref().unwrap();
    assert_eq!(spaces_fr.total_matches, 2, "{spaces_doc:?}");
    assert!(!spaces_fr.expanded, "{spaces_doc:?}");
    assert!(
        spaces_doc.content.contains("`alpha two  spaces one`")
            && spaces_doc.content.contains("`beta two  spaces two`"),
        "literal code snippets must preserve consecutive spaces:\n{}",
        spaces_doc.content
    );
}

#[test]
fn round10_exact_snippet_budgeting_and_inline_code_snippet_protection() {
    use super::{extract_document, ExtractOptions};
    use ::url::Url;

    let url = Url::parse("https://example.org/log").unwrap();

    // 1. 800 `ERR 000..799` lines + 200 normal lines under `text/plain` total 8,029 rendered bytes,
    //    which fit completely inside an 8,192-byte budget without false truncation.
    let mut log_body = String::new();
    for i in 0..800 {
        log_body.push_str(&format!("ERR {i:03}\n"));
    }
    for i in 0..200 {
        log_body.push_str(&format!("normal line {i:03} with extra padding text\n"));
    }
    let log_doc = extract_document(
        &log_body,
        &url,
        Some("text/plain"),
        &ExtractOptions {
            find: Some("ERR".into()),
            max_bytes: Some(8192),
            ..Default::default()
        },
    )
    .unwrap();
    let log_fr = log_doc.find_result.as_ref().unwrap();
    assert_eq!(log_fr.total_matches, 800, "{log_fr:?}");
    assert!(!log_doc.truncated, "len={}", log_doc.content.len());
    assert!(log_doc.content.len() <= 8192);
    assert_eq!(log_doc.content.matches("\n- ERR ").count(), 800);
    assert!(log_doc.content.contains("- ERR 799"));

    // 2. Inline code spans on prose lines preserve interior multi-space runs in snippet fallback.
    let mut inline_spaces = String::from("Lead `alpha two  spaces one` end.\n");
    for _ in 0..15 {
        inline_spaces.push_str("Filler prose line inside the same paragraph block.\n");
    }
    inline_spaces.push_str("Tail `beta two  spaces two` end.\n");
    let inline_spaces_doc = extract_document(
        &inline_spaces,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            find: Some("two  spaces".into()),
            max_bytes: Some(150),
            ..Default::default()
        },
    )
    .unwrap();
    let inline_spaces_fr = inline_spaces_doc.find_result.as_ref().unwrap();
    assert_eq!(inline_spaces_fr.total_matches, 2, "{inline_spaces_doc:?}");
    assert!(!inline_spaces_fr.expanded, "{inline_spaces_doc:?}");
    assert!(!inline_spaces_doc.truncated, "{inline_spaces_doc:?}");
    assert!(
        inline_spaces_doc
            .content
            .contains("`alpha two  spaces one`")
            && inline_spaces_doc.content.contains("`beta two  spaces two`"),
        "inline code spans in prose snippets must preserve multi-space runs:\n{}",
        inline_spaces_doc.content
    );

    // 3. Long inline-code spans exceeding `MAX_FIND_SNIPPET_BYTES` whose snippet window clips
    //    opening/closing backticks must rewrap in backticks so `--no-links` keeps both hits.
    let pad = "x".repeat(160);
    let long_inline = format!(
        "See `{pad} callbacks[i](payload) {pad}` first.\n\nSee `{pad} handlers[j](payload) {pad}` second.\n"
    );
    let clipped_doc = extract_document(
        &long_inline,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(600),
            ..Default::default()
        },
    )
    .unwrap();
    let clipped_fr = clipped_doc.find_result.as_ref().unwrap();
    assert_eq!(clipped_fr.total_matches, 2, "{clipped_doc:?}");
    assert!(!clipped_fr.expanded, "{clipped_doc:?}");
    assert!(!clipped_doc.truncated, "{clipped_doc:?}");
    let clipped_reextracted = extract_document(
        &clipped_doc.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        clipped_reextracted
            .content
            .contains("callbacks[i](payload)")
            && clipped_reextracted.content.contains("handlers[j](payload)"),
        "re-extracting clipped inline-code snippets under --no-links lost payload:\n{}",
        clipped_reextracted.content
    );

    // 4. An earlier inline-code span straddled by `win_start` must not leave a stray closing
    //    backtick that inverts backtick parity around `callbacks[i](payload)` / `handlers[j](payload)`.
    let earlier_code = "z".repeat(220);
    let straddled = format!(
        "`{earlier_code}` prose `lead callbacks[i](payload) tail`\n\n`{earlier_code}` prose `lead handlers[j](payload) tail`\n"
    );
    let prose_clipped = extract_document(
        &straddled,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            find: Some("payload".into()),
            max_bytes: Some(250),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(prose_clipped.find_result.as_ref().unwrap().total_matches, 2);
    assert!(!prose_clipped.truncated, "{prose_clipped:?}");
    let prose_reextracted = extract_document(
        &prose_clipped.content,
        &url,
        Some("text/markdown"),
        &ExtractOptions {
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        prose_reextracted.content.contains("callbacks[i](payload)")
            && prose_reextracted.content.contains("handlers[j](payload)"),
        "re-extracting straddled inline-code snippets lost payload:\n{}",
        prose_reextracted.content
    );
}

#[test]
fn find_surfaces_enclosing_parent_heading_context_and_respects_budget() {
    let md = "\
# Struct HashMap

## Methods

### impl<K, V> HashMap<K, V>

#### fn reserve(&mut self, additional: usize)

Reserves capacity for at least `additional` more elements.

#### fn try_reserve(&mut self, additional: usize)

Tries to reserve capacity without aborting on OOM.

### impl<K, V> Extend<(K, V)> for HashMap<K, V>

#### fn extend_reserve(&mut self, additional: usize)

Reserves space before extending the map with unique_marker_extend.

## Flat Overview

Top-level section mentioning flat_only_marker once.
";

    // 1. Single match in deep subsection includes enclosing level>=2 parent heading and parent > leaf label.
    let single = apply_find(
        md,
        "unique_marker_extend",
        super::ExtractionScope::Clean,
        true,
        Some(4096),
        false,
    );
    assert!(single.result.expanded);
    assert!(!single.truncated);
    assert!(
        single.content.starts_with(
            "### impl<K, V> Extend<(K, V)> for HashMap<K, V>\n\n#### fn extend_reserve"
        ),
        "expected enclosing impl heading above expanded leaf:\n{}",
        single.content
    );
    assert_eq!(
        single.result.matches[0].section.as_deref(),
        Some("impl<K, V> Extend<(K, V)> for HashMap<K, V> > fn extend_reserve(&mut self, additional: usize)")
    );

    // 2. Multi-match across sibling methods deduplicates shared parent heading and surfaces distinct impl blocks.
    let multi = apply_find(
        md,
        "reserve",
        super::ExtractionScope::Clean,
        true,
        Some(4096),
        false,
    );
    assert!(multi.result.expanded);
    assert!(!multi.truncated);
    assert_eq!(
        multi
            .content
            .matches("### impl<K, V> HashMap<K, V>")
            .count(),
        1,
        "shared parent heading should appear once:\n{}",
        multi.content
    );
    assert_eq!(
        multi
            .content
            .matches("### impl<K, V> Extend<(K, V)> for HashMap<K, V>")
            .count(),
        1,
        "distinct parent heading should appear once:\n{}",
        multi.content
    );

    // 3. Tight budget where leaf fits without parent gracefully omits parent without truncating.
    let leaf_only = "#### fn extend_reserve(&mut self, additional: usize)\n\nReserves space before extending the map with unique_marker_extend.";
    let tight = apply_find(
        md,
        "unique_marker_extend",
        super::ExtractionScope::Clean,
        true,
        Some(leaf_only.len() + 4),
        false,
    );
    assert!(tight.result.expanded, "{}", tight.content);
    assert!(!tight.truncated, "{}", tight.content);
    assert!(tight.content.contains("unique_marker_extend"));
    assert!(tight.content.len() <= leaf_only.len() + 4);

    // 4. Flat ## under # H1 does not prepend redundant H1 document title.
    let flat = apply_find(
        md,
        "flat_only_marker",
        super::ExtractionScope::Clean,
        true,
        Some(4096),
        false,
    );
    assert!(
        !flat.content.contains("# Struct HashMap"),
        "{}",
        flat.content
    );
    assert_eq!(
        flat.result.matches[0].section.as_deref(),
        Some("Flat Overview")
    );
}

#[test]
fn joint_definitions_require_a_shared_scope_and_complete_clauses() {
    let doc = "# Disk\n\n## read_record\n\nReads a record.\n\n# Cache\n\n## take_record\n\nRemoves a record.";
    let (_, sections) = split_sections(doc);
    assert!(FocusSelection::joint_definitions(
        &sections,
        &[3, 1],
        &[false, true, false, true],
        "",
        64,
        512
    )
    .is_none());

    let doc = format!("# Records\n\n## read_record\n\nSince v2.1.\n\n{}\n\n### Errors\n\nAn invalid cursor ends the transaction.\n\n## take_record\n\nRemove the record and take ownership.\n\n### Errors\n\nA missing record returns ownership to the caller.", "More about the storage format. ".repeat(10));
    for cap in (350..=610).step_by(5) {
        let (text, _) = focused_projection(
            &doc,
            "read_record v2.1 take_record missing record returns ownership",
            cap,
            true,
        )
        .unwrap();
        let shown = text.split(COLLAPSED_PREFIX).next().unwrap();
        assert!(text.len() <= cap);
        assert!(
            shown.contains("## read_record\n\nSince v2.1.")
                && shown.contains(
                    "### take_record > Errors\n\nA missing record returns ownership to the caller."
                ),
            "{cap}: {text}"
        );
    }
}

#[test]
fn joint_definitions_do_not_trade_away_an_escaped_literal() {
    let doc = r"# Storage operations

Methods available on an open database handle.

## read\_record()

Since v2.1.

Read a record without changing its owner.

The archive\_tag field means the caller can continue to use the same transaction after inspecting the result. Keep the transaction open until the last outstanding read completes. A read operation observes a consistent database snapshot and callers may share this snapshot with other outstanding operations.

### Errors

An invalid cursor ends the transaction.

## take\_record()

Remove the record and take ownership.

### Errors

A missing record returns ownership to the caller.";
    let query = "read_record v2.1 take_record missing record returns ownership archive_tag";
    let (text, shortened) = focused_projection(doc, query, 545, true).unwrap();
    assert!(shortened && text.len() <= 545);
    assert!(
        text.split(COLLAPSED_PREFIX)
            .next()
            .unwrap()
            .contains(r"archive\_tag"),
        "{text}"
    );
}

#[test]
fn pass4_comment_frontmatter_leaks_wide_backticks_and_tokenizer_parity() {
    use std::time::{Duration, Instant};

    // 1. Section body starting with `---\nVersion: 2\n<!-- hidden -->\n---` must strip comment.
    let md_hr = "## Startup\n\n---\nVersion: 2\n<!-- hidden -->\n---";
    let (_, secs_hr) = split_sections(md_hr);
    assert_eq!(secs_hr.len(), 1);
    assert!(
        !secs_hr[0].body.contains("hidden"),
        "hidden comment leaked: {:?}",
        secs_hr[0].body
    );
    assert!(
        secs_hr[0].body.contains("Version: 2"),
        "{:?}",
        secs_hr[0].body
    );

    // 2. Comment spanning heading into fake frontmatter block must be stripped completely.
    let md_span = "## Topic <!--\n---\nkey: concealed\n---\n-->\n\nVisible prose.";
    let (_, secs_span) = split_sections(md_span);
    assert_eq!(secs_span.len(), 1);
    assert!(
        !secs_span[0].body.contains("concealed"),
        "concealed comment leaked: {:?}",
        secs_span[0].body
    );
    assert!(
        secs_span[0].body.contains("Visible prose."),
        "{:?}",
        secs_span[0].body
    );

    // 3. Wide line with inline backticks and many hits stays linear.
    let wide = format!("{} `note`", "x ".repeat(25_000));
    let t0 = Instant::now();
    let res = apply_find(
        &wide,
        "x",
        super::ExtractionScope::Clean,
        true,
        Some(512),
        false,
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "wide backtick find took {:?}",
        t0.elapsed()
    );
    assert!(res.result.total_matches >= 25_000);

    // 4. Huge parent heading with many matching children normalizes parent once.
    let mut big_doc = format!("## {}\n", "ParentWord ".repeat(300));
    for i in 0..40 {
        big_doc.push_str(&format!("\n### Child {i}\n\nmatch_token here\n"));
    }
    let out = apply_find(
        &big_doc,
        "match_token",
        super::ExtractionScope::Clean,
        true,
        Some(512),
        false,
    );
    assert_eq!(out.result.total_matches, 40);
    assert!(out.result.matches.iter().all(|m| m
        .section
        .as_deref()
        .is_some_and(|s| s.contains("ParentWord"))));

    // 5. Differential test: ASCII fast path in `scan_words` matches Unicode `char_indices` path.
    let samples = [
        "hello world foo_bar baz-qux camelCase HTTPServer",
        "don't can't user@example.com https://a.b/c?x=1&y=2",
        "v1.2.3 ./.config .hidden 2024-05-06 --flag=val a::b/c+d",
        "UPPER lower MiXeD 123 4567890 ___ --- ... :::",
        "日本語とEnglishの混在 café résumé naïve",
    ];
    let reference_scan_words = |text: &str, query: bool| -> Vec<(usize, usize, String)> {
        let mut out = Vec::new();
        let mut lower_buf = String::new();
        let mut emit = |s: usize, e: usize, term: &str| {
            out.push((s, e, term.to_owned()));
            ControlFlow::Continue(())
        };
        let mut start = None;
        for (index, ch) in text.char_indices() {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '+' | '=') {
                start.get_or_insert(index);
            } else if let Some(begin) = start.take() {
                let _ = emit_identifier_tokens(
                    &text[begin..index],
                    begin,
                    query,
                    &mut lower_buf,
                    &mut emit,
                );
            }
        }
        if let Some(begin) = start {
            let _ = emit_identifier_tokens(&text[begin..], begin, query, &mut lower_buf, &mut emit);
        }
        out
    };
    for sample in samples {
        for query in [false, true] {
            let mut fast = Vec::new();
            let mut lower_buf = String::new();
            let _ = scan_words(sample, 0, query, &mut lower_buf, &mut |s, e, t| {
                fast.push((s, e, t.to_owned()));
                ControlFlow::Continue(())
            });
            assert_eq!(
                fast,
                reference_scan_words(sample, query),
                "sample={sample:?} query={query}"
            );
        }
    }
}
