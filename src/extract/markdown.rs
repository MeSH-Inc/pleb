use std::borrow::Cow;

use super::cmark::{
    code_block_at, code_block_ranges, code_block_ranges_in_slice,
    open_fence_at as cmark_open_fence_at, CodeBlockSpan,
};
use super::{choose_boundary_cut, floor_char_boundary, TRUNCATED_SUFFIX};

pub(super) fn is_compact_citation_anchor(raw_href: &str, core: &str) -> bool {
    let Some(frag) = raw_href
        .trim()
        .strip_prefix('#')
        .map(str::to_ascii_lowercase)
    else {
        return false;
    };
    let cite = ["cite_note", "cite_ref", "fnref", "footnote", "endnote"]
        .iter()
        .any(|p| frag.starts_with(p))
        || frag.strip_prefix("fn").is_some_and(|r| {
            r.as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b'_'))
        });
    let u = core.replace("\\[", "[").replace("\\]", "]");
    cite && (1..=12).contains(&u.chars().count()) && !u.contains(['\n', '('])
}

pub(super) fn split_document_whitespace(text: &str) -> (&str, &str, &str) {
    let ts = text.trim_start_matches(['\t', '\n', '\r', ' ']);
    let core = ts.trim_end_matches(['\t', '\n', '\r', ' ']);
    (&text[..text.len() - ts.len()], core, &ts[core.len()..])
}

pub(crate) fn split_atx_heading(trimmed_start: &str) -> Option<(u8, &str, &str)> {
    let hashes = trimmed_start.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) || !trimmed_start[hashes..].starts_with([' ', '\t']) {
        return None;
    }
    let text = trimmed_start[hashes + 1..].trim();
    (!text.is_empty()).then_some((hashes as u8, &trimmed_start[..hashes + 1], text))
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
    let has_fence = || {
        code_block_ranges_in_slice(core)
            .iter()
            .any(|s| s.is_fenced && !s.is_nested_container(core))
    };
    if core.contains("\n\n") || has_fence() {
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
    let mut depth = 0i32;
    for ch in s.chars() {
        match ch {
            '(' => depth += 1,
            ')' if depth == 0 => return true,
            ')' => depth -= 1,
            _ => {}
        }
    }
    depth != 0
}

pub(crate) fn format_destination(dest: &str) -> String {
    let angle = dest
        .chars()
        .any(|c| c.is_ascii_whitespace() || c.is_ascii_control() || matches!(c, '<' | '>'));
    if !angle && !has_unbalanced_parens(dest) {
        return dest.to_string();
    }
    let esc_fn = |ch: char| {
        if angle {
            matches!(ch, '\\' | '<' | '>')
        } else {
            matches!(ch, '(' | ')')
        }
    };
    let body: String = dest
        .chars()
        .flat_map(|ch| esc_fn(ch).then_some('\\').into_iter().chain(Some(ch)))
        .collect();
    if angle {
        format!("<{body}>")
    } else {
        body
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
    let collapsed = title.map(collapse_lines).unwrap_or_default();
    if collapsed.is_empty() {
        String::new()
    } else {
        format!(
            " \"{}\"",
            collapsed.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }
}

pub(super) fn clean_alt_text(raw: &str) -> String {
    collapse_lines(raw).replace('[', "\\[").replace(']', "\\]")
}

/// Truncate Markdown cleanly within `max_bytes`, closing any open fenced code block
/// (or rewinding past its opening fence if no code line fits inside the budget).
pub fn truncate_markdown(md: &str, max_bytes: usize) -> (String, bool) {
    let (out, truncated, _) = truncate_markdown_with_offset(md, max_bytes);
    (out, truncated)
}

pub(crate) fn advance_past_newline(text: &str, idx: usize) -> usize {
    idx + usize::from(text.as_bytes().get(idx) == Some(&b'\n'))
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
        return (String::new(), true, 0, 0);
    }
    let suffix = if max_bytes <= TRUNCATED_SUFFIX.len() {
        ""
    } else {
        TRUNCATED_SUFFIX
    };
    let pick_cut = |limit: usize| {
        if suffix.is_empty() {
            floor_char_boundary(md, limit)
        } else {
            choose_boundary_cut(md, limit)
        }
    };
    let rewind = |start: usize| {
        let (out, source_bytes) = rewind_before_fence(md, start, max_bytes, suffix);
        (out, true, start, source_bytes)
    };
    let finish = |prefix: &str, close: Option<&str>, cut: usize| {
        let mut out =
            String::with_capacity(prefix.len() + close.map_or(0, |c| 1 + c.len()) + suffix.len());
        out.push_str(prefix);
        if let Some(c) = close {
            out.push('\n');
            out.push_str(c);
        }
        out.push_str(suffix);
        debug_assert!(out.len() <= max_bytes && open_fence_at(&out, out.len()).is_none());
        (out, true, advance_past_newline(md, cut), prefix.len())
    };

    let candidate_cut = pick_cut(max_bytes - suffix.len());
    if let Some(fence) = open_fence_info_at(&md[..candidate_cut], candidate_cut) {
        let closing_line = fence.closing_line_in(md);
        let fence_budget = max_bytes.saturating_sub(1 + closing_line.len() + suffix.len());
        if candidate_cut <= fence.open_line_end || fence_budget <= fence.open_line_end {
            return rewind(fence.open_line_start);
        }
        let mut inner_cut = pick_cut(fence_budget);
        if inner_cut < fence.open_line_end {
            inner_cut = floor_char_boundary(md, fence_budget);
        }
        let prefix = md[..inner_cut].trim_end_matches('\n');
        if prefix.len() < fence.open_line_end.saturating_sub(1)
            || prefix.len() <= fence.open_line_start
        {
            return rewind(fence.open_line_start);
        }
        if let Some(pf) = open_fence_info_at(prefix, prefix.len()) {
            let close = pf.closing_line_in(prefix);
            if prefix.len() + 1 + close.len() + suffix.len() <= max_bytes {
                return finish(prefix, Some(&close), inner_cut);
            }
            return rewind(pf.open_line_start);
        }
        return finish(prefix, None, inner_cut);
    }
    finish(&md[..candidate_cut], None, candidate_cut)
}

fn rewind_before_fence(
    md: &str,
    open_start: usize,
    max_bytes: usize,
    suffix: &str,
) -> (String, usize) {
    let clean = md[..open_start].trim_end_matches(['\n', ' ']);
    if clean.is_empty() {
        let trimmed = suffix.trim_start_matches('\n');
        return (
            trimmed[..floor_char_boundary(trimmed, max_bytes)].to_string(),
            0,
        );
    }
    let out = format!("{clean}{suffix}");
    debug_assert!(out.len() <= max_bytes && open_fence_at(&out, out.len()).is_none());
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

/// Build standalone top-level `(open_line_with_nl, close_line)` for slicing into a fenced code block.
pub(crate) fn standalone_fence_lines(fence: &CodeBlockSpan, body: &str) -> (String, String) {
    let delim = fence.standalone_fence_delim(body);
    let open = format!("{delim}{}\n", fence.lang);
    (open, delim)
}

fn for_each_code_aware_line<'a>(
    md: &'a str,
    mut on_line: impl FnMut(&'a str, usize, Option<&CodeBlockSpan>),
) {
    let blocks = code_block_ranges(md);
    let mut offset = 0usize;
    for raw in md.split_inclusive('\n') {
        let start = offset;
        offset += raw.len();
        on_line(
            raw.trim_end_matches(['\r', '\n']),
            start,
            code_block_at(&blocks, start),
        );
    }
}

/// Keep inner ATX headings below a level-two feed entry or PDF page.
pub(crate) fn demote_nested_headings(md: &str) -> String {
    let mut out = String::with_capacity(md.len() + 32);
    let mut first = true;
    for_each_code_aware_line(md, |line, _, code| {
        if !first {
            out.push('\n');
        }
        first = false;
        if code.is_none() {
            if let Some((level, _, title)) = split_atx_heading(line.trim_start()) {
                out.push_str(&"#".repeat(usize::from((level + 2).min(6))));
                out.push(' ');
                out.push_str(title);
                return;
            }
        }
        out.push_str(line);
    });
    out
}

/// Compact bloated markdown outside fenced code blocks:
/// - Remove column-width padding inside pipe tables and normalize separator cells (`------` -> `---`)
/// - Collapse 3+ consecutive newlines down to 2, dedup/trim horizontal rules and adjacent `![](u)` icons
/// - Trim trailing horizontal whitespace per line
pub fn compact_markdown(md: &str) -> String {
    compact_rows(md, false, false, None, None).0
}

pub(super) fn compact_html_markdown(md: &str, full: bool) -> String {
    compact_rows(md, true, full, None, None).0
}

pub(super) fn compact_traced_html_markdown_with_anchor(
    md: &str,
    full: bool,
    trace: &mut super::dom::table_trace::TableTrace,
    anchor_sentinel: Option<&str>,
) -> (String, Option<usize>) {
    compact_rows(md, true, full, Some(trace), anchor_sentinel)
}

struct CompactTableRow {
    cells: Vec<String>,
    is_sep: bool,
}

impl CompactTableRow {
    fn all_empty(&self) -> bool {
        self.cells.iter().all(String::is_empty)
    }
}

struct CompactState<'a, 't, 's> {
    trace: Option<&'t mut super::dom::table_trace::TableTrace>,
    pending_range: std::ops::Range<usize>,
    next_line: usize,
    out: Vec<Cow<'a, str>>,
    pending: Vec<CompactTableRow>,
    blank_run: usize,
    last_was_hr: bool,
    last_heading: Option<Cow<'a, str>>,
    preserve_rows: bool,
    full: bool,
    anchor_sentinel: Option<&'s str>,
    anchor_pending: bool,
    anchor_offset: Option<usize>,
}

impl<'a> CompactState<'a, '_, '_> {
    fn push_line(&mut self, line: Cow<'a, str>) {
        if self.anchor_pending && !line.is_empty() && self.anchor_offset.is_none() {
            self.anchor_offset = Some(self.next_line);
            self.anchor_pending = false;
        }
        // Final output joins retained lines with one newline each.
        self.next_line += line.len() + 1;
        self.out.push(line);
    }

    fn reset_runs(&mut self) {
        self.last_was_hr = false;
        self.blank_run = 0;
        self.last_heading = None;
    }

    fn reset_blank(&mut self) {
        if self.out.last().is_some_and(|l| l.is_empty()) {
            self.blank_run = 1;
        }
    }

    fn flush_table(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let has_data = self.pending.iter().any(|r| !r.is_sep);
        if has_data && !self.full && self.pending.iter().all(|r| r.is_sep || r.all_empty()) {
            self.pending.clear();
            return self.reset_blank();
        }
        let keep_row0 = self.pending.get(1).is_some_and(|r| r.is_sep);
        let kept: Vec<_> = self
            .pending
            .drain(..)
            .enumerate()
            .filter_map(|(i, r)| {
                (self.preserve_rows || r.is_sep || !r.all_empty() || (i == 0 && keep_row0))
                    .then_some(r)
            })
            .collect();
        if kept.is_empty() {
            return self.reset_blank();
        }
        let cols = kept[0].cells.len();
        let keep_cols = (has_data && cols >= 2 && kept.iter().all(|r| r.cells.len() <= cols))
            .then(|| {
                let mut empty = vec![true; cols];
                for r in kept.iter().filter(|r| !r.is_sep) {
                    for (c, v) in r.cells.iter().enumerate() {
                        empty[c] &= v.is_empty();
                    }
                }
                let empty_n = empty.iter().filter(|&&e| e).count();
                let last_non = empty.iter().rposition(|&e| !e);
                let mask: Vec<_> = (0..cols)
                    .map(|c| !empty[c] || (empty_n < 2 && !last_non.is_some_and(|l| c > l)))
                    .collect();
                (empty_n > 0 && mask.iter().any(|&k| k) && mask.iter().any(|&k| !k)).then_some(mask)
            })
            .flatten();
        let mut mapping = self
            .trace
            .as_deref_mut()
            .and_then(|trace| trace.begin(self.pending_range.clone(), kept.len(), self.next_line));
        for (i, row) in kept.into_iter().enumerate() {
            if let Some(table) = &mut mapping {
                table.check_line(i, row.cells.len(), row.is_sep);
            }
            let blank_hdr =
                self.preserve_rows && !self.full && i == 0 && keep_row0 && row.all_empty();
            let mut line = String::from("|");
            for (c, cell) in row.cells.iter().enumerate() {
                let keep = !keep_cols.as_ref().is_some_and(|m| !m[c]);
                if let Some(table) = &mut mapping {
                    // Suppressed empty columns have an insertion boundary,
                    // never a fabricated source value or a neighboring quote.
                    let offset = self.next_line + line.len() + usize::from(keep && !blank_hdr);
                    table.cell(i, c, cell, offset);
                }
                if keep {
                    if blank_hdr {
                        line.push('|');
                    } else {
                        line.push(' ');
                        line.push_str(cell);
                        line.push_str(" |");
                    }
                }
            }
            if line.len() == 1 {
                line.push_str(" |");
            }
            self.push_line(Cow::Owned(line));
        }
        if let (Some(table), Some(trace)) = (mapping, self.trace.as_deref_mut()) {
            trace.commit(table, self.next_line - 1);
        }
        self.reset_runs();
    }
}

fn compact_rows(
    md: &str,
    preserve_rows: bool,
    full: bool,
    trace: Option<&mut super::dom::table_trace::TableTrace>,
    anchor_sentinel: Option<&str>,
) -> (String, Option<usize>) {
    let mut st = CompactState {
        trace,
        pending_range: 0..0,
        next_line: 0,
        out: Vec::new(),
        pending: Vec::new(),
        blank_run: 0,
        last_was_hr: false,
        last_heading: None,
        preserve_rows,
        full,
        anchor_sentinel,
        anchor_pending: false,
        anchor_offset: None,
    };
    for_each_code_aware_line(md, |raw_line, line_start, code| {
        let mut owned_cleaned: Option<String> = None;
        let active_line: &str = if let Some(sentinel) = st.anchor_sentinel {
            if code.is_none() && raw_line.trim() == sentinel {
                st.anchor_pending = true;
                return;
            }
            if raw_line.contains(sentinel) {
                st.anchor_pending = true;
                owned_cleaned = Some(raw_line.replace(sentinel, ""));
                owned_cleaned.as_deref().unwrap()
            } else {
                raw_line
            }
        } else {
            raw_line
        };
        if let Some(span) = code {
            st.flush_table();
            st.reset_runs();
            let kept = if span.is_fenced && line_start == span.open_line_start {
                active_line.trim_end()
            } else {
                active_line
            };
            let line = if owned_cleaned.is_some() {
                Cow::Owned(kept.to_owned())
            } else {
                Cow::Borrowed(if span.is_fenced && line_start == span.open_line_start {
                    raw_line.trim_end()
                } else {
                    raw_line
                })
            };
            return st.push_line(line);
        }
        let trimmed = active_line.trim_end();
        if trimmed.is_empty() {
            st.flush_table();
            st.blank_run += 1;
            if st.blank_run <= 1 && !st.out.is_empty() {
                st.push_line(Cow::Borrowed(""));
            }
            return;
        }
        if is_empty_atx_heading(trimmed) {
            return st.flush_table();
        }
        let allow_setext = st.pending.is_empty()
            && !st.last_was_hr
            && st.out.last().is_some_and(|p| !p.is_empty());
        if is_thematic_break(trimmed, allow_setext) {
            st.flush_table();
            if !st.out.is_empty() && !st.last_was_hr {
                st.reset_runs();
                st.last_was_hr = true;
                let line = if owned_cleaned.is_some() {
                    Cow::Owned(trimmed.to_owned())
                } else {
                    Cow::Borrowed(raw_line.trim_end())
                };
                st.push_line(line);
            }
            return;
        }
        let deduped: Cow<'_, str> = if owned_cleaned.is_some() {
            Cow::Owned(dedup_adjacent_empty_alt_images(trimmed).into_owned())
        } else {
            dedup_adjacent_empty_alt_images(raw_line.trim_end())
        };
        if let Some(row) = compact_table_row(&deduped, st.pending.len() == 1, preserve_rows) {
            if st.pending.is_empty() {
                st.pending_range.start = line_start;
            }
            st.pending_range.end = line_start + trimmed.len();
            return st.pending.push(row);
        }
        st.flush_table();
        st.last_was_hr = false;
        st.blank_run = 0;
        let heading: Option<Cow<'_, str>> = split_atx_heading(trimmed).map(|_| {
            if owned_cleaned.is_some() {
                Cow::Owned(trimmed.trim().to_owned())
            } else {
                Cow::Borrowed(raw_line.trim_end().trim())
            }
        });
        if let (Some(h), Some(p)) = (heading.as_deref(), st.last_heading.as_deref()) {
            if p.eq_ignore_ascii_case(h) {
                return;
            }
        }
        st.last_heading = heading;
        st.push_line(deduped);
    });
    st.flush_table();
    while st
        .out
        .last()
        .is_some_and(|l| l.is_empty() || std::mem::take(&mut st.last_was_hr))
    {
        st.out.pop();
    }
    let joined = st.out.join("\n");
    let anchor_offset = st.anchor_offset.filter(|&off| off < joined.len());
    (joined, anchor_offset)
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

fn dedup_adjacent_empty_alt_images(line: &str) -> Cow<'_, str> {
    if !line.contains("![](") {
        return Cow::Borrowed(line);
    }
    let bytes = line.as_bytes();
    let (mut stack, mut spans) = (Vec::new(), Vec::new());
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'(' {
            stack.push((idx >= 3 && &bytes[idx - 3..idx] == b"![]").then_some(idx - 3));
        } else if b == b')' {
            if let Some(Some(start)) = stack.pop() {
                spans.push((start, idx + 1));
            }
        }
    }
    if spans.is_empty() {
        return Cow::Borrowed(line);
    }
    spans.sort_unstable_by_key(|&(start, _)| start);
    let (mut out, mut i) = (String::with_capacity(line.len()), 0usize);
    for (start, end) in spans {
        if start < i {
            continue;
        }
        out.push_str(&line[i..start]);
        let tok = &line[start..end];
        out.push_str(tok);
        i = end;
        while let Some(rest) = line[i..].trim_start_matches([' ', '\t']).strip_prefix(tok) {
            i = line.len() - rest.len();
        }
    }
    out.push_str(&line[i..]);
    Cow::Owned(out)
}

fn compact_table_row(line: &str, expect_sep: bool, generated: bool) -> Option<CompactTableRow> {
    let trimmed = line.trim();
    if !(trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 2) {
        return None;
    }
    let raw = split_table_cells(&trimmed[1..trimmed.len() - 1]);
    let is_sep = if generated {
        expect_sep && raw.iter().all(|c| c.trim() == "---")
    } else {
        raw.iter().all(|c| is_sep_cell(c, 1))
            || (raw.iter().all(|c| c.trim().is_empty() || is_sep_cell(c, 1))
                && ((expect_sep && raw.iter().any(|c| is_sep_cell(c, 1)))
                    || raw.iter().any(|c| is_sep_cell(c, 3))))
    };
    let cells = raw
        .into_iter()
        .map(|cell| {
            let t = cell.trim();
            if is_sep {
                match (t.starts_with(':'), t.ends_with(':')) {
                    (true, true) => ":---:",
                    (true, false) => ":---",
                    (false, true) => "---:",
                    (false, false) => "---",
                }
                .to_string()
            } else {
                collapse_spaces(t)
            }
        })
        .collect();
    Some(CompactTableRow { cells, is_sep })
}

fn split_table_cells(inner: &str) -> Vec<&str> {
    let (mut cells, mut start, mut escaped, mut code_ticks, mut idx) =
        (Vec::new(), 0, false, None, 0);
    let bytes = inner.as_bytes();
    while idx < bytes.len() {
        let ch = inner[idx..].chars().next().unwrap();
        if escaped {
            escaped = false;
        } else if ch == '`' {
            let run = bytes[idx..].iter().take_while(|&&b| b == b'`').count();
            code_ticks = match code_ticks {
                None => Some(run),
                Some(open) if open == run => None,
                other => other,
            };
            idx += run;
            continue;
        } else if code_ticks.is_none() {
            if ch == '\\' {
                escaped = true;
            } else if ch == '|' {
                cells.push(&inner[start..idx]);
                start = idx + 1;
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

fn collapse_spaces(s: &str) -> String {
    if !s.contains("  ") && !s.contains('\t') {
        return s.to_string();
    }
    s.split([' ', '\t'])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns the text that closes a code fence left open at the end of `prefix` (a newline when
/// needed, then the fence), or an empty string when every fence is closed.
pub(crate) fn fence_closure(prefix: &str) -> String {
    open_fence_info_at(prefix, prefix.len()).map_or_else(String::new, |fence| {
        let close = fence.closing_line_in(prefix);
        if prefix.ends_with('\n') {
            close
        } else {
            format!("\n{close}")
        }
    })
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
