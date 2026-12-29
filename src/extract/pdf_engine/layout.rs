use std::collections::{BTreeMap, HashMap, HashSet};

use super::super::cmark::{FenceLine, FenceTracker};
use super::PageMarks;

const MAX_XY_CUT_DEPTH: usize = 4;
/// Leading pages whose words help to rejoin words broken across lines. In a longer list more
/// fragments happen to be words themselves, which wrongly keeps the hyphen.
pub(super) const VOCABULARY_PAGES: usize = 200;
pub(super) const RASTER_GRID_DIM: usize = 16;
const RASTER_FULL_PAGE_CELL_THRESHOLD: usize = (RASTER_GRID_DIM * RASTER_GRID_DIM) / 2;

#[derive(Clone)]
pub(super) struct Span {
    pub(super) x0: f32,
    pub(super) x1: f32,
    pub(super) y: f32,
    pub(super) font_size: f32,
    pub(super) is_bold: bool,
    pub(super) text: String,
}

pub(super) type MarginKey = (i32, String);
pub(super) fn margin_lines(
    spans: &[Span],
    height: f32,
    page: usize,
) -> HashMap<MarginKey, Vec<usize>> {
    let mut bands: BTreeMap<i32, Vec<usize>> = BTreeMap::new();
    for (i, s) in spans.iter().enumerate() {
        if (s.y < height * 0.09 || s.y > height * 0.91) && !s.text.trim().is_empty() {
            bands.entry((s.y / 3.).round() as i32).or_default().push(i);
        }
    }
    let mut lines = HashMap::new();
    if bands.is_empty() {
        return lines;
    }
    let body = median_font_size(
        spans
            .iter()
            .filter(|s| s.y >= height * 0.09 && s.y <= height * 0.91),
    );
    for (band, mut ids) in bands {
        ids.sort_by(|a, b| spans[*a].x0.total_cmp(&spans[*b].x0));
        // Keep aligned table cells intact. A detached folio is the only
        // permissible second column. Never wildcard a chapter number.
        let mut fields = vec![String::new()];
        let mut end = None;
        for &i in &ids {
            let span = &spans[i];
            if let Some(x) = end {
                let gap = span.x0 - x;
                if gap > span.font_size * 1.5 {
                    fields.push(String::new());
                } else if gap > span.font_size * 0.15 {
                    fields.last_mut().unwrap().push(' ');
                }
            }
            fields.last_mut().unwrap().push_str(&span.text);
            end = Some(span.x1);
        }
        let folio = fields
            .iter()
            .position(|f| f.trim().parse::<usize>().ok() == Some(page + 1));
        let header = spans[ids[0]].y > height * 0.91;
        if fields.len() > 2 || (fields.len() == 2 && (header || folio.is_none())) {
            continue;
        }
        // A bibliography or dense figure can reduce the page median.
        // Detached bottom folios still identify the running footer there.
        if (folio.is_none() || header)
            && ids
                .iter()
                .any(|&i| spans[i].font_size > body + 0.1 || spans[i].is_bold)
        {
            continue;
        }
        if let Some(index) = folio {
            fields[index] = "{page}".into();
        }
        let text = fields
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        // A standalone folio can sit higher on the title page.
        let band = if text == "{page}" && spans[ids[0]].y < height * 0.09 {
            0
        } else {
            band
        };
        if text.len() <= 256 {
            // Two folios share a key: the one nearest the page edge is the running footer.
            lines.entry((band, text)).or_insert(ids);
        }
    }
    lines
}

pub(super) struct InvisibleSpan {
    pub(super) span: Span,
    pub(super) is_vertical: bool,
    pub(super) raw_bbox: (f32, f32, f32, f32),
}

impl super::PageTextExtractor<'_> {
    pub(super) fn resolve_invisible_spans(&mut self) {
        if self.invisible_spans.is_empty() {
            return;
        }
        let is_raster_backed =
            self.raster_grid.iter().filter(|&&c| c).count() >= RASTER_FULL_PAGE_CELL_THRESHOLD;
        let has_visible_text = self
            .spans
            .iter()
            .chain(&self.vertical_spans)
            .chain(&self.figure_spans)
            .any(|s| s.text.chars().any(|c| !c.is_whitespace()));
        let allow_ocr = is_raster_backed && !has_visible_text;
        for item in std::mem::take(&mut self.invisible_spans) {
            let b = item.raw_bbox;
            let hit = self
                .raster_rects
                .iter()
                .any(|r| b.2 >= r.0 && b.0 <= r.2 && b.3 >= r.1 && b.1 <= r.3);
            if allow_ocr && hit {
                if item.is_vertical {
                    self.vertical_spans.push(item.span);
                } else {
                    self.spans.push(item.span);
                }
            } else if item.span.text.chars().any(|c| !c.is_whitespace()) {
                self.suppressed_concealed = true;
            }
        }
    }
}
pub(super) fn strip_margins(
    spans: &mut [Span],
    height: f32,
    page: usize,
    running: &HashSet<MarginKey>,
) {
    if running.is_empty() {
        return;
    }
    for (key, indices) in margin_lines(spans, height, page) {
        if running.contains(&key) {
            for index in indices {
                spans[index].text.clear();
            }
        }
    }
}

pub(super) fn attach_overbar(
    prior: &[Span],
    base: &mut Span,
    left: f32,
    right: f32,
    y: f32,
) -> bool {
    let tolerance = base.font_size * 0.1;
    if (0.35..=0.95).contains(&((y - base.y) / base.font_size))
        && (left - base.x0).abs() <= tolerance
        && (right - base.x1).abs() <= tolerance
        && base.text.chars().count() == 1
        && base.text.starts_with(char::is_alphabetic)
        // A nearby operand above the rule makes an underline or fraction
        // ambiguous. Bound lookback even for streams full of short strokes.
        && !prior.iter().rev().take(16).any(|s| {
            let gap = s.y - y;
            (0.0..=base.font_size).contains(&gap)
                && (gap <= base.font_size * 0.3 || (s.x1-s.x0) <= right-left+2.*tolerance)
                && s.x0 < right-tolerance && s.x1 > left+tolerance
                && !s.text.trim().is_empty()
        })
    {
        base.text.push('\u{304}');
        true
    } else {
        false
    }
}

#[derive(Clone)]
pub(super) struct TextLine {
    pub(super) x1: f32,
    pub(super) column_starts: Vec<f32>,
    pub(super) y: f32,
    pub(super) bottom_y: f32,
    pub(super) font_size: f32,
    pub(super) is_bold: bool,
    pub(super) text: String,
}

fn is_math_exponent_var(text: &str) -> bool {
    matches!(
        text,
        "n" | "k" | "m" | "i" | "j" | "p" | "q" | "r" | "t" | "x" | "y" | "z"
    )
}

fn is_algebraic_exponent(text: &str) -> bool {
    let body = text.strip_prefix(['-', '−']).unwrap_or(text);
    let rest = body.trim_start_matches(|c: char| c.is_ascii_digit());
    let has_coeff = rest.len() < body.len();
    let mut chars = rest.chars();
    let Some(var) = chars.next() else {
        return false;
    };
    let mut buf = [0u8; 4];
    if !is_math_exponent_var(var.encode_utf8(&mut buf)) {
        return false;
    }
    let tail = chars.as_str();
    if tail.is_empty() {
        return has_coeff;
    }
    let Some(rhs) = tail.strip_prefix(['+', '-', '−']) else {
        return false;
    };
    !rhs.is_empty() && (rhs.bytes().all(|b| b.is_ascii_digit()) || is_math_exponent_var(rhs))
}

fn has_math_exponent_context(context: &str, base: &str, after: Option<&str>) -> bool {
    let right = after.map(str::trim_start).unwrap_or("");
    let right_op = right.starts_with(['=', '+', '−', '×', '÷', '<', '>', '≤', '≥', '≈', '≠', '≡'])
        || right.strip_prefix('-').is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || c.is_ascii_digit())
        });
    let left_op = context.ends_with(|c: char| "+=*/×÷<>≈−-≤≥~^".contains(c));
    let wrapped_paren = context.ends_with('(')
        && (right.starts_with(')')
            || right_op
            || context[..context.len() - 1]
                .trim_end()
                .ends_with(|c: char| "+=*/×÷<>≈−-≤≥~^O".contains(c))
            || base == "e");
    left_op || right_op || wrapped_paren
}

fn following_text_on_baseline<'a>(
    spans: &'a [Span],
    base: &Span,
    power: &Span,
    after_idx: usize,
) -> Option<&'a str> {
    let next = spans.get(after_idx)?;
    if (next.y - base.y).abs() <= base.font_size * 0.45
        && next.x0 >= power.x1 - base.font_size * 0.08
        && next.x0 - power.x1 <= base.font_size * 1.5
    {
        Some(next.text.as_str())
    } else {
        None
    }
}

fn mathematical_base(prefix: &str, exponent: &str, after: Option<&str>) -> bool {
    let boundary = |c: char| c.is_whitespace() || "+=*/×÷(<>≈".contains(c);
    let base = prefix.rsplit(boundary).next().unwrap_or_default();
    let before = &prefix[..prefix.len() - base.len()];
    if base.is_empty() || !(base == "e" || base.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    let context = before.trim_end();
    let label = context
        .split_whitespace()
        .next_back()
        .unwrap_or("")
        .trim_end_matches(['.', ':']);
    if [
        "table", "figure", "fig", "section", "page", "version", "chapter", "appendix", "eq",
        "equation",
    ]
    .iter()
    .any(|l| label.eq_ignore_ascii_case(l))
    {
        return false;
    }
    let unsigned = exponent.strip_prefix(['-', '−']).unwrap_or(exponent);
    let is_signed = unsigned.len() < exponent.len();
    if !unsigned.is_empty() && unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return exponent != "1"
            || (matches!(base, "10" | "2" | "e")
                && context.ends_with(|c: char| "+=*/×÷<>≈".contains(c)));
    }
    if is_signed && is_math_exponent_var(unsigned) {
        return true;
    }
    if is_algebraic_exponent(exponent) {
        return true;
    }
    if is_math_exponent_var(exponent) {
        return (exponent == "n" && matches!(base, "2" | "10" | "e"))
            || (base == "e" && matches!(exponent, "x" | "t" | "k"))
            || has_math_exponent_context(context, base, after);
    }
    false
}

fn is_footnote_marker(text: &str) -> bool {
    let n = text.chars().count();
    ((1..=2).contains(&n) && text.bytes().all(|b| b.is_ascii_lowercase()))
        || matches!(text, "*" | "†" | "‡" | "§")
}

fn has_footnote_base(prefix: &str) -> bool {
    prefix.ends_with(|c: char| c.is_alphanumeric() || matches!(c, ')' | ']'))
}

fn is_raised_adjacent(base: &Span, marker: &Span) -> bool {
    let size = base.font_size;
    let gap = marker.x0 - base.x1;
    (0.5..=0.85).contains(&(marker.font_size / size))
        && (0.2..=0.65).contains(&((marker.y - base.y) / size))
        && (-0.08..=0.17).contains(&(gap / size))
}

// Reconstruct a baseline in content-stream order before XY cuts can separate
// a raised run. Fence recognition and token boundaries both span Tj operations.
fn bind_exponents(spans: &mut [Span]) {
    let mut fence = FenceTracker::default();
    let mut start = 0;
    let mut line = String::new();
    let mut candidates = Vec::new();
    while start < spans.len() {
        line.clear();
        candidates.clear();
        line.push_str(&spans[start].text);
        let mut end = start + 1;
        while end < spans.len() {
            let base = &spans[end - 1];
            let power = &spans[end];
            let size = base.font_size;
            let gap = power.x0 - base.x1;
            // TeX often switches fonts between the raised minus and digits.
            let split_sign = matches!(power.text.as_str(), "-" | "−")
                && spans.get(end + 1).is_some_and(|digits| {
                    gap.abs() <= size * 0.08
                        && (0.25..=0.65).contains(&((digits.y - base.y) / size))
                        && (0.5..=0.85).contains(&(digits.font_size / size))
                        && (digits.y - power.y).abs() <= size * 0.08
                        && (digits.font_size - power.font_size).abs() <= size * 0.1
                        && (digits.x0 - power.x1).abs() <= size * 0.08
                        && !digits.text.is_empty()
                        && (digits.text.bytes().all(|b| b.is_ascii_digit())
                            || is_math_exponent_var(&digits.text))
                });
            let raised = is_raised_adjacent(base, power);
            let after = following_text_on_baseline(spans, base, power, end + 1);
            let split_after = split_sign
                .then(|| following_text_on_baseline(spans, base, &spans[end + 1], end + 2))
                .flatten();
            let is_math = raised
                && (mathematical_base(&line, &power.text, after)
                    || (split_sign
                        && mathematical_base(
                            &line,
                            &format!("-{}", spans[end + 1].text),
                            split_after,
                        )));
            let is_footnote =
                raised && !is_math && is_footnote_marker(&power.text) && has_footnote_base(&line);
            if is_math || is_footnote {
                candidates.push((end, split_sign && is_math, is_math));
                if split_sign && is_math {
                    line.push_str(&power.text);
                    end += 1;
                }
            } else if (power.y - spans[start].y).abs() > spans[start].font_size * 0.45
                || power.x0 < base.x0
            {
                break;
            } else if gap > (power.font_size * 0.16).max(1.2) {
                line.push(' ');
            }
            line.push_str(&spans[end].text);
            end += 1;
        }
        if fence.step(&line) == FenceLine::Outside {
            for &(i, split_sign, is_math) in &candidates {
                let (prior, rest) = spans.split_at_mut(i);
                let base = &mut prior[i - 1];
                if is_math {
                    base.text.push('^');
                }
                for power in &mut rest[..=usize::from(split_sign)] {
                    if is_math {
                        for ch in power.text.chars() {
                            base.text.push(if ch == '−' { '-' } else { ch });
                        }
                    } else {
                        base.text.push_str(&power.text);
                    }
                    base.x1 = power.x1;
                    power.text.clear();
                }
            }
        }
        start = end;
    }
}

// Some PDF generators emit raised footnote markers outside the cell's text
// stream order (e.g. grouped after the row or table). Match isolated raised
// markers spatially to a unique immediately preceding baseline span while
// keeping fenced code blocks and small-font subheaders/captions untouched.
fn bind_raised_footnotes(spans: &mut [Span]) {
    if !spans
        .iter()
        .any(|s| !s.text.is_empty() && is_footnote_marker(&s.text))
    {
        return;
    }
    let mut order: Vec<usize> = (0..spans.len())
        .filter(|&i| !spans[i].text.is_empty())
        .collect();
    order.sort_by(|&a, &b| {
        spans[b]
            .y
            .total_cmp(&spans[a].y)
            .then_with(|| spans[a].x0.total_cmp(&spans[b].x0))
    });
    let max_base_fs = order
        .iter()
        .map(|&i| spans[i].font_size)
        .fold(0.0f32, f32::max);
    let max_rise = max_base_fs * 0.65;

    // Track fenced code blocks only if the page contains fence markers.
    let mut fenced = vec![false; spans.len()];
    if spans
        .iter()
        .any(|s| s.text.contains("```") || s.text.contains("~~~"))
    {
        let mut bands: Vec<(f32, f32, Vec<usize>)> = Vec::new();
        for &idx in &order {
            let sp = &spans[idx];
            let tol = (sp.font_size * 0.45).max(2.0);
            if let Some(last) = bands.last_mut() {
                if (last.0 - sp.y).abs() <= tol.max(last.1 * 0.45) {
                    last.2.push(idx);
                    continue;
                }
            }
            bands.push((sp.y, sp.font_size, vec![idx]));
        }
        let mut fence = FenceTracker::default();
        for (_, _, mut band) in bands {
            band.sort_by(|&a, &b| spans[a].x0.total_cmp(&spans[b].x0));
            let mut text = String::new();
            let mut prev_x1: Option<f32> = None;
            for &idx in &band {
                let sp = &spans[idx];
                if let Some(px1) = prev_x1 {
                    if sp.x0 - px1 > (sp.font_size * 0.16).max(1.2) {
                        text.push(' ');
                    }
                }
                text.push_str(&sp.text);
                prev_x1 = Some(prev_x1.map_or(sp.x1, |p| p.max(sp.x1)));
            }
            if fence.step(text.trim()) != FenceLine::Outside {
                for idx in band {
                    fenced[idx] = true;
                }
            }
        }
    }

    let mut bindings: Vec<(usize, usize)> = Vec::new();
    for (pos, &mi) in order.iter().enumerate() {
        let marker = &spans[mi];
        if fenced[mi] || !is_footnote_marker(&marker.text) {
            continue;
        }
        let hi_y = marker.y + marker.font_size * 0.25;
        let lo_y = marker.y - max_rise;
        let win_start = order[..pos].partition_point(|&i| spans[i].y > hi_y);
        let win_end = pos + order[pos..].partition_point(|&i| spans[i].y >= lo_y);
        let window = &order[win_start..win_end];
        // Never tear a token out of a small-font subheader or caption line.
        // Tighten y tolerance so a minimally raised marker (0.20 * base.font_size
        // at 0.85x size) never treats its own baseline span as a peer.
        let has_peer = window.iter().any(|&oi| {
            if oi == mi {
                return false;
            }
            let other = &spans[oi];
            (other.y - marker.y).abs() <= marker.font_size * 0.15
                && other.x0 < marker.x1 + marker.font_size * 3.0
                && other.x1 > marker.x0 - marker.font_size * 3.0
        });
        if has_peer {
            continue;
        }
        let mut matched: Option<usize> = None;
        let mut ambiguous = false;
        for &bi in window {
            if bi == mi || fenced[bi] {
                continue;
            }
            let base = &spans[bi];
            if !has_footnote_base(&base.text) || !is_raised_adjacent(base, marker) {
                continue;
            }
            // Reject if another span already sits on the base's line at the marker's x.
            let occupied = window.iter().any(|&oi| {
                if oi == bi || oi == mi {
                    return false;
                }
                let other = &spans[oi];
                (other.y - base.y).abs() <= base.font_size * 0.25
                    && other.x0 < marker.x1
                    && other.x1 > marker.x0
            });
            if occupied {
                continue;
            }
            if matched.is_some() {
                ambiguous = true;
                break;
            }
            matched = Some(bi);
        }
        if !ambiguous {
            if let Some(bi) = matched {
                bindings.push((bi, mi));
            }
        }
    }
    bindings.sort_by_key(|&(bi, mi)| (bi, spans[mi].x0.to_bits()));
    for (bi, mi) in bindings {
        if spans[bi].text.is_empty() || spans[mi].text.is_empty() {
            continue;
        }
        let suffix = std::mem::take(&mut spans[mi].text);
        let x1 = spans[mi].x1;
        spans[bi].text.push_str(&suffix);
        spans[bi].x1 = spans[bi].x1.max(x1);
    }
}

#[derive(Default)]
pub(super) struct PageLayout {
    pub(super) lines: Vec<TextLine>,
    ranges: Vec<std::ops::Range<usize>>,
    body_font_size: f32,
}

pub(super) fn layout_lines(spans: Vec<Span>, page_width: f32) -> PageLayout {
    let mut spans: Vec<Span> = spans
        .into_iter()
        .filter(|s| {
            !s.text.trim().is_empty() && s.y.is_finite() && s.x0.is_finite() && s.x1.is_finite()
        })
        .collect();
    if spans.is_empty() {
        return PageLayout::default();
    }

    bind_exponents(&mut spans);
    bind_raised_footnotes(&mut spans);

    // Some fonts emit the accent itself as a separate text run.
    for i in 0..spans.len().saturating_sub(1) {
        let (prior, pair) = spans.split_at_mut(i);
        let [a, b, ..] = pair else { break };
        let (mark, base) = if a.y > b.y { (a, b) } else { (b, a) };
        if matches!(mark.text.as_str(), "¯" | "‾" | "\u{304}" | "\u{305}")
            && attach_overbar(prior, base, mark.x0, mark.x1, mark.y)
        {
            mark.text.clear();
        }
    }
    spans.retain(|s| !s.text.is_empty());
    let body_font_size = compute_median_font_size(&spans);
    let mut regions: Vec<Vec<Span>> = Vec::new();
    xy_cut_partition(spans, body_font_size, page_width, 0, &mut regions);

    // A horizontal XY cut can fall between adjacent rows of a sparse table.
    // Check alignment in reading order across cuts before formatting regions.
    let mut lines = Vec::new();
    let mut ranges = Vec::new();
    for region in regions {
        let start = lines.len();
        lines.extend(group_region_into_lines(region));
        ranges.push(start..lines.len());
    }
    merge_wrapped_row_labels(&mut lines, &mut ranges);
    retain_aligned_columns(&mut lines);
    PageLayout {
        lines,
        ranges,
        body_font_size,
    }
}

// Only accept contiguous body lines from a single layout region. Walk
// back through the paragraph to catch captions whose labels wrapped.
pub(super) fn prose_edge(layout: &PageLayout, head: bool) -> Option<&[TextLine]> {
    let range = if head {
        layout.ranges.first()?
    } else {
        layout.ranges.last()?
    };
    let lines = &layout.lines[range.clone()];
    if lines.len() < 2 {
        return None;
    }
    let edge = if head {
        &lines[..lines.len().min(3)]
    } else {
        &lines[lines.len() - 2..]
    };
    let prose = |l: &TextLine| {
        let text = l.text.trim_start();
        let first = text.split_whitespace().next().unwrap_or("");
        !matches!(first, "Figure" | "Fig." | "Table" | "Note:" | "Footnote")
            && !text.starts_with(|c: char| c.is_numeric() || "*†‡[#".contains(c))
            && !text.contains(['|', '\t'])
            && text
                .split_whitespace()
                .filter(|s| s.starts_with(|c: char| c.is_numeric()))
                .count()
                < 2
            && l.column_starts.len() == 1
            && !l.is_bold
            && l.font_size >= layout.body_font_size * 0.9
            && classify_heading_level(l, layout.body_font_size).is_none()
    };
    if !edge[..2].iter().all(prose) {
        return None;
    }
    if !head {
        for pair in lines.windows(2).rev() {
            if pair[0].y - pair[1].y > pair[1].font_size * 1.55
                || pair[0].text.ends_with(['.', '!', '?'])
            {
                break;
            }
            if ["Figure ", "Table ", "Fig. "]
                .iter()
                .any(|prefix| pair[0].text.starts_with(prefix))
            {
                return None;
            }
        }
    }
    Some(edge)
}

// Normalize Unicode case expansions (including sharp s and final sigma)
// consistently for intact words and both halves of a wrap.
pub(super) fn fold_word(word: &str) -> String {
    if word.is_ascii() {
        word.to_ascii_lowercase()
    } else {
        word.chars()
            .flat_map(char::to_uppercase)
            .flat_map(char::to_lowercase)
            .collect()
    }
}

pub(super) fn collect_words(
    lines: &[TextLine],
    words: &mut HashSet<String>,
    dictionary_fence: &mut FenceTracker,
    page_continuation: bool,
    opening: &mut Option<String>,
) {
    for (i, line) in lines.iter().enumerate() {
        match dictionary_fence.step(&line.text) {
            FenceLine::Opening => {
                *opening = Some(line.text.clone());
                continue;
            }
            FenceLine::Closing => {
                *opening = None;
                continue;
            }
            FenceLine::Inside => continue,
            FenceLine::Outside => (),
        }
        // Neither half of a wrapped word is independent lexical evidence.
        let continuation = if i == 0 {
            page_continuation
        } else {
            lines[i - 1].text.ends_with(['-', '\u{ad}'])
        };
        for (j, word) in line
            .text
            .split(|c: char| !c.is_alphabetic() && c != '-')
            .enumerate()
        {
            if !(continuation && j == 0) && (2..=128).contains(&word.len()) && !word.ends_with('-')
            {
                words.insert(fold_word(word));
            }
        }
    }
}

#[cfg(test)]
pub(super) fn format_lines(
    layout: PageLayout,
    page_width: f32,
    markdown: bool,
    first_page: bool,
    words: &HashSet<String>,
    incoming: Option<&str>,
) -> (String, Option<String>) {
    format_page(
        layout,
        page_width,
        markdown,
        first_page,
        words,
        incoming,
        &mut PageMarks::default(),
    )
}

pub(super) fn format_page(
    layout: PageLayout,
    page_width: f32,
    markdown: bool,
    first_page: bool,
    words: &HashSet<String>,
    incoming: Option<&str>,
    marks: &mut PageMarks,
) -> (String, Option<String>) {
    let PageLayout {
        lines,
        ranges,
        body_font_size,
    } = layout;
    let mut blocks = String::new();
    let mut title = None;
    let mut largest = 0.0;
    if first_page {
        for (idx, line) in lines.iter().enumerate() {
            if line.font_size > largest
                && classify_heading_level(line, body_font_size).is_some()
                && !matches!(
                    line.text.to_ascii_lowercase().as_str(),
                    "abstract" | "contents" | "table of contents" | "introduction" | "untitled"
                )
            {
                let mut block = line.text.clone();
                if let Some(next) = lines.get(idx + 1) {
                    if (next.font_size - line.font_size).abs() < 0.5
                        && (line.y - next.y).abs() < line.font_size * 1.6
                        && classify_heading_level(next, body_font_size).is_some()
                    {
                        block.push(' ');
                        block.push_str(&next.text);
                    }
                }
                if block == line.text && is_part_of_wrapped_block(&lines, idx) {
                    continue;
                }
                largest = line.font_size;
                title = Some(block);
            }
        }
    }
    let mut fence = FenceTracker::default();
    if let Some(open) = incoming {
        fence.step(open);
    }
    for range in ranges {
        let start = range.start;
        let in_fence = fence.closing_fence().is_some();
        let first_mark = marks.entries.len();
        let formatted = format_region_lines(
            &lines[range],
            body_font_size,
            markdown,
            &mut fence,
            words,
            marks,
        );
        if formatted.is_empty() {
            continue;
        }
        if !blocks.is_empty() {
            let prev = &lines[start - 1];
            let next = &lines[start];
            // A forward column cut resets the baseline upward. Only bridge
            // prose runs on both sides, never a heading, table or fence.
            if !in_fence
                && next.y - prev.y > body_font_size * 4.0
                && next.column_starts[0] - prev.column_starts[0] > page_width * 0.2
                && filled_continuation(&lines, start, true)
                && prev.text.len() >= 32
                && next.text.len() >= 32
                && blocks.ends_with('-')
                && formatted.starts_with(char::is_lowercase)
                && wrap_separator(prev, next, words, true) == Some(WordBreak::Join)
            {
                blocks.pop();
            } else {
                blocks.push_str("\n\n");
            }
        }
        marks.translate(first_mark, blocks.len());
        blocks.push_str(&formatted);
    }
    if markdown && !blocks.is_empty() {
        if let Some(open) = incoming {
            blocks.insert(0, '\n');
            blocks.insert_str(0, open);
            marks.translate(0, open.len() + 1);
        }
        if let Some(close) = fence.closing_fence() {
            blocks.push('\n');
            blocks.push_str(&close);
        }
    }
    (blocks, title)
}

fn compute_median_font_size(spans: &[Span]) -> f32 {
    median_font_size(spans.iter())
}

fn median_font_size<'a>(spans: impl Iterator<Item = &'a Span>) -> f32 {
    let mut sizes: Vec<(f32, usize)> = spans
        .map(|s| (s.font_size, s.text.trim().chars().count().max(1)))
        .collect();
    sizes.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total_chars: usize = sizes.iter().map(|(_, c)| *c).sum();
    let half = total_chars / 2;
    let mut acc = 0usize;
    for (sz, c) in sizes {
        acc += c;
        if acc >= half {
            return sz.max(6.0);
        }
    }
    10.0
}

// Sweep the horizontal gaps between neighbours on each baseline. A heading
// crossing the gutter casts no vote, so it cannot shift the prose columns.
fn baseline_gutter(spans: &[Span], size: f32, width: f32) -> Option<f32> {
    let mut events = Vec::new();
    let mut remaining = spans;
    while let Some(first) = remaining.first() {
        let n = remaining.partition_point(|s| first.y - s.y <= size * 0.45);
        let (line, rest) = remaining.split_at(n);
        remaining = rest;
        let mut line: Vec<_> = line.iter().collect();
        line.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut end = line[0].x1;
        for span in &line[1..] {
            if span.x0 - end > (size * 1.15).max(10.)
                && end >= width * 0.22
                && span.x0 <= width * 0.78
            {
                events.push((end + size * 0.5, 1i32));
                events.push((span.x0 - size * 0.5, -1));
            }
            end = end.max(span.x1);
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut votes = 0;
    let mut best = (0, 0.);
    let mut center = None;
    for pair in events.windows(2) {
        votes += pair[0].1;
        let gap = pair[1].0 - pair[0].0;
        if gap > 0. && (votes, gap) > best {
            best = (votes, gap);
            center = Some(pair[0].0 + gap * 0.5);
        }
    }
    center
}

/// Separate spanning baselines before looking for a continuous gutter. Never
/// use ordinary paragraph spacing as a band boundary: the other column may
/// still be in the middle of a paragraph.
fn xy_cut_partition(
    spans: Vec<Span>,
    body_size: f32,
    page_width: f32,
    depth: usize,
    out: &mut Vec<Vec<Span>>,
) {
    if spans.len() < 6 || depth >= MAX_XY_CUT_DEPTH {
        if !spans.is_empty() {
            out.push(spans);
        }
        return;
    }

    if depth == 0 {
        let mut spans = spans;
        spans.sort_by(|a, b| b.y.total_cmp(&a.y));
        // Compare neighbouring regions independently so a dense figure
        // cannot outvote the prose below it. Blank space alone is not a cut.
        let mut cuts = Vec::new();
        let mut offset = 0;
        let mut previous = None;
        for group in spans.chunk_by(|a, b| a.y - b.y <= body_size * 3.0) {
            // Check for a shared uninterrupted gutter across the gap. Each
            // group participates in at most two comparisons.
            if let Some(start) = previous {
                let shared =
                    column_gutter(&spans[start..offset + group.len()], body_size, page_width)
                        .is_some_and(|mid| {
                            let right_start = |rows: &[Span]| {
                                rows.iter()
                                    .filter(|s| s.x0 >= mid)
                                    .map(|s| s.x0)
                                    .fold(f32::INFINITY, f32::min)
                            };
                            (right_start(&spans[start..offset]) - right_start(group)).abs()
                                <= body_size * 2.
                        });
                if !shared
                    || full_width_table(&spans[start..offset], body_size, page_width)
                    || full_width_table(group, body_size, page_width)
                {
                    cuts.push(offset);
                }
            }
            previous = Some(offset);
            offset += group.len();
        }
        let mut rest = spans.into_iter();
        let mut start = 0;
        for end in cuts {
            partition_band(
                rest.by_ref().take(end - start).collect(),
                body_size,
                page_width,
                out,
            );
            start = end;
        }
        partition_band(rest.collect(), body_size, page_width, out);
        return;
    }
    if let Some(split_x) = find_vertical_column_gutter(&spans, body_size, page_width) {
        let (left, right) = spans.into_iter().partition(|sp| sp.x1 <= split_x);
        xy_cut_partition(left, body_size, page_width, depth + 1, out);
        xy_cut_partition(right, body_size, page_width, depth + 1, out);
    } else {
        out.push(spans);
    }
}

// A wrapped last cell can straddle its row's baseline. Align the upper
// half with the row label only when the two halves share an indent beyond
// the end of the other columns, leaving the lower half as a continuation.
fn align_wrapped_cells(spans: &mut [Span], size: f32) {
    let mut bands: Vec<_> = spans
        .chunk_by_mut(|a, b| a.y - b.y <= size * 0.45)
        .collect();
    for i in 1..bands.len().saturating_sub(1) {
        let (before, rest) = bands.split_at_mut(i);
        let upper = &mut before[i - 1];
        let row = &rest[0];
        let lower = &rest[1];
        let y = row[0].y;
        if upper[0].y - lower[0].y > size * 1.5
            || (upper[0].y + lower[0].y - 2. * y).abs() > size * 0.2
            || row.len() < 2
        {
            continue;
        }
        let left = |line: &[Span]| line.iter().map(|s| s.x0).fold(f32::INFINITY, f32::min);
        let x = left(upper);
        if (x - left(lower)).abs() < size * 0.2 && row.iter().all(|s| s.x1 + size < x) {
            for s in upper.iter_mut() {
                s.y = y
            }
        }
    }
}

fn partition_band(mut spans: Vec<Span>, body_size: f32, page_width: f32, out: &mut Vec<Vec<Span>>) {
    if full_width_table(&spans, body_size, page_width) {
        align_wrapped_cells(&mut spans, body_size);
        out.push(spans);
        return;
    }
    // If the whole band already has an uninterrupted vertical column gutter,
    // split directly so internal table gaps inside one column cannot outvote
    // the real column gutter in `baseline_gutter`.
    if let Some(split_x) = find_vertical_column_gutter(&spans, body_size, page_width) {
        let (left, right) = spans.into_iter().partition(|sp| sp.x1 <= split_x);
        xy_cut_partition(left, body_size, page_width, 2, out);
        xy_cut_partition(right, body_size, page_width, 2, out);
        return;
    }
    let Some(center) = baseline_gutter(&spans, body_size, page_width) else {
        xy_cut_partition(spans, body_size, page_width, 1, out);
        return;
    };
    let radius = body_size * 0.5;
    let mut band = Vec::new();
    let mut spanning = false;
    let mut rows = spans.into_iter().peekable();
    while let Some(first) = rows.next() {
        let y = first.y;
        let start = band.len();
        band.push(first);
        while let Some(next) = rows.next_if(|s| y - s.y <= body_size * 0.45) {
            band.push(next);
        }
        let crosses = band[start..]
            .iter()
            .any(|s| s.x0 < center + radius && s.x1 > center - radius);
        if start > 0 && spanning != crosses {
            let row = band.split_off(start);
            xy_cut_partition(band, body_size, page_width, 1, out);
            band = row;
        }
        spanning = crosses;
    }
    xy_cut_partition(band, body_size, page_width, 1, out);
}

fn column_gutter(spans: &[Span], body_size: f32, page_width: f32) -> Option<f32> {
    let min_gutter = (body_size * 1.15).max(10.0);
    let mut intervals: Vec<(f32, f32)> =
        spans.iter().map(|s| (s.x0, s.x1.max(s.x0 + 1.0))).collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let region_min_x = intervals.first()?.0;
    let region_max_x = intervals
        .iter()
        .map(|(_, hi)| *hi)
        .fold(f32::NEG_INFINITY, f32::max);
    let region_width = region_max_x - region_min_x;
    if region_width < page_width * 0.45 {
        return None;
    }

    // Only evaluate the widest continuous gutter with room for two columns.
    // The sweep and the final partition each visit every span once.
    let mut best: Option<(f32, f32)> = None;
    let mut end = intervals[0].1;
    for (lo, hi) in intervals.into_iter().skip(1) {
        let gap = lo - end;
        if gap > min_gutter
            && end - region_min_x >= page_width * 0.22
            && region_max_x - lo >= page_width * 0.22
            && best.is_none_or(|(prev, _)| gap > prev)
        {
            best = Some((gap, end + gap * 0.5));
        }
        end = end.max(hi);
    }
    best.map(|(_, mid)| mid)
}

// Look for three or more aligned cells on repeated baselines. Allow a
// wrapped cell on its own line, but reject a table beside a prose column.
pub(super) fn full_width_table(mut spans: &[Span], size: f32, width: f32) -> bool {
    if spans.len() < 9 {
        return false;
    }
    let mut previous: Vec<(f32, f32)> = Vec::new();
    let mut prev_y = f32::INFINITY;
    let mut aligned = 0;
    let mut run = 0;
    let mut rows = 0;
    while let Some(first) = spans.first() {
        let n = spans.partition_point(|sp| first.y - sp.y <= size * 0.45);
        let (line, rest) = spans.split_at(n);
        spans = rest;
        rows += 1;
        if n < 3 {
            continue;
        }
        let mut row: Vec<_> = line.iter().collect();
        row.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut cells: Vec<(f32, f32)> = Vec::new();
        for sp in row {
            if let Some(last) = cells.last_mut() {
                if sp.x0 - last.1 < size {
                    last.1 = last.1.max(sp.x1);
                    continue;
                }
            }
            cells.push((sp.x0, sp.x1));
        }
        // Each voting row must span the page. A list marker and its
        // indented text are one prose column, not two independent fields.
        if cells.len() < 3
            || cells[0].0 > width * 0.35
            || cells.last().unwrap().1 < width * 0.65
            || cells.last().unwrap().1 - cells[0].0 < width * 0.42
            || cells.iter().any(|(a, b)| b - a > width * 0.34)
            || (cells.len() == 3 && cells.windows(2).any(|w| w[1].0 - w[0].0 < size * 3.0))
        {
            continue;
        }
        if prev_y - first.y <= size * 3.5
            && previous.len() == cells.len()
            && cells.iter().zip(&previous).all(|(&(a, b), &(c, d))| {
                // Left, right or center alignment.
                (a - c)
                    .abs()
                    .min((b - d).abs())
                    .min(((a + b) - (c + d)).abs() * 0.5)
                    < size * 0.65
            })
        {
            run += 1;
            aligned = aligned.max(run);
        } else {
            run = 0;
        }
        prev_y = first.y;
        previous = cells;
    }
    // Count only one consistent run. Allow a caption in addition to
    // the extra baselines consumed by wrapped cells.
    aligned >= 2 && (aligned + 1) * 2 + 1 >= rows
}

fn find_vertical_column_gutter(spans: &[Span], body_size: f32, page_width: f32) -> Option<f32> {
    if full_width_table(spans, body_size, page_width) {
        return None;
    }
    let mid = column_gutter(spans, body_size, page_width).or_else(|| {
        // Short list items may leave more whitespace than a normal column.
        // Require repeated numeric markers and a continuous central gap.
        let center = page_width * 0.5;
        let mut markers = 0;
        for s in spans {
            if s.x0 < center && s.x1 > center - body_size {
                return None;
            }
            if s.x0 < page_width * 0.25
                && s.x1 - s.x0 <= body_size * 2.
                && s.text
                    .trim()
                    .strip_suffix(['.', ')'])
                    .is_some_and(|n| n.parse::<u32>().is_ok())
            {
                markers += 1;
            }
        }
        (markers >= 3).then_some(center)
    })?;
    let (left, right): (Vec<_>, Vec<_>) = spans.iter().partition(|s| s.x1 <= mid);
    let extent = |side: &[&Span]| {
        side.iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), s| {
                (lo.min(s.y), hi.max(s.y))
            })
    };
    let (l0, l1) = extent(&left);
    let (r0, r1) = extent(&right);
    // Baselines are already in descending order. Repeated pairs of long,
    // aligned labels suggest a spec table even if descriptions vary in length.
    let uniform_cells = |side: &[&Span]| {
        side.iter().all(|s| {
            (s.x0 - side[0].x0).abs() < body_size
                && (s.x1 - side[0].x1).abs() < body_size
                && s.text.split_whitespace().count() >= 4
        })
    };
    let tabular = left.len() == right.len()
        && uniform_cells(&left)
        && right.iter().all(|s| (s.x0 - right[0].x0).abs() < body_size)
        && left.windows(2).all(|w| w[0].y - w[1].y <= body_size * 3.)
        && left
            .iter()
            .zip(&right)
            .all(|(a, b)| (a.y - b.y).abs() < body_size * 0.25);
    (!tabular
        && l1.min(r1) - l0.max(r0) >= 1.5 * body_size
        && prose_column(left, body_size)
        && prose_column(right, body_size))
    .then_some(mid)
}

// A run of aligned numbers, short labels or multiple spaced-out cells
// is a table, even when its outer bounds are as wide as prose columns.
fn prose_column(mut spans: Vec<&Span>, body_size: f32) -> bool {
    let mut count = 0;
    let mut remaining = spans.as_mut_slice();
    while let Some(first) = remaining.first() {
        let n = remaining.partition_point(|s| first.y - s.y <= body_size * 0.45);
        let (line, rest) = remaining.split_at_mut(n);
        line.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let letters = line
            .iter()
            .flat_map(|s| s.text.chars())
            .filter(|c| c.is_alphabetic())
            .count();
        if letters >= 8 && line.windows(2).all(|w| w[1].x0 - w[0].x1 < body_size * 1.5) {
            count += 1;
            if count == 3 {
                return true;
            }
        }
        remaining = rest;
    }
    false
}

pub(super) fn group_region_into_lines(mut spans: Vec<Span>) -> Vec<TextLine> {
    spans.sort_by(|a, b| b.y.total_cmp(&a.y).then_with(|| a.x0.total_cmp(&b.x0)));

    let mut bands: Vec<(f32, f32, Vec<Span>)> = Vec::new();
    for sp in spans {
        let tol = (sp.font_size * 0.45).max(2.0);
        if let Some(last) = bands.last_mut() {
            if (last.0 - sp.y).abs() <= tol.max(last.1 * 0.45) {
                last.2.push(sp);
                continue;
            }
        }
        let y = sp.y;
        let fs = sp.font_size;
        bands.push((y, fs, vec![sp]));
    }

    let mut lines = Vec::with_capacity(bands.len());
    for (y, _, mut band) in bands {
        band.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let mut text = String::new();
        let mut column_starts = vec![band[0].x0];
        let mut prev_x1: Option<f32> = None;
        let mut max_fs = 0.0f32;
        let mut text_max_fs = 0.0f32;
        let mut bold_chars = 0usize;
        let mut total_chars = 0usize;

        for sp in band {
            let trimmed_len = sp.text.trim().chars().count();
            total_chars += trimmed_len;
            if sp.is_bold {
                bold_chars += trimmed_len;
            }
            max_fs = max_fs.max(sp.font_size);
            if sp.text.chars().any(char::is_alphanumeric) {
                text_max_fs = text_max_fs.max(sp.font_size);
            }

            if let Some(px1) = prev_x1 {
                let space_gap = (sp.font_size * 0.16).max(1.2);
                if sp.x0 - px1 > (sp.font_size * 3.0).max(24.0) {
                    column_starts.push(sp.x0);
                    text.push('\t');
                } else if !text.ends_with(' ')
                    && !sp.text.starts_with(' ')
                    && sp.x0 - px1 > space_gap
                {
                    text.push(' ');
                }
            }
            text.push_str(&sp.text);
            prev_x1 = Some(prev_x1.map_or(sp.x1, |p| p.max(sp.x1)));
        }

        let clean = text.trim().to_string();
        if !clean.is_empty() {
            let line_fs = if text_max_fs > 0.0 {
                text_max_fs
            } else {
                max_fs
            };
            lines.push(TextLine {
                x1: prev_x1.unwrap_or_default(),
                column_starts,
                y,
                bottom_y: y,
                font_size: line_fs.max(1.0),
                is_bold: total_chars > 0 && bold_chars * 2 >= total_chars,
                text: clean,
            });
        }
    }
    lines
}

const MAX_ROW_LABEL_CONTINUATIONS: usize = 4;

fn same_table_columns(a: &TextLine, b: &TextLine) -> bool {
    a.column_starts.len() >= 2
        && a.column_starts.len() == b.column_starts.len()
        && a.column_starts
            .iter()
            .zip(&b.column_starts)
            .all(|(x, y)| (x - y).abs() <= 3.0)
}

fn is_non_continuation_prefix(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with(['*', '†', '‡', '§'])
        || [
            "Note:", "Notes:", "Footnote", "Source:", "Table ", "Figure ", "Fig. ",
        ]
        .iter()
        .any(|p| trimmed.starts_with(p))
        || is_footnote_marker(trimmed)
}

fn is_col0_continuation(row: &TextLine, prev_y: f32, cont: &TextLine) -> bool {
    if cont.column_starts.len() != 1 || row.column_starts.len() < 2 {
        return false;
    }
    if cont.is_bold != row.is_bold || cont.text.contains('\t') {
        return false;
    }
    let ratio = cont.font_size / row.font_size;
    if !(0.85..=1.15).contains(&ratio) {
        return false;
    }
    let x_tol = (row.font_size * 0.45).max(3.0);
    if (cont.column_starts[0] - row.column_starts[0]).abs() > x_tol {
        return false;
    }
    if cont.x1 + row.font_size * 0.5 > row.column_starts[1] {
        return false;
    }
    let dy = prev_y - cont.y;
    if dy <= 0.0 || dy > row.font_size * 1.55 {
        return false;
    }
    !is_non_continuation_prefix(&cont.text)
}

fn continuation_chain_len(lines: &[TextLine], fenced: &[bool], row_idx: usize) -> usize {
    let row = &lines[row_idx];
    let mut prev_y = row.y;
    let mut last_dy = 0.0f32;
    let mut count = 0usize;
    while count < MAX_ROW_LABEL_CONTINUATIONS {
        let idx = row_idx + 1 + count;
        let Some(cont) = lines.get(idx) else {
            break;
        };
        if fenced[idx] || !is_col0_continuation(row, prev_y, cont) {
            break;
        }
        let dy = prev_y - cont.y;
        if count > 0 && (dy - last_dy).abs() > 2.0 {
            break;
        }
        prev_y = cont.y;
        last_dy = dy;
        count += 1;
    }
    if count == 0 {
        return 0;
    }
    if let Some(after) = lines.get(row_idx + 1 + count) {
        if after.y <= prev_y && (prev_y - after.y) <= last_dy + 0.5 {
            return 0;
        }
    }
    count
}

// Top-aligned table rows often wrap a long column-0 label (e.g. a part or
// qualifier line) beneath the row's single-line values. Merge verified column-0
// continuations back into cell 0 before `retain_aligned_columns` so row order,
// alignment tabs, and structured table cells stay intact.
fn merge_wrapped_row_labels(lines: &mut Vec<TextLine>, ranges: &mut Vec<std::ops::Range<usize>>) {
    if lines.len() < 4 {
        return;
    }
    let mut fenced = vec![false; lines.len()];
    if lines
        .iter()
        .any(|l| l.text.contains("```") || l.text.contains("~~~"))
    {
        let mut tracker = FenceTracker::default();
        for (i, line) in lines.iter().enumerate() {
            if tracker.step(&line.text) != FenceLine::Outside {
                fenced[i] = true;
            }
        }
    }
    let mut merges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if fenced[i] || lines[i].column_starts.len() < 2 {
            i += 1;
            continue;
        }
        let mut rows = vec![i];
        let mut row_chains = vec![continuation_chain_len(lines, &fenced, i)];
        let mut j = i + 1 + row_chains[0];
        while j < lines.len()
            && !fenced[j]
            && same_table_columns(&lines[i], &lines[j])
            && lines[j].y < lines[*rows.last().unwrap()].y
        {
            let chain = continuation_chain_len(lines, &fenced, j);
            rows.push(j);
            row_chains.push(chain);
            j = j + 1 + chain;
        }
        if rows.len() >= 3 {
            for (row_idx, chain_len) in rows.into_iter().zip(row_chains) {
                if chain_len > 0 {
                    merges.push((row_idx, chain_len));
                }
            }
        }
        i = j;
    }
    if merges.is_empty() {
        return;
    }
    let mut keep = vec![true; lines.len()];
    for (row_idx, chain_len) in merges {
        let Some(tab) = lines[row_idx].text.find('\t') else {
            continue;
        };
        let mut insert = String::new();
        for k in 1..=chain_len {
            let cont_idx = row_idx + k;
            let prev_ends_ws = if insert.is_empty() {
                lines[row_idx].text[..tab].ends_with(' ')
            } else {
                insert.ends_with(' ')
            };
            if !prev_ends_ws && !lines[cont_idx].text.starts_with(' ') {
                insert.push(' ');
            }
            insert.push_str(&lines[cont_idx].text);
            keep[cont_idx] = false;
        }
        lines[row_idx].text.insert_str(tab, &insert);
        lines[row_idx].bottom_y = lines[row_idx + chain_len].y;
    }
    let mut prefix_kept = Vec::with_capacity(lines.len() + 1);
    prefix_kept.push(0usize);
    for &k in &keep {
        prefix_kept.push(*prefix_kept.last().unwrap() + usize::from(k));
    }
    let mut idx = 0;
    lines.retain(|_| {
        let k = keep[idx];
        idx += 1;
        k
    });
    for range in ranges.iter_mut() {
        range.start = prefix_kept[range.start];
        range.end = prefix_kept[range.end];
    }
    ranges.retain(|r| r.start < r.end);
}

pub(super) fn retain_aligned_columns(lines: &mut [TextLine]) {
    // Keep tabs only for runs of at least three aligned rows. A single
    // oversized space in justified prose does not establish a table.
    let mut aligned_until = 0;
    for idx in 0..lines.len() {
        if lines[idx].column_starts.len() > 1 {
            if let Some(rows) = lines.get(idx..idx + 3) {
                let starts = &rows[0].column_starts;
                if rows[1..].iter().all(|row| {
                    row.column_starts.len() == starts.len()
                        && row
                            .column_starts
                            .iter()
                            .zip(starts)
                            .all(|(a, b)| (a - b).abs() <= 3.0)
                }) {
                    aligned_until = idx + 3;
                }
            }
            if idx >= aligned_until {
                lines[idx].text = lines[idx].text.replace('\t', " ");
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WordBreak {
    Join,
    Preserve,
    NumericRange,
    /// The source shows a physical wrap. Keep its spelling, but also allow
    /// a retrieval-only joined spelling when a hyphen remains in the output.
    Ambiguous,
}

impl WordBreak {
    fn separator(self) -> &'static str {
        match self {
            Self::Join => "",
            Self::Preserve | Self::Ambiguous => "-",
            Self::NumericRange => "- ",
        }
    }
}

// Return the separator to replace a line-end hyphen and newline. Preserve
// the visible hyphen unless a soft break or word evidence justifies removal.
pub(super) fn wrap_separator(
    previous: &TextLine,
    next: &TextLine,
    words: &HashSet<String>,
    column_cut: bool,
) -> Option<WordBreak> {
    let prefix = previous.text.strip_suffix(['-', '\u{ad}'])?;
    if previous.column_starts.len() != 1
        || next.column_starts.len() != 1
        || (previous.font_size - next.font_size).abs()
            > previous.font_size.max(next.font_size) * 0.11
        || (!column_cut
            && (previous.column_starts[0] - next.column_starts[0]).abs() > previous.font_size * 1.6)
    {
        return None;
    }
    if prefix.ends_with(char::is_whitespace) {
        return (prefix.trim_end().ends_with(|c: char| c.is_ascii_digit())
            && next.text.starts_with(|c: char| c.is_ascii_digit()))
        .then_some(WordBreak::NumericRange);
    }
    let left = prefix
        .split_whitespace()
        .next_back()
        .unwrap_or_default()
        .trim_start_matches(['(', '[', '"', '“']);
    let right = next
        .text
        .split(|c: char| !c.is_alphabetic())
        .next()
        .unwrap_or_default();
    if left.len() >= 2
        && left.bytes().all(|b| b.is_ascii_alphanumeric())
        && (left.bytes().all(|b| b.is_ascii_uppercase())
            || left.ends_with(|c: char| c.is_ascii_digit()))
        && next.text.starts_with(|c: char| c.is_ascii_digit())
    {
        return Some(WordBreak::Preserve);
    }
    if left.eq_ignore_ascii_case("end-to") && right.eq_ignore_ascii_case("end") {
        return Some(WordBreak::Preserve);
    }
    if !left.ends_with(char::is_alphabetic) || !right.starts_with(char::is_lowercase) {
        return None;
    }
    if previous.text.ends_with('\u{ad}') {
        return Some(WordBreak::Join);
    }
    if left.len() < 2 || !left.chars().all(char::is_alphabetic) {
        return None;
    }
    // Preserve acronyms even if the following word resembles a suffix.
    if left.bytes().all(|b| b.is_ascii_uppercase()) {
        return Some(WordBreak::Preserve);
    }
    let folded_left = fold_word(left);
    let folded_right = fold_word(right);
    let compound = format!("{folded_left}-{folded_right}");
    let lower = format!("{folded_left}{folded_right}");
    let attested = words.contains(&lower)
        || lower
            .strip_suffix('s')
            .is_some_and(|stem| words.contains(stem));
    // An indefinite article is weak evidence for a standalone left stem.
    let independent_stems = !left.eq_ignore_ascii_case("an")
        && words.contains(&folded_left)
        && words.contains(&folded_right);
    if words.contains(&compound)
        || compound
            .strip_suffix('s')
            .is_some_and(|s| words.contains(s))
    {
        return Some(WordBreak::Preserve);
    }
    if matches!(
        compound.as_str(),
        "re-duce" | "re-duces" | "re-duced" | "re-ducing" | "mapre-duce"
    ) {
        return Some(WordBreak::Join);
    }
    if left.eq_ignore_ascii_case("non")
        || matches!(
            compound.as_str(),
            "co-op"
                | "re-create"
                | "first-class"
                | "cost-effective"
                | "re-executed"
                | "user-defined"
                | "re-execution"
                | "re-shard"
                | "in-memory"
                | "web-based"
                | "on-demand"
                | "per-request"
                | "end-to"
                | "low-latency"
                | "high-throughput"
                | "re-sign"
                | "re-creation"
                | "read-only"
                | "write-only"
                | "read-write"
                | "two-phase"
                | "client-server"
                | "real-time"
                | "run-time"
                | "long-term"
                | "short-term"
                | "well-known"
                | "lock-free"
                | "open-source"
                | "key-value"
        )
    {
        return Some(WordBreak::Preserve);
    }

    // English hyphenation patterns corroborate the *exact* break. Pattern
    // matches alone are insufficient (e.g. custom-word), so require a short
    // syllable, a bound suffix or an inflected closed compound as well.

    let boundary = lower.len() <= 64
        && lower.bytes().all(|b| b.is_ascii_lowercase())
        && hypher::hyphenate(&lower, hypher::Lang::English)
            .scan(0, |offset, part| {
                *offset += part.len();
                Some(*offset)
            })
            .any(|offset| offset == left.len());
    // "able" frequently occurs on its own elsewhere in a document.
    // As a productive suffix require an exact syllable break and a full stem.
    if independent_stems && !(boundary && right == "able" && left.len() >= 5) {
        return Some(WordBreak::Preserve);
    }
    let suffix = right.strip_suffix('s').unwrap_or(right);
    let derived = matches!(right, "cies" | "tifies")
        || right.starts_with("aliz")
        || right.starts_with("alis")
        || matches!(
            suffix,
            "ator"
                | "cating"
                | "nificantly"
                | "rization"
                | "ery"
                | "ically"
                | "vestigate"
                | "plication"
                | "tifying"
                | "ture"
                | "cation"
                | "ization"
                | "isation"
                | "ted"
                | "ting"
                | "sion"
        );
    let syllabic = boundary
        && (derived
            || (left.starts_with(char::is_lowercase)
                && (left.len() <= 2
                    || (left.len() == 3 && !left.ends_with(['w', 'y']))
                    || (left.len() == 4
                        && right.ends_with('s')
                        && suffix.len() >= 4
                        && !words.contains(suffix)))));
    if attested
        || syllabic
        || matches!(
            lower.strip_suffix('s').unwrap_or(&lower),
            "therefore"
                | "terabyte"
                | "gigabyte"
                | "petabyte"
                | "parallel"
                | "parallelism"
                | "parallelize"
                | "parallelized"
                | "parallelization"
                | "external"
                | "internal"
                | "failure"
                | "guarantee"
                | "control"
                | "controlled"
                | "program"
                | "machine"
        )
        || matches!(
            right,
            "ing"
                | "ings"
                | "tency"
                | "tion"
                | "tions"
                | "tional"
                | "tionally"
                | "tioned"
                | "tioning"
                | "ation"
                | "ations"
                | "ment"
                | "ments"
                | "ity"
                | "ities"
                | "ly"
                | "ally"
                | "cally"
                | "ated"
                | "ble"
                | "able"
                | "ible"
                | "ness"
                | "ously"
                | "ily"
        )
    {
        Some(WordBreak::Join)
    } else {
        Some(WordBreak::Ambiguous)
    }
}

// The final sentence of a paragraph may occupy only part of the first
// line on the new page. Require an indented next paragraph whose second
// line confirms both the original column width and the continuation margin.
pub(super) fn short_page_continuation(lines: &[TextLine]) -> bool {
    let [before, left, right, indent, body] = lines else {
        return false;
    };
    let size = left.font_size;
    let start = |l: &TextLine| l.column_starts[0];
    let width = |l: &TextLine| l.x1 - start(l);
    right.text.ends_with(['.', '!', '?'])
        && indent.text.starts_with(char::is_uppercase)
        && lines.iter().all(|l| {
            l.column_starts.len() == 1 && !l.is_bold && (l.font_size - size).abs() < size * 0.11
        })
        && width(left) > size * 15.
        && (start(before) - start(left)).abs() < size * 0.45
        && (before.x1 - left.x1).abs() < size * 1.5
        && (start(right) - start(body)).abs() < size * 0.45
        && (0.5..=2.).contains(&((start(indent) - start(body)) / size))
        && (width(body) - width(left)).abs() < size * 1.5
        && (indent.x1 - body.x1).abs() < size * 1.5
        && width(right) < width(body)
        && (0.8..=1.8).contains(&((right.y - indent.y) / size))
        && (0.8..=1.8).contains(&((before.y - left.y) / size))
        && ((before.y - left.y) - (indent.y - body.y)).abs() < size * 0.25
}

// Crossing a layout break needs independent evidence on both sides.
// Compare measured line edges, not character counts (proportional fonts).
pub(super) fn filled_continuation(lines: &[TextLine], i: usize, column: bool) -> bool {
    if i < 2 || i + 1 >= lines.len() {
        return false;
    }
    let [before, left, right, after] = &lines[i - 2..=i + 1] else {
        return false;
    };
    let size = left.font_size;
    let aligned =
        |a: &TextLine, b: &TextLine| (a.column_starts[0] - b.column_starts[0]).abs() <= size * 0.45;
    let width = |line: &TextLine| line.x1 - line.column_starts[0];
    let leading = |a: &TextLine, b: &TextLine| a.y - b.y;
    // A bullet at the foot of a column starts at the list margin. Its
    // continuation aligns with the indented body, not with the marker.
    let hanging = column
        && left.text.starts_with("• ")
        && i >= 3
        && (0.5..=2.).contains(&((before.column_starts[0] - left.column_starts[0]) / size))
        && aligned(&lines[i - 3], before)
        && (lines[i - 3].x1 - left.x1).abs() < size * 1.5
        && (width(&lines[i - 3]) - width(right)).abs() < size * 1.5
        && aligned(right, after)
        && (0.8..=1.6).contains(&(leading(right, after) / size));
    [before, left, right, after].iter().all(|l| {
        l.column_starts.len() == 1 && (l.font_size - size).abs() < size * 0.11 && !l.is_bold
    }) && (hanging
        || (aligned(before, left)
            && aligned(right, after)
            && width(left) > size * 15.
            && (width(before) - width(left)).abs() < size * 1.5
            && (width(right) - width(left)).abs() < size * 1.5
            && (leading(before, left) - leading(right, after)).abs() < size * 0.25
            && (0.8..=2.).contains(&(leading(before, left) / size))
            && (column
                || (aligned(left, right)
                    && (leading(left, right) - leading(before, left)).abs() < size * 0.25))))
}

fn format_region_lines(
    lines: &[TextLine],
    body_size: f32,
    markdown: bool,
    fence: &mut FenceTracker,
    words: &HashSet<String>,
    marks: &mut PageMarks,
) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut prev_y: Option<f32> = None;
    let mut prev_fs = body_size;
    let mut prev_was_heading = false;
    let mut prev_prose = false;

    for (idx, line) in lines.iter().enumerate() {
        let wrapped_prose = is_part_of_wrapped_block(lines, idx);
        let prose = fence.step(&line.text) == FenceLine::Outside;
        let outside = markdown && prose;
        let heading_level = if outside && !wrapped_prose {
            classify_heading_level(line, body_size)
        } else {
            None
        };

        if let Some(py) = prev_y {
            let dy = (py - line.y).abs();
            let para_gap = (prev_fs.max(line.font_size) * 1.45).max(14.0);
            let previous_end = out.len();
            let decision = if prose && (dy <= para_gap || dy <= prev_fs * 2.0) {
                wrap_separator(&lines[idx - 1], line, words, false)
            } else {
                None
            };
            if prose
                && !prev_was_heading
                && heading_level.is_none()
                && dy > para_gap
                && dy <= prev_fs * 2.0
                && filled_continuation(lines, idx, false)
                && decision == Some(WordBreak::Join)
            {
                out.pop();
            } else if heading_level.is_some() || prev_was_heading || dy > para_gap {
                out.push_str("\n\n");
            } else if prose {
                if let Some(separator) = decision {
                    out.pop();
                    out.push_str(separator.separator());
                } else {
                    out.push('\n');
                }
            } else {
                out.push('\n');
            }
            if outside
                && prev_prose
                && !prev_was_heading
                && heading_level.is_none()
                && dy <= prev_fs.max(line.font_size) * 1.6
                && matches!(decision, Some(WordBreak::Join | WordBreak::Ambiguous))
                && previous_end > 0
                && out.as_bytes().get(previous_end - 1) == Some(&b'-')
            {
                marks.hyphen(previous_end - 1);
            }
        }

        prev_prose = prose;
        marks.line(line, outside && heading_level.is_none(), out.len());
        if let Some(lvl) = heading_level {
            for _ in 0..lvl {
                out.push('#');
            }
            out.push(' ');
            out.push_str(&super::super::escape_md_link_brackets(&line.text));
            prev_was_heading = true;
        } else {
            if outside && line.text.starts_with('#') {
                out.push('\\');
            }
            if outside {
                out.push_str(&super::super::escape_md_link_brackets(&line.text));
            } else {
                out.push_str(&line.text);
            }
            prev_was_heading = false;
        }
        prev_y = Some(line.y);
        prev_fs = line.font_size;
    }

    out
}

fn is_part_of_wrapped_block(lines: &[TextLine], idx: usize) -> bool {
    let cur = &lines[idx];
    let same_tight_line = |other: &TextLine| {
        let same_size = (cur.font_size - other.font_size).abs() <= 0.6;
        let dy = (cur.y - other.y).abs();
        same_size && dy <= cur.font_size * 1.45 && other.text.len() >= 40
    };
    let prev_tight = idx > 0 && same_tight_line(&lines[idx - 1]);
    let next_tight = idx + 1 < lines.len() && same_tight_line(&lines[idx + 1]);
    prev_tight || next_tight
}

fn classify_heading_level(line: &TextLine, body_size: f32) -> Option<usize> {
    let trimmed = line.text.trim();
    if line.y < 48.
        || trimmed.is_empty()
        || trimmed.len() > 100
        || trimmed.starts_with(['#', '•', '◦', '▪', '▫', '‣', '⁃'])
        || trimmed.ends_with([',', ';', '.', '-'])
        || trimmed.contains(['≤', '≥', '∑', '∈', '∫'])
    {
        return None;
    }
    if line.column_starts.len() >= 3
        || trimmed
            .chars()
            .filter(|c| c.is_alphabetic())
            .take(2)
            .count()
            < 2
        || trimmed.contains('=')
        || (trimmed.contains(['+', '×', '−', '÷', '^'])
            && !trimmed
                .split(|c: char| !c.is_alphabetic())
                .any(|word| word.chars().count() > 1))
    {
        return None;
    }
    let ratio = line.font_size / body_size;
    if ratio >= 1.55 {
        Some(1)
    } else if ratio >= 1.30 {
        Some(2)
    } else if ratio >= 1.18 || (line.is_bold && ratio >= 1.10 && trimmed.len() <= 80) {
        Some(3)
    } else {
        None
    }
}
