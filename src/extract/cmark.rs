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
    !has_title
        && !dest.contains(['/', '.', '#', '?', ':'])
        && !md
            .get(span)
            .and_then(|s| s.split_once(':'))
            .map_or("", |(_, r)| r.trim_start())
            .starts_with('<')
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

pub(super) fn is_ref_link(lt: LinkType) -> bool {
    matches!(
        lt,
        LinkType::Reference
            | LinkType::Collapsed
            | LinkType::Shortcut
            | LinkType::ReferenceUnknown
            | LinkType::CollapsedUnknown
            | LinkType::ShortcutUnknown
    )
}

pub(super) fn collect_defined_ref_labels(md: &str) -> HashSet<String> {
    let body = &md[frontmatter_end(md)..];
    Parser::new_ext(body, options())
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
        .collect()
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
    let collect = |src: &str, p: &Parser<'_, RefLinkCb<'_>>, f: &mut dyn FnMut(WalkItem<'_>)| {
        let (mut max_cost, mut batch) = (0usize, Vec::new());
        for (l, d) in p.reference_definitions().iter() {
            f(WalkItem::Def(
                l,
                &d.dest,
                d.title.as_deref(),
                d.span.clone(),
            ));
            let keep = !l.trim_start().starts_with('^')
                && (!skip_bare
                    || !is_bare_ref_def(src, &d.dest, d.title.is_some(), d.span.clone()));
            if keep {
                max_cost = max_cost.max(d.dest.len() + d.title.as_deref().map_or(0, str::len));
                batch.push((normalize_ref_label(l), d.span.clone()));
            }
        }
        (max_cost, batch)
    };
    let parser =
        Parser::new_with_broken_link_callback(body, options(), Some(RefLinkCb(extra_refs, None)));
    let (max_cost, mut batch) = collect(body, &parser, on_item);
    if (body.len() / 3).saturating_mul(max_cost) < body.len().max(100_000) {
        parser
            .into_offset_iter()
            .for_each(|(ev, r)| on_item(WalkItem::Ev(body, ev, r)));
        return;
    }
    drop(parser);
    let (mut bytes, mut masked) = (body.as_bytes().to_vec(), HashSet::new());
    for pass in 0..4 {
        if batch.is_empty() {
            break;
        }
        for (norm, span) in batch.drain(..) {
            masked.insert(norm);
            bytes[span]
                .iter_mut()
                .filter(|b| !matches!(**b, b'\r' | b'\n'))
                .for_each(|b| *b = b' ');
        }
        if pass == 3 {
            break;
        }
        let Ok(cur) = std::str::from_utf8(&bytes) else {
            return;
        };
        let p = Parser::new_with_broken_link_callback(cur, options(), None::<RefLinkCb<'_>>);
        batch = collect(cur, &p, on_item).1;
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

pub(super) fn expand_trailing_eol(bytes: &[u8], mut end: usize) -> usize {
    if bytes.get(end) == Some(&b'\r') {
        end += 1;
    }
    if bytes.get(end) == Some(&b'\n') {
        end += 1;
    }
    end
}

pub(super) fn link_label_start(bytes: &[u8], start: usize, is_image: bool) -> usize {
    start + 1 + usize::from(is_image && bytes.get(start..start + 2) == Some(b"!["))
}

fn fence_run_len(rest: &str, ch: u8, allow_cr: bool) -> Option<usize> {
    let run = rest.bytes().take_while(|&b| b == ch).count();
    let tail = rest[run..]
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t') || (allow_cr && b == b'\r'));
    (run > 0 && tail).then_some(run)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FenceLine {
    Outside,
    Opening,
    Inside,
    Closing,
}

/// Lightweight line-by-line top-level fence tracker for streaming callers (`pdf_engine`, prefix checks).
#[derive(Clone, Default)]
pub(crate) struct FenceTracker {
    open: Option<(char, usize)>,
}

impl FenceTracker {
    pub(crate) fn step(&mut self, line: &str) -> FenceLine {
        let rest = line.trim_start_matches(' ');
        if line.len() - rest.len() > 3 || rest.starts_with('\t') {
            return if self.open.is_some() {
                FenceLine::Inside
            } else {
                FenceLine::Outside
            };
        }
        match (self.open, rest.as_bytes().first().copied()) {
            (Some((ch, min)), _) => {
                if fence_run_len(rest, ch as u8, false).is_some_and(|r| r >= min) {
                    self.open = None;
                    FenceLine::Closing
                } else {
                    FenceLine::Inside
                }
            }
            (None, Some(first @ (b'`' | b'~'))) => {
                let run = rest.bytes().take_while(|&b| b == first).count();
                if run < 3 || (first == b'`' && rest[run..].contains('`')) {
                    FenceLine::Outside
                } else {
                    self.open = Some((first as char, run));
                    FenceLine::Opening
                }
            }
            (None, _) => FenceLine::Outside,
        }
    }

    pub(crate) fn closing_fence(&self) -> Option<String> {
        self.open.map(|(ch, len)| ch.to_string().repeat(len))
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
        let s = &md[self.open_line_start..self.open_line_end];
        &s[..s.find(self.fence_char).unwrap_or(0)]
    }

    pub(crate) fn is_nested_container(&self, md: &str) -> bool {
        let p = self.open_prefix(md);
        p.len() >= 4 || p.bytes().any(|b| b != b' ')
    }

    pub(crate) fn standalone_fence_delim(&self, body: &str) -> String {
        let ch = if self.fence_char == '~' { '~' } else { '`' };
        let best = body
            .lines()
            .filter_map(|line| {
                let rest = line.trim_start_matches(' ');
                (line.len() - rest.len() <= 3)
                    .then(|| fence_run_len(rest, ch as u8, true))
                    .flatten()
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
            .map(|c| if matches!(c, '>' | '\t') { c } else { ' ' })
            .collect();
        format!("{prefix}{}", self.closing_line())
    }
}

pub(super) fn line_start_at(s: &str, pos: usize) -> usize {
    s[..pos].rfind(['\n', '\r']).map_or(0, |n| n + 1)
}

pub(super) fn line_end_after(s: &str, pos: usize, limit: usize) -> usize {
    let Some(rel) = s[pos..limit].find(['\n', '\r']) else {
        return limit;
    };
    let end = pos + rel + 1;
    if s.as_bytes().get(pos + rel) == Some(&b'\r')
        && s.as_bytes().get(end) == Some(&b'\n')
        && end < limit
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
                let s = fm_end + range.start;
                active = Some((s..(fm_end + range.end), kind, s));
            }
            Event::Text(_) => {
                if let Some((_, _, last_end)) = active.as_mut() {
                    *last_end = (*last_end).max(fm_end + range.end);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                let Some((abs, kind, last_end)) = active.take() else {
                    continue;
                };
                let open_line_start = line_start_at(md, abs.start);
                let (open_line_end, close_line_start, is_fenced, fence_char, fence_len, lang) =
                    match kind {
                        CodeBlockKind::Fenced(lang) => {
                            let ole = line_end_after(md, abs.start, abs.end);
                            let open = md[abs.start..ole].trim_start_matches([' ', '\t', '>']);
                            let ch = if open.starts_with('~') { '~' } else { '`' };
                            let flen = open.bytes().take_while(|&b| b == ch as u8).count().max(3);
                            let tend = ole + md[ole..abs.end].trim_end_matches(['\r', '\n']).len();
                            let cls = (tend > ole)
                                .then(|| {
                                    let last = md[ole..tend]
                                        .rfind(['\n', '\r'])
                                        .map_or(ole, |n| ole + n + 1);
                                    let rem = md[last..tend].trim_start_matches([' ', '\t', '>']);
                                    let ok = last >= last_end
                                        && fence_run_len(rem, ch as u8, false)
                                            .is_some_and(|r| r >= flen);
                                    ok.then_some(last)
                                })
                                .flatten()
                                .unwrap_or(abs.end);
                            (ole, cls, true, ch, flen, lang.into_string())
                        }
                        CodeBlockKind::Indented => {
                            (open_line_start, abs.end, false, '\0', 0, String::new())
                        }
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
    let find = |s: &str, closed_ok: bool| {
        code_block_ranges(s).into_iter().find(|b| {
            b.is_fenced
                && b.open_line_start < cut
                && ((closed_ok && cut <= b.close_line_start)
                    || (!b.is_closed() && cut <= b.range.end))
        })
    };
    (cut < md.len())
        .then(|| find(md, true))
        .flatten()
        .or_else(|| find(&md[..cut], false))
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
    let (fm_end, mut protected, mut in_code) = (frontmatter_end(md), Vec::new(), false);
    for (ev, r) in Parser::new_ext(&md[fm_end..], options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code = true;
                protected.push(line_start_at(md, fm_end + r.start)..(fm_end + r.end));
            }
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Code(_) if !in_code => protected.push((fm_end + r.start)..(fm_end + r.end)),
            _ => {}
        }
    }
    let (mut out, mut pos, mut pi) = (Vec::new(), fm_end, 0usize);
    while let Some(rel) = md[pos..].find("<!--") {
        let open = pos + rel;
        while protected.get(pi).is_some_and(|p| p.end <= open) {
            pi += 1;
        }
        if let Some(p) = protected
            .get(pi)
            .filter(|p| open >= p.start && open < p.end)
        {
            pos = p.end;
            continue;
        }
        pos = md[open + 4..]
            .find("-->")
            .map_or(md.len(), |n| open + 7 + n);
        out.push(open..pos);
    }
    out
}

pub(super) fn strip_ranges<'a>(s: &'a str, ranges: &[Range<usize>]) -> Cow<'a, str> {
    if ranges.is_empty() {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(emit_unmasked(s, &mut ranges.to_vec(), None))
    }
}

pub(super) fn link_tag<'a>(ev: &'a Event<'a>) -> Option<(bool, LinkType, &'a str, &'a str)> {
    match ev {
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            id,
            ..
        }) => Some((false, *link_type, dest_url, id)),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            id,
            ..
        }) => Some((true, *link_type, dest_url, id)),
        _ => None,
    }
}

pub(super) struct LinkFrame<T> {
    pub is_image: bool,
    pub range: Range<usize>,
    pub label_start: usize,
    pub last_inner_end: usize,
    pub extra: T,
}

impl<T> LinkFrame<T> {
    pub fn close_bracket(&self, md: &str) -> Option<usize> {
        md.get(self.last_inner_end..self.range.end)?
            .find(']')
            .map(|n| self.last_inner_end + n)
    }
}

pub(super) struct LinkStack<T> {
    in_code: bool,
    autolink_depth: usize,
    pub frames: Vec<LinkFrame<T>>,
}

impl<T> LinkStack<T> {
    pub fn new() -> Self {
        Self {
            in_code: false,
            autolink_depth: 0,
            frames: Vec::new(),
        }
    }

    pub fn bump(&mut self, end: usize) {
        if let Some(top) = self.frames.last_mut() {
            top.last_inner_end = top.last_inner_end.max(end);
        }
    }

    /// Returns `Some(is_autolink)` if `ev` was skipped/consumed as code, autolink, or inner bump.
    pub fn ctrl(&mut self, ev: &Event<'_>, end: usize) -> Option<bool> {
        match ev {
            Event::Start(Tag::CodeBlock(_)) => {
                self.in_code = true;
                Some(false)
            }
            Event::End(TagEnd::CodeBlock) => {
                self.in_code = false;
                Some(true)
            }
            _ if self.in_code => Some(false),
            Event::Start(Tag::Link {
                link_type: LinkType::Autolink | LinkType::Email,
                ..
            }) => {
                self.autolink_depth += 1;
                self.bump(end);
                Some(true)
            }
            Event::End(TagEnd::Link) if self.autolink_depth > 0 => {
                self.autolink_depth -= 1;
                Some(false)
            }
            Event::InlineHtml(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                self.bump(end);
                Some(true)
            }
            _ => None,
        }
    }

    pub fn push(&mut self, md: &str, is_image: bool, lt: LinkType, range: Range<usize>, extra: T) {
        let label_start = link_label_start(md.as_bytes(), range.start, is_image).min(range.end);
        let range = range.start..effective_link_end(md, lt, range.end);
        self.frames.push(LinkFrame {
            is_image,
            range,
            label_start,
            last_inner_end: label_start,
            extra,
        });
    }

    pub fn pop_matching(&mut self, want_image: bool) -> Option<LinkFrame<T>> {
        self.frames
            .last()
            .is_some_and(|f| f.is_image == want_image)
            .then(|| self.frames.pop().unwrap())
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
    let (body, bytes) = (&md[fm_end..], md.as_bytes());
    let (mut hidden, mut ignored_refs, mut prev_end) = (Vec::new(), HashSet::new(), fm_end);
    let mut ls: LinkStack<bool> = LinkStack::new();

    walk_events(body, defined_refs, true, &mut |item| match item {
        WalkItem::Def(label, dest, title, span) => {
            if is_ignored_ref_def(body, label, dest, title.is_some(), span.clone()) {
                ignored_refs.insert(normalize_ref_label(label));
            } else if strip_emphasis {
                hidden.push((fm_end + span.start)..expand_trailing_eol(bytes, fm_end + span.end));
            }
        }
        WalkItem::Ev(_, ev, range) => {
            let abs = (fm_end + range.start)..(fm_end + range.end);
            if let Some(bumped) = ls.ctrl(&ev, abs.end) {
                if bumped {
                    prev_end = prev_end.max(abs.end);
                }
                return;
            }
            if let Some((is_img, lt, _, id)) = link_tag(&ev) {
                if strip_emphasis {
                    let ign = is_ref_link(lt) && ignored_refs.contains(&normalize_ref_label(id));
                    ls.push(md, is_img, lt, abs, ign);
                }
                return;
            }
            match ev {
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
                    prev_end = prev_end.max(abs.end);
                    ls.bump(abs.end);
                }
                Event::Text(text) => {
                    let esc = abs.start > prev_end
                        && bytes[abs.start - 1] == b'\\'
                        && bytes[abs.start].is_ascii_punctuation();
                    if esc {
                        hidden.push(abs.start - 1..abs.start);
                    }
                    if text.len() < abs.len() && bytes[abs.start..abs.end].contains(&b'\\') {
                        let mut i = abs.start + usize::from(esc);
                        while i + 1 < abs.end {
                            if bytes[i] == b'\\' && bytes[i + 1] == b'|' {
                                hidden.push(i..i + 1);
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                    }
                    prev_end = prev_end.max(abs.end);
                    ls.bump(abs.end);
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    if let Some(f) = ls.pop_matching(matches!(ev, Event::End(TagEnd::Image))) {
                        if !f.extra {
                            let open = f.label_start.saturating_sub(1);
                            if open < f.range.end && bytes[open] == b'[' {
                                hidden.push(open..open + 1);
                            }
                            if let Some(c) = f.close_bracket(md) {
                                hidden.push(c..f.range.end);
                            }
                        }
                        prev_end = prev_end.max(f.range.end);
                        ls.bump(f.range.end);
                    }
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
    let mut vis = String::with_capacity(md.len());
    let mut push = |s: usize, e: usize| {
        if e > s {
            if let Some(p) = pieces.as_mut() {
                p.push(VisiblePiece {
                    vis_start: vis.len(),
                    src_start: s,
                    len: e - s,
                });
            }
            vis.push_str(&md[s..e]);
        }
    };
    if hidden.is_empty() {
        push(0, md.len());
        return vis;
    }
    hidden.sort_unstable_by_key(|r| (r.start, r.end));
    let mut cur = 0usize;
    for r in hidden.iter() {
        let (s, e) = (r.start.min(md.len()), r.end.min(md.len()));
        if s > cur {
            push(cur, s);
        }
        cur = cur.max(e);
    }
    push(cur, md.len());
    vis
}

pub(super) fn visit_inline_destinations(
    md: &str,
    include_images: bool,
    mut visit: impl FnMut(&str, &str),
) {
    let body = &md[frontmatter_end(md)..];
    let mut ls: LinkStack<Option<String>> = LinkStack::new();
    walk_events(body, None, false, &mut |item| {
        let WalkItem::Ev(_, ev, range) = item else {
            return;
        };
        if ls.ctrl(&ev, range.end).is_some() {
            return;
        }
        if let Some((is_img, lt, dest, _)) = link_tag(&ev) {
            let keep =
                (lt == LinkType::Inline && (!is_img || include_images)).then(|| dest.to_string());
            ls.push(body, is_img, lt, range, keep);
        } else if matches!(ev, Event::End(TagEnd::Link | TagEnd::Image)) {
            if let Some(f) = ls.pop_matching(matches!(ev, Event::End(TagEnd::Image))) {
                if let Some(ref d) = f.extra {
                    let lbl = f
                        .close_bracket(body)
                        .and_then(|c| body.get(f.label_start..c))
                        .unwrap_or("");
                    visit(lbl, d);
                }
                ls.bump(f.range.end);
            }
        } else if matches!(ev, Event::Text(_) | Event::Code(_)) {
            ls.bump(range.end);
        }
    });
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
