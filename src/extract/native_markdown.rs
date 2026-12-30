use anyhow::Result;
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use unicase::UniCase;
use url::Url;

use super::cmark::{self, code_block_at, code_block_ranges, collapse_ws};
use super::focus::heading_boundaries;
use super::markdown::{compact_markdown, format_destination};
use super::url::{ResolvedUrl, UrlBudget};
use super::{
    floor_char_boundary, starts_with_title_heading, ExtractOptions, ExtractedDocument,
    ExtractionScope, OutputFormat,
};

const MAX_FRONTMATTER_BYTES: usize = 4096;

pub fn is_markdown_mime(mime: Option<&str>) -> bool {
    matches!(mime, Some("text/markdown" | "text/x-markdown"))
}

fn join_with_blank(head: &str, tail: &str) -> String {
    let head = head.trim_end_matches(['\r', '\n']);
    if tail.is_empty() {
        head.to_string()
    } else {
        format!("{head}\n\n{tail}")
    }
}

pub(crate) fn extract_native_markdown_with_bases(
    body: &str,
    link_base_url: &Url,
    image_base_url: &Url,
    options: &ExtractOptions,
) -> Result<ExtractedDocument> {
    if options.format == OutputFormat::Html {
        return Ok(ExtractedDocument::plain(None, body.to_string(), false));
    }
    let frontmatter = parse_leading_frontmatter(body);
    let preserve_fm = options.scope == ExtractionScope::Full && frontmatter.is_some();
    let (fm_prefix, markdown_body) = match &frontmatter {
        Some(fm) if preserve_fm => (&body[..fm.end_offset], &body[fm.end_offset..]),
        Some(fm) => ("", body[fm.end_offset..].trim_start_matches(['\r', '\n'])),
        None => ("", body),
    };
    let cleaned = if options.scope == ExtractionScope::Full {
        Cow::Borrowed(markdown_body)
    } else {
        strip_json_ld(markdown_body)
    };
    let markdown_body = cleaned.as_ref();
    let fm_title = frontmatter.as_ref().and_then(|fm| fm.title.clone());
    let first_h1 = first_markdown_h1(markdown_body);
    let title = fm_title.clone().or_else(|| first_h1.clone());
    let budget = UrlBudget::default();
    let rewritten = rewrite_markdown_links(
        markdown_body,
        link_base_url,
        image_base_url,
        options.include_images,
        options.include_links,
        options.scope != ExtractionScope::Full,
        &budget,
    );
    let normalized = if options.scope == ExtractionScope::Full {
        Cow::Borrowed(rewritten.as_str())
    } else {
        normalize_table_inline_html(&rewritten)
    };
    let rewritten = normalized.as_ref();
    let content = match (options.format, preserve_fm) {
        (OutputFormat::Markdown, true) => join_with_blank(fm_prefix, &compact_markdown(rewritten)),
        (OutputFormat::Markdown, false) => {
            let compacted = compact_markdown(rewritten);
            let trimmed = compacted.trim_end();
            let has_h1 = |t: &str| {
                starts_with_title_heading(trimmed, t)
                    || first_h1
                        .as_deref()
                        .is_some_and(|h| h.trim().eq_ignore_ascii_case(t.trim()))
            };
            match &fm_title {
                Some(t) if !has_h1(t) => {
                    join_with_blank(&format!("# {}", super::escape_md_link_brackets(t)), trimmed)
                }
                _ => trimmed.to_string(),
            }
        }
        (OutputFormat::Text, true) => {
            join_with_blank(fm_prefix, &markdown_to_plain_text(rewritten))
        }
        (OutputFormat::Text, false) => markdown_to_plain_text(rewritten),
        (OutputFormat::Html, _) => unreachable!(),
    };
    let mut doc = ExtractedDocument::plain(title, content, false);
    doc.note_expansion_limits(budget.omitted(), false);
    if let Some(fm) = frontmatter {
        let yaml = &body[..fm.end_offset];
        doc.author =
            yaml_scalar(yaml, &["author"]).and_then(|s| super::dom::normalize_meta_author(&s));
        doc.published_date = yaml_scalar(
            yaml,
            &["published_date", "date", "published", "datePublished"],
        )
        .and_then(|s| super::dom::normalize_meta_date(&s));
    }
    Ok(doc)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SafeTableContainer {
    Ul = 0,
    Ol = 1,
    Li = 2,
    P = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SafeTableTag {
    Open(SafeTableContainer),
    Close(SafeTableContainer),
    Br,
}

fn match_safe_table_tag(s: &str) -> Option<(usize, SafeTableTag)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let is_close = bytes.get(1) == Some(&b'/');
    let name_start = 1 + usize::from(is_close);
    let name_end = name_start
        + bytes[name_start..]
            .iter()
            .take(3)
            .take_while(|b| b.is_ascii_alphabetic())
            .count();
    let name = &bytes[name_start..name_end];
    let mut i = name_end;
    while bytes.get(i).is_some_and(|b| matches!(b, b' ' | b'\t')) {
        i += 1;
    }
    let self_closing = if bytes.get(i) == Some(&b'/') {
        i += 1;
        true
    } else {
        false
    };
    if bytes.get(i) != Some(&b'>') {
        return None;
    }
    let tag = if name.eq_ignore_ascii_case(b"br") && !is_close {
        SafeTableTag::Br
    } else if !self_closing {
        let container = if name.eq_ignore_ascii_case(b"ul") {
            SafeTableContainer::Ul
        } else if name.eq_ignore_ascii_case(b"ol") {
            SafeTableContainer::Ol
        } else if name.eq_ignore_ascii_case(b"li") {
            SafeTableContainer::Li
        } else if name.eq_ignore_ascii_case(b"p") {
            SafeTableContainer::P
        } else {
            return None;
        };
        if is_close {
            SafeTableTag::Close(container)
        } else {
            SafeTableTag::Open(container)
        }
    } else {
        return None;
    };
    Some((i + 1, tag))
}

fn is_pipe_table_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.ends_with('|') && t.len() >= 2
}

fn is_pipe_sep_line(line: &str) -> bool {
    let t = line.trim();
    if !(t.starts_with('|') && t.ends_with('|') && t.len() >= 3) {
        return false;
    }
    t[1..t.len() - 1].split('|').all(|cell| {
        let core = cell.trim().trim_start_matches(':').trim_end_matches(':');
        !core.is_empty() && core.bytes().all(|b| b == b'-')
    })
}

fn html_block_ranges(md: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut open: Option<usize> = None;
    for (ev, r) in Parser::new_ext(md, cmark::options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::HtmlBlock) => open = Some(r.start),
            Event::End(TagEnd::HtmlBlock) => {
                if let Some(start) = open.take() {
                    ranges.push(start..r.end);
                }
            }
            _ => {}
        }
    }
    ranges
}

fn range_contains(ranges: &[Range<usize>], pos: usize) -> bool {
    let idx = ranges.partition_point(|r| r.end <= pos);
    ranges.get(idx).is_some_and(|r| pos >= r.start)
}

fn inline_code_ranges_raw(line: &str) -> Vec<Range<usize>> {
    if !line.contains('`') {
        return Vec::new();
    }
    Parser::new_ext(line, pulldown_cmark::Options::empty())
        .into_offset_iter()
        .filter_map(|(ev, r)| matches!(ev, Event::Code(_)).then_some(r))
        .collect()
}

fn count_pipe_cells(line: &str, code_spans: &[Range<usize>]) -> usize {
    let t = line.trim();
    if !(t.starts_with('|') && t.ends_with('|') && t.len() >= 2) {
        return 0;
    }
    let trim_start = line.len() - line.trim_start().len();
    let inner_start = trim_start + 1;
    let inner_end = trim_start + t.len() - 1;
    let bytes = line.as_bytes();
    let (mut pipes, mut i, mut ci) = (0usize, inner_start, 0usize);
    while i < inner_end {
        while ci < code_spans.len() && code_spans[ci].end <= i {
            ci += 1;
        }
        if let Some(cs) = code_spans.get(ci).filter(|r| i >= r.start) {
            i = cs.end;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < inner_end {
            i += 1 + line[i + 1..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if bytes[i] == b'|' {
            pipes += 1;
        }
        i += 1;
    }
    pipes + 1
}

struct OpenFrame {
    kind: SafeTableContainer,
    pipes: Vec<usize>,
}

/// Compute literal `|` byte offsets that sit strictly inside explicitly closed
/// `<li>...</li>` or `<p>...</p>` frames using HTML5 optional-close rules,
/// refusing to escape pipes unless the row exceeds the table's separator column
/// count and escaping resolves back to `expected_cols` exactly.
fn closed_item_pipe_offsets(
    line: &str,
    code_spans: &[Range<usize>],
    expected_cols: usize,
) -> Option<Vec<usize>> {
    let raw_cols = count_pipe_cells(line, code_spans);
    if raw_cols <= expected_cols {
        return Some(Vec::new());
    }
    let bytes = line.as_bytes();
    let mut stack: Vec<OpenFrame> = Vec::new();
    let mut escaped: Vec<usize> = Vec::new();
    let (mut i, mut ci) = (0usize, 0usize);
    while i < bytes.len() {
        while ci < code_spans.len() && code_spans[ci].end <= i {
            ci += 1;
        }
        if let Some(cs) = code_spans.get(ci).filter(|r| i >= r.start) {
            i = cs.end;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1 + line[i + 1..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if bytes[i] == b'<' {
            if let Some((len, tag)) = match_safe_table_tag(&line[i..]) {
                match tag {
                    SafeTableTag::Open(SafeTableContainer::Li) => {
                        stack.pop_if(|f| f.kind == SafeTableContainer::P);
                        stack.pop_if(|f| f.kind == SafeTableContainer::Li);
                        stack.push(OpenFrame {
                            kind: SafeTableContainer::Li,
                            pipes: Vec::new(),
                        });
                    }
                    SafeTableTag::Open(SafeTableContainer::P) => {
                        stack.pop_if(|f| f.kind == SafeTableContainer::P);
                        stack.push(OpenFrame {
                            kind: SafeTableContainer::P,
                            pipes: Vec::new(),
                        });
                    }
                    SafeTableTag::Open(
                        kind @ (SafeTableContainer::Ul | SafeTableContainer::Ol),
                    ) => {
                        // A list directly inside another list (outside `<li>`) or `<p>` implicitly
                        // closes the unclosed predecessor rather than spanning across cells.
                        while stack
                            .pop_if(|f| {
                                matches!(
                                    f.kind,
                                    SafeTableContainer::Ul
                                        | SafeTableContainer::Ol
                                        | SafeTableContainer::P
                                )
                            })
                            .is_some()
                        {}
                        stack.push(OpenFrame {
                            kind,
                            pipes: Vec::new(),
                        });
                    }
                    SafeTableTag::Close(SafeTableContainer::Li) => {
                        stack.pop_if(|f| f.kind == SafeTableContainer::P);
                        if let Some(frame) = stack.pop_if(|f| f.kind == SafeTableContainer::Li) {
                            escaped.extend(frame.pipes);
                        }
                    }
                    SafeTableTag::Close(SafeTableContainer::P) => {
                        if let Some(frame) = stack.pop_if(|f| f.kind == SafeTableContainer::P) {
                            escaped.extend(frame.pipes);
                        }
                    }
                    SafeTableTag::Close(
                        kind @ (SafeTableContainer::Ul | SafeTableContainer::Ol),
                    ) => {
                        // Closing a list implicitly closes any unclosed inner `<li>`/`<p>` (without
                        // committing their pipes), matching HTML5 optional end tags.
                        if let Some(pos) = stack.iter().rposition(|f| f.kind == kind) {
                            stack.truncate(pos);
                        }
                    }
                    SafeTableTag::Br => {}
                }
                i += len;
                continue;
            }
        }
        if bytes[i] == b'|' {
            if let Some(frame) = stack
                .iter_mut()
                .rev()
                .find(|f| matches!(f.kind, SafeTableContainer::Li | SafeTableContainer::P))
            {
                frame.pipes.push(i);
            }
        }
        i += 1;
    }
    escaped.sort_unstable();
    escaped.dedup();
    if !escaped.is_empty() && raw_cols.saturating_sub(escaped.len()) != expected_cols {
        return None;
    }
    Some(escaped)
}

fn normalize_table_row_html(line: &str, expected_cols: usize) -> Cow<'_, str> {
    if !line.contains('<') {
        return Cow::Borrowed(line);
    }
    let code_spans = inline_code_ranges_raw(line);
    let Some(escaped_pipes) = closed_item_pipe_offsets(line, &code_spans, expected_cols) else {
        return Cow::Borrowed(line);
    };
    let bytes = line.as_bytes();

    let flush_pending = |out: &mut String, pending: &mut Option<&'static str>| {
        if let Some(sep) = pending.take() {
            let trimmed = out.trim_end_matches([' ', '\t']).len();
            out.truncate(trimmed);
            out.push_str(sep);
        }
    };

    let mut out = String::with_capacity(line.len());
    let mut has_cell_content = false;
    let mut pending_sep: Option<&'static str> = None;
    let mut changed = false;
    let (mut i, mut code_idx, mut esc_idx) = (0usize, 0usize, 0usize);
    while i < bytes.len() {
        while code_idx < code_spans.len() && code_spans[code_idx].end <= i {
            code_idx += 1;
        }
        if let Some(cs) = code_spans.get(code_idx).filter(|r| i >= r.start) {
            flush_pending(&mut out, &mut pending_sep);
            out.push_str(&line[cs.start..cs.end]);
            has_cell_content = true;
            i = cs.end;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            flush_pending(&mut out, &mut pending_sep);
            let next_len = line[i + 1..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&line[i..i + 1 + next_len]);
            has_cell_content = true;
            i += 1 + next_len;
            continue;
        }
        if bytes[i] == b'<' {
            if let Some((len, tag)) = match_safe_table_tag(&line[i..]) {
                changed = true;
                match tag {
                    SafeTableTag::Open(_) | SafeTableTag::Close(_) => {
                        if has_cell_content && pending_sep.is_none() {
                            pending_sep = Some("; ");
                        }
                    }
                    SafeTableTag::Br => {
                        if has_cell_content {
                            pending_sep = Some(" ");
                        }
                    }
                }
                i += len;
                continue;
            }
        }
        if bytes[i] == b'|' {
            while escaped_pipes.get(esc_idx).is_some_and(|&p| p < i) {
                esc_idx += 1;
            }
            if escaped_pipes.get(esc_idx) == Some(&i) {
                flush_pending(&mut out, &mut pending_sep);
                out.push_str(r"\|");
                has_cell_content = true;
                changed = true;
                esc_idx += 1;
            } else {
                if pending_sep.take().is_some() && !out.ends_with([' ', '\t']) {
                    out.push(' ');
                }
                out.push('|');
                has_cell_content = false;
            }
            i += 1;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        if matches!(ch, ' ' | '\t') {
            if pending_sep.is_none() {
                out.push(ch);
            }
        } else {
            flush_pending(&mut out, &mut pending_sep);
            out.push(ch);
            has_cell_content = true;
        }
        i += ch.len_utf8();
    }
    if pending_sep.is_some() && !out.ends_with([' ', '\t']) {
        out.push(' ');
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(line)
    }
}

/// Normalize safe inline HTML formatting tags (`<ul>`, `<ol>`, `<li>`, `<br>`, `<br/>`, `<p>`)
/// inside GFM pipe-table rows outside code blocks, HTML blocks, and inline code spans.
fn normalize_table_inline_html(md: &str) -> Cow<'_, str> {
    if !md.contains('|') || !md.contains('<') {
        return Cow::Borrowed(md);
    }
    let code_blocks = code_block_ranges(md);
    let html_blocks = html_block_ranges(md);
    let is_protected = |pos: usize| {
        code_block_at(&code_blocks, pos).is_some() || range_contains(&html_blocks, pos)
    };
    let mut lines = md.split_inclusive('\n').peekable();
    let mut offset = 0usize;
    let mut table_cols: Option<usize> = None;
    let mut out: Option<String> = None;
    let push_slice = |out: &mut Option<String>, raw: &str| {
        if let Some(buf) = out.as_mut() {
            buf.push_str(raw);
        }
    };
    let record_norm =
        |out: &mut Option<String>, start: usize, norm: Cow<'_, str>, eol: &str| match norm {
            Cow::Owned(s) => {
                let buf = out.get_or_insert_with(|| md[..start].to_string());
                buf.push_str(&s);
                buf.push_str(eol);
            }
            Cow::Borrowed(s) => {
                if let Some(buf) = out.as_mut() {
                    buf.push_str(s);
                    buf.push_str(eol);
                }
            }
        };
    while let Some(raw) = lines.next() {
        let start = offset;
        offset += raw.len();
        let content = raw.trim_end_matches(['\r', '\n']);
        let eol = &raw[content.len()..];
        if is_protected(start) {
            table_cols = None;
            push_slice(&mut out, raw);
            continue;
        }
        if let Some(expected_cols) = table_cols {
            if is_pipe_table_line(content) {
                let norm = normalize_table_row_html(content, expected_cols);
                record_norm(&mut out, start, norm, eol);
            } else {
                table_cols = None;
                push_slice(&mut out, raw);
            }
        } else {
            let sep_cols = lines.peek().and_then(|next| {
                if is_protected(offset) || !is_pipe_table_line(content) {
                    return None;
                }
                let sep = next.trim_end_matches(['\r', '\n']);
                is_pipe_sep_line(sep).then(|| count_pipe_cells(sep, &[]))
            });
            if let Some(expected_cols) = sep_cols {
                table_cols = Some(expected_cols);
                let norm = normalize_table_row_html(content, expected_cols);
                record_norm(&mut out, start, norm, eol);
                let sep_raw = lines.next().unwrap();
                offset += sep_raw.len();
                push_slice(&mut out, sep_raw);
            } else {
                push_slice(&mut out, raw);
            }
        }
    }
    out.map_or(Cow::Borrowed(md), Cow::Owned)
}

/// Some HTML-to-Markdown mirrors serialize page metadata as a final code block.
/// Check only the last fence pair, leaving examples and ambiguous input intact.
pub(crate) fn strip_schema_footer(md: &str) -> &str {
    #[derive(serde::Deserialize)]
    struct Schema {
        #[serde(rename = "@context")]
        context: String,
        #[serde(rename = "@type")]
        kind: String,
    }
    let Some(body) = md.trim_end().strip_suffix("\n```") else {
        return md;
    };
    let Some((prefix, block)) = body.rsplit_once("\n```") else {
        return md;
    };
    let Some((language, json)) = block.split_once('\n') else {
        return md;
    };
    let p_trim = prefix.trim_end();
    let has_example_heading = p_trim
        .lines()
        .next_back()
        .and_then(|l| super::markdown::split_atx_heading(l.trim_start()))
        .is_some_and(|(_, _, h)| {
            h.split(|c: char| !c.is_alphanumeric()).any(|w| {
                matches!(
                    w.to_ascii_lowercase().as_str(),
                    "example" | "examples" | "tutorial"
                )
            })
        });
    if !language.trim().eq_ignore_ascii_case("json")
        || prefix.trim().is_empty()
        || p_trim.ends_with(':')
        || has_example_heading
        || !json.trim_start().starts_with('{')
    {
        return md;
    }
    let Ok(schema) = serde_json::from_str::<Schema>(json) else {
        return md;
    };
    let ok = !schema.kind.trim().is_empty()
        && matches!(
            schema.context.trim_end_matches('/'),
            "https://schema.org" | "http://schema.org"
        )
        && code_block_ranges(md).last().is_some_and(|s| {
            s.is_fenced
                && s.is_closed()
                && !s.is_nested_container(md)
                && s.open_line_start == prefix.len() + 1
        });
    if ok {
        p_trim
    } else {
        md
    }
}

fn is_valid_ld_json_block(slice: &str) -> bool {
    let tag = slice.trim_start_matches(' ');
    if slice.len() - tag.len() > 3
        || !tag
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("<script"))
        || !tag.as_bytes().get(7).is_some_and(u8::is_ascii_whitespace)
    {
        return false;
    }
    let Some(open_end) = tag.bytes().take(2048).position(|b| b == b'>') else {
        return false;
    };
    let is_ld = super::html_tree::Html::parse_fragment(&tag[..=open_end])
        .root_element()
        .child_elements()
        .any(|e| {
            e.value().as_element().is_some_and(|el| {
                el.name() == "script"
                    && el
                        .attr("type")
                        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json"))
            })
        });
    let rest = &tag[open_end + 1..];
    let Some(close) = is_ld
        .then(|| find_ascii_ci(rest.as_bytes(), b"</script>"))
        .flatten()
    else {
        return false;
    };
    let inner = &rest[..close];
    rest[close + 9..].trim().is_empty()
        && find_ascii_ci(inner.as_bytes(), b"<script").is_none()
        && !inner.lines().any(|l| {
            let t = l.trim_start_matches(' ');
            l.len() - t.len() <= 3 && (t.starts_with("```") || t.starts_with("~~~"))
        })
}

// Remove only complete top-level raw HTML `<script type="application/ld+json">` blocks.
fn strip_json_ld(md: &str) -> Cow<'_, str> {
    if find_ascii_ci(md.as_bytes(), b"<script").is_none() {
        return Cow::Borrowed(md);
    }
    let (mut strip, mut depth, mut html_block) = (Vec::new(), 0usize, None);
    for (ev, range) in Parser::new_ext(md, cmark::options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::BlockQuote(_) | Tag::List(_) | Tag::Item) => depth += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item) => {
                depth = depth.saturating_sub(1)
            }
            Event::Start(Tag::HtmlBlock) if depth == 0 => html_block = Some(range),
            Event::End(TagEnd::HtmlBlock) => {
                if let Some(br) = html_block
                    .take()
                    .filter(|r| is_valid_ld_json_block(&md[r.start..r.end]))
                {
                    strip.push(br);
                }
            }
            _ => {}
        }
    }
    if !strip.is_empty() && md.contains('`') {
        // Mask candidates (preserving trailing EOLs) so `pulldown-cmark` reveals enclosing code spans.
        let mut masked = md.as_bytes().to_vec();
        for r in &strip {
            let trail = masked[r.clone()]
                .iter()
                .rev()
                .take_while(|&&b| matches!(b, b'\r' | b'\n'))
                .count();
            masked[r.start..r.end - trail].fill(b'x');
        }
        if let Ok(s) = std::str::from_utf8(&masked) {
            let (spans, mut si) = (cmark::inline_code_spans(s), 0usize);
            strip.retain(|r| {
                while si < spans.len() && spans[si].close_end <= r.start {
                    si += 1;
                }
                !spans
                    .get(si)
                    .is_some_and(|cs| cs.open_start < r.end && cs.close_end > r.start)
            });
        }
    }
    cmark::strip_ranges(md, &strip)
}

pub(super) struct Frontmatter {
    title: Option<String>,
    pub(super) end_offset: usize,
}

/// Parse leading YAML frontmatter strictly at byte 0 (`---\n...\n---` or `---\r\n...\r\n---`),
/// capped to the first 4 KiB so mid-document `---` horizontal rules are never misclassified.
pub(super) fn parse_leading_frontmatter(body: &str) -> Option<Frontmatter> {
    let rest = body
        .strip_prefix("---\n")
        .or_else(|| body.strip_prefix("---\r\n"))?;
    let start0 = body.len() - rest.len();
    let cap = floor_char_boundary(body, MAX_FRONTMATTER_BYTES);
    let mut off = start0;
    let (close, end_offset) = body
        .get(start0..cap)?
        .split_inclusive('\n')
        .find_map(|raw| {
            let s = off;
            off += raw.len();
            (raw.trim_end_matches(['\r', '\n', ' ', '\t']) == "---").then_some((s, off))
        })?;
    let yaml = &body[start0..close];
    let first = yaml
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let valid = first.starts_with(['{', '['])
        || first.starts_with("- ")
        || first
            .split_once(':')
            .is_some_and(|(k, v)| !k.is_empty() && (v.is_empty() || v.starts_with([' ', '\t'])));
    valid.then(|| Frontmatter {
        title: yaml_scalar(yaml, &["title"]),
        end_offset,
    })
}

fn yaml_scalar(yaml: &str, keys: &[&str]) -> Option<String> {
    yaml.lines().find_map(|raw| {
        let (k, r) = (!raw.starts_with([' ', '\t'])).then(|| raw.split_once(':'))??;
        let val = keys
            .iter()
            .any(|key| k.trim().eq_ignore_ascii_case(key))
            .then_some(r.trim())?;
        let unq = (!matches!(val, "" | "|" | ">")).then(|| unquote_yaml_scalar(val))?;
        (!unq.trim().is_empty()).then(|| unq.trim().to_string())
    })
}

fn unquote_yaml_scalar(val: &str) -> String {
    if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let (mut out, mut chars) = (String::with_capacity(inner.len()), inner.chars());
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                out.push(ch);
            } else if let Some(n) = chars.next() {
                match n {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    '"' | '\\' => out.push(n),
                    o => {
                        out.push('\\');
                        out.push(o);
                    }
                }
            } else {
                out.push('\\');
            }
        }
        return out;
    }
    val.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .map_or_else(|| val.to_string(), |s| s.replace("''", "'"))
}

fn first_markdown_h1(md: &str) -> Option<String> {
    let md_title = heading_boundaries(md).find(|h| h.level == 1 && !h.label.is_empty());
    let before = md_title.as_ref().map_or(md, |h| &md[..h.start]);
    if find_ascii_ci(before.as_bytes(), b"<h1").is_some() {
        let (mut in_code, mut html_buf) = (false, String::new());
        for ev in Parser::new_ext(before, cmark::options()) {
            match ev {
                Event::Start(Tag::CodeBlock(_)) => in_code = true,
                Event::End(TagEnd::CodeBlock) => in_code = false,
                Event::Html(s) | Event::InlineHtml(s) if !in_code => {
                    html_buf.push_str(&s);
                    html_buf.push('\n');
                }
                _ => {}
            }
        }
        if let Some(title) = extract_html_fragment_h1(&html_buf) {
            return Some(title);
        }
    }
    md_title.map(|h| collapse_ws(&h.label))
}

fn extract_html_fragment_h1(html: &str) -> Option<String> {
    find_ascii_ci(html.as_bytes(), b"<h1")?;
    super::html_tree::Html::parse_fragment(html)
        .root_element()
        .descendants()
        .find_map(|node| {
            let el = node.value().as_element()?;
            if el.name() != "h1"
                || node.ancestors().skip(1).any(|a| {
                    a.value().as_element().is_some_and(|e| {
                        matches!(e.name(), "script" | "style" | "pre" | "textarea")
                    })
                })
            {
                return None;
            }
            let text: String = node
                .descendants()
                .filter_map(|d| Some(d.value().as_text()?.text.as_str()))
                .collect();
            let collapsed = collapse_ws(&text);
            (!collapsed.is_empty()).then_some(collapsed)
        })
}

pub(super) fn normalize_ref_label(label: &str) -> String {
    UniCase::new(collapse_ws(label)).to_folded_case()
}

/// Extract the original trailing title suffix (including leading spaces) after the destination
/// inside an inline `(dest title)` or reference-definition `dest title` slice.
fn extract_title_suffix(after_open: &str) -> &str {
    let t = after_open.trim_start_matches([' ', '\t', '\r', '\n']);
    let bytes = t.as_bytes();
    let angle = bytes.first() == Some(&b'<');
    let (mut i, mut depth) = (usize::from(angle), 0usize);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 1,
            b'>' if angle => {
                i += 1;
                break;
            }
            b'(' if !angle => depth += 1,
            b')' if !angle && depth > 0 => depth -= 1,
            c if !angle && c.is_ascii_whitespace() => break,
            _ => {}
        }
        i += 1;
    }
    let tail = &t[i..];
    if tail.trim().is_empty() {
        ""
    } else {
        tail.trim_end()
    }
}

fn is_skip_link(label: &str, dest: &str) -> bool {
    let label = label.trim();
    label.len() <= 48
        && label.to_ascii_lowercase().starts_with("skip to ")
        && dest.starts_with('#')
        && dest.len() > 1
        && !dest.contains(|c: char| c.is_ascii_whitespace())
}

struct RewriteExtra {
    lt: LinkType,
    dest: String,
    id: String,
    dropped_img: bool,
    has_content: bool,
}

fn rewrite_inline_dest(
    md: &str,
    close: usize,
    end: usize,
    dest: &str,
    base: &Url,
    budget: &UrlBudget,
) -> Option<String> {
    let ResolvedUrl::Resolved(cleaned) = budget.resolve(dest, base) else {
        return None;
    };
    let title = md[close + 1..end]
        .strip_prefix('(')?
        .strip_suffix(')')
        .map_or("", extract_title_suffix);
    Some(format!("({}{title})", format_destination(&cleaned)))
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn is_indent_only(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn rewrite_markdown_links(
    md: &str,
    link_base: &Url,
    image_base: &Url,
    include_images: bool,
    include_links: bool,
    strip_skip: bool,
    budget: &UrlBudget,
) -> String {
    let mut defs: HashMap<String, (Range<usize>, Option<String>)> = HashMap::new();
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut uses: HashMap<String, bool> = HashMap::new();
    let mut ls: cmark::LinkStack<RewriteExtra> = cmark::LinkStack::new();
    let fail = |edits: &mut Vec<(Range<usize>, String)>,
                img: bool,
                r: &Range<usize>,
                close: Option<usize>| {
        if img {
            edits.push((r.clone(), String::new()));
            return false;
        }
        if let Some(c) = close {
            edits.push((r.start..r.start + 1, String::new()));
            edits.push((c..r.end, String::new()));
        }
        true
    };

    cmark::walk_events(md, None, false, &mut |item| match item {
        cmark::WalkItem::Def(label, dest, _, span) => {
            if label.trim_start().starts_with('^') {
                return;
            }
            defs.entry(normalize_ref_label(label)).or_insert_with(|| {
                let path = dest.split(['?', '#']).next().unwrap_or("");
                let base = if super::resources::infer_image_mime(path).is_some() {
                    image_base
                } else {
                    link_base
                };
                let rep = match budget.resolve(dest, base) {
                    ResolvedUrl::Resolved(c) => {
                        let raw = &md[span.start..span.end];
                        let col = raw.find("]:").map_or(raw.len(), |i| i + 2);
                        let t = extract_title_suffix(raw.get(col..).unwrap_or(""));
                        Some(format!("{} {}{t}", &raw[..col], format_destination(&c)))
                    }
                    _ => None,
                };
                (span, rep)
            });
        }
        cmark::WalkItem::Ev(_, ev, range) => {
            if let Some(bumped) = ls.ctrl(&ev, range.end) {
                if bumped && matches!(ev, Event::Start(Tag::Link { .. })) {
                    if let Some(f) = ls.frames.last_mut() {
                        f.extra.has_content = true;
                    }
                }
                return;
            }
            if let Some((is_img, lt, dest, id)) = cmark::link_tag(&ev) {
                let ex = RewriteExtra {
                    lt,
                    dest: if cmark::is_ref_link(lt) || !budget.permits_raw(dest) {
                        String::new()
                    } else {
                        dest.into()
                    },
                    id: id.into(),
                    dropped_img: false,
                    has_content: false,
                };
                return ls.push(md, is_img, lt, range, ex);
            }
            match ev {
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    let Some(f) = ls.pop_matching(matches!(ev, Event::End(TagEnd::Image))) else {
                        return;
                    };
                    let (close, ex, is_ref) = (
                        f.close_bracket(md),
                        &f.extra,
                        cmark::is_ref_link(f.extra.lt),
                    );
                    if is_ref && ex.id.trim_start().starts_with('^') {
                        if let Some(p) = ls.frames.last_mut() {
                            p.last_inner_end = p.last_inner_end.max(f.range.end);
                            p.extra.has_content = true;
                        }
                        return;
                    }
                    let norm = is_ref.then(|| normalize_ref_label(&ex.id));
                    let (allow, base) = if f.is_image {
                        (include_images, image_base)
                    } else {
                        (include_links, link_base)
                    };
                    let skip = (!f.is_image
                        && strip_skip
                        && ls.frames.is_empty()
                        && ex.lt == LinkType::Inline)
                        .then_some(close)
                        .flatten()
                        .filter(|&c| is_skip_link(&md[f.range.start + 1..c], &ex.dest))
                        .and_then(|_| {
                            let (s, e) = (
                                cmark::line_start_at(md, f.range.start),
                                cmark::line_end_after(md, f.range.end, md.len()),
                            );
                            (is_indent_only(&md[s..f.range.start])
                                && md[f.range.end..e]
                                    .bytes()
                                    .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')))
                            .then_some(s..e)
                        });
                    let mut survived = true;
                    if let Some(lr) = skip {
                        edits.push((lr, String::new()));
                        survived = false;
                    } else if !allow || (!f.is_image && ex.dropped_img && !ex.has_content) {
                        if let Some(n) = norm {
                            uses.entry(n).or_insert(false);
                        }
                        survived = if allow {
                            edits.push((f.range.clone(), String::new()));
                            false
                        } else {
                            fail(&mut edits, f.is_image, &f.range, close)
                        };
                    } else if let Some(n) = norm {
                        let ok = defs.get(&n).is_some_and(|(_, r)| r.is_some());
                        *uses.entry(n).or_insert(false) |= ok;
                        let need_id = !f.is_image
                            && ex.dropped_img
                            && matches!(
                                ex.lt,
                                LinkType::Collapsed
                                    | LinkType::Shortcut
                                    | LinkType::CollapsedUnknown
                                    | LinkType::ShortcutUnknown
                            );
                        if !ok {
                            survived = fail(&mut edits, f.is_image, &f.range, close);
                        } else if need_id {
                            if let Some(c) = close {
                                edits.push((
                                    (c + 1)..f.range.end,
                                    format!("[{}]", &md[f.range.start + 1..c]),
                                ));
                            }
                        }
                    } else if let Some((c, rep)) = close.and_then(|c| {
                        Some((
                            c,
                            rewrite_inline_dest(md, c, f.range.end, &ex.dest, base, budget)?,
                        ))
                    }) {
                        edits.push(((c + 1)..f.range.end, rep));
                    } else {
                        survived = fail(&mut edits, f.is_image, &f.range, close);
                    }
                    if let Some(p) = ls.frames.last_mut() {
                        p.last_inner_end = p.last_inner_end.max(f.range.end);
                        if f.is_image && !survived {
                            p.extra.dropped_img = true;
                        } else if survived {
                            p.extra.has_content = true;
                        }
                    }
                }
                Event::Text(s) | Event::Code(s) => {
                    ls.bump(range.end);
                    if !s.trim().is_empty() {
                        if let Some(f) = ls.frames.last_mut() {
                            f.extra.has_content = true;
                        }
                    }
                }
                _ => {}
            }
        }
    });

    let bytes = md.as_bytes();
    for (norm, (span, rep)) in defs {
        match uses.get(&norm) {
            Some(true) => {
                if let Some(r) = rep {
                    edits.push((span, r));
                }
            }
            rem if rep.is_some()
                && ((include_links && include_images)
                    || (rem.is_none() && (include_links || include_images))) => {}
            _ => {
                let s = cmark::line_start_at(md, span.start);
                let ds = if is_indent_only(&md[s..span.start]) {
                    s
                } else {
                    span.start
                };
                edits.push((
                    ds..cmark::expand_trailing_eol(bytes, span.end),
                    String::new(),
                ));
            }
        }
    }
    if edits.is_empty() {
        return md.to_string();
    }
    edits.sort_by(|a, b| {
        a.0.start
            .cmp(&b.0.start)
            .then_with(|| b.0.end.cmp(&a.0.end))
    });
    let (mut out, mut cursor) = (String::with_capacity(md.len()), 0usize);
    for (r, rep) in edits {
        if r.start >= cursor {
            out.push_str(&md[cursor..r.start]);
            out.push_str(&rep);
            cursor = r.end;
        }
    }
    out.push_str(&md[cursor..]);
    out
}

#[cfg(test)]
use cmark::collect_defined_ref_labels;
pub(super) use cmark::visit_inline_destinations;

pub(crate) fn visit_inline_links(markdown: &str, visit: impl FnMut(&str, &str)) {
    cmark::visit_inline_destinations(markdown, false, visit);
}

pub(super) fn markdown_to_plain_text(md: &str) -> String {
    markdown_to_plain_text_with_sep(md, " | ")
}

pub(super) fn markdown_to_plain_text_with_sep(md: &str, table_sep: &str) -> String {
    let defined_refs = cmark::collect_refs_in(&md[cmark::frontmatter_end(md)..]);
    let mut out = String::with_capacity(md.len().min(4096));
    markdown_to_plain_text_into(md, defined_refs.as_ref(), true, table_sep, &mut out);
    let (mut lines, mut blank) = (Vec::new(), 0usize);
    for raw in out.lines().map(str::trim_end) {
        if raw.trim().is_empty() {
            blank += 1;
            if blank == 1 && !lines.is_empty() {
                lines.push("");
            }
        } else {
            blank = 0;
            lines.push(raw);
        }
    }
    while lines.last() == Some(&"") {
        lines.pop();
    }
    lines.join("\n")
}

fn markdown_to_plain_text_into(
    md: &str,
    defined_refs: Option<&HashSet<String>>,
    allow_html_reparse: bool,
    table_sep: &str,
    out: &mut String,
) {
    // Escape bare and footnote-style reference definitions (`[status]: PENDING`, `[^1]: note`)
    // so `pulldown-cmark` preserves them as visible paragraph text instead of swallowing them.
    let mut working = Cow::Borrowed(md);
    for _ in 0..4 {
        let cur = working.as_ref();
        if !cur.contains("]:") {
            break;
        }
        let mut starts: Vec<_> = Parser::new_ext(cur, cmark::options())
            .reference_definitions()
            .iter()
            .filter(|(l, d)| {
                cmark::is_ignored_ref_def(cur, l, &d.dest, d.title.is_some(), d.span.clone())
            })
            .map(|(_, d)| d.span.start)
            .collect();
        if starts.is_empty() {
            break;
        }
        starts.sort_unstable();
        let (mut esc, mut pos) = (String::with_capacity(cur.len() + starts.len()), 0);
        for s in starts {
            esc.push_str(&cur[pos..s]);
            esc.push('\\');
            pos = s;
        }
        esc.push_str(&cur[pos..]);
        working = Cow::Owned(esc);
    }

    let (mut list_stack, mut autolinks): (Vec<Option<u64>>, Vec<bool>) = (Vec::new(), Vec::new());
    let (mut pending, mut html_buf): (Option<String>, Option<String>) = (None, None);
    let (mut in_code, mut in_row, mut cell_idx) = (false, false, 0usize);
    let push_sep = |out: &mut String| {
        out.truncate(out.trim_end_matches([' ', '\t', '\r', '\n']).len());
        if !out.is_empty() {
            out.push_str("\n\n");
        }
    };
    let flush = |out: &mut String, p: &mut Option<String>| {
        if let Some(s) = p.take() {
            out.push_str(&s);
        }
    };

    cmark::walk_events(&working, defined_refs, true, &mut |item| {
        let cmark::WalkItem::Ev(src, ev, range) = item else {
            return;
        };
        match ev {
            Event::Start(Tag::HtmlBlock) => html_buf = Some(String::new()),
            Event::End(TagEnd::HtmlBlock) => {
                if let Some(buf) = html_buf.take() {
                    let mut stripped = String::with_capacity(buf.len());
                    strip_html_or_mdx_to_plain(&buf, &mut stripped, &mut None);
                    let cleaned = stripped
                        .lines()
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !cleaned.trim().is_empty() {
                        push_sep(out);
                        if allow_html_reparse {
                            markdown_to_plain_text_into(
                                &cleaned,
                                defined_refs,
                                false,
                                table_sep,
                                out,
                            );
                        } else {
                            out.push_str(cleaned.trim());
                        }
                    }
                }
            }
            Event::Html(h) if html_buf.is_some() => html_buf.as_mut().unwrap().push_str(&h),
            Event::Start(Tag::List(s)) => list_stack.push(s),
            Event::End(TagEnd::List(_)) => {
                list_stack.pop();
            }
            Event::Start(Tag::Item) => {
                ensure_newline(out);
                pending = Some(match list_stack.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "- ".to_string(),
                });
            }
            Event::End(TagEnd::Item) => {
                pending = None;
                ensure_newline(out);
            }
            Event::Start(Tag::Heading { .. } | Tag::Paragraph) if pending.is_none() => {
                push_sep(out)
            }
            Event::End(TagEnd::Heading(_) | TagEnd::Paragraph) => pending = None,
            Event::Start(Tag::CodeBlock(_)) => {
                push_sep(out);
                in_code = true;
            }
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Start(Tag::Link { link_type, .. }) => {
                let auto = matches!(link_type, LinkType::Autolink | LinkType::Email);
                autolinks.push(auto);
                if auto {
                    flush(out, &mut pending);
                    out.push('<');
                }
            }
            Event::End(TagEnd::Link) => {
                if autolinks.pop() == Some(true) {
                    out.push('>');
                }
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                ensure_newline(out);
                in_row = true;
                cell_idx = 0;
            }
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                in_row = false;
                ensure_newline(out);
            }
            Event::Start(Tag::TableCell) => {
                if in_row && cell_idx > 0 {
                    out.push_str(table_sep);
                }
                cell_idx += 1;
            }
            Event::Text(t) if in_code => {
                flush(out, &mut pending);
                for l in t.split_inclusive('\n') {
                    out.push_str(l.trim_end());
                    if l.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
            Event::Text(s) | Event::Code(s) => {
                flush(out, &mut pending);
                out.push_str(&s);
            }
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::Html(h) | Event::InlineHtml(h) => {
                let prev_id = range.start > 0
                    && matches!(src.as_bytes()[range.start - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':');
                if prev_id && !h.starts_with("<!--") {
                    flush(out, &mut pending);
                    out.push_str(&h);
                } else {
                    strip_html_or_mdx_to_plain(&h, out, &mut pending);
                }
            }
            _ => {}
        }
    });
}

fn strip_html_or_mdx_to_plain(s: &str, out: &mut String, pending_prefix: &mut Option<String>) {
    let (mut no_close_script, mut no_close_style, mut i, bytes) =
        (false, false, 0usize, s.as_bytes());
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if s[i..].starts_with("<!--") {
                i = s[i + 4..].find("-->").map_or(bytes.len(), |n| i + 7 + n);
                continue;
            }
            if let Some((tag_len, block_break)) =
                match_html_or_mdx_tag(&s[i..], &mut no_close_script, &mut no_close_style)
            {
                if block_break {
                    ensure_newline(out);
                }
                i += tag_len;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        if !ch.is_whitespace() {
            if let Some(p) = pending_prefix.take() {
                out.push_str(&p);
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
}

fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn match_html_or_mdx_tag(
    s: &str,
    no_close_script: &mut bool,
    no_close_style: &mut bool,
) -> Option<(usize, bool)> {
    const INLINE_HTML_TAGS: &[&str] = &[
        "a", "abbr", "b", "code", "del", "em", "font", "i", "ins", "kbd", "mark", "q", "s",
        "small", "span", "strong", "sub", "sup", "u",
    ];
    const BLOCK_HTML_TAGS: &str = "article aside audio blockquote br caption center col colgroup dd details div dl dt figcaption figure footer h1 h2 h3 h4 h5 h6 header hr iframe img li main nav ol p picture pre script section source style summary svg table tbody td tfoot th thead tr track ul video";
    let bytes = s.as_bytes();
    let is_close = bytes.get(1) == Some(&b'/');
    let name_start = 1 + usize::from(is_close);
    let first = (*bytes.get(name_start)?)
        .is_ascii_alphabetic()
        .then_some(bytes[name_start])?;
    let j0 = name_start
        + 1
        + bytes[name_start + 1..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-')
            .count();
    let name = &s[name_start..j0];
    if !matches!(*bytes.get(j0)?, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let is_inline = INLINE_HTML_TAGS.binary_search(&lower.as_str()).is_ok();
    let is_mdx = first.is_ascii_uppercase()
        && name.bytes().any(|b| b.is_ascii_lowercase())
        && !name.contains('-');
    if !is_inline && !is_mdx && !BLOCK_HTML_TAGS.split(' ').any(|t| t == lower) {
        return None;
    }
    let (limit, mut quote, mut depth) = (bytes.len().min(2048), None, 0usize);
    for (j, &b) in bytes.iter().enumerate().take(limit).skip(j0) {
        if quote.is_none() && depth == 0 && b == b'\n' && bytes.get(j + 1) == Some(&b'\n') {
            return None;
        }
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if matches!(b, b'"' | b'\'') => quote = Some(b),
            None if b == b'{' => depth += 1,
            None if b == b'}' && depth > 0 => depth -= 1,
            None if depth == 0 && b == b'<' => return None,
            None if depth == 0 && b == b'>' => {
                let mut total = j + 1;
                let target = (!is_close)
                    .then(|| match lower.as_str() {
                        "script" => Some((no_close_script, &b"</script>"[..])),
                        "style" => Some((no_close_style, &b"</style>"[..])),
                        _ => None,
                    })
                    .flatten();
                if let Some((missing, pat)) = target.filter(|(m, _)| !**m) {
                    match find_ascii_ci(&bytes[total..], pat) {
                        Some(rel) => total += rel + pat.len(),
                        None => *missing = true,
                    }
                }
                return Some((total, is_mdx || !is_inline));
            }
            None => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e2_inline_json_example() {
        let md = "Example `begin\n<script\n type=\"application/ld+json\">sample</script>\nend`";
        assert_eq!(strip_json_ld(md), md);
    }
    #[test]
    fn e2_unclosed_json_example() {
        for boundary in ["```html", "~~~", "<script>"] {
            let md = format!(
                "<script type='application/ld+json'>\nKeep prose\n{boundary}\n</script>\n```"
            );
            assert_eq!(strip_json_ld(&md), md);
        }
    }

    #[test]
    fn schema_footer_requires_a_complete_standalone_schema_object_at_eof() {
        let block = "```json\n{\"@context\":\"https://schema.org/\",\"@type\":\"Article\"}\n```";
        let page = format!("# News\n\n{block}\n\n");
        assert_eq!(strip_schema_footer(&page), "# News");
        assert_eq!(strip_schema_footer(&page.replace('\n', "\r\n")), "# News");
        for example in [
            block.to_owned(),
            format!("# JSON-LD Example\n\n{block}"),
            format!("## Structured Data Example\n{block}"),
            format!("### JSON-LD Tutorial\n{block}"),
            format!("For example:\n\n{block}"),
            format!("{page}More tutorial prose"),
            format!("````markdown\n{page}"),
            format!("<pre>\n{page}"),
            page.replace("schema.org", "schema.org.example"),
            page.replace("@type", "type"),
            page.replace('}', "} extra prose"),
            page.replace("```json", "```js"),
        ] {
            assert_eq!(strip_schema_footer(&example), example);
        }
    }

    #[test]
    fn inline_index_rewrite_strip_visit_stay_linear_and_preserve_cached_angle_titles() {
        let base = Url::parse("https://example.org/docs/").unwrap();

        // 1. Angle-bracketed destinations with titles preserve the title suffix during link rewriting.
        let angle_md = "[title link](</guide> \"My Title\") and [single](</other> 'Alt')";
        let angle_out = rewrite_markdown_links(
            angle_md,
            &base,
            &base,
            true,
            true,
            false,
            &UrlBudget::default(),
        );
        assert!(
            angle_out.contains("[title link](https://example.org/guide \"My Title\")"),
            "{angle_out}"
        );
        assert!(
            angle_out.contains("[single](https://example.org/other 'Alt')"),
            "{angle_out}"
        );

        // 2. Pathological unclosed parens, brackets, and angles stay linear in rewrite, strip, and visit.
        for (pat, tail) in [
            ("[a](".repeat(10_000), " [ok](/page)"),
            ("[a][".repeat(10_000), " [ok][ref]\n\n[ref]: /page"),
            (
                format!("{}{}", "[".repeat(5_000), "](<".repeat(5_000)),
                " [ok](/page)",
            ),
        ] {
            let md = format!("{pat}{tail}");
            let rewritten =
                rewrite_markdown_links(&md, &base, &base, true, true, false, &UrlBudget::default());
            assert!(
                rewritten.contains("https://example.org/page"),
                "missing rewritten link"
            );
            let plain = markdown_to_plain_text(&rewritten);
            assert!(plain.contains("ok"), "missing stripped label");
            let mut visited = Vec::new();
            visit_inline_links(&rewritten, |label, dest| {
                visited.push((label.to_string(), dest.to_string()));
            });
            if tail.contains("(/page)") {
                assert_eq!(visited.len(), 1);
                assert_eq!(visited[0].0, "ok");
                assert_eq!(visited[0].1, "https://example.org/page");
            }
        }
    }

    #[test]
    fn round4_link_ref_label_limits_and_nested_brackets_stay_linear() {
        let base = Url::parse("https://example.org/docs/").unwrap();

        // CommonMark §4.7: reject >999-char labels and unescaped inner brackets; accept 999 chars & escaped brackets.
        assert!(cmark::is_non_bare_ref_def(&format!(
            "[{}]: /ok",
            "a".repeat(999)
        )));
        assert!(!cmark::is_non_bare_ref_def(&format!(
            "[{}]: /too-long",
            "a".repeat(1_000)
        )));
        assert!(!cmark::is_non_bare_ref_def("[outer [inner]]: /bad"));
        assert!(cmark::is_non_bare_ref_def(r"[escaped \[ok\]]: /good"));

        // Deeply nested brackets stay linear during rewrite & plain-text stripping.
        let nested = format!(
            "{}inner{}\n\n[d]: /ref",
            "[".repeat(4_000),
            "]".repeat(4_000)
        );
        let rewritten = rewrite_markdown_links(
            &nested,
            &base,
            &base,
            true,
            true,
            false,
            &UrlBudget::default(),
        );
        assert!(rewritten.contains("inner"));
        assert!(markdown_to_plain_text(&rewritten).contains("inner"));

        // Nested display text inside a full reference link `[![alt](img)][d]` is preserved.
        let badge = "[![alt](/pic.png)][d]\n\n[d]: /target";
        let rewritten_badge = rewrite_markdown_links(
            badge,
            &base,
            &base,
            true,
            true,
            false,
            &UrlBudget::default(),
        );
        assert!(
            rewritten_badge.contains("[![alt](https://example.org/pic.png)][d]"),
            "{rewritten_badge}"
        );
        assert!(
            rewritten_badge.contains("[d]: https://example.org/target"),
            "{rewritten_badge}"
        );
        assert_eq!(markdown_to_plain_text(&rewritten_badge), "alt");
    }

    #[test]
    fn round5_list_and_continuation_link_rewrite_and_indented_code_text() {
        let base = Url::parse("https://example.org/docs/index.md").unwrap();

        // 1. 4-space paragraph continuation and list continuation both rewrite & clean tracking params,
        //    while genuine indented code blocks remain untouched.
        let md = "# Doc\n\nRead the docs\n    [click here](/guide?utm_source=x) for more.\n\nAlso [inline](/other?utm_source=y).";
        let doc = super::super::extract_document(
            md,
            &base,
            Some("text/markdown"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(
            doc.content
                .contains("[click here](https://example.org/guide)"),
            "{}",
            doc.content
        );
        assert!(
            doc.content.contains("[inline](https://example.org/other)"),
            "{}",
            doc.content
        );
        assert!(!doc.content.contains("utm_source"), "{}", doc.content);

        let list_md = "- Install.\n\n    See [guide](/guide?utm_source=z).\n\n      [literal](/keep?utm_source=k)";
        let list_doc = super::super::extract_document(
            list_md,
            &base,
            Some("text/markdown"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(
            list_doc
                .content
                .contains("[guide](https://example.org/guide)"),
            "{}",
            list_doc.content
        );
        assert!(
            list_doc
                .content
                .contains("      [literal](/keep?utm_source=k)"),
            "{}",
            list_doc.content
        );

        // 2. Native Markdown `--format text` preserves indented code blocks verbatim so `--find`
        //    finds `payload`, while still stripping inline Markdown in list continuations.
        let indented = "A guide\n\n    callbacks[i](payload)";
        let plain = super::super::extract_document(
            indented,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            plain.content.contains("callbacks[i](payload)"),
            "{}",
            plain.content
        );

        let plain_find = super::super::extract_document(
            indented,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = plain_find.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && !fr.certified_absent);

        let list_plain = super::super::extract_document(
            "- Install the tool.\n\n    Then run **quick start** with [the wizard](https://example.org/hidden_wiz) today.",
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            list_plain
                .content
                .contains("Then run quick start with the wizard today."),
            "{}",
            list_plain.content
        );
        assert!(!list_plain.content.contains("hidden_wiz"));

        // 3. Standalone skip links stripped only when genuine top-level Markdown links.
        let base = Url::parse("https://example.org/").unwrap();
        assert_eq!(
            rewrite_markdown_links(
                "[Skip to content](#main)\nBody",
                &base,
                &base,
                true,
                true,
                true,
                &UrlBudget::default()
            ),
            "Body"
        );
        assert_eq!(
            rewrite_markdown_links(
                "[Skip to content](https://example.org/)\nBody",
                &base,
                &base,
                true,
                true,
                true,
                &UrlBudget::default()
            ),
            "[Skip to content](https://example.org/)\nBody"
        );
    }

    #[test]
    fn round6_blockquote_code_text_list_relative_refs_and_image_destinations() {
        let base = Url::parse("https://example.org/blog/post.md").unwrap();

        // 1. Native Markdown blockquote fenced code preserves code verbatim in `--format text`
        //    and in Markdown link rewriting, so `--format text --find payload` finds it.
        let quoted_code = "> ```js\n> callbacks[i](payload)\n> ```";
        let rewritten_quoted = rewrite_markdown_links(
            quoted_code,
            &base,
            &base,
            true,
            true,
            false,
            &UrlBudget::default(),
        );
        assert_eq!(rewritten_quoted, quoted_code);

        let plain_quoted = super::super::extract_document(
            quoted_code,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(plain_quoted.content, "callbacks[i](payload)");

        let plain_quoted_find = super::super::extract_document(
            quoted_code,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = plain_quoted_find.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && !fr.certified_absent);

        // 2. List-relative reference definitions (`10. ...\n\n    [ref]: /docs?utm_source=mail`)
        //    are recognized consistently across Markdown, `--no-links`, `--format text`, and `--find`.
        let list_ref_md = "10. Open [the guide][ref] now.\n\n    [ref]: /docs?utm_source=mail";
        let md_out = super::super::extract_document(
            list_ref_md,
            &base,
            Some("text/markdown"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(
            md_out
                .content
                .contains("    [ref]: https://example.org/docs"),
            "{}",
            md_out.content
        );
        assert!(!md_out.content.contains("utm_source"), "{}", md_out.content);

        let no_links_out = super::super::extract_document(
            list_ref_md,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                include_links: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(no_links_out.content, "10. Open the guide now.");

        let text_out = super::super::extract_document(
            list_ref_md,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(text_out.content, "10. Open the guide now.");

        let find_vis = super::super::extract_document(
            list_ref_md,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("Open the guide now.".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(find_vis.find_result.as_ref().unwrap().total_matches, 1);

        let find_url = super::super::extract_document(
            list_ref_md,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("example.org/docs".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(find_url.find_result.as_ref().unwrap().total_matches, 0);
        assert!(find_url.find_result.as_ref().unwrap().certified_absent);

        // Inverse guards: paragraph continuation (no blank line) and 8-space indented code are NOT ref defs.
        let list_ref_para = "10. Open [the guide][ref] now.\n    [ref]: /docs?utm_source=mail";
        assert!(collect_defined_ref_labels(list_ref_para).is_empty());

        let list_ref_code =
            "10. Open [the guide][ref] now.\n\n        [ref]: /docs?utm_source=mail";
        assert!(collect_defined_ref_labels(list_ref_code).is_empty());

        // 3. `visit_inline_destinations` includes images only when requested and visits both image
        //    and enclosing link URLs for linked images `[![alt](img)](href)`.
        let linked_img = "[![Hero](https://example.org/thumb.jpg)](https://example.org/post)";
        let mut link_only = Vec::new();
        visit_inline_links(linked_img, |_, url| link_only.push(url.to_string()));
        assert_eq!(link_only, vec!["https://example.org/post"]);

        let mut with_images = Vec::new();
        visit_inline_destinations(linked_img, true, |_, url| {
            with_images.push(url.to_string());
        });
        assert_eq!(
            with_images,
            vec!["https://example.org/thumb.jpg", "https://example.org/post"]
        );
    }

    #[test]
    fn round7_promoted_yaml_title_escapes_link_brackets() {
        let base = Url::parse("https://example.org/docs/guide.md").unwrap();
        let md = "---\ntitle: \"Using callbacks[i](payload)\"\n---\n\nBody instructions.";

        let doc = super::super::extract_document(
            md,
            &base,
            Some("text/markdown"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(doc.title.as_deref(), Some("Using callbacks[i](payload)"));
        assert!(
            doc.content.starts_with(r"# Using callbacks\[i\](payload)"),
            "{:?}",
            doc.content
        );

        let found = super::super::extract_document(
            md,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "{found:?}");
        assert!(!fr.certified_absent, "{fr:?}");

        let no_links = super::super::extract_document(
            md,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                include_links: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            no_links.title.as_deref(),
            Some("Using callbacks[i](payload)")
        );
        assert!(
            no_links
                .content
                .starts_with(r"# Using callbacks\[i\](payload)"),
            "{:?}",
            no_links.content
        );

        let full = super::super::extract_document(
            md,
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                scope: ExtractionScope::Full,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            full.content
                .starts_with("---\ntitle: \"Using callbacks[i](payload)\"\n---"),
            "{:?}",
            full.content
        );
    }

    #[test]
    fn pass4_script_comment_stripping_and_wide_skip_link_line() {
        use std::time::{Duration, Instant};

        // Inline mention of `<script>` must not disable stripping of subsequent `<script>` blocks.
        let md_script = "Use the <script> tag\n\n<script>SECRET_BODY()</script>\n\nVisible";
        let plain_script = markdown_to_plain_text(md_script);
        assert!(
            !plain_script.contains("SECRET_BODY"),
            "script body leaked: {plain_script:?}"
        );
        assert!(plain_script.contains("Visible"), "{plain_script:?}");

        // Adjacent HTML comment after an identifier must be stripped; generics/angle literals stay.
        let md_comment = "word<!--HIDDEN_NOTE--> and Vec<T> and foo<bar>";
        let plain_comment = markdown_to_plain_text(md_comment);
        assert!(
            !plain_comment.contains("HIDDEN_NOTE"),
            "adjacent comment leaked: {plain_comment:?}"
        );
        assert!(
            plain_comment.contains("Vec<T>") && plain_comment.contains("foo<bar>"),
            "technical literals altered: {plain_comment:?}"
        );

        // 50,000 unclosed `<script>` tags stay linear.
        let many_scripts = "<script>".repeat(50_000);
        let t0 = Instant::now();
        let _ = markdown_to_plain_text(&many_scripts);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "many_scripts took {:?}",
            t0.elapsed()
        );

        // Wide line packed with inline links with `strip_skip_lines = true` stays linear.
        let base = Url::parse("https://example.org/").unwrap();
        let dense_line = "[a](/b) ".repeat(10_000);
        let t1 = Instant::now();
        let rewritten = rewrite_markdown_links(
            &dense_line,
            &base,
            &base,
            true,
            true,
            true,
            &UrlBudget::default(),
        );
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "dense_line skip check took {:?}",
            t1.elapsed()
        );
        assert!(rewritten.contains("[a](https://example.org/b)"));
    }

    #[test]
    fn table_inline_html_normalization_handles_lists_breaks_pipes_and_guards() {
        let base = Url::parse("https://developer.example.com/docs/api-limits.md").unwrap();
        let md = concat!(
            "# API Limits\n\n",
            "| Limit | Editions | Notes |\n",
            "| --- | --- | --- |\n",
            "| Total API requests | <ul><li>Unlimited Edition</li><li>Enterprise Edition</li></ul> | Per 24 hours<br>Rolling window<br/>Reset nightly |\n",
            "| Bulk API batches | <ol><li>Standard | Full</li><li>Sandbox | Partial</li></ol> | <p>First paragraph</p><p>Second paragraph</p> |\n",
            "| Code | `<ul><li>raw | item</li></ul><br>` | <ul><li>Keep me</li></ul><br><ol><li>A | B</li></ol><p>Para</p> |\n",
            "| Header<br>Tag | <span>literal</span> | <ul><li></li><li>Only</li></ul> |\n",
            "\n```markdown\n",
            "| Inside | <ul><li>Code | Block</li></ul><br><p>Keep</p> |\n",
            "| --- | --- |\n",
            "```\n\n",
            "<pre>\n",
            "| Pre | <ul><li>Verbatim</li></ul> |\n",
            "| --- | --- |\n",
            "</pre>\n\n",
            "Not a table | <ul><li>Prose</li></ul> |\n"
        );
        let clean = super::super::extract_document(
            md,
            &base,
            Some("text/markdown; charset=utf-8"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(
            clean
                .content
                .contains("| Total API requests | Unlimited Edition; Enterprise Edition | Per 24 hours Rolling window Reset nightly |"),
            "{}",
            clean.content
        );
        assert!(
            clean
                .content
                .contains(r"| Bulk API batches | Standard \| Full; Sandbox \| Partial | First paragraph; Second paragraph |"),
            "{}",
            clean.content
        );
        assert!(
            clean
                .content
                .contains(r"| Code | `<ul><li>raw | item</li></ul><br>` | Keep me A \| B; Para |"),
            "{}",
            clean.content
        );
        assert!(
            clean
                .content
                .contains("| Header Tag | <span>literal</span> | Only |"),
            "{}",
            clean.content
        );
        assert!(
            clean
                .content
                .contains("| Inside | <ul><li>Code | Block</li></ul><br><p>Keep</p> |"),
            "{}",
            clean.content
        );
        assert!(
            clean
                .content
                .contains("| Pre | <ul><li>Verbatim</li></ul> |"),
            "{}",
            clean.content
        );
        assert!(
            clean
                .content
                .contains("Not a table | <ul><li>Prose</li></ul> |"),
            "{}",
            clean.content
        );

        let full = super::super::extract_document(
            md,
            &base,
            Some("text/markdown; charset=utf-8"),
            &ExtractOptions {
                scope: ExtractionScope::Full,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            full.content
                .contains("<ul><li>Unlimited Edition</li><li>Enterprise Edition</li></ul>"),
            "{}",
            full.content
        );
        assert!(
            full.content
                .contains("<ol><li>Standard | Full</li><li>Sandbox | Partial</li></ol>"),
            "{}",
            full.content
        );

        // Cross-cell unclosed tags (including HTML5 optional `</li>` / `</p>`) must NEVER
        // escape column delimiters and merge neighboring columns.
        for (input, expected_row) in [
            (
                "| Plan | Notes |\n| --- | --- |\n| <ul><li>Basic</ul> | <ul><li>Pro</li></ul> |\n",
                "| Basic | Pro |",
            ),
            (
                "| A | B | C |\n| --- | --- | --- |\n| <li>oops | <li>ok</li> | end |\n",
                "| oops | ok | end |",
            ),
            (
                "| Col1 | Col2 |\n| --- | --- |\n| <p>First | <p>Second</p> |\n",
                "| First | Second |",
            ),
            (
                "| Col1 | Col2 |\n| --- | --- |\n| <ul><li>Item A</li> | <ul><li>Item B</li></ul> |\n",
                "| Item A | Item B |",
            ),
            (
                "| Col1 | Col2 |\n| --- | --- |\n| <ul><li>Item A | <ul><li>Item B</li></ul></li> |\n",
                "| Item A | Item B |",
            ),
            (
                "| Col1 | Col2 |\n| --- | --- |\n| <p>First | <p>Second | Third</p> |\n",
                r"| First | Second \| Third |",
            ),
            (
                "| Col1 | Col2 |\n| --- | --- |\n| A | <ul><li>Outer | <ul><li>Inner</li></ul></li></ul> |\n",
                r"| A | Outer \|; Inner |",
            ),
        ] {
            let doc = super::super::extract_document(
                input,
                &base,
                Some("text/markdown"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert_eq!(
                doc.content.lines().nth(2),
                Some(expected_row),
                "input={input:?} full={:?}",
                doc.content
            );
        }

        // Unclosed container tags must not swallow subsequent table column delimiters.
        let unclosed = "| A | B | C |\n| --- | --- | --- |\n| 1 | <li>oops | next |\n";
        let norm_unclosed = normalize_table_inline_html(unclosed);
        assert_eq!(
            norm_unclosed,
            "| A | B | C |\n| --- | --- | --- |\n| 1 | oops | next |\n"
        );

        // Pathological unclosed tags and pipes stay linear.
        let stress = format!(
            "| A | B |\n| --- | --- |\n| 1 | {} |\n",
            "<li>x | ".repeat(10_000)
        );
        let t0 = std::time::Instant::now();
        let _ = normalize_table_inline_html(&stress);
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));

        // Text output also receives normalized cells with intact column boundaries.
        let text = super::super::extract_document(
            "| Limit | Editions |\n| --- | --- |\n| Bulk | <ol><li>A | B</li><li>C</li></ol> |\n",
            &base,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(text.content.contains("A | B; C"), "{}", text.content);
    }
}
