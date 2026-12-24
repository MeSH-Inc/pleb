use std::borrow::Cow;

use super::cmark::{
    code_block_at, code_block_ranges, open_fence_at as cmark_open_fence_at, CodeBlockSpan,
};
use super::{choose_boundary_cut, floor_char_boundary, TRUNCATED_SUFFIX};

pub(super) fn is_compact_citation_anchor(raw_href: &str, core: &str) -> bool {
    let Some(fragment) = raw_href.trim().strip_prefix('#') else {
        return false;
    };
    let frag_lower = fragment.to_ascii_lowercase();
    let is_citation_frag = frag_lower.starts_with("cite_note")
        || frag_lower.starts_with("cite_ref")
        || frag_lower.starts_with("fnref")
        || frag_lower.starts_with("footnote")
        || frag_lower.starts_with("endnote")
        || frag_lower.strip_prefix("fn").is_some_and(|rest| {
            rest.as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b'_'))
        });
    if !is_citation_frag {
        return false;
    }
    let unescaped = core.replace("\\[", "[").replace("\\]", "]");
    let char_count = unescaped.chars().count();
    (1..=12).contains(&char_count) && !unescaped.contains('\n') && !unescaped.contains('(')
}

pub(super) fn split_document_whitespace(text: &str) -> (&str, &str, &str) {
    let trimmed_start = text.trim_start_matches(['\t', '\n', '\r', ' ']);
    let leading_ws = &text[..text.len() - trimmed_start.len()];
    let core = trimmed_start.trim_end_matches(['\t', '\n', '\r', ' ']);
    let trailing_ws = &trimmed_start[core.len()..];
    (leading_ws, core, trailing_ws)
}

pub(crate) fn split_atx_heading(trimmed_start: &str) -> Option<(u8, &str, &str)> {
    let hashes = trimmed_start.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) || !trimmed_start[hashes..].starts_with([' ', '\t']) {
        return None;
    }
    let heading_text = trimmed_start[hashes + 1..].trim();
    (!heading_text.is_empty()).then_some((hashes as u8, &trimmed_start[..hashes + 1], heading_text))
}

pub(super) fn format_anchor_markdown(
    core: &str,
    dest: &str,
    formatted_dest: &str,
    wraps_block: bool,
    already_linked: bool,
) -> String {
    let (first_line, rest) = core
        .split_once('\n')
        .map_or((core, None), |(f, r)| (f, Some(r)));
    if let Some((_, prefix, heading_text)) = split_atx_heading(first_line) {
        return match rest {
            Some(after) => format!("{prefix}[{heading_text}]({formatted_dest})\n{after}"),
            None => format!("{prefix}[{heading_text}]({formatted_dest})"),
        };
    }
    let has_fence_opener = || {
        let mut tracker = FenceTracker::default();
        core.lines().any(|l| tracker.step(l) == FenceLine::Opening)
    };
    if core.contains("\n\n") || has_fence_opener() {
        if already_linked {
            core.to_string()
        } else {
            format!("{core}\n\n[{dest}]({formatted_dest})")
        }
    } else if already_linked && (wraps_block || dest.starts_with('#')) {
        core.to_string()
    } else {
        format!("[{core}]({formatted_dest})")
    }
}

fn has_unbalanced_parens(s: &str) -> bool {
    let mut depth: i32 = 0;
    for ch in s.chars() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    depth != 0
}

pub(crate) fn format_destination(dest: &str) -> String {
    if dest
        .chars()
        .any(|c| c.is_ascii_whitespace() || c.is_ascii_control() || c == '<' || c == '>')
    {
        let mut out = String::with_capacity(dest.len() + 4);
        out.push('<');
        for ch in dest.chars() {
            match ch {
                '\\' | '<' | '>' => {
                    out.push('\\');
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        out.push('>');
        return out;
    }

    if has_unbalanced_parens(dest) {
        let mut out = String::with_capacity(dest.len() + 4);
        for ch in dest.chars() {
            match ch {
                '(' => out.push_str("\\("),
                ')' => out.push_str("\\)"),
                _ => out.push(ch),
            }
        }
        out
    } else {
        dest.to_string()
    }
}

fn collapse_lines(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn format_title(title: Option<&str>) -> String {
    let Some(raw) = title else {
        return String::new();
    };
    let collapsed = collapse_lines(raw);
    if collapsed.is_empty() {
        return String::new();
    }
    let escaped = collapsed.replace('\\', "\\\\").replace('"', "\\\"");
    format!(" \"{escaped}\"")
}

pub(super) fn clean_alt_text(raw: &str) -> String {
    let collapsed = collapse_lines(raw);
    let mut out = String::with_capacity(collapsed.len());
    for ch in collapsed.chars() {
        match ch {
            '[' | ']' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Truncate Markdown cleanly within `max_bytes`, closing any open fenced code block
/// (or rewinding past its opening fence if no code line fits inside the budget).
pub fn truncate_markdown(md: &str, max_bytes: usize) -> (String, bool) {
    let (out, truncated, _) = truncate_markdown_with_offset(md, max_bytes);
    (out, truncated)
}

pub(crate) fn advance_past_newline(text: &str, idx: usize) -> usize {
    if text.as_bytes().get(idx) == Some(&b'\n') {
        idx + 1
    } else {
        idx
    }
}

pub(crate) fn truncate_markdown_with_offset(md: &str, max_bytes: usize) -> (String, bool, usize) {
    let (content, truncated, next_offset, _) = truncate_markdown_with_source(md, max_bytes);
    (content, truncated, next_offset)
}

/// Focus can receive unfinished source Markdown. Repair it before slicing
/// so the synthetic closer never contributes to source or resume offsets.
pub(super) fn truncate_focused_markdown(
    md: &str,
    max_bytes: usize,
) -> (String, bool, usize, usize) {
    if md.len() <= max_bytes {
        let closure = fence_closure(md);
        if !closure.is_empty() {
            let (out, truncated, resume, copied) =
                truncate_markdown_with_source(&format!("{md}{closure}"), max_bytes);
            return (out, truncated, resume.min(md.len()), copied.min(md.len()));
        }
    }
    truncate_markdown_with_source(md, max_bytes)
}

/// Returns content, truncation, the next source position, and source bytes copied into the output.
/// The next position can skip a newline or rewind to a fence, and the output can add a fence or suffix.
pub(super) fn truncate_markdown_with_source(
    md: &str,
    max_bytes: usize,
) -> (String, bool, usize, usize) {
    if md.len() <= max_bytes {
        return (md.to_string(), false, md.len(), md.len());
    }
    if max_bytes == 0 {
        return (String::new(), !md.is_empty(), 0, 0);
    }

    let suffix = if max_bytes <= TRUNCATED_SUFFIX.len() {
        ""
    } else {
        TRUNCATED_SUFFIX
    };
    let raw_limit = max_bytes - suffix.len();
    let candidate_cut = if suffix.is_empty() {
        floor_char_boundary(md, raw_limit)
    } else {
        choose_boundary_cut(md, raw_limit)
    };

    if let Some(fence) = open_fence_info_at(&md[..candidate_cut], candidate_cut) {
        let closing_line = fence.closing_line_in(md);
        let reserve = 1 + closing_line.len() + suffix.len();
        let fence_budget = max_bytes.saturating_sub(reserve);
        if candidate_cut <= fence.open_line_end || fence_budget <= fence.open_line_end {
            let (out, source_bytes) =
                rewind_before_fence(md, fence.open_line_start, max_bytes, suffix);
            return (out, true, fence.open_line_start, source_bytes);
        }

        let inner_cut = if suffix.is_empty() {
            floor_char_boundary(md, fence_budget)
        } else {
            let cut = choose_boundary_cut(md, fence_budget);
            if cut < fence.open_line_end {
                floor_char_boundary(md, fence_budget)
            } else {
                cut
            }
        };
        let prefix = md[..inner_cut].trim_end_matches('\n');
        if prefix.len() < fence.open_line_end.saturating_sub(1)
            || prefix.len() <= fence.open_line_start
        {
            let (out, source_bytes) =
                rewind_before_fence(md, fence.open_line_start, max_bytes, suffix);
            return (out, true, fence.open_line_start, source_bytes);
        }

        let mut out = String::with_capacity(prefix.len() + 1 + closing_line.len() + suffix.len());
        out.push_str(prefix);
        if let Some(prefix_fence) = open_fence_info_at(prefix, prefix.len()) {
            let close = prefix_fence.closing_line_in(prefix);
            if out.len() + 1 + close.len() + suffix.len() <= max_bytes {
                out.push('\n');
                out.push_str(&close);
            } else {
                let (out, source_bytes) =
                    rewind_before_fence(md, prefix_fence.open_line_start, max_bytes, suffix);
                return (out, true, prefix_fence.open_line_start, source_bytes);
            }
        }
        out.push_str(suffix);
        debug_assert!(out.len() <= max_bytes);
        debug_assert!(open_fence_at(&out, out.len()).is_none());
        return (out, true, advance_past_newline(md, inner_cut), prefix.len());
    }

    let prefix = &md[..candidate_cut];
    let mut out = String::with_capacity(prefix.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(suffix);
    debug_assert!(out.len() <= max_bytes);
    debug_assert!(open_fence_at(&out, out.len()).is_none());
    (
        out,
        true,
        advance_past_newline(md, candidate_cut),
        prefix.len(),
    )
}

fn rewind_before_fence(
    md: &str,
    open_start: usize,
    max_bytes: usize,
    suffix: &str,
) -> (String, usize) {
    let clean = md[..open_start].trim_end_matches(['\n', ' ']);
    if clean.is_empty() {
        if suffix.is_empty() {
            return (String::new(), 0);
        }
        let trimmed_suffix = suffix.trim_start_matches('\n');
        let end = floor_char_boundary(trimmed_suffix, max_bytes);
        return (trimmed_suffix[..end].to_string(), 0);
    }
    let mut out = String::with_capacity(clean.len() + suffix.len());
    out.push_str(clean);
    out.push_str(suffix);
    debug_assert!(out.len() <= max_bytes);
    debug_assert!(open_fence_at(&out, out.len()).is_none());
    (out, clean.len())
}

/// Returns open-fence details if `cut` lies inside an active fenced code block
/// according to CommonMark rules (`pulldown-cmark`).
pub(crate) fn open_fence_info_at(md: &str, cut: usize) -> Option<CodeBlockSpan> {
    cmark_open_fence_at(md, cut)
}

/// Returns `Some((fence_char, fence_len, open_line_start, open_line_end))` if `cut`
/// lies inside an unclosed fenced code block.
pub fn open_fence_at(md: &str, cut: usize) -> Option<(char, usize, usize, usize)> {
    open_fence_info_at(md, cut).map(|f| {
        (
            f.fence_char,
            f.fence_len,
            f.open_line_start,
            f.open_line_end,
        )
    })
}

/// Compact bloated markdown outside fenced code blocks:
/// - Remove column-width padding inside pipe tables
/// - Normalize table separator cells (`------` -> `---`)
/// - Collapse 3+ consecutive newlines down to 2 (one blank line)
/// - Collapse duplicate horizontal rules, trim leading/trailing ones, and dedup adjacent `![](u)` icons
/// - Trim trailing horizontal whitespace per line
struct CompactTableRow {
    cells: Vec<String>,
    is_sep: bool,
    all_empty: bool,
}

/// Build standalone top-level `(open_line_with_nl, close_line)` for slicing into a fenced code block.
pub(crate) fn standalone_fence_lines(fence: &CodeBlockSpan, body: &str) -> (String, String) {
    let delim = fence.standalone_fence_delim(body);
    let open = if fence.lang.is_empty() {
        format!("{delim}\n")
    } else {
        format!("{delim}{}\n", fence.lang)
    };
    (open, delim)
}

/// Keep inner ATX headings below a level-two feed entry or PDF page.
pub(crate) fn demote_nested_headings(md: &str) -> String {
    let code_blocks = code_block_ranges(md);
    let mut out = String::with_capacity(md.len() + 32);
    let mut offset = 0usize;
    let mut first = true;
    for raw_line in md.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if !first {
            out.push('\n');
        }
        first = false;
        if code_block_at(&code_blocks, line_start).is_none() {
            let trimmed_start = line.trim_start();
            if let Some((level, _, title)) = split_atx_heading(trimmed_start) {
                let demoted = usize::from((level + 2).min(6));
                out.push_str(&"#".repeat(demoted));
                out.push(' ');
                out.push_str(title);
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

pub fn compact_markdown(md: &str) -> String {
    compact_rows(md, false, false)
}

pub(super) fn compact_html_markdown(md: &str, full: bool) -> String {
    compact_rows(md, true, full)
}

struct CompactState<'a> {
    out: Vec<Cow<'a, str>>,
    pending: Vec<CompactTableRow>,
    blank_run: usize,
    last_was_hr: bool,
    last_heading: Option<&'a str>,
    preserve_rows: bool,
    full: bool,
}

impl<'a> CompactState<'a> {
    fn flush_table(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let has_data_row = self.pending.iter().any(|r| !r.is_sep);
        let all_data_empty = has_data_row && self.pending.iter().all(|r| r.is_sep || r.all_empty);
        if all_data_empty && !self.full {
            self.pending.clear();
            if self.out.last().is_some_and(|l| l.is_empty()) {
                self.blank_run = 1;
            }
            return;
        }

        let keep_row0_for_sep = self.pending.get(1).is_some_and(|r| r.is_sep);
        let mut kept_rows: Vec<CompactTableRow> = self
            .pending
            .drain(..)
            .enumerate()
            .filter_map(|(idx, row)| {
                (self.preserve_rows
                    || row.is_sep
                    || !row.all_empty
                    || (idx == 0 && keep_row0_for_sep))
                    .then_some(row)
            })
            .collect();
        if kept_rows.is_empty() {
            if self.out.last().is_some_and(|l| l.is_empty()) {
                self.blank_run = 1;
            }
            return;
        }

        let col_count = kept_rows[0].cells.len();
        let keep_cols: Option<Vec<bool>> = if has_data_row
            && col_count >= 2
            && kept_rows.iter().all(|r| r.cells.len() <= col_count)
        {
            let mut col_empty = vec![true; col_count];
            for row in kept_rows.iter().filter(|r| !r.is_sep) {
                for (c, cell) in row.cells.iter().enumerate() {
                    if !cell.is_empty() {
                        col_empty[c] = false;
                    }
                }
            }
            let empty_count = col_empty.iter().filter(|&&e| e).count();
            let last_non_empty = col_empty.iter().rposition(|&e| !e);
            (empty_count > 0)
                .then(|| {
                    (0..col_count)
                        .map(|c| {
                            !col_empty[c]
                                || (empty_count < 2 && !last_non_empty.is_some_and(|last| c > last))
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|mask| mask.iter().any(|&k| k) && mask.iter().any(|&k| !k))
        } else {
            None
        };

        for (index, row) in kept_rows.drain(..).enumerate() {
            let blank_header = self.preserve_rows
                && !self.full
                && index == 0
                && keep_row0_for_sep
                && row.all_empty;
            let mut line = String::from("|");
            for (idx, cell) in row.cells.iter().enumerate() {
                if keep_cols.as_ref().is_some_and(|mask| !mask[idx]) {
                    continue;
                }
                if blank_header {
                    line.push('|');
                } else {
                    line.push(' ');
                    line.push_str(cell);
                    line.push_str(" |");
                }
            }
            if line.len() == 1 {
                line.push_str(" |");
            }
            self.out.push(Cow::Owned(line));
        }
        self.last_was_hr = false;
        self.blank_run = 0;
        self.last_heading = None;
    }
}

fn compact_rows(md: &str, preserve_rows: bool, full: bool) -> String {
    let code_blocks = code_block_ranges(md);
    let mut st = CompactState {
        out: Vec::new(),
        pending: Vec::new(),
        blank_run: 0,
        last_was_hr: false,
        last_heading: None,
        preserve_rows,
        full,
    };

    let mut offset = 0usize;
    for raw_line_nl in md.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line_nl.len();
        let raw_line = raw_line_nl.trim_end_matches(['\r', '\n']);
        if let Some(span) = code_block_at(&code_blocks, line_start) {
            st.flush_table();
            st.last_was_hr = false;
            st.blank_run = 0;
            st.last_heading = None;
            let kept = if span.is_fenced && line_start == span.open_line_start {
                raw_line.trim_end()
            } else {
                raw_line
            };
            st.out.push(Cow::Borrowed(kept));
            continue;
        }

        let trimmed_end = raw_line.trim_end();
        if trimmed_end.is_empty() {
            st.flush_table();
            st.blank_run += 1;
            if st.blank_run <= 1 && !st.out.is_empty() {
                st.out.push(Cow::Borrowed(""));
            }
            continue;
        }
        if is_empty_atx_heading(trimmed_end) {
            st.flush_table();
            continue;
        }
        let allow_setext = st.pending.is_empty()
            && !st.last_was_hr
            && st.out.last().is_some_and(|p| !p.is_empty());
        if is_thematic_break(trimmed_end, allow_setext) {
            st.flush_table();
            if st.out.is_empty() || st.last_was_hr {
                continue;
            }
            st.last_was_hr = true;
            st.blank_run = 0;
            st.last_heading = None;
            st.out.push(Cow::Borrowed(trimmed_end));
            continue;
        }

        let deduped = dedup_adjacent_empty_alt_images(trimmed_end);
        if let Some(table_row) = compact_table_row(&deduped, st.pending.len() == 1, preserve_rows) {
            st.pending.push(table_row);
            continue;
        }

        st.flush_table();
        st.last_was_hr = false;
        st.blank_run = 0;

        if split_atx_heading(trimmed_end).is_some() {
            let trimmed_h = trimmed_end.trim();
            if st
                .last_heading
                .is_some_and(|prev| prev.eq_ignore_ascii_case(trimmed_h))
            {
                continue;
            }
            st.last_heading = Some(trimmed_h);
        } else {
            st.last_heading = None;
        }
        st.out.push(deduped);
    }

    st.flush_table();
    while let Some(last) = st.out.last() {
        if last.is_empty() || std::mem::take(&mut st.last_was_hr) {
            st.out.pop();
        } else {
            break;
        }
    }

    let total_len = st
        .out
        .iter()
        .map(|l| l.len())
        .sum::<usize>()
        .saturating_add(st.out.len().saturating_sub(1));
    let mut out = String::with_capacity(total_len);
    for (idx, line) in st.out.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

pub(super) fn is_empty_atx_heading(line: &str) -> bool {
    let t = line.trim();
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && t[hashes..].trim().is_empty()
}

pub(super) fn is_thematic_break(line: &str, allow_setext_dash: bool) -> bool {
    let t = line.trim();
    let Some(m) = t.bytes().next() else {
        return false;
    };
    matches!(m, b'*' | b'-' | b'_')
        && !(m == b'-' && allow_setext_dash)
        && t.bytes().all(|b| b == m || b.is_ascii_whitespace())
        && t.bytes().filter(|&b| b == m).count() >= 3
}

fn dedup_adjacent_empty_alt_images(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains("![](") {
        return std::borrow::Cow::Borrowed(line);
    }
    let bytes = line.as_bytes();
    let mut stack: Vec<Option<usize>> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => {
                let marker = (idx >= 3 && &bytes[idx - 3..idx] == b"![]").then_some(idx - 3);
                stack.push(marker);
            }
            b')' => {
                if let Some(Some(start)) = stack.pop() {
                    spans.push((start, idx + 1));
                }
            }
            _ => {}
        }
    }
    if spans.is_empty() {
        return std::borrow::Cow::Borrowed(line);
    }
    spans.sort_unstable_by_key(|&(start, _)| start);
    let (mut out, mut i) = (String::with_capacity(line.len()), 0usize);
    for (start, tok_end) in spans {
        if start < i {
            continue;
        }
        out.push_str(&line[i..start]);
        let tok = &line[start..tok_end];
        out.push_str(tok);
        i = tok_end;
        while let Some(rest) = line[i..].trim_start_matches([' ', '\t']).strip_prefix(tok) {
            i = line.len() - rest.len();
        }
    }
    out.push_str(&line[i..]);
    std::borrow::Cow::Owned(out)
}

fn compact_table_row(
    line: &str,
    expect_separator: bool,
    generated: bool,
) -> Option<CompactTableRow> {
    let trimmed = line.trim();
    if !(trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 2) {
        return None;
    }

    // Split interior between outer pipes without breaking escaped `\|`.
    let inner = &trimmed[1..trimmed.len() - 1];
    let raw_cells = split_table_cells(inner);
    if raw_cells.is_empty() {
        return None;
    }

    let is_sep = if generated {
        expect_separator && raw_cells.iter().all(|c| c.trim() == "---")
    } else {
        raw_cells.iter().all(|c| is_sep_cell(c, 1))
            || (raw_cells
                .iter()
                .all(|c| c.trim().is_empty() || is_sep_cell(c, 1))
                && ((expect_separator && raw_cells.iter().any(|c| is_sep_cell(c, 1)))
                    || raw_cells.iter().any(|c| is_sep_cell(c, 3))))
    };
    let all_empty = raw_cells.iter().all(|c| c.trim().is_empty());
    let cells = raw_cells
        .into_iter()
        .map(|cell| {
            let cell_trimmed = cell.trim();
            if is_sep {
                compact_separator_cell(cell_trimmed).to_string()
            } else {
                collapse_spaces(cell_trimmed)
            }
        })
        .collect();
    Some(CompactTableRow {
        cells,
        is_sep,
        all_empty,
    })
}

fn split_table_cells(inner: &str) -> Vec<&str> {
    let mut cells = Vec::new();
    let mut start = 0usize;
    let mut escaped = false;
    let mut code_ticks: Option<usize> = None;
    let bytes = inner.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() {
        let ch = inner[idx..].chars().next().unwrap();
        if escaped {
            escaped = false;
            idx += ch.len_utf8();
            continue;
        }
        if ch == '`' {
            let run = bytes[idx..].iter().take_while(|&&b| b == b'`').count();
            match code_ticks {
                None => code_ticks = Some(run),
                Some(open) if open == run => code_ticks = None,
                Some(_) => {}
            }
            idx += run;
            continue;
        }
        if code_ticks.is_none() {
            match ch {
                '\\' => escaped = true,
                '|' => {
                    cells.push(&inner[start..idx]);
                    start = idx + 1;
                }
                _ => {}
            }
        }
        idx += ch.len_utf8();
    }
    cells.push(&inner[start..]);
    cells
}

fn is_sep_cell(cell: &str, min_dashes: usize) -> bool {
    let core = cell.trim().trim_start_matches(':').trim_end_matches(':');
    core.len() >= min_dashes && core.chars().all(|c| c == '-')
}

fn compact_separator_cell(cell: &str) -> &'static str {
    match (cell.starts_with(':'), cell.ends_with(':')) {
        (true, true) => ":---:",
        (true, false) => ":---",
        (false, true) => "---:",
        (false, false) => "---",
    }
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FenceLine {
    Outside,
    Opening,
    Inside,
    Closing,
}

/// Returns the text that closes a code fence left open at the end of `prefix` (a newline when
/// needed, then the fence), or an empty string when every fence is closed.
pub(crate) fn fence_closure(prefix: &str) -> String {
    match open_fence_info_at(prefix, prefix.len()) {
        Some(fence) => {
            let close = fence.closing_line_in(prefix);
            if prefix.ends_with('\n') {
                close
            } else {
                format!("\n{close}")
            }
        }
        None => String::new(),
    }
}

/// Lightweight line-by-line top-level fence tracker for PDF line extraction.
#[derive(Clone, Default)]
pub(crate) struct FenceTracker {
    open: Option<(char, usize)>,
}

impl FenceTracker {
    pub(crate) fn step(&mut self, line: &str) -> FenceLine {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() > 3 || trimmed.starts_with('\t') {
            return if self.open.is_some() {
                FenceLine::Inside
            } else {
                FenceLine::Outside
            };
        }
        if let Some((ch, min_len)) = self.open {
            let run = trimmed.bytes().take_while(|&b| b == ch as u8).count();
            if run >= min_len && trimmed[run..].bytes().all(|b| matches!(b, b' ' | b'\t')) {
                self.open = None;
                return FenceLine::Closing;
            }
            return FenceLine::Inside;
        }
        let Some(&first) = trimmed.as_bytes().first() else {
            return FenceLine::Outside;
        };
        if first != b'`' && first != b'~' {
            return FenceLine::Outside;
        }
        let run = trimmed.bytes().take_while(|&b| b == first).count();
        if run < 3 || (first == b'`' && trimmed[run..].contains('`')) {
            return FenceLine::Outside;
        }
        self.open = Some((first as char, run));
        FenceLine::Opening
    }

    pub(crate) fn closing_fence(&self) -> Option<String> {
        self.open.map(|(ch, len)| ch.to_string().repeat(len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{extract_document, ExtractOptions};
    use url::Url;

    #[test]
    fn round7_compact_and_demote_preserve_indented_code_blocks() {
        let url = Url::parse("https://example.org/code.md").unwrap();

        // 1. Indented pipe-delimited code block survives `compact_markdown` with indentation
        //    intact so `--find payload` still treats it as indented code (Astra P1-2).
        let indented_pipe =
            "Output:\n\n    | status   | result |\n    | ok       | callbacks[i](payload) |";
        assert_eq!(compact_markdown(indented_pipe), indented_pipe);

        let doc = extract_document(
            indented_pipe,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = doc.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "{doc:?}");
        assert!(!fr.certified_absent, "{fr:?}");
        assert!(
            doc.content
                .contains("    | ok       | callbacks[i](payload) |"),
            "{:?}",
            doc.content
        );

        // 2. `demote_nested_headings` preserves `# comment` lines inside indented code blocks
        //    while still demoting genuine ATX headings (Opus P2-9).
        let with_indented_comment = "# Intro\n\n    # comment\n    x = 1\n\n## Details";
        assert_eq!(
            demote_nested_headings(with_indented_comment),
            "### Intro\n\n    # comment\n    x = 1\n\n#### Details"
        );
    }

    #[test]
    fn round8_ragged_gfm_table_prunes_all_empty_columns_and_keeps_valid_rows() {
        // Trailing all-empty column pruned on a ragged GFM table where body rows omit trailing cells.
        let ragged = "| Name | Value |  |\n| --- | --- | --- |\n| Alpha |\n| Beta | 2 |";
        assert_eq!(
            compact_markdown(ragged),
            "| Name | Value |\n| --- | --- |\n| Alpha |\n| Beta | 2 |"
        );

        // When 2+ all-empty columns are pruned and a preserved short row loses every cell,
        // emit at least `| |` rather than a bare `|`.
        let pruned_to_empty = "|  | Keep |  |\n| --- | --- | --- |\n|  |\n|  | Val |";
        assert_eq!(
            compact_html_markdown(pruned_to_empty, false),
            "| Keep |\n| --- |\n| |\n| Val |"
        );
    }

    #[test]
    fn round9_sparse_ragged_table_prunes_empty_columns_in_linear_time() {
        let cols = 4_000usize;
        let rows = 4_000usize;
        let mut md = String::with_capacity(cols * 14 + rows * 16);
        md.push('|');
        for c in 0..cols {
            if c == 1 || c == cols - 1 {
                md.push_str("  |");
            } else {
                md.push_str(&format!(" h{c} |"));
            }
        }
        md.push_str("\n|");
        for _ in 0..cols {
            md.push_str(" --- |");
        }
        for r in 0..rows {
            md.push_str(&format!("\n| item{r} |"));
        }

        let started = std::time::Instant::now();
        let compacted = compact_markdown(&md);
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "expected linear-time compaction for {cols}x{rows} sparse ragged table, took {elapsed:?}"
        );
        let mut lines = compacted.lines();
        let header = lines.next().expect("header row");
        let sep = lines.next().expect("separator row");
        assert!(
            header.starts_with("| h0 | h2 |"),
            "empty col 1 must be pruned: {}",
            &header[..40]
        );
        assert!(
            header.ends_with(&format!("| h{} |", cols - 2)),
            "trailing empty column must be pruned: {}",
            &header[header.len().saturating_sub(40)..]
        );
        // 2 empty columns pruned from 4,000 -> 3,998 columns remain.
        assert_eq!(header.matches('|').count(), (cols - 2) + 1);
        assert_eq!(sep.matches('|').count(), (cols - 2) + 1);
        assert_eq!(lines.next(), Some("| item0 |"));
        assert_eq!(lines.last(), Some("| item3999 |"));
    }

    #[test]
    fn pass4_dedup_empty_alt_images_is_linear_and_handles_nested_and_unclosed() {
        let plain = "no image marker here";
        assert!(matches!(
            dedup_adjacent_empty_alt_images(plain),
            Cow::Borrowed(_)
        ));

        let nested = "![](a(b)c)  ![](a(b)c) tail";
        assert_eq!(
            dedup_adjacent_empty_alt_images(nested).as_ref(),
            "![](a(b)c) tail"
        );

        let after_unclosed = "![](".to_string() + "![](ok.png) ![](ok.png)";
        assert_eq!(
            dedup_adjacent_empty_alt_images(&after_unclosed).as_ref(),
            "![](![](ok.png)"
        );

        let pathological = "![](".repeat(50_000);
        let started = std::time::Instant::now();
        let out = dedup_adjacent_empty_alt_images(&pathological);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "dedup took {:?}",
            started.elapsed()
        );
        assert_eq!(out.as_ref(), pathological);
    }
}
