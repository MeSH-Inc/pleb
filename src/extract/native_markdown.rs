use anyhow::Result;
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use unicase::UniCase;
use url::Url;

use super::cmark::{self, code_block_ranges};
use super::focus::heading_boundaries;
use super::markdown::{compact_markdown, format_destination};
use super::url::{resolve_and_clean_url, ResolvedUrl};
use super::{
    floor_char_boundary, starts_with_title_heading, ExtractOptions, ExtractedDocument,
    ExtractionScope, OutputFormat,
};

const MAX_FRONTMATTER_BYTES: usize = 4096;

pub fn is_markdown_mime(mime: Option<&str>) -> bool {
    matches!(mime, Some("text/markdown" | "text/x-markdown"))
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
    let preserve_frontmatter = options.scope == ExtractionScope::Full && frontmatter.is_some();

    let (frontmatter_prefix, markdown_body) = match &frontmatter {
        Some(fm) if preserve_frontmatter => (&body[..fm.end_offset], &body[fm.end_offset..]),
        Some(fm) => ("", body[fm.end_offset..].trim_start_matches(['\r', '\n'])),
        None => ("", body),
    };

    let cleaned = if options.scope == ExtractionScope::Full {
        Cow::Borrowed(markdown_body)
    } else {
        strip_json_ld(markdown_body)
    };
    let markdown_body = cleaned.as_ref();
    let frontmatter_title = frontmatter.as_ref().and_then(|fm| fm.title.clone());
    let first_h1 = first_markdown_h1(markdown_body);
    let title = frontmatter_title.clone().or_else(|| first_h1.clone());

    let rewritten_body = rewrite_markdown_links(
        markdown_body,
        link_base_url,
        image_base_url,
        options.include_images,
        options.include_links,
        options.scope != ExtractionScope::Full,
    );

    let content = match options.format {
        OutputFormat::Markdown => {
            let compacted_body = compact_markdown(&rewritten_body);
            if preserve_frontmatter {
                if compacted_body.is_empty() {
                    frontmatter_prefix.trim_end().to_string()
                } else {
                    format!(
                        "{}\n\n{}",
                        frontmatter_prefix.trim_end_matches(['\r', '\n']),
                        compacted_body
                    )
                }
            } else {
                let trimmed = compacted_body.trim_end();
                let has_matching_h1 = |t: &str| {
                    starts_with_title_heading(trimmed, t)
                        || first_h1
                            .as_deref()
                            .is_some_and(|h| h.trim().eq_ignore_ascii_case(t.trim()))
                };
                match &frontmatter_title {
                    Some(t) if !has_matching_h1(t) => {
                        let escaped = super::escape_md_link_brackets(t);
                        if trimmed.is_empty() {
                            format!("# {escaped}")
                        } else {
                            format!("# {escaped}\n\n{trimmed}")
                        }
                    }
                    _ => trimmed.to_string(),
                }
            }
        }
        OutputFormat::Text => {
            let plain_body = markdown_to_plain_text(&rewritten_body);
            if preserve_frontmatter {
                let fm = frontmatter_prefix.trim_end_matches(['\r', '\n']);
                if plain_body.is_empty() {
                    fm.to_string()
                } else {
                    format!("{fm}\n\n{plain_body}")
                }
            } else {
                plain_body
            }
        }
        OutputFormat::Html => unreachable!(),
    };
    let mut doc = ExtractedDocument::plain(title, content, false);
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
    if !language.trim().eq_ignore_ascii_case("json")
        || prefix.trim().is_empty()
        || prefix.trim_end().ends_with(':')
        || prefix
            .trim_end()
            .lines()
            .next_back()
            .and_then(|line| super::markdown::split_atx_heading(line.trim_start()))
            .is_some_and(|(_, _, heading)| {
                heading.split(|c: char| !c.is_alphanumeric()).any(|word| {
                    matches!(
                        word.to_ascii_lowercase().as_str(),
                        "example" | "examples" | "tutorial"
                    )
                })
            })
        || !json.trim_start().starts_with('{')
    {
        return md;
    }
    let Ok(schema) = serde_json::from_str::<Schema>(json) else {
        return md;
    };
    if schema.kind.trim().is_empty()
        || !matches!(
            schema.context.trim_end_matches('/'),
            "https://schema.org" | "http://schema.org"
        )
    {
        return md;
    }
    // Verify the final ```json block is a genuine standalone top-level fenced code block
    // (not inside a longer fence, HTML block, or comment).
    let expected_start = prefix.len() + 1;
    let is_standalone = code_block_ranges(md).last().is_some_and(|span| {
        span.is_fenced
            && span.is_closed()
            && !span.is_nested_container(md)
            && span.open_line_start == expected_start
    });
    if is_standalone {
        prefix.trim_end()
    } else {
        md
    }
}

// Remove only complete top-level raw HTML `<script type="application/ld+json">` blocks.
fn strip_json_ld(md: &str) -> Cow<'_, str> {
    if find_ascii_ci(md.as_bytes(), b"<script").is_none() {
        return Cow::Borrowed(md);
    }
    let mut strip: Vec<Range<usize>> = Vec::new();
    let mut container_depth = 0usize;
    let mut html_block: Option<Range<usize>> = None;
    let mut backticks = MultilineBacktickScanner::new(md);
    for (ev, range) in Parser::new_ext(md, cmark::options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::BlockQuote(_) | Tag::List(_) | Tag::Item) => container_depth += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item) => {
                container_depth = container_depth.saturating_sub(1);
            }
            Event::Start(Tag::HtmlBlock) if container_depth == 0 => html_block = Some(range),
            Event::End(TagEnd::HtmlBlock) => {
                let Some(block_range) = html_block.take() else {
                    continue;
                };
                let slice = &md[block_range.start..block_range.end];
                let tag = slice.trim_start_matches(' ');
                if slice.len() - tag.len() > 3
                    || !tag
                        .get(..7)
                        .is_some_and(|s| s.eq_ignore_ascii_case("<script"))
                    || !tag.as_bytes().get(7).is_some_and(u8::is_ascii_whitespace)
                {
                    continue;
                }
                let Some(open_end) = tag.bytes().take(2048).position(|b| b == b'>') else {
                    continue;
                };
                let fragment = super::html_tree::Html::parse_fragment(&tag[..=open_end]);
                let is_ld_json = fragment.root_element().child_elements().any(|e| {
                    e.value().as_element().is_some_and(|el| {
                        el.name() == "script"
                            && el.attr("type").is_some_and(|t| {
                                t.trim().eq_ignore_ascii_case("application/ld+json")
                            })
                    })
                });
                if !is_ld_json {
                    continue;
                }
                let rest = &tag[open_end + 1..];
                let Some(close) = find_ascii_ci(rest.as_bytes(), b"</script>") else {
                    continue;
                };
                let inner = &rest[..close];
                let has_ambiguous_boundary = find_ascii_ci(inner.as_bytes(), b"<script").is_some()
                    || inner.lines().any(|l| {
                        let t = l.trim_start_matches(' ');
                        l.len() - t.len() <= 3 && (t.starts_with("```") || t.starts_with("~~~"))
                    })
                    || backticks.contains(&block_range);
                if !has_ambiguous_boundary && rest[close + 9..].trim().is_empty() {
                    strip.push(block_range);
                }
            }
            _ => {}
        }
    }
    cmark::strip_ranges(md, &strip)
}

struct MultilineBacktickScanner<'a> {
    md: &'a str,
    chunk_end: usize,
    scan_pos: usize,
    open_run: Option<usize>,
    last_run_pos: HashMap<usize, usize>,
}

impl<'a> MultilineBacktickScanner<'a> {
    fn new(md: &'a str) -> Self {
        Self {
            md,
            chunk_end: 0,
            scan_pos: 0,
            open_run: None,
            last_run_pos: HashMap::new(),
        }
    }

    fn contains(&mut self, block_range: &Range<usize>) -> bool {
        let bytes = self.md.as_bytes();
        if block_range.start >= self.chunk_end {
            let start = self.md[..block_range.start]
                .rfind("\n\n")
                .map_or(0, |i| i + 2);
            self.chunk_end = block_range.end
                + self.md[block_range.end..]
                    .find("\n\n")
                    .unwrap_or(self.md.len() - block_range.end);
            self.scan_pos = start;
            self.open_run = None;
            self.last_run_pos.clear();
            if self.md[start..self.chunk_end].contains('`') {
                let mut j = start;
                while j < self.chunk_end {
                    let run = bytes[j..self.chunk_end]
                        .iter()
                        .take_while(|&&b| b == b'`')
                        .count();
                    if run > 0 {
                        self.last_run_pos.insert(run, j);
                        j += run;
                    } else {
                        j += 1;
                    }
                }
            }
        }
        if self.last_run_pos.is_empty() {
            return false;
        }
        let mut i = self.scan_pos;
        while i < block_range.start {
            if bytes[i] == b'\n' && bytes.get(i + 1) == Some(&b'\n') {
                self.open_run = None;
                i += 2;
            } else if bytes[i] == b'\\' && self.open_run.is_none() {
                i = (i + 2).min(block_range.start);
            } else if bytes[i] == b'`' {
                let run = bytes[i..block_range.start]
                    .iter()
                    .take_while(|&&b| b == b'`')
                    .count();
                self.open_run = if self.open_run == Some(run) {
                    None
                } else {
                    self.open_run.or(Some(run))
                };
                i += run;
            } else {
                i += 1;
            }
        }
        self.scan_pos = block_range.start;
        self.open_run.is_some_and(|t| {
            self.last_run_pos
                .get(&t)
                .is_some_and(|&p| p >= block_range.end)
        })
    }
}

pub(super) struct Frontmatter {
    title: Option<String>,
    pub(super) end_offset: usize,
}

/// Parse leading YAML frontmatter strictly at byte 0 (`---\n...\n---` or `---\r\n...\r\n---`),
/// capped to the first 4 KiB so mid-document `---` horizontal rules are never misclassified.
pub(super) fn parse_leading_frontmatter(body: &str) -> Option<Frontmatter> {
    let content_start = if body.starts_with("---\n") {
        4
    } else if body.starts_with("---\r\n") {
        5
    } else {
        return None;
    };

    let cap = floor_char_boundary(body, MAX_FRONTMATTER_BYTES);
    if content_start > cap {
        return None;
    }

    let search_slice = &body[content_start..cap];
    let mut offset = content_start;
    let mut close_start = None;
    let mut end_offset = None;

    for raw_line in search_slice.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.trim_end_matches([' ', '\t']) == "---" {
            close_start = Some(offset);
            end_offset = Some(offset + raw_line.len());
            break;
        }
        offset += raw_line.len();
    }

    let close_start = close_start?;
    let end_offset = end_offset?;
    let yaml_block = &body[content_start..close_start];
    let first_entry = yaml_block
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    if !first_entry.starts_with(['{', '['])
        && !first_entry.starts_with("- ")
        && !first_entry.split_once(':').is_some_and(|(key, value)| {
            !key.is_empty() && (value.is_empty() || value.starts_with([' ', '\t']))
        })
    {
        return None;
    }
    let title = yaml_scalar(yaml_block, &["title"]);

    Some(Frontmatter { title, end_offset })
}

fn yaml_scalar(yaml: &str, keys: &[&str]) -> Option<String> {
    for raw_line in yaml.lines() {
        if raw_line.starts_with([' ', '\t']) {
            continue;
        }
        let Some((key, rest)) = raw_line.split_once(':') else {
            continue;
        };
        if !keys.iter().any(|k| key.trim().eq_ignore_ascii_case(k)) {
            continue;
        }
        let val = rest.trim();
        if val.is_empty() || val == "|" || val == ">" {
            continue;
        }
        let unquoted = unquote_yaml_scalar(val);
        let trimmed = unquoted.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn unquote_yaml_scalar(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    match next {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                } else {
                    out.push('\\');
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        return val[1..val.len() - 1].replace("''", "'");
    }
    val.to_string()
}

fn first_markdown_h1(md: &str) -> Option<String> {
    let markdown_title =
        heading_boundaries(md).find(|heading| heading.level == 1 && !heading.label.is_empty());
    let before_title = markdown_title
        .as_ref()
        .map_or(md, |heading| &md[..heading.start]);
    if find_ascii_ci(before_title.as_bytes(), b"<h1").is_some() {
        let mut in_code = false;
        let mut html_buf = String::new();
        for ev in Parser::new_ext(before_title, cmark::options()) {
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
    markdown_title.map(|heading| {
        heading
            .label
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    })
}

fn extract_html_fragment_h1(html: &str) -> Option<String> {
    find_ascii_ci(html.as_bytes(), b"<h1")?;
    let frag = super::html_tree::Html::parse_fragment(html);
    for node in frag.root_element().descendants() {
        let Some(el) = node.value().as_element() else {
            continue;
        };
        if el.name() != "h1" {
            continue;
        }
        if node.ancestors().skip(1).any(|a| {
            a.value()
                .as_element()
                .is_some_and(|e| matches!(e.name(), "script" | "style" | "pre" | "textarea"))
        }) {
            continue;
        }
        let text: String = node
            .descendants()
            .filter_map(|d| d.value().as_text().map(|t| t.text.as_str()))
            .collect();
        let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            return Some(collapsed);
        }
    }
    None
}

pub(super) fn normalize_ref_label(label: &str) -> String {
    UniCase::new(label.split_whitespace().collect::<Vec<_>>().join(" ")).to_folded_case()
}

/// Extract the original trailing title suffix (including leading spaces) after the destination
/// inside an inline `(dest title)` or reference-definition `dest title` slice.
fn extract_title_suffix(after_open: &str) -> &str {
    let trimmed = after_open.trim_start_matches([' ', '\t', '\r', '\n']);
    let bytes = trimmed.as_bytes();
    let (mut i, mut depth) = (usize::from(bytes.first() == Some(&b'<')), 0usize);
    let angle = i == 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'>' if angle => {
                i += 1;
                break;
            }
            b'(' if !angle => {
                depth += 1;
                i += 1;
            }
            b')' if !angle && depth > 0 => {
                depth -= 1;
                i += 1;
            }
            c if !angle && c.is_ascii_whitespace() => break,
            _ => i += 1,
        }
    }
    let tail = &trimmed[i..];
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

struct RewriteFrame {
    is_image: bool,
    range: Range<usize>,
    link_type: LinkType,
    dest: String,
    id: String,
    last_inner_end: usize,
    had_dropped_image: bool,
    has_surviving_content: bool,
}

fn rewrite_inline_dest(
    md: &str,
    close: usize,
    end: usize,
    dest: &str,
    base: &Url,
) -> Option<String> {
    let ResolvedUrl::Resolved(cleaned) = resolve_and_clean_url(dest, base) else {
        return None;
    };
    let title = md[close + 1..end]
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .map_or("", extract_title_suffix);
    Some(format!("({}{title})", format_destination(&cleaned)))
}

fn rewrite_markdown_links(
    md: &str,
    link_base_url: &Url,
    image_base_url: &Url,
    include_images: bool,
    include_links: bool,
    strip_skip_lines: bool,
) -> String {
    let mut resolved_defs: HashMap<String, (Range<usize>, Option<String>)> = HashMap::new();
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut uses: HashMap<String, bool> = HashMap::new();
    let mut stack: Vec<RewriteFrame> = Vec::new();
    let (mut in_code, mut autolink_depth) = (false, 0usize);
    let unwrap_link =
        |edits: &mut Vec<(Range<usize>, String)>, start: usize, close: usize, end: usize| {
            edits.push((start..start + 1, String::new()));
            edits.push((close..end, String::new()));
        };

    cmark::walk_events(md, None, false, &mut |item| match item {
        cmark::WalkItem::Def(label, dest, _, span) => {
            if label.trim_start().starts_with('^') {
                return;
            }
            resolved_defs
                .entry(normalize_ref_label(label))
                .or_insert_with(|| {
                    let path = dest.split(['?', '#']).next().unwrap_or("");
                    let base = if super::resources::infer_image_mime(path).is_some() {
                        image_base_url
                    } else {
                        link_base_url
                    };
                    let resolved = match resolve_and_clean_url(dest, base) {
                        ResolvedUrl::Resolved(cleaned) => {
                            let raw = &md[span.start..span.end];
                            let colon = raw.find("]:").map_or(raw.len(), |i| i + 2);
                            let title = extract_title_suffix(raw.get(colon..).unwrap_or(""));
                            Some(format!(
                                "{} {}{title}",
                                &raw[..colon],
                                format_destination(&cleaned)
                            ))
                        }
                        ResolvedUrl::Drop | ResolvedUrl::UnwrapText => None,
                    };
                    (span, resolved)
                });
        }
        cmark::WalkItem::Ev(_, ev, range) => match ev {
            Event::Start(Tag::CodeBlock(_)) => in_code = true,
            Event::End(TagEnd::CodeBlock) => in_code = false,
            _ if in_code => {}
            Event::Start(Tag::Link {
                link_type: LinkType::Autolink | LinkType::Email,
                ..
            }) => {
                autolink_depth += 1;
                if let Some(frame) = stack.last_mut() {
                    frame.last_inner_end = frame.last_inner_end.max(range.end);
                    frame.has_surviving_content = true;
                }
            }
            Event::End(TagEnd::Link) if autolink_depth > 0 => autolink_depth -= 1,
            Event::Start(
                Tag::Link {
                    link_type,
                    ref dest_url,
                    ref id,
                    ..
                }
                | Tag::Image {
                    link_type,
                    ref dest_url,
                    ref id,
                    ..
                },
            ) => {
                let is_image = matches!(ev, Event::Start(Tag::Image { .. }));
                let after = range.start
                    + 1
                    + usize::from(
                        is_image && md.as_bytes().get(range.start..range.start + 2) == Some(b"!["),
                    );
                stack.push(RewriteFrame {
                    is_image,
                    last_inner_end: after,
                    range: range.start..cmark::effective_link_end(md, link_type, range.end),
                    link_type,
                    dest: dest_url.to_string(),
                    id: id.to_string(),
                    had_dropped_image: false,
                    has_surviving_content: false,
                });
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                let want_img = matches!(ev, Event::End(TagEnd::Image));
                let Some(frame) = stack.pop().filter(|f| f.is_image == want_img) else {
                    return;
                };
                let close = md[frame.last_inner_end..frame.range.end]
                    .find(']')
                    .map(|rel| frame.last_inner_end + rel);
                let is_ref = matches!(
                    frame.link_type,
                    LinkType::Reference
                        | LinkType::Collapsed
                        | LinkType::Shortcut
                        | LinkType::ReferenceUnknown
                        | LinkType::CollapsedUnknown
                        | LinkType::ShortcutUnknown
                );
                if is_ref && frame.id.trim_start().starts_with('^') {
                    if let Some(parent) = stack.last_mut() {
                        parent.last_inner_end = parent.last_inner_end.max(frame.range.end);
                        parent.has_surviving_content = true;
                    }
                    return;
                }
                let norm = is_ref.then(|| normalize_ref_label(&frame.id));
                let mut survived = true;
                let allow = if frame.is_image {
                    include_images
                } else {
                    include_links
                };
                let base = if frame.is_image {
                    image_base_url
                } else {
                    link_base_url
                };
                let fail_link = |edits: &mut Vec<(Range<usize>, String)>, close: Option<usize>| {
                    if frame.is_image {
                        edits.push((frame.range.clone(), String::new()));
                        false
                    } else {
                        if let Some(c) = close {
                            unwrap_link(edits, frame.range.start, c, frame.range.end);
                        }
                        true
                    }
                };

                let standalone_skip = (!frame.is_image
                    && strip_skip_lines
                    && stack.is_empty()
                    && frame.link_type == LinkType::Inline)
                    .then(|| {
                        let c = close?;
                        if !is_skip_link(&md[frame.range.start + 1..c], &frame.dest) {
                            return None;
                        }
                        let ls = cmark::line_start_at(md, frame.range.start);
                        if !md[ls..frame.range.start]
                            .bytes()
                            .all(|b| matches!(b, b' ' | b'\t'))
                        {
                            return None;
                        }
                        let le = cmark::line_end_after(md, frame.range.end, md.len());
                        md[frame.range.end..le]
                            .bytes()
                            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                            .then_some(ls..le)
                    })
                    .flatten();

                if let Some(line_range) = standalone_skip {
                    edits.push((line_range, String::new()));
                    survived = false;
                } else if !frame.is_image && frame.had_dropped_image && !frame.has_surviving_content
                {
                    if let Some(norm) = norm {
                        uses.entry(norm).or_insert(false);
                    }
                    edits.push((frame.range.clone(), String::new()));
                    survived = false;
                } else if !allow {
                    if let Some(norm) = norm {
                        uses.entry(norm).or_insert(false);
                    }
                    survived = fail_link(&mut edits, close);
                } else if let Some(norm) = norm {
                    let ok = resolved_defs.get(&norm).is_some_and(|(_, r)| r.is_some());
                    uses.entry(norm.clone()).or_insert(false);
                    if ok {
                        uses.insert(norm, true);
                        if !frame.is_image && frame.had_dropped_image {
                            if let (
                                Some(c),
                                LinkType::Collapsed
                                | LinkType::Shortcut
                                | LinkType::CollapsedUnknown
                                | LinkType::ShortcutUnknown,
                            ) = (close, frame.link_type)
                            {
                                edits.push((
                                    (c + 1)..frame.range.end,
                                    format!("[{}]", &md[frame.range.start + 1..c]),
                                ));
                            }
                        }
                    } else {
                        survived = fail_link(&mut edits, close);
                    }
                } else if let Some((c, rep)) = close.and_then(|c| {
                    rewrite_inline_dest(md, c, frame.range.end, &frame.dest, base).map(|r| (c, r))
                }) {
                    edits.push(((c + 1)..frame.range.end, rep));
                } else {
                    survived = fail_link(&mut edits, close);
                }
                if let Some(parent) = stack.last_mut() {
                    parent.last_inner_end = parent.last_inner_end.max(frame.range.end);
                    if frame.is_image && !survived {
                        parent.had_dropped_image = true;
                    } else if survived {
                        parent.has_surviving_content = true;
                    }
                }
            }
            Event::Text(s) | Event::Code(s) => {
                if let Some(frame) = stack.last_mut() {
                    frame.last_inner_end = frame.last_inner_end.max(range.end);
                    if !s.trim().is_empty() {
                        frame.has_surviving_content = true;
                    }
                }
            }
            Event::InlineHtml(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                if let Some(frame) = stack.last_mut() {
                    frame.last_inner_end = frame.last_inner_end.max(range.end);
                }
            }
            _ => {}
        },
    });

    let bytes = md.as_bytes();
    for (norm, (span, replacement)) in resolved_defs {
        match uses.get(&norm) {
            Some(true) => {
                if let Some(rep) = replacement {
                    edits.push((span, rep));
                }
            }
            remaining
                if replacement.is_some()
                    && (include_links && include_images
                        || remaining.is_none() && (include_links || include_images)) => {}
            _ => {
                let line_start = cmark::line_start_at(md, span.start);
                let del_start = if md[line_start..span.start]
                    .bytes()
                    .all(|b| matches!(b, b' ' | b'\t'))
                {
                    line_start
                } else {
                    span.start
                };
                let mut del_end = span.end;
                if bytes.get(del_end) == Some(&b'\r') {
                    del_end += 1;
                }
                if bytes.get(del_end) == Some(&b'\n') {
                    del_end += 1;
                }
                edits.push((del_start..del_end, String::new()));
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
    let mut out = String::with_capacity(md.len());
    let mut cursor = 0usize;
    for (range, rep) in edits {
        if range.start < cursor {
            continue;
        }
        out.push_str(&md[cursor..range.start]);
        out.push_str(&rep);
        cursor = range.end;
    }
    out.push_str(&md[cursor..]);
    out
}

pub(super) use cmark::{collect_defined_ref_labels, visit_inline_destinations};

pub(crate) fn visit_inline_links(markdown: &str, visit: impl FnMut(&str, &str)) {
    cmark::visit_inline_destinations(markdown, false, visit);
}

pub(super) fn markdown_to_plain_text(md: &str) -> String {
    markdown_to_plain_text_with_sep(md, " | ")
}

pub(super) fn markdown_to_plain_text_with_sep(md: &str, table_sep: &str) -> String {
    let defined_refs = collect_defined_ref_labels(md);
    let mut out = String::with_capacity(md.len().min(4096));
    markdown_to_plain_text_into(md, &defined_refs, true, table_sep, &mut out);

    // Normalize line endings and collapse 3+ newlines to a single blank line.
    let mut lines: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    for raw in out.lines() {
        let trimmed = raw.trim_end();
        if trimmed.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push("");
            }
        } else {
            blank_run = 0;
            lines.push(trimmed);
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn markdown_to_plain_text_into(
    md: &str,
    defined_refs: &HashSet<String>,
    allow_html_reparse: bool,
    table_sep: &str,
    out: &mut String,
) {
    // Escape bare and footnote-style reference definitions (`[status]: PENDING`, `[^1]: note`)
    // so `pulldown-cmark` preserves them as visible paragraph text instead of swallowing them.
    let mut working = Cow::Borrowed(md);
    for _ in 0..4 {
        let cur = working.as_ref();
        let mut starts: Vec<usize> = Parser::new_ext(cur, cmark::options())
            .reference_definitions()
            .iter()
            .filter(|(label, def)| {
                cmark::is_ignored_ref_def(
                    cur,
                    label,
                    &def.dest,
                    def.title.is_some(),
                    def.span.clone(),
                )
            })
            .map(|(_, def)| def.span.start)
            .collect();
        if starts.is_empty() {
            break;
        }
        starts.sort_unstable();
        let mut escaped = String::with_capacity(cur.len() + starts.len());
        let mut pos = 0usize;
        for s in starts {
            escaped.push_str(&cur[pos..s]);
            escaped.push('\\');
            pos = s;
        }
        escaped.push_str(&cur[pos..]);
        working = Cow::Owned(escaped);
    }

    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut pending_item_prefix: Option<String> = None;
    let (mut in_code_block, mut in_table_row, mut table_cell_idx) = (false, false, 0usize);
    let mut autolink_stack: Vec<bool> = Vec::new();
    let mut html_block_buf: Option<String> = None;

    let push_block_sep = |out: &mut String| {
        let trimmed = out.trim_end_matches([' ', '\t', '\r', '\n']);
        out.truncate(trimmed.len());
        if !out.is_empty() {
            out.push_str("\n\n");
        }
    };
    let flush_item_prefix = |out: &mut String, prefix: &mut Option<String>| {
        if let Some(p) = prefix.take() {
            out.push_str(&p);
        }
    };

    cmark::walk_events(&working, Some(defined_refs), true, &mut |item| {
        let cmark::WalkItem::Ev(src, ev, range) = item else {
            return;
        };
        match ev {
            Event::Start(Tag::HtmlBlock) => html_block_buf = Some(String::new()),
            Event::End(TagEnd::HtmlBlock) => {
                if let Some(buf) = html_block_buf.take() {
                    let mut stripped = String::with_capacity(buf.len());
                    let mut dummy_prefix = None;
                    strip_html_or_mdx_to_plain(&buf, &mut stripped, &mut dummy_prefix);
                    let cleaned: String = stripped
                        .lines()
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !cleaned.trim().is_empty() {
                        push_block_sep(out);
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
            Event::Html(h) if html_block_buf.is_some() => {
                if let Some(buf) = html_block_buf.as_mut() {
                    buf.push_str(&h);
                }
            }
            Event::Start(Tag::List(start)) => list_stack.push(start),
            Event::End(TagEnd::List(_)) => {
                list_stack.pop();
            }
            Event::Start(Tag::Item) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                pending_item_prefix = Some(match list_stack.last_mut() {
                    Some(Some(n)) => {
                        let cur = *n;
                        *n += 1;
                        format!("{cur}. ")
                    }
                    _ => "- ".to_string(),
                });
            }
            Event::End(TagEnd::Item) => {
                pending_item_prefix = None;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::Start(Tag::Heading { .. } | Tag::Paragraph) => {
                if pending_item_prefix.is_none() {
                    push_block_sep(out);
                }
            }
            Event::End(TagEnd::Heading(_) | TagEnd::Paragraph) => pending_item_prefix = None,
            Event::Start(Tag::CodeBlock(_)) => {
                push_block_sep(out);
                in_code_block = true;
            }
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Start(Tag::Link { link_type, .. }) => {
                let is_auto = matches!(link_type, LinkType::Autolink | LinkType::Email);
                autolink_stack.push(is_auto);
                if is_auto {
                    flush_item_prefix(out, &mut pending_item_prefix);
                    out.push('<');
                }
            }
            Event::End(TagEnd::Link) => {
                if autolink_stack.pop() == Some(true) {
                    out.push('>');
                }
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                in_table_row = true;
                table_cell_idx = 0;
            }
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                in_table_row = false;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::Start(Tag::TableCell) => {
                if in_table_row && table_cell_idx > 0 {
                    out.push_str(table_sep);
                }
                table_cell_idx += 1;
            }
            Event::Text(t) => {
                flush_item_prefix(out, &mut pending_item_prefix);
                if in_code_block {
                    for line in t.split_inclusive('\n') {
                        out.push_str(line.trim_end_matches(['\r', '\n']).trim_end());
                        if line.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                } else {
                    out.push_str(&t);
                }
            }
            Event::Code(c) => {
                flush_item_prefix(out, &mut pending_item_prefix);
                out.push_str(&c);
            }
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::Html(h) | Event::InlineHtml(h) => {
                let prev_is_ident = range.start > 0
                    && matches!(
                        src.as_bytes()[range.start - 1],
                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':'
                    );
                if prev_is_ident && !h.starts_with("<!--") {
                    flush_item_prefix(out, &mut pending_item_prefix);
                    out.push_str(&h);
                } else {
                    strip_html_or_mdx_to_plain(&h, out, &mut pending_item_prefix);
                }
            }
            _ => {}
        }
    });
}

fn strip_html_or_mdx_to_plain(s: &str, out: &mut String, pending_item_prefix: &mut Option<String>) {
    let (mut no_close_script, mut no_close_style) = (false, false);
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if s[i..].starts_with("<!--") {
                i = s[i + 4..].find("-->").map_or(bytes.len(), |n| i + 7 + n);
                continue;
            }
            if let Some((tag_len, block_break)) =
                match_html_or_mdx_tag(&s[i..], &mut no_close_script, &mut no_close_style)
            {
                if block_break && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                i += tag_len;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        if !ch.is_whitespace() {
            if let Some(p) = pending_item_prefix.take() {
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
    let name_start = if is_close { 2 } else { 1 };
    let first = *bytes.get(name_start)?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let mut j = name_start + 1;
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
        j += 1;
    }
    let name = &s[name_start..j];
    if !matches!(*bytes.get(j)?, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let is_inline_html = INLINE_HTML_TAGS.binary_search(&lower.as_str()).is_ok();
    let is_block_html = !is_inline_html && BLOCK_HTML_TAGS.split(' ').any(|t| t == lower);
    let is_mdx = first.is_ascii_uppercase()
        && name.bytes().any(|b| b.is_ascii_lowercase())
        && !name.contains('-');
    if !is_inline_html && !is_block_html && !is_mdx {
        return None;
    }

    let limit = bytes.len().min(2048);
    let (mut quote, mut brace_depth) = (None, 0usize);
    while j < limit {
        let b = bytes[j];
        if quote.is_none() && brace_depth == 0 && b == b'\n' && bytes.get(j + 1) == Some(&b'\n') {
            return None;
        }
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'{' => brace_depth += 1,
            None if b == b'}' && brace_depth > 0 => brace_depth -= 1,
            None if brace_depth == 0 && b == b'<' => return None,
            None if brace_depth == 0 && b == b'>' => {
                let mut total = j + 1;
                if !is_close {
                    let close_target: Option<(&mut bool, &[u8])> = match lower.as_str() {
                        "script" => Some((no_close_script, b"</script>")),
                        "style" => Some((no_close_style, b"</style>")),
                        _ => None,
                    };
                    if let Some((missing, pat)) = close_target.filter(|(m, _)| !**m) {
                        match find_ascii_ci(&bytes[total..], pat) {
                            Some(rel) => total += rel + pat.len(),
                            None => *missing = true,
                        }
                    }
                }
                return Some((total, is_mdx || !is_inline_html));
            }
            None => {}
        }
        j += 1;
    }
    None
}

#[test]
fn e2_inline_json_example() {
    let md = "Example `begin\n<script\n type=\"application/ld+json\">sample</script>\nend`";
    assert_eq!(strip_json_ld(md), md);
}
#[test]
fn e2_unclosed_json_example() {
    for boundary in ["```html", "~~~", "<script>"] {
        let md =
            format!("<script type='application/ld+json'>\nKeep prose\n{boundary}\n</script>\n```");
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
    let angle_out = rewrite_markdown_links(angle_md, &base, &base, true, true, false);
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
        let rewritten = rewrite_markdown_links(&md, &base, &base, true, true, false);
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
    let rewritten = rewrite_markdown_links(&nested, &base, &base, true, true, false);
    assert!(rewritten.contains("inner"));
    assert!(markdown_to_plain_text(&rewritten).contains("inner"));

    // Nested display text inside a full reference link `[![alt](img)][d]` is preserved.
    let badge = "[![alt](/pic.png)][d]\n\n[d]: /target";
    let rewritten_badge = rewrite_markdown_links(badge, &base, &base, true, true, false);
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
    let doc = super::extract_document(md, &base, Some("text/markdown"), &ExtractOptions::default())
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
    let list_doc = super::extract_document(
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
    let plain = super::extract_document(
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

    let plain_find = super::extract_document(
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

    let list_plain = super::extract_document(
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
            true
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
            true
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
    let rewritten_quoted = rewrite_markdown_links(quoted_code, &base, &base, true, true, false);
    assert_eq!(rewritten_quoted, quoted_code);

    let plain_quoted = super::extract_document(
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

    let plain_quoted_find = super::extract_document(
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
    let md_out = super::extract_document(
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

    let no_links_out = super::extract_document(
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

    let text_out = super::extract_document(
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

    let find_vis = super::extract_document(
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

    let find_url = super::extract_document(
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

    let list_ref_code = "10. Open [the guide][ref] now.\n\n        [ref]: /docs?utm_source=mail";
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

    let doc = super::extract_document(md, &base, Some("text/markdown"), &ExtractOptions::default())
        .unwrap();
    assert_eq!(doc.title.as_deref(), Some("Using callbacks[i](payload)"));
    assert!(
        doc.content.starts_with(r"# Using callbacks\[i\](payload)"),
        "{:?}",
        doc.content
    );

    let found = super::extract_document(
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

    let no_links = super::extract_document(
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

    let full = super::extract_document(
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
    let rewritten = rewrite_markdown_links(&dense_line, &base, &base, true, true, true);
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "dense_line skip check took {:?}",
        t1.elapsed()
    );
    assert!(rewritten.contains("[a](https://example.org/b)"));
}
