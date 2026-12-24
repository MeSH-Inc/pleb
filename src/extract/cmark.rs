use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use pulldown_cmark::{
    BrokenLink, CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd,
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

pub(super) fn is_ignored_ref_def(
    md: &str,
    label: &str,
    dest: &str,
    has_title: bool,
    span: Range<usize>,
) -> bool {
    label.trim_start().starts_with('^') || is_bare_ref_def(md, dest, has_title, span)
}

pub(super) fn is_non_bare_ref_def(line: &str) -> bool {
    !collect_defined_ref_labels(line).is_empty()
}

pub(super) fn collect_defined_ref_labels(md: &str) -> HashSet<String> {
    let body = &md[frontmatter_end(md)..];
    let labels = Parser::new_ext(body, options())
        .reference_definitions()
        .iter()
        .filter(|(label, def)| {
            label.chars().count() <= 999
                && !is_ignored_ref_def(
                    body,
                    label,
                    &def.dest,
                    def.title.is_some(),
                    def.span.clone(),
                )
        })
        .map(|(label, _)| normalize_ref_label(label))
        .collect();
    labels
}

pub(super) enum WalkItem<'a> {
    Def(&'a str, &'a str, Option<&'a str>, Range<usize>),
    Ev(&'a str, Event<'a>, Range<usize>),
}

struct RefLinkCb<'a>(Option<&'a HashSet<String>>, Option<&'a HashSet<String>>);

impl<'i> pulldown_cmark::BrokenLinkCallback<'i> for RefLinkCb<'_> {
    fn handle_broken_link(&mut self, link: BrokenLink<'i>) -> Option<(CowStr<'i>, CowStr<'i>)> {
        let norm = normalize_ref_label(&link.reference);
        (self.0.is_some_and(|r| r.contains(&norm)) || self.1.is_some_and(|r| r.contains(&norm)))
            .then(|| ("".into(), "".into()))
    }
}

/// Walk `pulldown-cmark` events for `body` without exhausting `link_ref_expansion_limit`.
pub(super) fn walk_events(
    body: &str,
    extra_refs: Option<&HashSet<String>>,
    skip_bare: bool,
    on_item: &mut dyn FnMut(WalkItem<'_>),
) {
    let valid_def = |src: &str, label: &str, dest: &str, has_title: bool, span: Range<usize>| {
        if skip_bare {
            !is_ignored_ref_def(src, label, dest, has_title, span)
        } else {
            !label.trim_start().starts_with('^')
        }
    };
    let parser =
        Parser::new_with_broken_link_callback(body, options(), Some(RefLinkCb(extra_refs, None)));
    let mut max_cost = 0usize;
    let mut first_batch: Vec<(String, Range<usize>)> = Vec::new();
    for (label, def) in parser.reference_definitions().iter() {
        on_item(WalkItem::Def(
            label,
            &def.dest,
            def.title.as_deref(),
            def.span.clone(),
        ));
        if valid_def(
            body,
            label,
            &def.dest,
            def.title.is_some(),
            def.span.clone(),
        ) {
            max_cost = max_cost.max(def.dest.len() + def.title.as_deref().map_or(0, str::len));
            first_batch.push((normalize_ref_label(label), def.span.clone()));
        }
    }
    if (body.len() / 3).saturating_mul(max_cost) < body.len().max(100_000) {
        parser
            .into_offset_iter()
            .for_each(|(ev, r)| on_item(WalkItem::Ev(body, ev, r)));
        return;
    }
    drop(parser);
    let mut bytes = body.as_bytes().to_vec();
    let mut masked = HashSet::new();
    let mask_batch =
        |batch: Vec<(String, Range<usize>)>, bytes: &mut [u8], masked: &mut HashSet<String>| {
            for (norm, span) in batch {
                masked.insert(norm);
                bytes[span]
                    .iter_mut()
                    .filter(|b| !matches!(**b, b'\r' | b'\n'))
                    .for_each(|b| *b = b' ');
            }
        };
    if !first_batch.is_empty() {
        mask_batch(first_batch, &mut bytes, &mut masked);
        for _ in 1..4 {
            let Ok(cur) = std::str::from_utf8(&bytes) else {
                return;
            };
            let batch: Vec<(String, Range<usize>)> = Parser::new_ext(cur, options())
                .reference_definitions()
                .iter()
                .filter(|(l, d)| valid_def(cur, l, &d.dest, d.title.is_some(), d.span.clone()))
                .map(|(l, d)| {
                    on_item(WalkItem::Def(
                        l,
                        &d.dest,
                        d.title.as_deref(),
                        d.span.clone(),
                    ));
                    (normalize_ref_label(l), d.span.clone())
                })
                .collect();
            if batch.is_empty() {
                break;
            }
            mask_batch(batch, &mut bytes, &mut masked);
        }
    }
    if let Ok(scratch) = std::str::from_utf8(&bytes) {
        Parser::new_with_broken_link_callback(
            scratch,
            options(),
            Some(RefLinkCb(extra_refs, Some(&masked))),
        )
        .into_offset_iter()
        .for_each(|(ev, r)| on_item(WalkItem::Ev(scratch, ev, r)));
    }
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
        let best = body
            .lines()
            .filter_map(|line| {
                let rest = line.trim_start_matches(' ');
                let run = rest.bytes().take_while(|&b| b == ch as u8).count();
                (line.len() - rest.len() <= 3
                    && run > 0
                    && rest[run..]
                        .bytes()
                        .all(|b| matches!(b, b' ' | b'\t' | b'\r')))
                .then_some(run)
            })
            .max()
            .unwrap_or(0);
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

pub(super) fn line_start_at(s: &str, pos: usize) -> usize {
    s[..pos].rfind(['\n', '\r']).map_or(0, |n| n + 1)
}

pub(super) fn line_end_after(s: &str, pos: usize, limit: usize) -> usize {
    let slice = &s[pos..limit];
    let Some(rel) = slice.find(['\n', '\r']) else {
        return limit;
    };
    let end = pos + rel + 1;
    if s.as_bytes().get(pos + rel) == Some(&b'\r')
        && end < limit
        && s.as_bytes().get(end) == Some(&b'\n')
    {
        end + 1
    } else {
        end
    }
}

pub(super) fn code_block_ranges(md: &str) -> Vec<CodeBlockSpan> {
    code_block_ranges_inner(md, true)
}

pub(super) fn code_block_ranges_in_slice(md: &str) -> Vec<CodeBlockSpan> {
    code_block_ranges_inner(md, false)
}

fn code_block_ranges_inner(md: &str, allow_frontmatter: bool) -> Vec<CodeBlockSpan> {
    if !md.contains("```") && !md.contains("~~~") && !md.contains("    ") && !md.contains('\t') {
        return Vec::new();
    }
    let fm_end = if allow_frontmatter {
        frontmatter_end(md)
    } else {
        0
    };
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
                let open_line_start = line_start_at(md, abs.start);
                let (open_line_end, close_line_start, is_fenced, fence_char, fence_len, lang) =
                    if let CodeBlockKind::Fenced(lang) = kind {
                        let ole = line_end_after(md, abs.start, abs.end);
                        let open = md[abs.start..ole].trim_start_matches([' ', '\t', '>']);
                        let ch = if open.starts_with('~') { '~' } else { '`' };
                        let flen = open.bytes().take_while(|&b| b == ch as u8).count().max(3);
                        let trimmed_end =
                            ole + md[ole..abs.end].trim_end_matches(['\r', '\n']).len();
                        let cls = (trimmed_end > ole)
                            .then(|| {
                                let last = md[ole..trimmed_end]
                                    .rfind(['\n', '\r'])
                                    .map_or(ole, |n| ole + n + 1);
                                let rem =
                                    md[last..trimmed_end].trim_start_matches([' ', '\t', '>']);
                                let run = rem.bytes().take_while(|&b| b == ch as u8).count();
                                (last >= last_text_end
                                    && run >= flen
                                    && rem[run..].bytes().all(|b| matches!(b, b' ' | b'\t')))
                                .then_some(last)
                            })
                            .flatten()
                            .unwrap_or(abs.end);
                        (ole, cls, true, ch, flen, lang.into_string())
                    } else {
                        (open_line_start, abs.end, false, '\0', 0, String::new())
                    };
                out.push(CodeBlockSpan {
                    range: abs,
                    open_line_start,
                    open_line_end,
                    close_line_start,
                    is_fenced,
                    fence_char,
                    fence_len,
                    lang,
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
pub(super) fn html_comment_ranges(md: &str) -> Vec<Range<usize>> {
    if !md.contains("<!--") {
        return Vec::new();
    }
    let fm_end = frontmatter_end(md);
    let mut protected: Vec<Range<usize>> = Vec::new();
    let mut in_code = false;
    for (ev, r) in Parser::new_ext(&md[fm_end..], options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code = true;
                let s = line_start_at(md, fm_end + r.start);
                protected.push(s..(fm_end + r.end));
            }
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Code(_) if !in_code => protected.push((fm_end + r.start)..(fm_end + r.end)),
            _ => {}
        }
    }
    let mut comments = Vec::new();
    let (mut pos, mut p_idx) = (fm_end, 0usize);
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
        Cow::Borrowed(s)
    } else {
        Cow::Owned(emit_unmasked(s, &mut ranges.to_vec(), None))
    }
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
    let mut ignored_refs: HashSet<String> = HashSet::new();
    let (mut in_code, mut autolink_depth, mut prev_text_end) = (false, 0usize, fm_end);
    let mut link_stack: Vec<(bool, bool, Range<usize>, usize)> = Vec::new();

    walk_events(body, defined_refs, true, &mut |item| match item {
        WalkItem::Def(label, dest, title, span) => {
            if is_ignored_ref_def(body, label, dest, title.is_some(), span.clone()) {
                ignored_refs.insert(normalize_ref_label(label));
            } else if strip_emphasis {
                let mut e = fm_end + span.end;
                if bytes.get(e) == Some(&b'\r') {
                    e += 1;
                }
                if bytes.get(e) == Some(&b'\n') {
                    e += 1;
                }
                hidden.push((fm_end + span.start)..e);
            }
        }
        WalkItem::Ev(_, ev, range) => {
            let abs = (fm_end + range.start)..(fm_end + range.end);
            let bump =
                |end: usize, prev: &mut usize, stack: &mut [(bool, bool, Range<usize>, usize)]| {
                    *prev = (*prev).max(end);
                    if let Some(top) = stack.last_mut() {
                        top.3 = top.3.max(end);
                    }
                };
            match ev {
                Event::Start(Tag::CodeBlock(_)) => in_code = true,
                Event::End(TagEnd::CodeBlock) => {
                    in_code = false;
                    prev_text_end = prev_text_end.max(abs.end);
                }
                _ if in_code => {}
                Event::Start(Tag::Emphasis) if strip_emphasis && abs.len() >= 2 => {
                    hidden.extend([abs.start..abs.start + 1, abs.end - 1..abs.end]);
                }
                Event::Start(Tag::Strong) if strip_emphasis && abs.len() >= 4 => {
                    hidden.extend([abs.start..abs.start + 2, abs.end - 2..abs.end]);
                }
                Event::Code(_) => {
                    if let Some(cs) = decode_code_span(bytes, &abs) {
                        hidden.extend([cs.open_start..cs.inner_start, cs.inner_end..cs.close_end]);
                    }
                    bump(abs.end, &mut prev_text_end, &mut link_stack);
                }
                Event::Text(text) => {
                    let escaped = abs.start > prev_text_end
                        && bytes[abs.start - 1] == b'\\'
                        && bytes[abs.start].is_ascii_punctuation();
                    if escaped {
                        hidden.push(abs.start - 1..abs.start);
                    }
                    if text.len() < abs.len() && bytes[abs.start..abs.end].contains(&b'\\') {
                        let mut i = abs.start + usize::from(escaped);
                        while i + 1 < abs.end {
                            if bytes[i] == b'\\' && bytes[i + 1] == b'|' {
                                hidden.push(i..i + 1);
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                    }
                    bump(abs.end, &mut prev_text_end, &mut link_stack);
                }
                Event::Start(Tag::Link {
                    link_type: LinkType::Autolink | LinkType::Email,
                    ..
                }) => {
                    autolink_depth += 1;
                    bump(abs.end, &mut prev_text_end, &mut link_stack);
                }
                Event::End(TagEnd::Link) if autolink_depth > 0 => autolink_depth -= 1,
                Event::Start(
                    Tag::Link {
                        link_type, ref id, ..
                    }
                    | Tag::Image {
                        link_type, ref id, ..
                    },
                ) if strip_emphasis => {
                    let is_image = matches!(ev, Event::Start(Tag::Image { .. }));
                    let is_ignored = matches!(
                        link_type,
                        LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut
                    ) && ignored_refs.contains(&normalize_ref_label(id));
                    let after = abs.start
                        + 1
                        + usize::from(
                            is_image && bytes.get(abs.start..abs.start + 2) == Some(b"!["),
                        );
                    link_stack.push((
                        is_image,
                        is_ignored,
                        abs.start..effective_link_end(md, link_type, abs.end),
                        after,
                    ));
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    if let Some((is_image, is_ignored, link_range, last_inner_end)) =
                        link_stack.pop()
                    {
                        if !is_ignored {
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
                        bump(link_range.end, &mut prev_text_end, &mut link_stack);
                    }
                }
                Event::InlineHtml(_)
                | Event::SoftBreak
                | Event::HardBreak
                | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                    bump(abs.end, &mut prev_text_end, &mut link_stack);
                }
                _ => {}
            }
        }
    });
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

pub(super) fn visit_inline_destinations(
    md: &str,
    include_images: bool,
    mut visit: impl FnMut(&str, &str),
) {
    struct DestFrame {
        emit: bool,
        dest: String,
        label_start: usize,
        last_inner_end: usize,
        end: usize,
    }
    let body = &md[frontmatter_end(md)..];
    let bytes = body.as_bytes();
    let mut stack: Vec<DestFrame> = Vec::new();
    let bump = |end: usize, stack: &mut [DestFrame]| {
        if let Some(top) = stack.last_mut() {
            top.last_inner_end = top.last_inner_end.max(end);
        }
    };
    for (ev, range) in Parser::new_ext(body, options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::Link {
                link_type: LinkType::Autolink | LinkType::Email,
                ..
            }) => {
                bump(range.end, &mut stack);
                stack.push(DestFrame {
                    emit: false,
                    dest: String::new(),
                    label_start: range.start,
                    last_inner_end: range.end,
                    end: range.end,
                });
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                let label_start = (range.start + 1).min(range.end);
                stack.push(DestFrame {
                    emit: link_type == LinkType::Inline,
                    dest: if link_type == LinkType::Inline {
                        dest_url.into_string()
                    } else {
                        String::new()
                    },
                    label_start,
                    last_inner_end: label_start,
                    end: range.end,
                });
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                ..
            }) => {
                let is_img = bytes.get(range.start..range.start + 2) == Some(b"![");
                let label_start = (range.start + 1 + usize::from(is_img)).min(range.end);
                let emit = include_images && link_type == LinkType::Inline;
                stack.push(DestFrame {
                    emit,
                    dest: if emit {
                        dest_url.into_string()
                    } else {
                        String::new()
                    },
                    label_start,
                    last_inner_end: label_start,
                    end: range.end,
                });
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(frame) = stack.pop() {
                    if frame.emit {
                        let label = body
                            .get(frame.last_inner_end..frame.end)
                            .and_then(|s| s.find(']'))
                            .and_then(|rel| body.get(frame.label_start..frame.last_inner_end + rel))
                            .unwrap_or("");
                        visit(label, &frame.dest);
                    }
                    bump(frame.end, &mut stack);
                }
            }
            Event::Text(_)
            | Event::Code(_)
            | Event::InlineHtml(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                bump(range.end, &mut stack);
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

        let titled = r#"[Guide](/path "a](b")"#;
        let mut titled_links = Vec::new();
        visit_inline_destinations(titled, false, |l, u| {
            titled_links.push((l.to_string(), u.to_string()))
        });
        assert_eq!(
            titled_links,
            vec![("Guide".to_string(), "/path".to_string())]
        );
    }

    #[test]
    fn wave2_astra_p1_regressions() {
        use crate::extract::{extract_document, ExtractOptions, OutputFormat};
        use url::Url;

        let url = Url::parse("https://example.org/doc.md").unwrap();

        // P1-1: Widened standalone opener also widens closer (and inline `~~~` does not widen).
        let md1 = "~~~js\nlet x = '~~~';\n~~~\n\nAfter";
        let d1 = extract_document(
            md1,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: 6,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(d1.content.starts_with("~~~js\n"), "{}", d1.content);
        assert!(open_fence_at(&d1.content, d1.content.len()).is_none());
        let blocks1 = code_block_ranges(&d1.content);
        assert_eq!(blocks1.len(), 1);
        assert!(!d1.content[blocks1[0].range.clone()].contains("After"));

        // Literal `~~~` line exposed by mid-line offset widens both opener and closer to `~~~~`.
        let md1b = "~~~js\nfoo ~~~\n~~~\n\nAfter";
        let d1b = extract_document(
            md1b,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(d1b.content.starts_with("~~~~js\n"), "{}", d1b.content);
        assert!(d1b.content.contains("\n~~~~\n\nAfter"), "{}", d1b.content);
        assert!(open_fence_at(&d1b.content, d1b.content.len()).is_none());

        // P1-2: Rewritten closer preserves exact original next_offset and drops zero tail bytes.
        let md2 = format!(
            "> ~~~js\n> a~~~~~~~~~\n> ~~~\n\n0123456789abcdefghijklmnopqrstuvwxyz{}",
            "B".repeat(55)
        );
        let p1 = extract_document(
            &md2,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: 10,
                max_bytes: Some(60),
                ..Default::default()
            },
        )
        .unwrap();
        let next = p1.next_offset.expect("should paginate");
        let p2 = extract_document(
            &md2,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: next,
                ..Default::default()
            },
        )
        .unwrap();
        let tail_start = md2.find("0123456789").unwrap();
        let p1_tail = p1.content.split("\n\n").nth(1).unwrap_or("");
        let p1_tail = p1_tail.trim_end_matches("[... truncated]").trim_end();
        let combined = format!("{p1_tail}{}", p2.content);
        assert!(
            combined.starts_with(&md2[tail_start..tail_start + 36]),
            "next={next} p1={:?} p2={:?}",
            p1.content,
            p2.content
        );

        // P1-3: Container-terminated unclosed fence inserts synthetic closer before trailing prose.
        let md3 = "> ~~~\n> first\n\nTail paragraph";
        let d3 = extract_document(
            md3,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                offset: 8,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            open_fence_at(&d3.content, d3.content.len()).is_none(),
            "{}",
            d3.content
        );
        let blocks3 = code_block_ranges(&d3.content);
        assert_eq!(blocks3.len(), 1, "{blocks3:?}");
        assert!(!d3.content[blocks3[0].range.clone()].contains("Tail paragraph"));
        assert!(d3.content.contains("Tail paragraph"));

        // P1-4: Escaped backslash before punctuation (`x\\.exe` -> `x\.exe`), while GFM `\|` works.
        let md4 = "Use x\\\\.exe instead\n\n| a | b |\n| --- | --- |\n| x \\| y | z |";
        let hit_bs = extract_document(
            md4,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some(r"x\.exe".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hit_bs.find_result.as_ref().unwrap().total_matches, 1);
        let miss_bs = extract_document(
            md4,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("x.exe".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(miss_bs.find_result.as_ref().unwrap().total_matches, 0);
        assert!(miss_bs.find_result.as_ref().unwrap().certified_absent);
        let hit_pipe = extract_document(
            md4,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("x | y".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(hit_pipe.find_result.as_ref().unwrap().total_matches, 1);

        // P1-5: Reference link expansion beyond pulldown-cmark's default fuel limit.
        let long_url = format!("https://example.org/{}", "a".repeat(1000));
        let md5 = format!(
            "[r]: {long_url}\n\n{}Read [final][r] now",
            "[ok][r] ".repeat(105)
        );
        let d5_find = extract_document(
            &md5,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("final now".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(d5_find.find_result.as_ref().unwrap().total_matches, 1);
        let d5_nolinks = extract_document(
            &md5,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                include_links: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            d5_nolinks.content.contains("Read final now"),
            "{}",
            d5_nolinks.content
        );
        let d5_text = extract_document(
            &md5,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            d5_text.content.contains("Read final now"),
            "{}",
            d5_text.content
        );

        // P1-6: Caret-prefixed footnote definitions preserved verbatim and searchable.
        let md6 = "Read [^1].\n\n[^1]: SecretVersion";
        let d6 =
            extract_document(md6, &url, Some("text/markdown"), &ExtractOptions::default()).unwrap();
        assert!(d6.content.contains("[^1]: SecretVersion"), "{}", d6.content);
        assert!(!d6.content.contains("https://example.org/SecretVersion"));
        for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
            let f6 = extract_document(
                md6,
                &url,
                Some("text/markdown"),
                &ExtractOptions {
                    format: fmt,
                    find: Some("SecretVersion".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(f6.find_result.as_ref().unwrap().total_matches, 1);
        }

        // P1-7: Autolink nested inside linked image does not pop enclosing rewrite frame.
        let md7 = "Read [![<https://a.test>](pic.jpg)](target)";
        let d7 = extract_document(
            md7,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                include_images: false,
                include_links: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(d7.content, "Read");
        let mut seen = Vec::new();
        visit_inline_destinations("[<https://a.test>](target)", false, |_, u| {
            seen.push(u.to_string())
        });
        assert_eq!(seen, vec!["target"]);

        // P1-8: Skip-link removal does not touch `<pre>` HTML blocks or multiline inline code.
        let md8 = "<pre>\n[Skip to specialCode](#test)\n</pre>\n\n[Skip to content](#main)\n\nBody";
        let d8 = extract_document(
            md8,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                find: Some("specialCode".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(d8.find_result.as_ref().unwrap().total_matches, 1);
        let d8_plain =
            extract_document(md8, &url, Some("text/markdown"), &ExtractOptions::default()).unwrap();
        assert!(d8_plain.content.contains("[Skip to specialCode](#test)"));
        assert!(!d8_plain.content.contains("[Skip to content](#main)"));

        // P1-9: Bare reference definition retained in `--format text`.
        let md9 = "Summary\n\n[status]: PENDING";
        let d9 = extract_document(
            md9,
            &url,
            Some("text/markdown"),
            &ExtractOptions {
                format: OutputFormat::Text,
                find: Some("PENDING".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(d9.find_result.as_ref().unwrap().total_matches, 1);

        // P1-10 & P1-11: Linear scaling on commented headings and consecutive JSON-LD blocks.
        let md10 = "## x <!-- note -->\n\n".repeat(1500);
        let headings: Vec<_> = super::super::focus::heading_boundaries(&md10).collect();
        assert_eq!(headings.len(), 1500);

        let md11 = format!(
            "`open\n{}close`",
            "<script type=\"application/ld+json\">{\"a\":1}</script>\n".repeat(400)
        );
        let d11 = extract_document(
            &md11,
            &url,
            Some("text/markdown"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(d11.content.contains("application/ld+json"));
    }
}
