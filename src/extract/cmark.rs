use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use pulldown_cmark::{
    BrokenLink, CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd,
};

use super::native_markdown::{normalize_ref_label, parse_leading_frontmatter};

pub(super) fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

pub(super) fn frontmatter_end(md: &str) -> usize {
    parse_leading_frontmatter(md).map_or(0, |fm| fm.end_offset)
}

pub(super) fn is_bare_ref_def(md: &str, dest: &str, has_title: bool, span: Range<usize>) -> bool {
    if has_title || dest.contains(['/', '.', '#', '?', ':']) {
        return false;
    }
    let after_colon = md
        .get(span)
        .and_then(|s| s.split_once(':'))
        .map_or("", |(_, r)| r.trim_start());
    !after_colon.starts_with('<')
}

pub(super) fn is_non_bare_ref_def(line: &str) -> bool {
    let parser = Parser::new_ext(line, options());
    let found = parser.reference_definitions().iter().any(|(label, def)| {
        label.chars().count() <= 999
            && !is_bare_ref_def(line, &def.dest, def.title.is_some(), def.span.clone())
    });
    found
}

pub(super) fn collect_defined_ref_labels(md: &str) -> HashSet<String> {
    let body = &md[frontmatter_end(md)..];
    let parser = Parser::new_ext(body, options());
    let labels = parser
        .reference_definitions()
        .iter()
        .filter(|(label, def)| {
            label.chars().count() <= 999
                && !is_bare_ref_def(body, &def.dest, def.title.is_some(), def.span.clone())
        })
        .map(|(label, _)| normalize_ref_label(label))
        .collect();
    labels
}

pub(super) fn effective_link_end(md: &str, link_type: LinkType, range_end: usize) -> usize {
    if matches!(link_type, LinkType::Collapsed | LinkType::CollapsedUnknown)
        && md.as_bytes().get(range_end..range_end + 2) == Some(b"[]")
    {
        range_end + 2
    } else {
        range_end
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodeBlockSpan {
    pub range: Range<usize>,
    pub open_line_start: usize,
    pub open_line_end: usize,
    pub close_line_start: usize,
    pub is_fenced: bool,
    pub fence_char: char,
    pub fence_len: usize,
    pub lang: String,
}

impl CodeBlockSpan {
    pub(crate) fn is_closed(&self) -> bool {
        self.is_fenced && self.close_line_start < self.range.end
    }

    fn open_prefix<'a>(&self, md: &'a str) -> &'a str {
        let open_slice = &md[self.open_line_start..self.open_line_end];
        &open_slice[..open_slice.find(self.fence_char).unwrap_or(0)]
    }

    pub(crate) fn is_nested_container(&self, md: &str) -> bool {
        let prefix = self.open_prefix(md);
        prefix.len() >= 4 || prefix.bytes().any(|b| b != b' ')
    }

    pub(crate) fn standalone_fence_delim(&self, body: &str) -> String {
        let ch = if self.fence_char == '~' { '~' } else { '`' };
        let (mut best, mut cur) = (0usize, 0usize);
        for b in body.bytes() {
            cur = if b == ch as u8 { cur + 1 } else { 0 };
            best = best.max(cur);
        }
        ch.to_string().repeat(self.fence_len.max(best + 1).max(3))
    }

    pub(crate) fn closing_line(&self) -> String {
        self.fence_char.to_string().repeat(self.fence_len.max(3))
    }

    pub(crate) fn closing_line_in(&self, md: &str) -> String {
        let prefix: String = self
            .open_prefix(md)
            .chars()
            .map(|c| if c == '>' || c == '\t' { c } else { ' ' })
            .collect();
        format!("{prefix}{}", self.closing_line())
    }
}

pub(super) fn code_block_ranges(md: &str) -> Vec<CodeBlockSpan> {
    let fm_end = frontmatter_end(md);
    let mut out = Vec::new();
    let mut active: Option<(Range<usize>, CodeBlockKind<'_>, usize)> = None;
    for (ev, range) in Parser::new_ext(&md[fm_end..], options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::CodeBlock(kind)) => {
                active = Some((
                    (fm_end + range.start)..(fm_end + range.end),
                    kind,
                    fm_end + range.start,
                ));
            }
            Event::Text(_) => {
                if let Some((_, _, last_text_end)) = active.as_mut() {
                    *last_text_end = (*last_text_end).max(fm_end + range.end);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                let Some((abs, kind, last_text_end)) = active.take() else {
                    continue;
                };
                let open_line_start = md[..abs.start].rfind('\n').map_or(0, |n| n + 1);
                let CodeBlockKind::Fenced(lang) = kind else {
                    out.push(CodeBlockSpan {
                        range: abs.clone(),
                        open_line_start,
                        open_line_end: open_line_start,
                        close_line_start: abs.end,
                        is_fenced: false,
                        fence_char: '\0',
                        fence_len: 0,
                        lang: String::new(),
                    });
                    continue;
                };
                let open_line_end = md[abs.start..abs.end]
                    .find('\n')
                    .map_or(abs.end, |n| abs.start + n + 1);
                let open_slice = md[abs.start..open_line_end].trim_start_matches([' ', '\t', '>']);
                let fence_char = if open_slice.starts_with('~') {
                    '~'
                } else {
                    '`'
                };
                let fence_len = open_slice
                    .bytes()
                    .take_while(|&b| b == fence_char as u8)
                    .count()
                    .max(3);
                let trimmed_end = open_line_end
                    + md[open_line_end..abs.end]
                        .trim_end_matches(['\r', '\n'])
                        .len();
                let close_line_start = (trimmed_end > open_line_end)
                    .then(|| {
                        let last = md[open_line_end..trimmed_end]
                            .rfind('\n')
                            .map_or(open_line_end, |n| open_line_end + n + 1);
                        let rem = md[last..trimmed_end].trim_start_matches([' ', '\t', '>']);
                        let run = rem.bytes().take_while(|&b| b == fence_char as u8).count();
                        (last >= last_text_end
                            && run >= fence_len
                            && rem[run..].bytes().all(|b| matches!(b, b' ' | b'\t')))
                        .then_some(last)
                    })
                    .flatten()
                    .unwrap_or(abs.end);
                out.push(CodeBlockSpan {
                    range: abs,
                    open_line_start,
                    open_line_end,
                    close_line_start,
                    is_fenced: true,
                    fence_char,
                    fence_len,
                    lang: lang.into_string(),
                });
            }
            _ => {}
        }
    }
    out
}

pub(super) fn code_block_at(spans: &[CodeBlockSpan], offset: usize) -> Option<&CodeBlockSpan> {
    let idx = spans.partition_point(|s| s.range.end <= offset);
    spans
        .get(idx)
        .filter(|s| offset >= s.open_line_start && offset < s.range.end)
}

pub(super) fn open_fence_at(md: &str, cut: usize) -> Option<CodeBlockSpan> {
    let cut = super::floor_char_boundary(md, cut.min(md.len()));
    if cut <= frontmatter_end(md) {
        return None;
    }
    if cut < md.len() {
        if let Some(span) = code_block_ranges(md).into_iter().find(|s| {
            s.is_fenced
                && s.open_line_start < cut
                && (cut <= s.close_line_start || (!s.is_closed() && cut <= s.range.end))
        }) {
            return Some(span);
        }
    }
    code_block_ranges(&md[..cut])
        .into_iter()
        .find(|s| s.is_fenced && !s.is_closed() && s.open_line_start < cut && s.range.end >= cut)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InlineCodeSpan {
    pub open_start: usize,
    pub inner_start: usize,
    pub inner_end: usize,
    pub close_end: usize,
}

fn decode_code_span(bytes: &[u8], range: &Range<usize>) -> Option<InlineCodeSpan> {
    let run = bytes[range.start..]
        .iter()
        .take_while(|&&b| b == b'`')
        .count();
    if run == 0 || range.len() < run * 2 {
        return None;
    }
    let (mut inner_start, mut inner_end) = (range.start + run, range.end - run);
    if inner_end >= inner_start + 2
        && bytes[inner_start] == b' '
        && bytes[inner_end - 1] == b' '
        && bytes[inner_start..inner_end].iter().any(|&b| b != b' ')
    {
        inner_start += 1;
        inner_end -= 1;
    }
    Some(InlineCodeSpan {
        open_start: range.start,
        inner_start,
        inner_end,
        close_end: range.end,
    })
}

pub(super) fn inline_code_spans(md: &str) -> Vec<InlineCodeSpan> {
    let bytes = md.as_bytes();
    Parser::new_ext(md, options())
        .into_offset_iter()
        .filter_map(|(ev, r)| {
            matches!(ev, Event::Code(_))
                .then(|| decode_code_span(bytes, &r))
                .flatten()
        })
        .collect()
}

/// Find `<!-- ... -->` comment byte spans in `md` outside code blocks and inline code spans.
pub(super) fn html_comment_ranges(md: &str, starts_inside_comment: bool) -> Vec<Range<usize>> {
    if !starts_inside_comment && !md.contains("<!--") {
        return Vec::new();
    }
    let fm_end = frontmatter_end(md);
    let mut protected: Vec<Range<usize>> = Vec::new();
    let mut in_code = false;
    for (ev, r) in Parser::new_ext(&md[fm_end..], options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code = true;
                let s = md[..fm_end + r.start].rfind('\n').map_or(0, |n| n + 1);
                protected.push(s..(fm_end + r.end));
            }
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Code(_) if !in_code => protected.push((fm_end + r.start)..(fm_end + r.end)),
            _ => {}
        }
    }
    let mut comments = Vec::new();
    let (mut pos, mut p_idx) = (fm_end, 0usize);
    if starts_inside_comment {
        let end = md[pos..].find("-->").map_or(md.len(), |n| pos + n + 3);
        comments.push(pos..end);
        pos = end;
    }
    while let Some(rel) = md[pos..].find("<!--") {
        let open = pos + rel;
        while p_idx < protected.len() && protected[p_idx].end <= open {
            p_idx += 1;
        }
        if protected
            .get(p_idx)
            .is_some_and(|p| open >= p.start && open < p.end)
        {
            pos = protected[p_idx].end;
            continue;
        }
        let end = md[open + 4..]
            .find("-->")
            .map_or(md.len(), |n| open + 7 + n);
        comments.push(open..end);
        pos = end;
    }
    comments
}

pub(super) fn strip_ranges<'a>(s: &'a str, ranges: &[Range<usize>]) -> Cow<'a, str> {
    if ranges.is_empty() {
        return Cow::Borrowed(s);
    }
    let mut sorted = ranges.to_vec();
    Cow::Owned(emit_unmasked(s, &mut sorted, None))
}

pub(super) struct VisiblePiece {
    pub vis_start: usize,
    pub src_start: usize,
    pub len: usize,
}

/// Build searchable visible Markdown text via subtractive span masking over `pulldown-cmark`.
pub(super) fn visible_text_with_pieces(
    md: &str,
    defined_refs: Option<&HashSet<String>>,
    strip_emphasis: bool,
    pieces: Option<&mut Vec<VisiblePiece>>,
) -> String {
    let fm_end = frontmatter_end(md);
    let body = &md[fm_end..];
    let bytes = md.as_bytes();
    let mut hidden: Vec<Range<usize>> = Vec::new();
    let mut bare_refs: HashSet<String> = HashSet::new();

    let mut callback = |broken: BrokenLink<'_>| {
        defined_refs
            .filter(|refs| refs.contains(&normalize_ref_label(&broken.reference)))
            .map(|_| ("".into(), "".into()))
    };
    let parser = Parser::new_with_broken_link_callback(body, options(), Some(&mut callback));

    if strip_emphasis {
        for (label, def) in parser.reference_definitions().iter() {
            if is_bare_ref_def(body, &def.dest, def.title.is_some(), def.span.clone()) {
                bare_refs.insert(normalize_ref_label(label));
            } else {
                let mut e = fm_end + def.span.end;
                if bytes.get(e) == Some(&b'\r') {
                    e += 1;
                }
                if bytes.get(e) == Some(&b'\n') {
                    e += 1;
                }
                hidden.push((fm_end + def.span.start)..e);
            }
        }
    }

    let mut in_code = false;
    let mut prev_text_end = fm_end;
    let mut link_stack: Vec<(bool, bool, Range<usize>, usize)> = Vec::new();
    for (ev, range) in parser.into_offset_iter() {
        let abs = (fm_end + range.start)..(fm_end + range.end);
        match ev {
            Event::Start(Tag::CodeBlock(_)) => in_code = true,
            Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                prev_text_end = prev_text_end.max(abs.end);
            }
            _ if in_code => {}
            Event::Start(Tag::Emphasis) if strip_emphasis && abs.len() >= 2 => {
                hidden.push(abs.start..abs.start + 1);
                hidden.push(abs.end - 1..abs.end);
            }
            Event::Start(Tag::Strong) if strip_emphasis && abs.len() >= 4 => {
                hidden.push(abs.start..abs.start + 2);
                hidden.push(abs.end - 2..abs.end);
            }
            Event::Code(_) => {
                if let Some(cs) = decode_code_span(bytes, &abs) {
                    hidden.push(cs.open_start..cs.inner_start);
                    hidden.push(cs.inner_end..cs.close_end);
                }
                prev_text_end = prev_text_end.max(abs.end);
                if let Some(top) = link_stack.last_mut() {
                    top.3 = top.3.max(abs.end);
                }
            }
            Event::Text(_) => {
                if abs.start > prev_text_end
                    && bytes[abs.start - 1] == b'\\'
                    && bytes[abs.start].is_ascii_punctuation()
                {
                    hidden.push(abs.start - 1..abs.start);
                }
                if bytes[abs.start..abs.end].contains(&b'\\') {
                    let mut i = abs.start;
                    while i + 1 < abs.end {
                        if bytes[i] == b'\\' && bytes[i + 1].is_ascii_punctuation() {
                            hidden.push(i..i + 1);
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                }
                prev_text_end = prev_text_end.max(abs.end);
                if let Some(top) = link_stack.last_mut() {
                    top.3 = top.3.max(abs.end);
                }
            }
            Event::Start(
                Tag::Link {
                    link_type, ref id, ..
                }
                | Tag::Image {
                    link_type, ref id, ..
                },
            ) if strip_emphasis && !matches!(link_type, LinkType::Autolink | LinkType::Email) => {
                let is_image = matches!(ev, Event::Start(Tag::Image { .. }));
                let is_bare = matches!(
                    link_type,
                    LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut
                ) && bare_refs.contains(&normalize_ref_label(id));
                let after = abs.start
                    + 1
                    + usize::from(is_image && bytes.get(abs.start..abs.start + 2) == Some(b"!["));
                link_stack.push((
                    is_image,
                    is_bare,
                    abs.start..effective_link_end(md, link_type, abs.end),
                    after,
                ));
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some((is_image, is_bare, link_range, last_inner_end)) = link_stack.pop() {
                    if !is_bare {
                        let open = link_range.start
                            + usize::from(
                                is_image
                                    && bytes.get(link_range.start..link_range.start + 2)
                                        == Some(b"!["),
                            );
                        if open < link_range.end && bytes[open] == b'[' {
                            hidden.push(open..open + 1);
                        }
                        if let Some(rel) = md[last_inner_end..link_range.end].find(']') {
                            hidden.push((last_inner_end + rel)..link_range.end);
                        }
                    }
                    prev_text_end = prev_text_end.max(link_range.end);
                    if let Some(parent) = link_stack.last_mut() {
                        parent.3 = parent.3.max(link_range.end);
                    }
                }
            }
            Event::InlineHtml(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                prev_text_end = prev_text_end.max(abs.end);
                if let Some(top) = link_stack.last_mut() {
                    top.3 = top.3.max(abs.end);
                }
            }
            _ => {}
        }
    }
    emit_unmasked(md, &mut hidden, pieces)
}

fn emit_unmasked(
    md: &str,
    hidden: &mut [Range<usize>],
    mut pieces: Option<&mut Vec<VisiblePiece>>,
) -> String {
    let mut visible = String::with_capacity(md.len());
    let mut push_seg = |s: usize, e: usize| {
        if e > s {
            if let Some(p) = pieces.as_mut() {
                p.push(VisiblePiece {
                    vis_start: visible.len(),
                    src_start: s,
                    len: e - s,
                });
            }
            visible.push_str(&md[s..e]);
        }
    };
    if hidden.is_empty() {
        push_seg(0, md.len());
        return visible;
    }
    hidden.sort_unstable_by_key(|r| (r.start, r.end));
    let mut cursor = 0usize;
    for r in hidden.iter() {
        let (s, e) = (r.start.min(md.len()), r.end.min(md.len()));
        if s > cursor {
            push_seg(cursor, s);
        }
        cursor = cursor.max(e);
    }
    push_seg(cursor, md.len());
    visible
}

pub(super) fn heading_level_u8(level: HeadingLevel) -> u8 {
    level as u8
}

pub(super) fn visit_inline_destinations(
    md: &str,
    include_images: bool,
    mut visit: impl FnMut(&str, &str),
) {
    let body = &md[frontmatter_end(md)..];
    let mut stack: Vec<(bool, String, Range<usize>)> = Vec::new();
    for (ev, range) in Parser::new_ext(body, options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::Link {
                link_type: LinkType::Inline,
                dest_url,
                ..
            }) => {
                stack.push((false, dest_url.into_string(), range));
            }
            Event::Start(Tag::Image {
                link_type: LinkType::Inline,
                dest_url,
                ..
            }) if include_images => {
                stack.push((true, dest_url.into_string(), range));
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                let is_img = matches!(ev, Event::End(TagEnd::Image));
                if stack
                    .last()
                    .is_some_and(|&(top_img, _, _)| top_img == is_img)
                {
                    let (_, dest, r) = stack.pop().unwrap();
                    let label = body
                        .get(r.start + 1 + usize::from(is_img)..r.end)
                        .and_then(|s| s.rsplit_once("]("))
                        .map_or("", |(l, _)| l);
                    visit(label, &dest);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulldown_cmark_code_blocks_emphasis_links_and_multiline_code() {
        let md = "1. Intro\n\n    ~~~js\n    callbacks[i](payload);\n    ~~~\n\n> ```rs\n> let x = 1;\n> ```\n";
        let blocks = code_block_ranges(md);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert!(blocks[0].is_fenced && blocks[0].fence_char == '~' && blocks[0].is_closed());
        assert!(blocks[0].is_nested_container(md));
        assert!(blocks[1].is_fenced && blocks[1].fence_char == '`' && blocks[1].is_closed());
        assert!(blocks[1].is_nested_container(md));

        let vis_md = "See ***bold_italic*** and \\*lit\\* and \\\\*esc* and `multi\nline` and [click](https://ex.com) [ref][r]\n\n[r]: https://r.example\n";
        let mut pieces = Vec::new();
        let vis = visible_text_with_pieces(vis_md, None, true, Some(&mut pieces));
        assert!(vis.contains("bold_italic"), "{vis:?}");
        assert!(vis.contains("*lit*"), "{vis:?}");
        assert!(vis.contains("\\esc"), "{vis:?}");
        assert!(vis.contains("multi\nline"), "{vis:?}");
        assert!(
            vis.contains("click") && !vis.contains("https://ex.com"),
            "{vis:?}"
        );
        assert!(
            vis.contains("ref") && !vis.contains("https://r.example"),
            "{vis:?}"
        );
        for p in &pieces {
            assert_eq!(
                &vis[p.vis_start..p.vis_start + p.len],
                &vis_md[p.src_start..p.src_start + p.len]
            );
        }

        let linked_img = "[![alt](https://img.ex/a.png)](https://link.ex/b)";
        let mut links_only = Vec::new();
        visit_inline_destinations(linked_img, false, |l, u| {
            links_only.push((l.to_string(), u.to_string()))
        });
        assert_eq!(links_only.len(), 1);
        assert_eq!(links_only[0].1, "https://link.ex/b");
        let mut with_imgs = Vec::new();
        visit_inline_destinations(linked_img, true, |l, u| {
            with_imgs.push((l.to_string(), u.to_string()))
        });
        assert_eq!(with_imgs.len(), 2);
    }
}
