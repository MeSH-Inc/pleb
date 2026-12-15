use anyhow::Result;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use unicase::UniCase;
use url::Url;

use super::focus::{
    heading_boundaries, CodeLineKind, MarkdownBlocks, MarkdownCodeTracker, MarkdownLine,
};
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
        OutputFormat::Html | OutputFormat::Axtree => unreachable!(),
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
    // A literal triple-backtick example inside a longer fence, HTML block
    // or comment is not a standalone footer.
    let mut blocks = MarkdownBlocks::default();
    for line in prefix.split('\n') {
        blocks.step(line.trim_end_matches('\r'));
    }
    if matches!(blocks.step("json"), MarkdownLine::Text) {
        prefix.trim_end()
    } else {
        md
    }
}

// Remove only complete top-level raw HTML blocks. Keep the original bytes
// until the closing tag has been checked, including any ambiguous examples.
fn strip_json_ld(md: &str) -> Cow<'_, str> {
    if find_ascii_ci(md.as_bytes(), b"<script").is_none() {
        return Cow::Borrowed(md);
    }
    let mut blocks = MarkdownBlocks::default();
    let mut out = String::new();
    let mut offset = 0;
    let mut copied = 0;
    let mut candidate = None;
    let mut inline = None;
    for line in md.split_inclusive('\n') {
        let inside = blocks.in_raw_html();
        let block = line.trim_end_matches(['\r', '\n']);
        if candidate.is_some()
            && MarkdownCodeTracker::default().step_kind(block) == CodeLineKind::FenceOpening
        {
            candidate = None;
            blocks = MarkdownBlocks::default();
        }
        let kind = blocks.step(block);
        let raw = matches!(kind, MarkdownLine::RawHtml);
        let was_inline = inline.is_some();
        if block.trim().is_empty() {
            inline = None;
        } else if was_inline || matches!(kind, MarkdownLine::Text) {
            let bytes = block.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\\' && inline.is_none() {
                    i += 2;
                    continue;
                }
                if bytes[i] != b'`' {
                    i += 1;
                    continue;
                }
                let run = count_byte_run(bytes, i, b'`');
                i += run;
                if inline == Some(run) {
                    inline = None;
                } else if inline.is_none() {
                    inline = Some(run);
                }
            }
        }
        let start = offset;
        offset += line.len();
        if !raw || was_inline {
            continue;
        }
        let mut rest = line;
        if !inside {
            let tag = line.trim_start_matches(' ');
            if line.len() - tag.len() > 3
                || !tag
                    .get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case("<script"))
                || !tag.as_bytes().get(7).is_some_and(u8::is_ascii_whitespace)
            {
                continue;
            }
            // Negotiated documents can wrap the type attribute onto a
            // continuation line. Inspect only a bounded opening tag and
            // still let MarkdownBlocks consume every original line.
            let opening = &md[start + line.len() - tag.len()..];
            let Some(end) = opening.bytes().take(2048).position(|b| b == b'>') else {
                continue;
            };
            let fragment = super::html_tree::Html::parse_fragment(&opening[..=end]);
            if !fragment.root_element().child_elements().any(|e| {
                e.value().as_element().is_some_and(|el| {
                    el.name() == "script"
                        && el
                            .attr("type")
                            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json"))
                })
            }) {
                continue;
            }
            candidate = Some(start);
            rest = tag.get(end + 1..).unwrap_or_default();
        }
        if let Some(begin) = candidate {
            if find_ascii_ci(rest.as_bytes(), b"<script").is_some() {
                candidate = None;
            } else if let Some(close) = find_ascii_ci(rest.as_bytes(), b"</script>") {
                if rest[close + 9..].trim().is_empty() {
                    out.push_str(&md[copied..begin]);
                    copied = offset;
                }
                candidate = None;
            }
        }
    }
    if copied == 0 {
        return Cow::Borrowed(md);
    }
    out.push_str(&md[copied..]);
    Cow::Owned(out)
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
    // A leading horizontal rule can also be followed by a Setext underline.
    // Require a YAML entry before treating the text between those markers as metadata.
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
        // Only match top-level keys (column 0).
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
    let mut blocks = MarkdownBlocks::default();
    for line in before_title.lines() {
        let visible = match blocks.step(line) {
            MarkdownLine::Text | MarkdownLine::Html => Cow::Borrowed(line),
            MarkdownLine::Comment(comment) => Cow::Owned(comment.visible()),
            MarkdownLine::RawHtml | MarkdownLine::Code => continue,
        };
        if let Some(title) = extract_inline_html_h1(&visible) {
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

fn extract_inline_html_h1(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let start = lower.find("<h1")?;
    matches!(lower.as_bytes().get(start + 3), Some(b'>' | b' ' | b'\t')).then_some(())?;
    let open_end = start + lower[start..].find('>')? + 1;
    let close = open_end + lower[open_end..].find("</h1>")?;
    let (mut text, mut in_tag) = (String::new(), false);
    for ch in line[open_end..close].chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

fn strip_trailing_atx_hashes(s: &str) -> &str {
    let trimmed = s.trim_end();
    let without_hashes = trimmed.trim_end_matches('#');
    if without_hashes.len() < trimmed.len()
        && (without_hashes.is_empty() || without_hashes.ends_with([' ', '\t']))
    {
        without_hashes.trim_end()
    } else {
        trimmed
    }
}

fn rewrite_markdown_links(
    md: &str,
    link_base_url: &Url,
    image_base_url: &Url,
    include_images: bool,
    include_links: bool,
    strip_skip_lines: bool,
) -> String {
    let definitions = reference_definitions(md, link_base_url, image_base_url);
    let rewrite = LinkRewrite {
        link_base_url,
        image_base_url,
        include_images,
        include_links,
        definitions: &definitions,
    };
    let mut uses = HashMap::new();
    let mut deferred = Vec::new();
    let mut out = String::with_capacity(md.len());
    let mut blocks = MarkdownBlocks::default();

    for raw_line in md.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let newline = &raw_line[line.len()..];
        match blocks.step(line) {
            MarkdownLine::Text => {}
            MarkdownLine::Comment(comment) => {
                for (hidden, fragment) in comment.fragments() {
                    if hidden {
                        out.push_str(fragment);
                    } else {
                        rewrite_inline_segment(fragment, &rewrite, &mut uses, &mut out);
                    }
                }
                out.push_str(newline);
                continue;
            }
            _ => {
                out.push_str(raw_line);
                continue;
            }
        }

        if strip_skip_lines && is_standalone_markdown_skip_link(line) {
            continue;
        }
        if let Some(def_offset) = blocks.last_link_ref_def_offset() {
            if let Some(definition) = parse_link_ref_definition(&line[def_offset..]) {
                deferred.push((
                    out.len(),
                    normalize_ref_label(definition.label),
                    raw_line,
                    newline,
                ));
                continue;
            }
        }
        rewrite_inline_segment(line, &rewrite, &mut uses, &mut out);
        out.push_str(newline);
    }

    if deferred.is_empty() {
        return out;
    }
    let mut content = String::with_capacity(md.len());
    let mut start = 0;
    for (end, label, raw_line, newline) in deferred {
        match uses.get_mut(&label) {
            Some(survives) if *survives => {
                if let Some(definition) = definitions[&label].as_deref() {
                    content.push_str(&out[start..end]);
                    content.push_str(definition);
                    content.push_str(newline);
                    start = end;
                }
                *survives = false;
            }
            remaining
                if definitions[&label].is_some()
                    && (include_links && include_images
                        || remaining.is_none() && (include_links || include_images)) =>
            {
                content.push_str(&out[start..end]);
                content.push_str(raw_line);
                start = end;
            }
            _ => {}
        }
    }
    content.push_str(&out[start..]);
    content
}

fn is_standalone_markdown_skip_link(line: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('[') || !t.ends_with(')') || !t.contains("](") {
        return false;
    }
    let Some(close) = InlineMarkdownIndex::build(t, 0, t.len()).matching_bracket(0) else {
        return false;
    };
    let label = t[1..close].trim();
    let Some(dest) = t
        .get(close + 1..)
        .and_then(|r| r.strip_prefix('('))
        .and_then(|r| r.strip_suffix(')'))
        .map(str::trim)
    else {
        return false;
    };
    label.len() <= 48
        && label.to_ascii_lowercase().starts_with("skip to ")
        && dest.starts_with('#')
        && dest.len() > 1
        && !dest.contains(|c: char| c.is_ascii_whitespace())
}

pub(super) struct LinkRefDef<'a> {
    indent: &'a str,
    pub(super) label: &'a str,
    dest: &'a str,
    title: &'a str,
    pub(super) bare_destination: bool,
}

const MAX_LINK_REF_LABEL_CHARS: usize = 999;

fn exceeds_ref_label_limit(label: &str) -> bool {
    label.len() > MAX_LINK_REF_LABEL_CHARS
        && (label.len() > MAX_LINK_REF_LABEL_CHARS * 4
            || label.chars().count() > MAX_LINK_REF_LABEL_CHARS)
}

pub(super) fn parse_link_ref_definition(line: &str) -> Option<LinkRefDef<'_>> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let bytes = line.as_bytes();
    if indent > 3 || bytes.get(indent) != Some(&b'[') {
        return None;
    }
    let mut i = indent + 1;
    let mut chars = 0usize;
    let mut close = None;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                chars += 2;
                if chars > MAX_LINK_REF_LABEL_CHARS {
                    return None;
                }
                i += 2;
            }
            b'[' => return None,
            b']' => {
                close = Some(i);
                break;
            }
            _ => {
                let ch = line[i..].chars().next().unwrap();
                chars += 1;
                if chars > MAX_LINK_REF_LABEL_CHARS {
                    return None;
                }
                i += ch.len_utf8();
            }
        }
    }
    let close = close?;
    let label = &line[indent + 1..close];
    let rest = line
        .get(close + 1..)?
        .strip_prefix(':')?
        .trim_start_matches([' ', '\t']);
    if label.trim().is_empty() || label.starts_with('^') || rest.is_empty() {
        return None;
    }
    let (dest, after_dest, angle) = if let Some(inner) = rest.strip_prefix('<') {
        let end = inner.find('>')?;
        (&inner[..end], &inner[end + 1..], true)
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        (&rest[..end], &rest[end..], false)
    };
    let title = after_dest.trim();
    let valid_title = title.is_empty()
        || (title.len() >= 2
            && matches!(
                (title.as_bytes()[0], title.as_bytes()[title.len() - 1]),
                (b'"', b'"') | (b'\'', b'\'') | (b'(', b')')
            ));
    if dest.is_empty() || !valid_title {
        return None;
    }
    Some(LinkRefDef {
        indent: &line[..indent],
        label,
        dest,
        title,
        bare_destination: !angle && title.is_empty() && !dest.contains(['/', '.', '#', '?', ':']),
    })
}

pub(super) fn normalize_ref_label(label: &str) -> String {
    UniCase::new(label.split_whitespace().collect::<Vec<_>>().join(" ")).to_folded_case()
}

fn reference_definitions(
    md: &str,
    link_base_url: &Url,
    image_base_url: &Url,
) -> HashMap<String, Option<String>> {
    let mut definitions = HashMap::new();
    let mut blocks = MarkdownBlocks::default();
    for line in md.lines() {
        if !matches!(blocks.step(line), MarkdownLine::Text) {
            continue;
        }
        let Some(def_offset) = blocks.last_link_ref_def_offset() else {
            continue;
        };
        if let Some(definition) = parse_link_ref_definition(&line[def_offset..]) {
            let container_prefix = &line[..def_offset];
            definitions
                .entry(normalize_ref_label(definition.label))
                .or_insert_with(|| {
                    let path = definition.dest.split(['?', '#']).next().unwrap_or("");
                    let base = if super::resources::infer_image_mime(path).is_some() {
                        image_base_url
                    } else {
                        link_base_url
                    };
                    let ResolvedUrl::Resolved(cleaned) =
                        resolve_and_clean_url(definition.dest, base)
                    else {
                        return None;
                    };
                    let mut line = format!(
                        "{}{}[{}]: {}",
                        container_prefix,
                        definition.indent,
                        definition.label,
                        format_destination(&cleaned)
                    );
                    if !definition.title.is_empty() {
                        line.push(' ');
                        line.push_str(definition.title);
                    }
                    Some(line)
                });
        }
    }
    definitions
}

struct LinkRewrite<'a> {
    link_base_url: &'a Url,
    image_base_url: &'a Url,
    include_images: bool,
    include_links: bool,
    definitions: &'a HashMap<String, Option<String>>,
}

pub(super) fn reference_label<'a>(
    s: &'a str,
    open: usize,
    close: usize,
    end: usize,
    index: &InlineMarkdownIndex,
) -> Option<(&'a str, usize)> {
    let after_display = close + 1;
    if after_display < end && s.as_bytes()[after_display] == b'[' {
        if let Some((ref_close, ref_has_inner)) = index
            .matching_bracket_info(after_display)
            .filter(|&(c, _)| c < end)
        {
            let label = &s[after_display + 1..ref_close];
            if label.is_empty() {
                let display = &s[open + 1..close];
                let (_, display_has_inner) = index.matching_bracket_info(open)?;
                return (!display_has_inner
                    && !exceeds_ref_label_limit(display)
                    && !display.trim().is_empty())
                .then_some((display, ref_close + 1));
            }
            if !ref_has_inner && !exceeds_ref_label_limit(label) && !label.trim().is_empty() {
                return Some((label, ref_close + 1));
            }
        }
    }
    let display = &s[open + 1..close];
    let (_, display_has_inner) = index.matching_bracket_info(open)?;
    (!display_has_inner && !exceeds_ref_label_limit(display) && !display.trim().is_empty())
        .then_some((display, after_display))
}

pub(super) fn inline_comment_start_from(
    bytes: &[u8],
    start: usize,
    backticks: Option<&LineBacktickIndex>,
) -> Option<usize> {
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if bytes.get(index + 1).is_some_and(u8::is_ascii_punctuation) => index += 2,
            b'`' => {
                let run = count_byte_run(bytes, index, b'`');
                index = backticks
                    .and_then(|bt| bt.find_close(index + run, run, bytes.len()))
                    .unwrap_or(index + run);
            }
            b'<' if bytes[index..].starts_with(b"<!--") => return Some(index),
            _ => index += 1,
        }
    }
    None
}

pub(super) fn inline_comment_start(s: &str) -> Option<usize> {
    if !s.contains("<!--") {
        return None;
    }
    let bytes = s.as_bytes();
    let backticks = LineBacktickIndex::build(bytes, 0, bytes.len());
    inline_comment_start_from(bytes, 0, backticks.as_ref())
}

const MAX_INLINE_NESTING: usize = 32;

pub(super) struct LineBacktickIndex {
    // Maps backtick run width -> sorted closing end offsets (`run_end <= seg_end`).
    by_width: HashMap<usize, Vec<usize>>,
}

impl LineBacktickIndex {
    pub(super) fn build(bytes: &[u8], start: usize, end: usize) -> Option<Self> {
        if !bytes[start..end].contains(&b'`') {
            return None;
        }
        let mut by_width: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut i = start;
        while i < end {
            if bytes[i] == b'`' {
                let run = count_byte_run(bytes, i, b'`');
                by_width.entry(run).or_default().push(i + run);
                i += run;
            } else {
                i += 1;
            }
        }
        Some(Self { by_width })
    }

    pub(super) fn find_close(
        &self,
        after_open: usize,
        width: usize,
        limit: usize,
    ) -> Option<usize> {
        let ends = self.by_width.get(&width)?;
        let idx = ends.partition_point(|&e| e < after_open.saturating_add(width));
        ends.get(idx).copied().filter(|&e| e <= limit)
    }
}

/// Precompute balanced bare-destination endings (`CloseParen` or `Whitespace` at depth 0)
/// in one linear scan so nested or unclosed parens never rescan to EOL.
fn build_bare_dest_map(bytes: &[u8], start: usize, end: usize) -> HashMap<usize, BareDestEnd> {
    let mut paren_stack: Vec<usize> = Vec::new();
    let mut bare_dest: HashMap<usize, BareDestEnd> = HashMap::new();
    let mut j = start;
    while j < end {
        match bytes[j] {
            b'\\' if j + 1 < end => j += 2,
            b'(' => {
                paren_stack.push(j);
                j += 1;
            }
            b')' => {
                if let Some(open_p) = paren_stack.pop() {
                    bare_dest.insert(open_p, BareDestEnd::CloseParen(j));
                }
                j += 1;
            }
            c if c.is_ascii_whitespace() => {
                if let Some(&open_p) = paren_stack.last() {
                    bare_dest.insert(open_p, BareDestEnd::Whitespace(j));
                }
                paren_stack.clear();
                j += 1;
            }
            _ => j += 1,
        }
    }
    bare_dest
}

/// Shared O(N) per-line inline Markdown index for backtick code spans, matched bracket pairs,
/// and balanced bare link destinations.
pub(super) struct InlineMarkdownIndex {
    end: usize,
    backticks: Option<LineBacktickIndex>,
    // Maps open bracket offset -> (close bracket offset, contains unescaped inner bracket).
    brackets: HashMap<usize, (usize, bool)>,
    bracket_pairs: Vec<(usize, usize)>,
    bare_dest: Option<HashMap<usize, BareDestEnd>>,
}

impl InlineMarkdownIndex {
    pub(super) fn build(full: &str, start: usize, end: usize) -> Self {
        let bytes = full.as_bytes();
        let backticks = LineBacktickIndex::build(bytes, start, end);
        let seg = &full[start..end];
        let mut brackets = HashMap::new();
        let mut bracket_pairs = Vec::new();
        if seg.contains('[') && seg.contains(']') {
            let mut stack: Vec<(usize, bool)> = Vec::new();
            let mut i = start;
            while i < end {
                match bytes[i] {
                    b'\\' if i + 1 < end && bytes[i + 1].is_ascii_punctuation() => i += 2,
                    b'`' => {
                        let run = count_byte_run(bytes, i, b'`');
                        i = backticks
                            .as_ref()
                            .and_then(|bt| bt.find_close(i + run, run, end))
                            .unwrap_or(i + run);
                    }
                    b'[' => {
                        if let Some(parent) = stack.last_mut() {
                            parent.1 = true;
                        }
                        stack.push((i, false));
                        i += 1;
                    }
                    b']' => {
                        if let Some((open, has_inner_bracket)) = stack.pop() {
                            brackets.insert(open, (i, has_inner_bracket));
                            bracket_pairs.push((open, i));
                        }
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
        }
        let bare_dest = seg
            .contains("](")
            .then(|| build_bare_dest_map(bytes, start, end));
        Self {
            end,
            backticks,
            brackets,
            bracket_pairs,
            bare_dest,
        }
    }

    pub(super) fn find_backtick_close(
        &self,
        after_open: usize,
        width: usize,
        limit: usize,
    ) -> Option<usize> {
        self.backticks
            .as_ref()?
            .find_close(after_open, width, limit)
    }

    pub(super) fn matching_bracket(&self, open_idx: usize) -> Option<usize> {
        self.brackets.get(&open_idx).map(|&(close, _)| close)
    }

    pub(super) fn matching_bracket_info(&self, open_idx: usize) -> Option<(usize, bool)> {
        self.brackets.get(&open_idx).copied()
    }

    pub(super) fn bracket_pairs(&self) -> &[(usize, usize)] {
        &self.bracket_pairs
    }

    pub(super) fn parse_paren_destination<'a>(
        &self,
        full: &'a str,
        open_paren: usize,
        cache: &mut ParenScanCache,
    ) -> Option<ParenDestination<'a>> {
        parse_paren_destination_cached(
            &full[..self.end],
            open_paren,
            self.bare_dest.as_ref(),
            Some(cache),
        )
    }
}

fn rewrite_inline_segment(
    s: &str,
    rewrite: &LinkRewrite<'_>,
    uses: &mut HashMap<String, bool>,
    out: &mut String,
) {
    let index = InlineMarkdownIndex::build(s, 0, s.len());
    let mut paren_cache = ParenScanCache::default();
    rewrite_inline_segment_slice(
        s,
        0,
        s.len(),
        &index,
        &mut paren_cache,
        0,
        rewrite,
        uses,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn rewrite_inline_segment_slice(
    full: &str,
    start: usize,
    end: usize,
    index: &InlineMarkdownIndex,
    paren_cache: &mut ParenScanCache,
    depth: usize,
    rewrite: &LinkRewrite<'_>,
    uses: &mut HashMap<String, bool>,
    out: &mut String,
) {
    if depth >= MAX_INLINE_NESTING {
        out.push_str(&full[start..end]);
        return;
    }
    let s = &full[..end];
    let bytes = s.as_bytes();
    let mut i = start;

    while i < end {
        let b = bytes[i];

        // Preserve backslash escapes verbatim.
        if b == b'\\' && i + 1 < end {
            let next_ch = s[i + 1..].chars().next().unwrap();
            let step = 1 + next_ch.len_utf8();
            out.push_str(&s[i..i + step]);
            i += step;
            continue;
        }

        // Preserve inline backtick code spans verbatim.
        if b == b'`' {
            let run = count_byte_run(bytes, i, b'`');
            if let Some(close_end) = index.find_backtick_close(i + run, run, end) {
                out.push_str(&s[i..close_end]);
                i = close_end;
                continue;
            }
            out.push_str(&s[i..i + run]);
            i += run;
            continue;
        }

        if bytes[i..].starts_with(b"<!--") {
            let comment_end = s[i + 4..].find("-->").map_or(end, |close| i + 7 + close);
            out.push_str(&s[i..comment_end]);
            i = comment_end;
            continue;
        }

        let is_image = b == b'!' && i + 1 < end && bytes[i + 1] == b'[';
        let is_link = b == b'[';

        if is_image || is_link {
            let bracket_start = if is_image { i + 1 } else { i };
            if let Some(bracket_end) = index.matching_bracket(bracket_start).filter(|&e| e < end) {
                let raw_label = &s[bracket_start + 1..bracket_end];
                if bracket_end + 1 < end && bytes[bracket_end + 1] == b'(' {
                    if let Some(parsed) = index
                        .parse_paren_destination(full, bracket_end + 1, paren_cache)
                        .filter(|p| p.close_paren < end)
                    {
                        if is_image {
                            if rewrite.include_images {
                                if let ResolvedUrl::Resolved(cleaned) =
                                    resolve_and_clean_url(parsed.dest, rewrite.image_base_url)
                                {
                                    out.push_str("![");
                                    out.push_str(raw_label);
                                    out.push_str("](");
                                    out.push_str(&format_destination(&cleaned));
                                    out.push_str(parsed.title_suffix);
                                    out.push(')');
                                }
                            }
                        } else {
                            let mut rewritten_label = String::new();
                            rewrite_inline_segment_slice(
                                full,
                                bracket_start + 1,
                                bracket_end,
                                index,
                                paren_cache,
                                depth + 1,
                                rewrite,
                                uses,
                                &mut rewritten_label,
                            );
                            if !rewrite.include_links {
                                out.push_str(&rewritten_label);
                            } else if rewritten_label.trim().is_empty()
                                && !raw_label.trim().is_empty()
                            {
                                // Label consisted solely of a dropped image; drop the empty link wrapper.
                            } else {
                                match resolve_and_clean_url(parsed.dest, rewrite.link_base_url) {
                                    ResolvedUrl::Resolved(cleaned) => {
                                        out.push('[');
                                        out.push_str(&rewritten_label);
                                        out.push_str("](");
                                        out.push_str(&format_destination(&cleaned));
                                        out.push_str(parsed.title_suffix);
                                        out.push(')');
                                    }
                                    ResolvedUrl::Drop | ResolvedUrl::UnwrapText => {
                                        out.push_str(&rewritten_label);
                                    }
                                }
                            }
                        }
                        i = parsed.close_paren + 1;
                        continue;
                    }
                }
                if !rewrite.definitions.is_empty() {
                    if let Some((label, ref_end)) =
                        reference_label(s, bracket_start, bracket_end, end, index)
                    {
                        let label = normalize_ref_label(label);
                        if let Some(definition) = rewrite.definitions.get(&label) {
                            let available = definition.is_some();
                            uses.entry(label.clone()).or_insert(false);
                            if is_image {
                                if rewrite.include_images && available {
                                    out.push_str(&s[i..ref_end]);
                                    uses.insert(label, true);
                                }
                            } else {
                                let mut display = String::new();
                                rewrite_inline_segment_slice(
                                    full,
                                    bracket_start + 1,
                                    bracket_end,
                                    index,
                                    paren_cache,
                                    depth + 1,
                                    rewrite,
                                    uses,
                                    &mut display,
                                );
                                if rewrite.include_links
                                    && available
                                    && (!display.trim().is_empty() || raw_label.trim().is_empty())
                                {
                                    out.push('[');
                                    out.push_str(&display);
                                    out.push(']');
                                    let suffix = &s[bracket_end + 1..ref_end];
                                    if display == raw_label
                                        || (!suffix.is_empty() && suffix != "[]")
                                    {
                                        out.push_str(suffix);
                                    } else {
                                        out.push('[');
                                        out.push_str(raw_label);
                                        out.push(']');
                                    }
                                    uses.insert(label, true);
                                } else {
                                    out.push_str(&display);
                                }
                            }
                            i = ref_end;
                            continue;
                        }
                    }
                }
            }
        }

        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
}

pub(super) fn count_byte_run(bytes: &[u8], start: usize, target: u8) -> usize {
    bytes[start..].iter().take_while(|&&b| b == target).count()
}

pub(super) struct ParenDestination<'a> {
    pub(super) dest: &'a str,
    pub(super) title_suffix: &'a str,
    pub(super) close_paren: usize,
}

#[derive(Clone, Copy)]
struct CachedAngleDest {
    start: usize,
    end: usize,
    resolved: Option<(usize, usize)>,
}

#[derive(Default)]
pub(super) struct ParenScanCache {
    // Cached `<...>` destination scan `(start, gt_or_end, resolved (title_end, close_paren))`.
    gt: Option<CachedAngleDest>,
    // `(scan_start, quote_pos_or_end, resolved_close_paren)` for `"..."`, `'...'`, `(...)`.
    titles: [Option<(usize, usize, Option<usize>)>; 3],
}

#[derive(Clone, Copy)]
enum BareDestEnd {
    CloseParen(usize),
    Whitespace(usize),
}

fn parse_paren_destination_cached<'a>(
    s: &'a str,
    open_paren: usize,
    bare_dest: Option<&HashMap<usize, BareDestEnd>>,
    mut cache: Option<&mut ParenScanCache>,
) -> Option<ParenDestination<'a>> {
    let bytes = s.as_bytes();
    let mut i = open_paren + 1;

    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }

    let (dest, after_dest) = if bytes[i] == b'<' {
        let start = i + 1;
        let cached_gt = cache.as_deref().and_then(|c| c.gt);
        if let Some(hit) = cached_gt {
            if hit.start <= start && start < hit.end {
                return hit
                    .resolved
                    .map(|(title_end, close_paren)| ParenDestination {
                        dest: &s[start..hit.end],
                        title_suffix: &s[hit.end + 1..title_end],
                        close_paren,
                    });
            }
        }
        let mut j = start;
        while j < bytes.len() {
            if let Some(hit) = cached_gt {
                if j == hit.start {
                    if let Some(c) = cache {
                        c.gt = Some(CachedAngleDest { start, ..hit });
                    }
                    return hit
                        .resolved
                        .map(|(title_end, close_paren)| ParenDestination {
                            dest: &s[start..hit.end],
                            title_suffix: &s[hit.end + 1..title_end],
                            close_paren,
                        });
                }
            }
            if bytes[j] == b'\\' && j + 1 < bytes.len() {
                j += 2;
                continue;
            }
            if bytes[j] == b'>' || bytes[j] == b'\n' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'>' {
            if let Some(c) = cache {
                c.gt = Some(CachedAngleDest {
                    start,
                    end: j,
                    resolved: None,
                });
            }
            return None;
        }
        let res = parse_paren_title_and_close(s, j + 1, cache.as_deref_mut());
        if let Some(c) = cache {
            c.gt = Some(CachedAngleDest {
                start,
                end: j,
                resolved: res.map(|(suffix, cp)| (j + 1 + suffix.len(), cp)),
            });
        }
        let (title_suffix, close_paren) = res?;
        return Some(ParenDestination {
            dest: &s[start..j],
            title_suffix,
            close_paren,
        });
    } else if i == open_paren + 1 {
        if let Some(map) = bare_dest {
            match map.get(&open_paren).copied() {
                Some(BareDestEnd::CloseParen(close_paren)) if close_paren < bytes.len() => {
                    return Some(ParenDestination {
                        dest: &s[i..close_paren],
                        title_suffix: "",
                        close_paren,
                    });
                }
                Some(BareDestEnd::Whitespace(ws)) if ws < bytes.len() => (&s[i..ws], ws),
                _ => return None,
            }
        } else {
            scan_bare_destination(s, i)?
        }
    } else {
        scan_bare_destination(s, i)?
    };

    let (title_suffix, close_paren) = parse_paren_title_and_close(s, after_dest, cache)?;
    Some(ParenDestination {
        dest,
        title_suffix,
        close_paren,
    })
}

fn scan_bare_destination(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    let mut j = start;
    let mut paren_depth = 0usize;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' if j + 1 < bytes.len() => j += 2,
            b'(' => {
                paren_depth += 1;
                j += 1;
            }
            b')' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
                j += 1;
            }
            c if c.is_ascii_whitespace() => break,
            _ => j += 1,
        }
    }
    (paren_depth == 0).then_some((&s[start..j], j))
}

fn parse_paren_title_and_close<'a>(
    s: &'a str,
    suffix_start: usize,
    cache: Option<&mut ParenScanCache>,
) -> Option<(&'a str, usize)> {
    let bytes = s.as_bytes();
    let mut j = suffix_start;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= bytes.len() {
        return None;
    }
    if bytes[j] == b')' {
        return Some(("", j));
    }
    if j == suffix_start {
        return None;
    }

    // Optional link title: "...", '...', or (...)
    let (slot, close_quote) = match bytes[j] {
        b'"' => (0, b'"'),
        b'\'' => (1, b'\''),
        b'(' => (2, b')'),
        _ => return None,
    };
    let t_start = j + 1;
    let cached_title = cache.as_deref().and_then(|c| c.titles[slot]);
    if let Some((cs, ce, res)) = cached_title {
        if cs <= t_start && t_start < ce {
            return res.map(|cp| (&s[suffix_start..ce + 1], cp));
        }
    }
    j = t_start;
    while j < bytes.len() {
        if let Some((cs, ce, res)) = cached_title {
            if j == cs {
                if let Some(c) = cache {
                    c.titles[slot] = Some((t_start, ce, res));
                }
                return res.map(|cp| (&s[suffix_start..ce + 1], cp));
            }
        }
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if bytes[j] == close_quote {
            break;
        }
        j += 1;
    }
    if j >= bytes.len() {
        if let Some(c) = cache {
            c.titles[slot] = Some((t_start, bytes.len(), None));
        }
        return None;
    }
    let quote_pos = j;
    let title_end = quote_pos + 1;
    j = title_end;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    let res = (j < bytes.len() && bytes[j] == b')').then_some(j);
    if let Some(c) = cache {
        c.titles[slot] = Some((t_start, quote_pos, res));
    }
    res.map(|cp| (&s[suffix_start..title_end], cp))
}

/// Visit inline link (and optionally image) labels and destinations outside code spans,
/// fenced blocks, and indented code.
pub(super) fn visit_inline_destinations(
    markdown: &str,
    include_images: bool,
    mut visit: impl FnMut(&str, &str),
) {
    let mut code = MarkdownCodeTracker::default();
    for line in markdown.lines() {
        if code.step(line) || !line.contains("](") {
            continue;
        }
        let bytes = line.as_bytes();
        let index = InlineMarkdownIndex::build(line, 0, line.len());
        let mut paren_cache = ParenScanCache::default();
        let mut brackets = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
                b'`' => {
                    let run = count_byte_run(bytes, i, b'`');
                    i = index
                        .find_backtick_close(i + run, run, bytes.len())
                        .unwrap_or(i + run);
                }
                b'[' => {
                    brackets.push(i);
                    i += 1;
                }
                b']' => {
                    if let Some(start) = brackets.pop() {
                        if bytes.get(i + 1) == Some(&b'(') {
                            if let Some(link) =
                                index.parse_paren_destination(line, i + 1, &mut paren_cache)
                            {
                                let is_image = start > 0 && bytes[start - 1] == b'!';
                                if include_images || !is_image {
                                    visit(&line[start + 1..i], link.dest);
                                    if !is_image {
                                        brackets.clear();
                                    }
                                }
                                i = link.close_paren + 1;
                                continue;
                            }
                        }
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
    }
}

/// Visit inline link labels and destinations outside code spans, fenced blocks, and indented code.
pub(crate) fn visit_inline_links(markdown: &str, visit: impl FnMut(&str, &str)) {
    visit_inline_destinations(markdown, false, visit);
}

fn flush_plain_text_segment(
    segment: &mut String,
    defined_refs: &HashSet<String>,
    lines: &mut Vec<String>,
    blank_run: &mut usize,
) {
    if segment.is_empty() {
        return;
    }
    for raw_line in segment.lines() {
        let stripped = strip_line_markdown(raw_line.trim_end(), defined_refs);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            *blank_run += 1;
            if *blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
            continue;
        }
        *blank_run = 0;
        lines.push(trimmed.to_string());
    }
    segment.clear();
}

fn sync_blocks_through_offset(
    md: &str,
    target_i: usize,
    cur_line_end: &mut usize,
    blocks: &mut MarkdownBlocks,
) {
    while *cur_line_end < target_i && *cur_line_end < md.len() {
        let next_end = md[*cur_line_end..]
            .find('\n')
            .map(|n| *cur_line_end + n + 1)
            .unwrap_or(md.len());
        let skipped = md[*cur_line_end..next_end].trim_end_matches(['\r', '\n']);
        blocks.step(skipped);
        *cur_line_end = next_end;
    }
}

fn markdown_to_plain_text(md: &str) -> String {
    let defined_refs = collect_defined_ref_labels(md);
    let bytes = md.as_bytes();
    let backticks = LineBacktickIndex::build(bytes, 0, bytes.len());
    let mut blocks = MarkdownBlocks::default();
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    let mut non_code = String::with_capacity(md.len().min(4096));
    let mut i = 0usize;
    let mut cur_line_end = 0usize;
    let mut at_line_start = true;
    let mut no_close_comment = false;
    let mut no_close_script = false;
    let mut no_close_style = false;

    while i < bytes.len() {
        if at_line_start {
            let line_end = md[i..].find('\n').map(|n| i + n + 1).unwrap_or(bytes.len());
            let raw_line = md[i..line_end].trim_end_matches(['\r', '\n']);
            cur_line_end = line_end;
            let md_line = blocks.step(raw_line);
            if matches!(md_line, MarkdownLine::Code) {
                flush_plain_text_segment(&mut non_code, &defined_refs, &mut lines, &mut blank_run);
                match blocks.last_code_kind() {
                    CodeLineKind::FenceOpening | CodeLineKind::FenceClosing => {}
                    CodeLineKind::FenceBody | CodeLineKind::IndentedCode => {
                        let content = &raw_line[blocks.last_quote_prefix_len()..];
                        lines.push(content.trim_end().to_string());
                        blank_run = 0;
                    }
                    CodeLineKind::Text => {}
                }
                i = line_end;
                continue;
            }
            if matches!(md_line, MarkdownLine::Text)
                && blocks.last_link_ref_def_offset().is_some_and(|off| {
                    parse_link_ref_definition(&raw_line[off..])
                        .is_some_and(|definition| !definition.bare_destination)
                })
            {
                i = line_end;
                continue;
            }
            at_line_start = false;
        }

        if bytes[i] == b'\n' {
            non_code.push('\n');
            at_line_start = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'`' {
            let run = count_byte_run(bytes, i, b'`');
            if let Some(close_end) = backticks
                .as_ref()
                .and_then(|bt| bt.find_close(i + run, run, bytes.len()))
            {
                if !md[i..close_end].contains("\n\n") {
                    non_code.push_str(&md[i..close_end]);
                    i = close_end;
                    sync_blocks_through_offset(md, i, &mut cur_line_end, &mut blocks);
                    continue;
                }
            }
            non_code.push_str(&md[i..i + run]);
            i += run;
            continue;
        }
        if bytes[i] == b'<' {
            if !no_close_comment && md[i..].starts_with("<!--") {
                if let Some(end) = md[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    sync_blocks_through_offset(md, i, &mut cur_line_end, &mut blocks);
                    continue;
                }
                no_close_comment = true;
            }
            let prev_is_ident = i > 0
                && matches!(bytes[i - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':');
            if !prev_is_ident {
                if let Some((tag_len, block_break)) =
                    match_html_or_mdx_tag(&md[i..], &mut no_close_script, &mut no_close_style)
                {
                    if block_break && !non_code.is_empty() && !non_code.ends_with('\n') {
                        non_code.push('\n');
                    }
                    i += tag_len;
                    sync_blocks_through_offset(md, i, &mut cur_line_end, &mut blocks);
                    continue;
                }
            }
        }
        let ch = md[i..].chars().next().unwrap();
        non_code.push(ch);
        i += ch.len_utf8();
    }

    flush_plain_text_segment(&mut non_code, &defined_refs, &mut lines, &mut blank_run);
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }

    lines.join("\n")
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
    const BLOCK_HTML_TAGS: &[&str] = &[
        "article",
        "aside",
        "audio",
        "blockquote",
        "br",
        "caption",
        "center",
        "col",
        "colgroup",
        "dd",
        "details",
        "div",
        "dl",
        "dt",
        "figcaption",
        "figure",
        "footer",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "iframe",
        "img",
        "li",
        "main",
        "nav",
        "ol",
        "p",
        "picture",
        "pre",
        "script",
        "section",
        "source",
        "style",
        "summary",
        "svg",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "tr",
        "track",
        "ul",
        "video",
    ];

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
    let after = *bytes.get(j)?;
    if !matches!(after, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let is_inline_html = INLINE_HTML_TAGS.binary_search(&lower.as_str()).is_ok();
    let is_block_html = !is_inline_html && BLOCK_HTML_TAGS.binary_search(&lower.as_str()).is_ok();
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
                if !is_close && matches!(lower.as_str(), "script" | "style") {
                    let missing = if lower == "script" {
                        no_close_script
                    } else {
                        no_close_style
                    };
                    if !*missing {
                        let close_pat: &[u8] = if lower == "script" {
                            b"</script>"
                        } else {
                            b"</style>"
                        };
                        if let Some(rel) = find_ascii_ci(&bytes[total..], close_pat) {
                            total += rel + close_pat.len();
                        } else {
                            *missing = true;
                        }
                    }
                }
                let block_break = is_mdx || !is_inline_html;
                return Some((total, block_break));
            }
            None => {}
        }
        j += 1;
    }
    None
}

pub(super) fn collect_defined_ref_labels(md: &str) -> HashSet<String> {
    if !md.contains("]:") {
        return HashSet::new();
    }
    let mut blocks = MarkdownBlocks::default();
    md.lines()
        .filter_map(|line| {
            matches!(blocks.step(line), MarkdownLine::Text)
                .then(|| blocks.last_link_ref_def_offset())
                .flatten()
                .and_then(|off| parse_link_ref_definition(&line[off..]))
                .filter(|definition| !definition.bare_destination)
                .map(|definition| normalize_ref_label(definition.label))
        })
        .collect()
}

fn strip_line_markdown(line: &str, defined_refs: &HashSet<String>) -> String {
    let trimmed = line.trim_start();
    let without_heading = {
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            strip_trailing_atx_hashes(trimmed[hashes + 1..].trim())
        } else {
            trimmed
        }
    };
    let without_quote = without_heading.trim_start_matches(['>', ' ']).trim_start();
    let mut out = String::with_capacity(without_quote.len());
    strip_inline_markdown(without_quote, defined_refs, &mut out);
    out
}

fn strip_inline_markdown(s: &str, defined_refs: &HashSet<String>, out: &mut String) {
    let index = InlineMarkdownIndex::build(s, 0, s.len());
    let mut paren_cache = ParenScanCache::default();
    strip_inline_markdown_slice(
        s,
        0,
        s.len(),
        &index,
        &mut paren_cache,
        0,
        defined_refs,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn strip_inline_markdown_slice(
    full: &str,
    start: usize,
    end: usize,
    index: &InlineMarkdownIndex,
    paren_cache: &mut ParenScanCache,
    depth: usize,
    defined_refs: &HashSet<String>,
    out: &mut String,
) {
    if depth >= MAX_INLINE_NESTING {
        out.push_str(&full[start..end]);
        return;
    }
    let s = &full[..end];
    let bytes = s.as_bytes();
    let mut i = start;
    let mut no_more_bold = false;
    let mut no_more_strike = false;
    while i < end {
        if bytes[i] == b'`' {
            let run = count_byte_run(bytes, i, b'`');
            if let Some(close_end) = index.find_backtick_close(i + run, run, end) {
                out.push_str(&s[i + run..close_end - run]);
                i = close_end;
                continue;
            }
            i += run;
            continue;
        }
        if matches!(bytes.get(i..i + 2), Some(b"**" | b"~~")) {
            let is_bold = &bytes[i..i + 2] == b"**";
            let exhausted = if is_bold {
                &mut no_more_bold
            } else {
                &mut no_more_strike
            };
            if !*exhausted {
                let marker = if is_bold { "**" } else { "~~" };
                if let Some(rel) = s[i + 2..].find(marker) {
                    if rel > 0 {
                        strip_inline_markdown_slice(
                            full,
                            i + 2,
                            i + 2 + rel,
                            index,
                            paren_cache,
                            depth + 1,
                            defined_refs,
                            out,
                        );
                        i = i + 2 + rel + 2;
                        continue;
                    }
                } else {
                    *exhausted = true;
                }
            }
        }
        let is_image = bytes[i] == b'!' && i + 1 < end && bytes[i + 1] == b'[';
        let is_link = bytes[i] == b'[';
        if is_image || is_link {
            let bracket_start = if is_image { i + 1 } else { i };
            if let Some(bracket_end) = index.matching_bracket(bracket_start).filter(|&e| e < end) {
                if bracket_end + 1 < end && bytes[bracket_end + 1] == b'(' {
                    if let Some(parsed) = index
                        .parse_paren_destination(full, bracket_end + 1, paren_cache)
                        .filter(|p| p.close_paren < end)
                    {
                        strip_inline_markdown_slice(
                            full,
                            bracket_start + 1,
                            bracket_end,
                            index,
                            paren_cache,
                            depth + 1,
                            defined_refs,
                            out,
                        );
                        i = parsed.close_paren + 1;
                        continue;
                    }
                } else if !defined_refs.is_empty() {
                    if let Some((reference, ref_end)) =
                        reference_label(s, bracket_start, bracket_end, end, index)
                    {
                        if defined_refs.contains(&normalize_ref_label(reference)) {
                            strip_inline_markdown_slice(
                                full,
                                bracket_start + 1,
                                bracket_end,
                                index,
                                paren_cache,
                                depth + 1,
                                defined_refs,
                                out,
                            );
                            i = ref_end;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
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

    // 1. ParenScanCache `<...>` cache hits (forward and reverse) preserve `title_suffix`.
    let nested_angle = "(<outer (<inner> \"My Title\")";
    let mut cache = ParenScanCache::default();
    let first = parse_paren_destination_cached(nested_angle, 0, None, Some(&mut cache)).unwrap();
    assert_eq!(first.dest, "outer (<inner");
    assert_eq!(first.title_suffix, " \"My Title\"");
    let inner_open = nested_angle.find("(<inner").unwrap();
    let cached_fwd =
        parse_paren_destination_cached(nested_angle, inner_open, None, Some(&mut cache)).unwrap();
    assert_eq!(cached_fwd.dest, "inner");
    assert_eq!(cached_fwd.title_suffix, " \"My Title\"");
    assert_eq!(cached_fwd.close_paren, first.close_paren);

    let mut rev_cache = ParenScanCache::default();
    let rev_inner =
        parse_paren_destination_cached(nested_angle, inner_open, None, Some(&mut rev_cache))
            .unwrap();
    let rev_outer =
        parse_paren_destination_cached(nested_angle, 0, None, Some(&mut rev_cache)).unwrap();
    assert_eq!(rev_inner.title_suffix, " \"My Title\"");
    assert_eq!(rev_outer.title_suffix, " \"My Title\"");
    assert_eq!(rev_outer.close_paren, rev_inner.close_paren);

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
    assert!(parse_link_ref_definition(&format!("[{}]: /ok", "a".repeat(999))).is_some());
    assert!(parse_link_ref_definition(&format!("[{}]: /too-long", "a".repeat(1_000))).is_none());
    assert!(parse_link_ref_definition("[outer [inner]]: /bad").is_none());
    assert!(parse_link_ref_definition(r"[escaped \[ok\]]: /good").is_some());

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

    // 3. Standalone skip link detection via InlineMarkdownIndex.
    assert!(is_standalone_markdown_skip_link("[Skip to content](#main)"));
    assert!(!is_standalone_markdown_skip_link(
        "[Skip to content](https://example.org)"
    ));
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

    // Clean scope escapes brackets in synthesized `# ...` while keeping `doc.title` verbatim.
    let doc = super::extract_document(md, &base, Some("text/markdown"), &ExtractOptions::default())
        .unwrap();
    assert_eq!(doc.title.as_deref(), Some("Using callbacks[i](payload)"));
    assert!(
        doc.content.starts_with(r"# Using callbacks\[i\](payload)"),
        "{:?}",
        doc.content
    );

    // `--find payload` finds 1 match (not swallowed as a Markdown link destination).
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

    // `--no-links` keeps `payload` intact in the promoted title.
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

    // Full scope preserves raw frontmatter verbatim.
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
