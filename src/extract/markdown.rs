use std::borrow::Cow;

use super::focus::{ActiveOpenFence, CodeLineKind, MarkdownCodeTracker};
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
    } else if already_linked && wraps_block {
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
        let closing_line = fence.closing_line();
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
            let close = prefix_fence.closing_line();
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

/// Returns full container-aware open-fence details if `cut` lies inside an unclosed fenced
/// code block according to CommonMark rules (shared with `MarkdownCodeTracker`).
pub(crate) fn open_fence_info_at(md: &str, cut: usize) -> Option<ActiveOpenFence> {
    let cut = floor_char_boundary(md, cut.min(md.len()));
    let fm_end =
        super::native_markdown::parse_leading_frontmatter(md).map_or(0, |fm| fm.end_offset);
    if cut <= fm_end {
        return None;
    }
    let mut tracker = MarkdownCodeTracker::default();
    let mut offset = fm_end;

    for raw_line in md[fm_end..].split_inclusive('\n') {
        let line_start = offset;
        let line_end = offset + raw_line.len();
        offset = line_end;

        if line_start >= cut {
            break;
        }

        let line = if line_end > cut && tracker.has_open_fence() {
            md[line_start..cut].trim_end_matches(['\r', '\n'])
        } else {
            raw_line.trim_end_matches(['\r', '\n'])
        };
        tracker.step_line(line, line_start, line_end);
    }

    tracker.active_open_fence()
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

/// Build the reopening fence prefix when slicing into an active fenced code block at `start`.
/// Prepends any enclosing list-container preamble needed so a list-continuation fence opener
/// parses as a fenced code block at column 0, and appends `fence.closing_prefix` when `start`
/// lands mid-line inside a container-nested fence so the resumed line remains inside the container.
pub(crate) fn reopen_fence_prefix<'a>(
    text: &'a str,
    fence: &ActiveOpenFence,
    start: usize,
) -> Cow<'a, str> {
    let open_line = &text[fence.open_line_start..fence.open_line_end];
    let need_mid_line =
        !fence.closing_prefix.is_empty() && start > 0 && text.as_bytes()[start - 1] != b'\n';
    if fence.container_preamble.is_empty() && !need_mid_line {
        Cow::Borrowed(open_line)
    } else {
        let mut out = String::with_capacity(
            fence.container_preamble.len()
                + open_line.len()
                + if need_mid_line {
                    fence.closing_prefix.len()
                } else {
                    0
                },
        );
        out.push_str(&fence.container_preamble);
        out.push_str(open_line);
        if need_mid_line {
            out.push_str(&fence.closing_prefix);
        }
        Cow::Owned(out)
    }
}

/// Keep inner ATX headings below a level-two feed entry or PDF page.
pub(crate) fn demote_nested_headings(md: &str) -> String {
    let mut out = String::with_capacity(md.len() + 32);
    let mut code = MarkdownCodeTracker::default();
    let mut first = true;
    for line in md.lines() {
        if !first {
            out.push('\n');
        }
        first = false;
        if code.step_kind(line) == CodeLineKind::Text {
            let trimmed_start = line.trim_start();
            if let Some((level, _, title)) = split_atx_heading(trimmed_start) {
                let demoted = usize::from((level + 2).min(6));
                let hashes = "#".repeat(demoted);
                out.push_str(&hashes);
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

fn compact_rows(md: &str, preserve_rows: bool, full: bool) -> String {
    let mut out_lines: Vec<Cow<'_, str>> = Vec::new();
    let mut pending_table: Vec<CompactTableRow> = Vec::new();
    let mut code = MarkdownCodeTracker::default();
    let mut blank_run = 0usize;
    let mut last_was_hr = false;
    let mut last_heading: Option<&str> = None;

    let flush_table = |pending: &mut Vec<CompactTableRow>,
                       out: &mut Vec<Cow<'_, str>>,
                       blank_run: &mut usize,
                       last_was_hr: &mut bool,
                       last_heading: &mut Option<&str>| {
        if pending.is_empty() {
            return;
        }
        let has_data_row = pending.iter().any(|r| !r.is_sep);
        let all_data_empty = has_data_row && pending.iter().all(|r| r.is_sep || r.all_empty);
        if all_data_empty && !full {
            pending.clear();
            if out.last().is_some_and(|l| l.is_empty()) {
                *blank_run = 1;
            }
            return;
        }

        // Drop all-empty spacer rows inside tables, except row 0 when row 1 is a GFM separator.
        let keep_row0_for_sep = pending.get(1).is_some_and(|r| r.is_sep);
        let mut kept_rows: Vec<CompactTableRow> = pending
            .drain(..)
            .enumerate()
            .filter_map(|(idx, row)| {
                (preserve_rows || row.is_sep || !row.all_empty || (idx == 0 && keep_row0_for_sep))
                    .then_some(row)
            })
            .collect();
        if kept_rows.is_empty() {
            if out.last().is_some_and(|l| l.is_empty()) {
                *blank_run = 1;
            }
            return;
        }

        // Prune all-empty padding columns (trailing empty columns, or any all-empty columns in
        // tables with 2+ all-empty columns such as SEC EDGAR financial layout grids).
        let col_count = kept_rows[0].cells.len();
        let keep_cols: Option<Vec<bool>> = if has_data_row
            && col_count >= 2
            && kept_rows.iter().all(|r| r.cells.len() <= col_count)
        {
            let mut col_empty = vec![true; col_count];
            for row in &kept_rows {
                if !row.is_sep {
                    for (c, cell) in row.cells.iter().enumerate() {
                        if !cell.is_empty() {
                            col_empty[c] = false;
                        }
                    }
                }
            }
            let empty_count = col_empty.iter().filter(|&&e| e).count();
            let last_non_empty = col_empty.iter().rposition(|&e| !e);
            if empty_count > 0 {
                let mask: Vec<bool> = (0..col_count)
                    .map(|c| {
                        if !col_empty[c] {
                            true
                        } else if empty_count >= 2 {
                            false
                        } else {
                            !last_non_empty.is_some_and(|last| c > last)
                        }
                    })
                    .collect();
                (mask.iter().any(|&k| k) && mask.iter().any(|&k| !k)).then_some(mask)
            } else {
                None
            }
        } else {
            None
        };

        for (index, row) in kept_rows.drain(..).enumerate() {
            // Use compact empty GFM cells for a synthetic HTML header.
            let blank_header =
                preserve_rows && !full && index == 0 && keep_row0_for_sep && row.all_empty;
            let mut line = String::from("|");
            for (idx, cell) in row.cells.iter().enumerate() {
                if keep_cols.as_ref().is_some_and(|mask| !mask[idx]) {
                    continue;
                }
                if blank_header {
                    line.push('|');
                    continue;
                }
                line.push(' ');
                line.push_str(cell);
                line.push_str(" |");
            }
            if line.len() == 1 {
                line.push_str(" |");
            }
            out.push(Cow::Owned(line));
        }
        *last_was_hr = false;
        *blank_run = 0;
        *last_heading = None;
    };

    for raw_line in md.lines() {
        let kind = code.step_kind(raw_line);
        if kind.is_code() {
            flush_table(
                &mut pending_table,
                &mut out_lines,
                &mut blank_run,
                &mut last_was_hr,
                &mut last_heading,
            );
            last_was_hr = false;
            blank_run = 0;
            last_heading = None;
            let kept = if kind == CodeLineKind::FenceOpening {
                raw_line.trim_end()
            } else {
                raw_line
            };
            out_lines.push(Cow::Borrowed(kept));
            continue;
        }

        let trimmed_end = raw_line.trim_end();
        if trimmed_end.is_empty() {
            flush_table(
                &mut pending_table,
                &mut out_lines,
                &mut blank_run,
                &mut last_was_hr,
                &mut last_heading,
            );
            blank_run += 1;
            if blank_run <= 1 && !out_lines.is_empty() {
                out_lines.push(Cow::Borrowed(""));
            }
            continue;
        }
        if is_empty_atx_heading(trimmed_end) {
            flush_table(
                &mut pending_table,
                &mut out_lines,
                &mut blank_run,
                &mut last_was_hr,
                &mut last_heading,
            );
            continue;
        }
        let allow_setext = pending_table.is_empty()
            && !last_was_hr
            && out_lines.last().is_some_and(|p| !p.is_empty());
        if is_thematic_break(trimmed_end, allow_setext) {
            flush_table(
                &mut pending_table,
                &mut out_lines,
                &mut blank_run,
                &mut last_was_hr,
                &mut last_heading,
            );
            if out_lines.is_empty() || last_was_hr {
                continue;
            }
            last_was_hr = true;
            blank_run = 0;
            last_heading = None;
            out_lines.push(Cow::Borrowed(trimmed_end));
            continue;
        }

        let deduped = dedup_adjacent_empty_alt_images(trimmed_end);
        let expect_separator = pending_table.len() == 1;
        if let Some(table_row) = compact_table_row(&deduped, expect_separator, preserve_rows) {
            pending_table.push(table_row);
            continue;
        }

        flush_table(
            &mut pending_table,
            &mut out_lines,
            &mut blank_run,
            &mut last_was_hr,
            &mut last_heading,
        );
        last_was_hr = false;
        blank_run = 0;

        if split_atx_heading(trimmed_end).is_some() {
            let trimmed_h = trimmed_end.trim();
            if last_heading.is_some_and(|prev| prev.eq_ignore_ascii_case(trimmed_h)) {
                continue;
            }
            last_heading = Some(trimmed_h);
        } else {
            last_heading = None;
        }

        out_lines.push(deduped);
    }

    flush_table(
        &mut pending_table,
        &mut out_lines,
        &mut blank_run,
        &mut last_was_hr,
        &mut last_heading,
    );

    while let Some(last) = out_lines.last() {
        if last.is_empty() || std::mem::take(&mut last_was_hr) {
            out_lines.pop();
        } else {
            break;
        }
    }

    let total_len = out_lines
        .iter()
        .map(|l| l.len())
        .sum::<usize>()
        .saturating_add(out_lines.len().saturating_sub(1));
    let mut out = String::with_capacity(total_len);
    for (idx, line) in out_lines.iter().enumerate() {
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
    let (mut out, mut i) = (String::with_capacity(line.len()), 0);
    while let Some(rel) = line[i..].find("![](") {
        let start = i + rel;
        out.push_str(&line[i..start]);
        let mut depth = 1usize;
        let Some(tok_end) = line[start + 4..].char_indices().find_map(|(k, c)| match c {
            '(' => {
                depth += 1;
                None
            }
            ')' if depth == 1 => Some(start + 4 + k + 1),
            ')' => {
                depth -= 1;
                None
            }
            _ => None,
        }) else {
            out.push_str("![](");
            i = start + 4;
            continue;
        };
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
        raw_cells.iter().all(|c| is_separator_cell(c))
            || (raw_cells
                .iter()
                .all(|c| c.trim().is_empty() || is_separator_cell(c))
                && ((expect_separator && raw_cells.iter().any(|c| is_separator_cell(c)))
                    || raw_cells.iter().any(|c| is_multi_dash_separator_cell(c))))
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

fn is_separator_cell(cell: &str) -> bool {
    let t = cell.trim();
    if t.is_empty() {
        return false;
    }
    let core = t.trim_start_matches(':').trim_end_matches(':');
    !core.is_empty() && core.chars().all(|c| c == '-')
}

fn is_multi_dash_separator_cell(cell: &str) -> bool {
    let t = cell.trim();
    if t.is_empty() {
        return false;
    }
    let core = t.trim_start_matches(':').trim_end_matches(':');
    core.len() >= 3 && core.chars().all(|c| c == '-')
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
    let fm_end =
        super::native_markdown::parse_leading_frontmatter(prefix).map_or(0, |fm| fm.end_offset);
    let mut tracker = FenceTracker::default();
    for line in prefix[fm_end..].lines() {
        tracker.step(line);
    }
    match tracker.closing_fence() {
        Some(fence) if prefix.ends_with('\n') => fence,
        Some(fence) => format!("\n{fence}"),
        None => String::new(),
    }
}

#[derive(Clone, Default)]
pub(crate) struct FenceTracker(MarkdownCodeTracker);

impl FenceTracker {
    pub(crate) fn step(&mut self, line: &str) -> FenceLine {
        match self.0.step_kind(line) {
            CodeLineKind::FenceOpening => FenceLine::Opening,
            CodeLineKind::FenceBody => FenceLine::Inside,
            CodeLineKind::FenceClosing => FenceLine::Closing,
            CodeLineKind::Text | CodeLineKind::IndentedCode => FenceLine::Outside,
        }
    }

    pub(crate) fn closing_fence(&self) -> Option<String> {
        self.0.active_open_fence().map(|f| f.closing_line())
    }

    pub(crate) fn closing_prefix(&self) -> Option<String> {
        self.0.active_open_fence().map(|f| f.closing_prefix)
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
}
