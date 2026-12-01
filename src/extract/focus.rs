use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use super::markdown::{
    is_empty_atx_heading, is_thematic_break, open_fence_at, split_atx_heading, truncate_markdown,
    truncate_markdown_with_source, FenceLine, FenceTracker,
};
use super::{
    native_markdown::parse_leading_frontmatter, ui_gates::sanitize_cue_label, SectionMatch,
};
use crate::arguments::Surface;

/// Default byte budget (~4,000 tokens) when `--focus` is used without explicit `--max-bytes`.
pub const DEFAULT_FOCUS_MAX_BYTES: usize = 16_000;

/// Minimum extracted Markdown byte length before emitting a compact `Sections:` navigation cue.
pub const SECTIONS_CUE_MIN_BYTES: usize = 12_000;

const MAX_SECTIONS_CUE_LIST_BYTES: usize = 340;

struct SectionBlock<'a> {
    heading: Cow<'a, str>,
    level: u8,
    body: String,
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

/// Build a compact indented Markdown heading outline with subtree byte sizes so callers can
/// follow up directly with `--section "<heading>"` or `--focus "<query>"`.
pub fn extract_outline(markdown: &str) -> OutlineResult {
    let (_, sections) = split_sections(markdown);
    let entries: Vec<(usize, u8, String)> = sections
        .iter()
        .enumerate()
        .filter_map(|(idx, sec)| {
            let label = normalize_heading_label(&sec.heading);
            (!label.is_empty()).then_some((idx, sec.level, label))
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

    let min_level = entries.iter().map(|(_, lvl, _)| *lvl).min().unwrap_or(1);
    let mut lines = Vec::with_capacity(entries.len());
    for (idx, level, label) in entries {
        let subtree_bytes = section_subtree_bytes(&sections, idx);
        let indent = "  ".repeat(usize::from(level.saturating_sub(min_level)));
        let hashes = "#".repeat(usize::from(level));
        lines.push(format!(
            "{indent}- {hashes} {label} ({})",
            format_byte_size(subtree_bytes)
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
        let headings: Vec<(u8, String)> = sections
            .iter()
            .filter_map(|sec| {
                let label = sanitize_cue_label(&normalize_heading_label(&sec.heading))?;
                Some((sec.level, label))
            })
            .collect();
        if headings.len() < 2 {
            return None;
        }

        let h2_labels: Vec<String> = headings
            .iter()
            .filter(|(lvl, _)| *lvl == 2)
            .map(|(_, label)| label.clone())
            .collect();
        let display_labels = if h2_labels.len() >= 2 {
            h2_labels
        } else {
            let shallow: Vec<String> = headings
                .iter()
                .filter(|(lvl, _)| *lvl <= 3)
                .map(|(_, label)| label.clone())
                .collect();
            if shallow.len() >= 2 {
                shallow
            } else {
                headings.into_iter().map(|(_, label)| label).collect()
            }
        };

        Some(Self {
            content_bytes,
            heading_count: sections.len(),
            summary: format_bounded_label_list(
                &display_labels,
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
    redact_authenticated_misses: bool,
) -> SectionExtractResult {
    let (_, sections) = split_sections(markdown);
    let (membership, mut matches, available) = select_sections(
        sections
            .iter()
            .map(|section| (section.heading.as_ref(), section.level)),
        std::slice::from_ref(&selector),
        redact_authenticated_misses,
    );
    let matched = matches.remove(0);
    let mut content = String::new();
    if matched.matched {
        for (section, mask) in sections.iter().zip(membership) {
            if mask != 0 {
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
            let query = normalize_heading_label(selector).to_ascii_lowercase();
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
            let matched = winning_rank > 0;
            if matched {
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
    redact_authenticated_misses: bool,
) -> (String, bool, Vec<SectionMatch>) {
    let (_, sections) = split_sections(markdown);
    let (membership, mut matches, _) = select_sections(
        sections
            .iter()
            .map(|section| (section.heading.as_ref(), section.level)),
        selectors,
        redact_authenticated_misses,
    );
    let mut union = String::new();
    let blocks: Vec<_> = sections
        .iter()
        .zip(membership)
        .filter(|(_, mask)| *mask != 0)
        .map(|(section, mask)| (mask, append_section(&mut union, section)))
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
    if content.len() <= max_bytes {
        return (content.to_string(), false);
    }
    let query_terms = tokenize_terms(query);
    if query_terms.is_empty() || max_bytes < 64 {
        return truncate_for_mode(content, max_bytes, is_markdown);
    }

    let (preamble, sections) = split_sections(content);
    if sections.is_empty() {
        let candidate = compress_blocks(content, &query_terms, max_bytes, false)
            .unwrap_or_else(|| content.to_string());
        if fits_safely(&candidate, max_bytes, is_markdown) {
            return (candidate, true);
        }
        return truncate_for_mode(&candidate, max_bytes, is_markdown);
    }

    let heading_tokens: Vec<Vec<String>> = sections
        .iter()
        .map(|s| tokenize_terms(&strip_inline_markdown_links(&s.heading)))
        .collect();
    let doc_tokens: Vec<Vec<String>> = sections
        .iter()
        .zip(&heading_tokens)
        .map(|(s, h)| h.iter().cloned().chain(tokenize_terms(&s.body)).collect())
        .collect();
    let heading_sets: Vec<HashSet<&str>> = heading_tokens
        .iter()
        .map(|h| h.iter().map(String::as_str).collect())
        .collect();
    let scores = bm25_scores(&doc_tokens, &query_terms, Some(&heading_sets), 0.35);

    let toc_budget = (max_bytes / 10).clamp(120, 560);
    let render = |sel: &HashSet<usize>, ov: &HashMap<usize, String>| {
        render_selected(&preamble, &sections, sel, ov, max_bytes, toc_budget)
    };
    let ranked = rank_indices(&scores);
    let mut selected: HashSet<usize> = HashSet::new();
    let mut overrides: HashMap<usize, String> = HashMap::new();

    if sections[0].level == 1 && render(&HashSet::from([0usize]), &overrides).len() <= max_bytes / 3
    {
        selected.insert(0);
    }

    for &idx in &ranked {
        if selected.contains(&idx) {
            continue;
        }
        let mut trial = selected.clone();
        trial.insert(idx);
        if sections[idx].level > 1 {
            if let Some(prev) = (0..idx)
                .rev()
                .find(|&p| sections[p].level < sections[idx].level)
            {
                if sections[prev].body.len() < 300 {
                    trial.insert(prev);
                }
            }
        }
        if render(&trial, &overrides).len() <= max_bytes {
            selected = trial;
            continue;
        }
        if scores[idx] > 0.0 {
            let current_len = render(&selected, &overrides).len();
            let rem = max_bytes.saturating_sub(current_len + sections[idx].heading.len() + 48);
            if rem >= 400 {
                if let Some(compressed) =
                    compress_blocks(&sections[idx].body, &query_terms, rem, true)
                {
                    let mut trial_sel = selected.clone();
                    trial_sel.insert(idx);
                    let mut trial_ov = overrides.clone();
                    trial_ov.insert(idx, compressed);
                    if render(&trial_sel, &trial_ov).len() <= max_bytes {
                        selected = trial_sel;
                        overrides = trial_ov;
                    }
                }
            }
        }
    }

    if selected.is_empty() {
        let top = ranked[0];
        let body_budget = max_bytes.saturating_sub(sections[top].heading.len() + toc_budget + 48);
        if body_budget >= 200 {
            if let Some(compressed) =
                compress_blocks(&sections[top].body, &query_terms, body_budget, true)
            {
                overrides.insert(top, compressed);
            }
        }
        selected.insert(top);
    }

    let rendered = render(&selected, &overrides);
    let was_collapsed = selected.len() < sections.len() || !overrides.is_empty();
    if fits_safely(&rendered, max_bytes, is_markdown) {
        return (rendered, was_collapsed);
    }
    let (capped, _) = truncate_for_mode(&rendered, max_bytes, is_markdown);
    (capped, true)
}

fn truncate_for_mode(content: &str, max_bytes: usize, is_markdown: bool) -> (String, bool) {
    if is_markdown {
        truncate_markdown(content, max_bytes)
    } else {
        super::truncate_utf8(content, max_bytes)
    }
}

fn fits_safely(content: &str, max_bytes: usize, is_markdown: bool) -> bool {
    content.len() <= max_bytes && (!is_markdown || open_fence_at(content, content.len()).is_none())
}

fn rank_indices(scores: &[f64]) -> Vec<usize> {
    let mut ranked: Vec<usize> = (0..scores.len()).collect();
    ranked.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));
    ranked
}

fn render_selected(
    preamble: &str,
    sections: &[SectionBlock<'_>],
    selected: &HashSet<usize>,
    overrides: &HashMap<usize, String>,
    max_bytes: usize,
    toc_budget: usize,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !preamble.is_empty() && preamble.len() <= max_bytes / 5 {
        parts.push(preamble.to_string());
    }
    for (idx, sec) in sections.iter().enumerate() {
        if selected.contains(&idx) {
            let body = overrides.get(&idx).map(String::as_str).unwrap_or(&sec.body);
            if body.is_empty() {
                parts.push(sec.heading.to_string());
            } else {
                parts.push(format!("{}\n\n{}", sec.heading, body));
            }
        }
    }
    let toc = format_bounded_toc(sections, selected, toc_budget);
    if !toc.is_empty() {
        parts.push(toc);
    }
    parts.join("\n\n")
}

fn normalize_heading_label(raw_heading: &str) -> String {
    let label = strip_inline_markdown_links(raw_heading)
        .trim_start_matches('#')
        .trim()
        .replace("\\_", "_")
        .replace("\\*", "*");
    label.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_bounded_label_list(labels: &[String], budget: usize, fallback_noun: &str) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let mut kept: Vec<&str> = Vec::new();
    for (idx, item) in labels.iter().enumerate() {
        let rem = labels.len() - idx - 1;
        let suffix = if rem > 0 {
            format!(" | ... (+{rem} more)")
        } else {
            String::new()
        };
        let joined = kept
            .iter()
            .copied()
            .chain(std::iter::once(item.as_str()))
            .collect::<Vec<_>>()
            .join(" | ");
        if joined.len() + suffix.len() > budget {
            let rem_all = labels.len() - kept.len();
            return if kept.is_empty() {
                format!("{rem_all} {fallback_noun}")
            } else {
                format!("{} | ... (+{rem_all} more)", kept.join(" | "))
            };
        }
        kept.push(item.as_str());
    }
    kept.join(" | ")
}

fn format_bounded_toc(
    sections: &[SectionBlock<'_>],
    selected: &HashSet<usize>,
    toc_budget: usize,
) -> String {
    let collapsed: Vec<String> = sections
        .iter()
        .enumerate()
        .filter(|(idx, _)| !selected.contains(idx))
        .filter_map(|(_, s)| {
            let norm = normalize_heading_label(&s.heading);
            (!norm.is_empty()).then_some(norm)
        })
        .collect();
    if collapsed.is_empty() {
        return String::new();
    }
    let inner_budget = toc_budget.saturating_sub("<!-- Collapsed sections:  -->".len());
    let summary = format_bounded_label_list(&collapsed, inner_budget, "omitted");
    format!("<!-- Collapsed sections: {summary} -->")
}

fn compress_blocks(
    body: &str,
    query_terms: &[String],
    max_bytes: usize,
    lead_boost: bool,
) -> Option<String> {
    let blocks = split_subblocks(body);
    if blocks.len() <= 1 {
        return None;
    }
    let block_tokens: Vec<Vec<String>> = blocks.iter().map(|b| tokenize_terms(b)).collect();
    let scores = bm25_scores(
        &block_tokens,
        query_terms,
        None,
        if lead_boost { 0.25 } else { 0.0 },
    );

    let mut chosen: Vec<usize> = Vec::new();
    for idx in rank_indices(&scores) {
        let mut trial = chosen.clone();
        trial.push(idx);
        trial.sort_unstable();
        if join_subblocks(&blocks, &trial).len() <= max_bytes {
            chosen = trial;
        }
    }
    (!chosen.is_empty()).then(|| join_subblocks(&blocks, &chosen))
}

fn join_subblocks(blocks: &[String], chosen: &[usize]) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(chosen.len() * 2);
    let mut prev: Option<usize> = None;
    for &idx in chosen {
        if prev.is_some_and(|p| idx > p + 1) {
            parts.push("[...]");
        }
        parts.push(blocks[idx].as_str());
        prev = Some(idx);
    }
    parts.join("\n\n")
}

fn split_sections(markdown: &str) -> (String, Vec<SectionBlock<'_>>) {
    let mut headings = heading_boundaries(markdown).peekable();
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
            Cow::Borrowed(heading.source)
        };
        sections.push(SectionBlock {
            heading: display,
            level: heading.level,
            body: section_text(&markdown[heading.end..end]),
        });
    }
    (section_text(&markdown[..preamble_end]), sections)
}

fn section_text(text: &str) -> String {
    text.lines()
        .skip_while(|line| line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned()
}

pub(crate) struct HeadingBoundary<'a> {
    pub start: usize,
    end: usize,
    pub level: u8,
    pub label: &'a str,
    source: &'a str,
    setext: bool,
}

pub(crate) fn heading_boundaries(markdown: &str) -> impl Iterator<Item = HeadingBoundary<'_>> {
    let mut offset =
        parse_leading_frontmatter(markdown).map_or(0, |frontmatter| frontmatter.end_offset);
    let mut paragraph = None;
    let mut fence = FenceTracker::default();
    markdown[offset..]
        .split_inclusive('\n')
        .filter_map(move |raw| {
            let start = offset;
            offset += raw.len();
            let line = raw.trim_end_matches(['\r', '\n']);
            let block = block_line_start(line);
            if fence.step(block.unwrap_or_default()) != FenceLine::Outside || block.is_none() {
                paragraph = None;
                return None;
            }
            let block = block.expect("unindented line outside fenced code");
            let atx = split_atx_heading(block)
                .map(|(level, _, label)| (level, label))
                .or_else(|| {
                    is_empty_atx_heading(block).then(|| (block.trim_end().len() as u8, ""))
                });
            if let Some((level, label)) = atx {
                paragraph = None;
                let prefix = label.trim_end_matches('#');
                let label = if prefix.is_empty() || prefix.ends_with([' ', '\t']) {
                    prefix.trim_end()
                } else {
                    label
                };
                return Some(HeadingBoundary {
                    start,
                    end: offset,
                    level,
                    label,
                    source: block,
                    setext: false,
                });
            }
            if let Some((level, paragraph_start)) = setext_level(block).zip(paragraph) {
                paragraph = None;
                return Some(HeadingBoundary {
                    start: paragraph_start,
                    end: offset,
                    level,
                    label: markdown[paragraph_start..start].trim(),
                    source: "",
                    setext: true,
                });
            }
            if is_setext_heading_text(block) {
                paragraph.get_or_insert(start);
            } else {
                paragraph = None;
            }
            None
        })
}

fn block_line_start(line: &str) -> Option<&str> {
    let start = line.trim_start_matches(' ');
    (line.len() - start.len() <= 3 && !start.starts_with('\t')).then_some(start)
}

fn setext_level(line: &str) -> Option<u8> {
    let underline = block_line_start(line)?.trim_end_matches([' ', '\t']);
    let marker = *underline.as_bytes().first()?;
    let level = match marker {
        b'=' => 1,
        b'-' => 2,
        _ => return None,
    };
    underline
        .bytes()
        .all(|byte| byte == marker)
        .then_some(level)
}

fn is_setext_heading_text(line: &str) -> bool {
    let line = line.trim_end();
    let pipe_delimited = line
        .strip_prefix('|')
        .or_else(|| line.strip_suffix('|'))
        .is_some_and(|row| row.contains('|'));
    if line.is_empty()
        || line.starts_with('>')
        || pipe_delimited
        || starts_html_block(line)
        || is_empty_atx_heading(line)
        || is_thematic_break(line, false)
    {
        return false;
    }
    let marker = line.trim_start_matches(|ch: char| ch.is_ascii_digit());
    let ordered = marker.len() < line.len() && marker.starts_with(['.', ')']);
    let unordered = line.starts_with(['-', '*', '+']);
    if ordered || unordered {
        let after_marker = &marker[1..];
        return !after_marker.is_empty() && !after_marker.starts_with([' ', '\t']);
    }
    true
}

fn starts_html_block(line: &str) -> bool {
    let Some(tag) = line.strip_prefix('<') else {
        return false;
    };
    // CommonMark comments, declarations and processing instructions.
    if tag.starts_with(['!', '?']) {
        return true;
    }
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let name = tag
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '>' | '/'))
        .next()
        .unwrap_or_default();
    // CommonMark raw-text and block tags, which can interrupt a paragraph.
    const BLOCK_TAGS: &str = concat!(
        "address article aside base basefont blockquote body caption center col colgroup dd ",
        "details dialog dir div dl dt fieldset figcaption figure footer form frame frameset h1 ",
        "h2 h3 h4 h5 h6 head header hr html iframe legend li link main menu menuitem nav ",
        "noframes ol optgroup option p param pre script search section style summary table ",
        "tbody td textarea tfoot th thead title tr track ul",
    );
    !name.is_empty()
        && BLOCK_TAGS
            .split_ascii_whitespace()
            .any(|tag| tag.eq_ignore_ascii_case(name))
}

fn split_subblocks(body: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut cur = Vec::new();
    let mut fence = FenceTracker::default();
    let flush = |cur: &mut Vec<&str>, blocks: &mut Vec<String>| {
        if !cur.is_empty() {
            let text = cur.join("\n").trim().to_string();
            if !text.is_empty() {
                blocks.push(text);
            }
            cur.clear();
        }
    };

    for line in body.lines() {
        if fence.step(line) == FenceLine::Outside && line.trim().is_empty() {
            flush(&mut cur, &mut blocks);
        } else {
            cur.push(line);
        }
    }
    flush(&mut cur, &mut blocks);
    blocks
}

fn strip_inline_markdown_links(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_close) = text[i + 1..].find(']') {
                let close_bracket = i + 1 + rel_close;
                if bytes.get(close_bracket + 1) == Some(&b'(') {
                    if let Some(rel_paren) = text[close_bracket + 2..].find(')') {
                        out.push_str(&text[i + 1..close_bracket]);
                        i = close_bracket + 2 + rel_paren + 1;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(crate) fn tokenize_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for_each_term(text, |_, term| terms.push(term));
    terms
}

pub(crate) fn for_each_term(text: &str, mut emit: impl FnMut(usize, String)) {
    let mut start = None;
    for (index, ch) in text.char_indices() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '+' | '=') {
            start.get_or_insert(index);
        } else if let Some(begin) = start.take() {
            emit_identifier_tokens(&text[begin..index], begin, &mut emit);
        }
    }
    if let Some(begin) = start {
        emit_identifier_tokens(&text[begin..], begin, &mut emit);
    }
}

fn emit_identifier_tokens(raw: &str, offset: usize, emit: &mut impl FnMut(usize, String)) {
    let leading = raw.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    let trimmed = leading.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        return;
    }
    let offset = offset + raw.len() - leading.len();
    let lower = trimmed.to_ascii_lowercase();
    emit(offset, lower.clone());
    // Split snake_case, kebab-case, paths, and camelCase identifiers into sub-tokens.
    let mut segment_offset = offset;
    for segment in trimmed.split(|c: char| !c.is_ascii_alphanumeric()) {
        let segment_start = segment_offset;
        segment_offset += segment.len() + 1;
        let segment_lower = segment.to_ascii_lowercase();
        if segment_lower.len() >= 2 && segment_lower != lower {
            emit(segment_start, segment_lower.clone());
        }
        let bytes = segment.as_bytes();
        let mut start = 0;
        let mut push_part = |start: usize, end: usize| {
            let part = segment[start..end].to_ascii_lowercase();
            if part.len() >= 2 && part != segment_lower && part != lower {
                emit(segment_start + start, part);
            }
        };
        for index in 1..bytes.len() {
            if bytes[index].is_ascii_uppercase() && bytes[index - 1].is_ascii_lowercase() {
                push_part(start, index);
                start = index;
            }
        }
        if start > 0 {
            push_part(start, bytes.len());
        }
    }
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

fn bm25_scores(
    doc_tokens: &[Vec<String>],
    query_terms: &[String],
    heading_boost_sets: Option<&[HashSet<&str>]>,
    lead_boost: f64,
) -> Vec<f64> {
    let n_docs = doc_tokens.len();
    if n_docs == 0 {
        return Vec::new();
    }
    let avgdl = doc_tokens.iter().map(Vec::len).sum::<usize>() as f64 / n_docs as f64;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for toks in doc_tokens {
        for term in toks.iter().map(String::as_str).collect::<HashSet<_>>() {
            *df.entry(term).or_insert(0) += 1;
        }
    }

    doc_tokens
        .iter()
        .enumerate()
        .map(|(idx, toks)| {
            let mut tf: HashMap<&str, usize> = HashMap::new();
            for t in toks {
                *tf.entry(t.as_str()).or_insert(0) += 1;
            }
            let mut score = if idx == 0 { lead_boost } else { 0.0 };
            for q in query_terms {
                let Some(&f_usize) = tf.get(q.as_str()) else {
                    continue;
                };
                let idf = bm25_idf(n_docs, df.get(q.as_str()).copied().unwrap_or(0));
                let mut term_score = bm25_term_score(idf, f_usize, toks.len(), avgdl.max(1.0));
                if heading_boost_sets.is_some_and(|sets| sets[idx].contains(q.as_str())) {
                    term_score *= 1.6;
                }
                score += term_score;
            }
            score
        })
        .collect()
}
