use anyhow::Result;
use url::Url;

use super::dom::ParsedHtml;
use super::markdown::{compact_markdown, format_destination};
use super::url::{resolve_and_clean_url, ResolvedUrl};
use super::{
    ExtractOptions, ExtractedDocument, ExtractedDocumentDraft, ExtractionScope, FeedBoundary,
    OutputFormat,
};

const MAX_FEED_ITEMS: usize = 50;
const MAX_FEED_EXCERPT_BYTES: usize = 360;
const MAX_XML_DEPTH: usize = 64;

/// Returns `true` only when `body` actually parses as a supported XML (RSS/Atom/RDF,
/// with an explicitly closed root element) or JSON Feed for the given `Content-Type`
/// header (or when `content_type` is absent).
pub(crate) fn is_parseable_feed(body: &str, content_type: Option<&str>) -> bool {
    let mime = super::extract_mime(content_type);
    match mime.as_deref() {
        Some("application/feed+json") => parse_json_feed(body, 0, false).is_some(),
        Some("application/json") => parse_json_feed(body, 0, true).is_some(),
        Some(
            "application/rss+xml"
            | "application/atom+xml"
            | "application/rdf+xml"
            | "application/xml"
            | "text/xml",
        ) => is_parseable_xml_feed(body),
        None => is_parseable_xml_feed(body) || parse_json_feed(body, 0, true).is_some(),
        _ => false,
    }
}

fn extract_feed_inner(
    body: &str,
    page_url: &Url,
    mime: Option<&str>,
    options: &ExtractOptions,
    fallback_plain: bool,
) -> Option<ExtractedDocumentDraft> {
    let passthrough =
        options.scope == ExtractionScope::Full || options.format == OutputFormat::Html;
    if passthrough && fallback_plain {
        return Some(ExtractedDocumentDraft::literal(ExtractedDocument::plain(
            None,
            body.to_string(),
            false,
        )));
    }
    let limit = if passthrough {
        0
    } else {
        options.max_entries.unwrap_or(MAX_FEED_ITEMS)
    };
    let parsed = match mime {
        Some("application/feed+json") => parse_json_feed(body, limit, false),
        Some("application/json") => parse_json_feed(body, limit, true),
        _ => parse_xml_feed(body, limit),
    };
    match parsed {
        Some(_) if passthrough => Some(ExtractedDocumentDraft::literal(ExtractedDocument::plain(
            None,
            body.to_string(),
            false,
        ))),
        Some(feed) => Some(render_parsed_feed(feed, page_url, options).into()),
        None if fallback_plain => Some(ExtractedDocumentDraft::literal(ExtractedDocument::plain(
            None,
            body.to_string(),
            false,
        ))),
        None => None,
    }
}

/// Single-pass feed detection and extraction used by `extract_document_core` so
/// `application/json` JSON Feeds are never parsed more than once.
pub(super) fn try_extract_feed_draft(
    body: &str,
    page_url: &Url,
    mime: Option<&str>,
    options: &ExtractOptions,
) -> Result<Option<ExtractedDocumentDraft>> {
    let fallback_plain = match mime {
        Some(
            "application/rss+xml"
            | "application/atom+xml"
            | "application/rdf+xml"
            | "application/feed+json",
        ) => true,
        Some("application/xml" | "text/xml") if detect_xml_feed_root(body).is_some() => true,
        Some("application/json") => false,
        _ => return Ok(None),
    };
    Ok(extract_feed_inner(
        body,
        page_url,
        mime,
        options,
        fallback_plain,
    ))
}

pub fn extract_feed(
    body: &str,
    page_url: &Url,
    mime: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocument> {
    Ok(extract_feed_inner(body, page_url, mime, options, true)
        .expect("fallback_plain always yields a document")
        .document)
}

fn render_parsed_feed(
    feed: ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
) -> ExtractedDocument {
    let inner = options.without_projection_or_slice();
    let budget = if options.focus.is_none()
        && options.find.is_none()
        && options.sections.is_empty()
        && !options.outline
        && options.offset == 0
    {
        options.max_bytes.unwrap_or(usize::MAX)
    } else {
        usize::MAX
    };
    let total = feed.total_entries;
    let (parts, any_omitted) = match options.format {
        // Fragments are compacted separately so adjacent equal entry titles survive.
        OutputFormat::Markdown => {
            render_feed_markdown(&feed, page_url, &inner, options.find.as_deref())
        }
        OutputFormat::Text => render_feed_text(&feed, page_url, &inner, options.find.as_deref()),
        OutputFormat::Html | OutputFormat::Axtree => unreachable!(),
    };
    let header = parts.len() - feed.items.len();
    let mut rendered = String::new();
    let mut ends = Vec::new();
    let mut clipped = false;
    let mut blocked = None;
    let mut shown = 0;
    for (i, mut part) in parts.into_iter().enumerate() {
        if super::strips_concealed_unicode(options) {
            super::strip_concealed_unicode(&mut part);
        }
        if part.is_empty() {
            continue;
        }
        let separator = if rendered.is_empty() { "" } else { "\n\n" };
        if rendered.len() + separator.len() + part.len() > budget {
            clipped = true;
            if part.len() > budget {
                blocked = Some(rendered.len() + separator.len() + part.len());
            }
            break;
        }
        rendered.push_str(separator);
        rendered.push_str(&part);
        ends.push(FeedBoundary {
            end: rendered.len(),
            next_offset: Some(rendered.len()),
        });
        shown += usize::from(i >= header);
    }
    let resume = (clipped && blocked.is_none() && !rendered.is_empty()).then_some(rendered.len());
    if blocked.is_some() {
        if let Some(last) = ends.last_mut() {
            last.next_offset = None;
        }
    }
    let truncated = clipped || shown < total;
    let warning = truncated.then(|| {
        if options.format == OutputFormat::Markdown
            && shown < total
            && options.focus.is_none()
            && options.find.is_none()
            && options.sections.is_empty()
            && options.offset == 0
        {
            let separator = if rendered.is_empty() { "" } else { "\n\n" };
            let note = format!("{separator}_Showing {shown} of {total} entries._");
            if rendered.len() + note.len() <= budget {
                rendered.push_str(&note);
                ends.push(FeedBoundary {
                    end: rendered.len(),
                    next_offset: resume,
                });
            }
        }
        let mut message = format!("feed contains {total} entries; showing first {shown}");
        if let Some(minimum) = blocked {
            message.push_str(&format!("; {}", oversized_part(minimum)));
        }
        message
    });
    // An explicit entry cap is an intentional selection. A byte cut still
    // warrants a warning, even if the user also supplied an entry cap.
    let warning = warning.filter(|_| clipped || options.max_entries.is_none());
    let mut doc = ExtractedDocument::plain(feed.title, rendered, truncated).with_warning(warning);
    doc.source_incomplete |= feed.incomplete || any_omitted;
    if !options.outline {
        doc.feed_ends = Some(ends);
        doc.next_offset = resume;
    }
    doc
}

fn oversized_part(minimum: usize) -> String {
    format!("next feed item exceeds the byte limit. Retry this page with --max-bytes {minimum} or --scope full")
}

// The header and each entry are atomic, including embedded headings and
// paragraph breaks. Select parts before spending any of the output budget.
// Returns the pre-projection content when projection replaced `doc.content`.
pub(super) fn project(
    doc: &mut ExtractedDocument,
    options: &ExtractOptions,
    redact: bool,
) -> Option<String> {
    use super::focus;
    if options.sections.is_empty() && options.focus.is_none() && options.offset == 0 {
        doc.slice_origin.source_bytes = doc.content.len();
        return None;
    }
    let ends = doc.feed_ends.take().unwrap();
    let source = std::mem::take(&mut doc.content);
    let mut start = 0;
    let parts: Vec<_> = ends
        .iter()
        .map(|boundary| {
            let end = boundary.end;
            let part = (start, &source[start..end]);
            start = end + 2;
            part
        })
        .collect();
    let mut masks = vec![1; parts.len()];
    let mut budget = options.max_bytes.unwrap_or(usize::MAX);
    if !options.sections.is_empty() {
        // Map nested heading hits back to their enclosing entry.
        let headings: Vec<_> = focus::heading_boundaries(&source).collect();
        let (membership, matches, _) = focus::select_sections(
            headings.iter().map(|h| (h.label.as_ref(), h.level)),
            &options.sections,
            redact,
        );
        if !matches.iter().any(|m| m.matched) {
            doc.content = source;
            return None;
        }
        masks.fill(0);
        for (h, mask) in headings.iter().zip(membership) {
            let idx = ends.partition_point(|boundary| boundary.end <= h.start);
            masks[idx] |= mask;
        }
        doc.section_matches = matches;
    } else if let Some(query) = &options.focus {
        budget = options.max_bytes.unwrap_or(focus::DEFAULT_FOCUS_MAX_BYTES);
        let terms: std::collections::HashSet<_> = focus::scoring_terms(query).into_iter().collect();
        let phrase = focus::priority_phrase(query);
        let is_markdown = options.format == OutputFormat::Markdown;
        let mut best = 0;
        for (mask, (_, part)) in masks.iter_mut().zip(&parts) {
            *mask = 0;
            focus::for_each_term_span(part, |_, _, term| {
                if terms.contains(term) {
                    *mask = 1;
                }
            });
            if phrase.as_deref().is_some_and(|p| {
                p.contains(' ')
                    && p.split_whitespace().any(|word| {
                        focus::atomic_identifier(word)
                            && focus::phrase_span_for_mode(part, Some(word), is_markdown).is_some()
                    })
            }) {
                *mask = 1;
            }
            if focus::phrase_span_for_mode(part, phrase.as_deref(), is_markdown).is_some() {
                *mask = 2;
            } else if phrase.as_deref().is_some_and(focus::atomic_identifier) {
                *mask = 0;
            }
            best = best.max(*mask);
        }
        if best == 0 {
            doc.focus_outcome = Some(super::FocusOutcome::NoMatch);
            if options.condense_focus_misses {
                doc.truncated = false;
                let _ = super::apply_document_projection(doc, super::focus_stub(budget));
                doc.feed_ends = Some(vec![FeedBoundary {
                    end: doc.content.len(),
                    next_offset: None,
                }]);
                return Some(source);
            }
            doc.warning = Some("focus query matched no entries, showing feed prefix".into());
        }
        for mask in &mut masks {
            *mask = u16::from(*mask == best);
        }
    }
    let mut output_ends = Vec::new();
    let mut clipped = false;
    let mut blocked = None;
    let mut section_offset = 0;
    for ((start, part), mask) in parts.into_iter().zip(masks) {
        if mask == 0 {
            continue;
        }
        let offset = if options.sections.is_empty() {
            start
        } else {
            let relative = section_offset;
            section_offset += part.len() + 2;
            relative
        };
        if offset < options.offset {
            continue;
        }
        let sep = if doc.content.is_empty() { "" } else { "\n\n" };
        let begin = doc.content.len() + sep.len();
        if !clipped && part.len() > budget && options.focus.is_none() && options.sections.is_empty()
        {
            blocked = Some(begin + part.len());
        }
        if clipped || begin + part.len() > budget {
            clipped = true;
            focus::account_section(&mut doc.section_matches, mask, 0..0, true);
            continue;
        }
        if doc.content.is_empty() {
            doc.slice_origin.start_offset = start;
        }
        doc.content.push_str(sep);
        doc.content.push_str(part);
        output_ends.push(FeedBoundary {
            end: doc.content.len(),
            next_offset: (options.focus.is_none() && options.sections.len() <= 1)
                .then_some(offset + part.len()),
        });
        focus::account_section(
            &mut doc.section_matches,
            mask,
            begin..doc.content.len(),
            false,
        );
    }
    if let Some(minimum) = blocked {
        doc.warning = Some(oversized_part(minimum));
        if let Some(last) = output_ends.last_mut() {
            last.next_offset = None;
        }
    }
    doc.next_offset = output_ends
        .last()
        .filter(|_| clipped)
        .and_then(|b| b.next_offset);
    doc.truncated |= clipped;
    doc.slice_origin.source_bytes = doc.content.len();
    doc.feed_ends = Some(output_ends);
    Some(source)
}

struct ParsedFeed {
    title: Option<String>,
    description: Option<FeedBody>,
    items: Vec<FeedItem>,
    total_entries: usize,
    incomplete: bool,
}

struct FeedItem {
    title: String,
    link: Option<String>,
    published: Option<String>,
    summary: Option<FeedBody>,
    content: Option<FeedBody>,
    alt_content: Option<FeedBody>,
    prefer_content_primary: bool,
}

#[derive(PartialEq, Eq)]
enum FeedBody {
    Html(String),
    Plain(String),
}

fn excerpt(mut body: String, markdown: bool) -> (String, bool) {
    if body.len() <= MAX_FEED_EXCERPT_BYTES {
        return (body, false);
    }
    let limit = MAX_FEED_EXCERPT_BYTES - '…'.len_utf8();
    let prefix = &body[..super::floor_char_boundary(&body, limit)];
    let mut cut = prefix
        .rfind("\n\n")
        .or_else(|| {
            prefix
                .rmatch_indices(['.', '!', '?'])
                .find(|&(i, _)| body[i + 1..].starts_with(char::is_whitespace))
                .map(|(i, _)| i + 1)
        })
        .or_else(|| prefix.rfind(char::is_whitespace).filter(|&i| i > 0))
        .unwrap_or(prefix.len());
    let mut fence_close = None;
    if markdown {
        if let Some(fence) = super::markdown::open_fence_info_at(prefix, cut) {
            if fence.open_line_start > 0 {
                cut = fence.open_line_start;
            } else {
                let close = fence.closing_line();
                cut = super::floor_char_boundary(
                    prefix,
                    cut.min(limit.saturating_sub(close.len() + 2)),
                );
                if cut < fence.open_line_end {
                    cut = 0;
                } else {
                    fence_close = Some(close);
                }
            }
        } else if let Some(start) = prefix[..cut].rfind('[') {
            let tail = &prefix[start..cut];
            let closed = tail
                .split_once("](")
                .map_or_else(|| tail.contains(']'), |(_, u)| u.contains(')'));
            if !closed && start > 0 {
                cut = start.saturating_sub(usize::from(prefix[..start].ends_with('!')));
            }
        }
    }
    let mut kept = body[..cut].trim_end();
    if markdown && fence_close.is_none() {
        while let Some((head, tail)) = kept.rsplit_once('\n') {
            if tail.trim_start().starts_with('#') && !head.trim().is_empty() {
                kept = head.trim_end();
            } else {
                break;
            }
        }
    }
    body.truncate(kept.len());
    if let Some(close) = fence_close {
        body.push('\n');
        body.push_str(&close);
        body.push('\n');
    }
    body.push('…');
    (body, true)
}

struct BodyCoverage {
    tokens: Vec<String>,
    urls: std::collections::HashSet<String>,
}

fn is_gfm_table_delimiter_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed.contains('-')
        && trimmed.contains('|')
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

fn strip_markdown_block_prefix(mut line: &str) -> Option<&str> {
    loop {
        line = line.trim_start();
        if line.is_empty()
            || super::markdown::is_thematic_break(line, false)
            || is_gfm_table_delimiter_line(line)
            || super::markdown::is_empty_atx_heading(line)
        {
            return None;
        }
        if let Some(rest) = line.strip_prefix('>') {
            line = rest;
            continue;
        }
        if let Some(rest) = super::focus::strip_list_marker(line) {
            line = rest;
            continue;
        }
        if let Some((_, _, heading_text)) = super::markdown::split_atx_heading(line) {
            return Some(heading_text);
        }
        return Some(line);
    }
}

fn normalized_coverage_tokens(
    rendered: &str,
    markdown: bool,
    strip_teaser_tail: bool,
) -> Vec<String> {
    const TEASER_SUFFIXES: &[&str] = &[
        "[…]",
        "[...]",
        "[&hellip;]",
        "[&#8230;]",
        "[&#x2026;]",
        "…",
        "...",
        "&hellip;",
        "&#8230;",
        "&#x2026;",
    ];
    let visible = if markdown {
        super::focus::markdown_visible_text_cow(rendered)
    } else {
        std::borrow::Cow::Borrowed(rendered)
    };
    let mut text = visible.as_ref();
    if strip_teaser_tail {
        loop {
            let trimmed = text.trim_end();
            let stripped = TEASER_SUFFIXES.iter().find_map(|suffix| {
                let start = trimmed.len().checked_sub(suffix.len())?;
                trimmed
                    .get(start..)
                    .filter(|tail| tail.eq_ignore_ascii_case(suffix))
                    .map(|_| &trimmed[..start])
            });
            match stripped {
                Some(rest) if rest.len() < text.len() => text = rest,
                _ => break,
            }
        }
    }
    let mut tokens = Vec::new();
    for line in text.lines() {
        if markdown {
            let Some(content) = strip_markdown_block_prefix(line) else {
                continue;
            };
            let is_table_row = content.starts_with('|') && content.ends_with('|');
            tokens.extend(
                content
                    .split_whitespace()
                    .filter(|tok| !(is_table_row && tok.bytes().all(|b| b == b'|')))
                    .map(str::to_ascii_lowercase),
            );
        } else {
            let trimmed = line.trim_start();
            let content = super::focus::strip_list_marker(trimmed).unwrap_or(trimmed);
            tokens.extend(content.split_whitespace().map(str::to_ascii_lowercase));
        }
    }
    tokens
}

fn contains_token_slice(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    if needle.len() == 1 {
        return haystack.iter().any(|t| t == &needle[0]);
    }
    let mut lps = vec![0usize; needle.len()];
    let mut len = 0usize;
    let mut i = 1usize;
    while i < needle.len() {
        if needle[i] == needle[len] {
            len += 1;
            lps[i] = len;
            i += 1;
        } else if len > 0 {
            len = lps[len - 1];
        } else {
            lps[i] = 0;
            i += 1;
        }
    }
    let mut j = 0usize;
    for tok in haystack {
        while j > 0 && tok != &needle[j] {
            j = lps[j - 1];
        }
        if tok == &needle[j] {
            j += 1;
            if j == needle.len() {
                return true;
            }
        }
    }
    false
}

impl BodyCoverage {
    fn from_rendered(rendered: &str, markdown: bool) -> Self {
        let tokens = normalized_coverage_tokens(rendered, markdown, false);
        let mut urls = std::collections::HashSet::new();
        if markdown {
            super::native_markdown::visit_inline_destinations(rendered, true, |_, url| {
                urls.insert(url.to_string());
            });
        }
        Self { tokens, urls }
    }

    fn covers(
        &self,
        primary_rendered: &str,
        other_rendered: &str,
        other_tokens: &[String],
        other_urls: &[String],
    ) -> bool {
        if !other_urls.iter().all(|url| self.urls.contains(url)) {
            return false;
        }
        if other_tokens.is_empty() {
            return !other_urls.is_empty() || primary_rendered.contains(other_rendered);
        }
        contains_token_slice(&self.tokens, other_tokens)
    }
}

fn select_and_render_item_body(
    item: &FeedItem,
    markdown: bool,
    find_query: Option<&str>,
    mut render: impl FnMut(&FeedBody) -> String,
) -> (String, bool) {
    let prefer_full_body = find_query.is_some();
    let find_query = find_query.map(str::trim).filter(|q| !q.is_empty());
    let ordered: [(bool, Option<&FeedBody>); 3] = if prefer_full_body || item.prefer_content_primary
    {
        [
            (false, item.content.as_ref()),
            (true, item.summary.as_ref()),
            (false, item.alt_content.as_ref()),
        ]
    } else {
        [
            (false, item.summary.as_ref()),
            (false, item.content.as_ref()),
            (false, item.alt_content.as_ref()),
        ]
    };

    let mut primary_idx = None;
    let mut primary_body: Option<&FeedBody> = None;
    let mut primary_rendered = String::new();
    for (idx, &(_, candidate)) in ordered.iter().enumerate() {
        if let Some(body) = candidate {
            let rendered = render(body);
            if !rendered.is_empty() {
                primary_idx = Some(idx);
                primary_body = Some(body);
                primary_rendered = rendered;
                break;
            }
        }
    }
    let Some(primary_idx) = primary_idx else {
        return (String::new(), false);
    };

    let mut before_primary: Vec<String> = Vec::new();
    let mut after_primary: Vec<String> = Vec::new();
    let mut primary_cov: Option<BodyCoverage> = None;
    let mut primary_has_find_match: Option<bool> = None;
    let mut kept_extra_covs: Vec<(bool, usize, BodyCoverage)> = Vec::new();
    let mut omitted = false;

    for (rel_idx, &(prepend_if_kept, candidate)) in ordered[primary_idx + 1..].iter().enumerate() {
        let Some(other) = candidate else {
            continue;
        };
        if primary_body == Some(other) {
            continue;
        }
        let other_rendered = render(other);
        if other_rendered.is_empty() || other_rendered == primary_rendered {
            continue;
        }
        let p_cov = primary_cov
            .get_or_insert_with(|| BodyCoverage::from_rendered(&primary_rendered, markdown));
        let other_tokens = normalized_coverage_tokens(&other_rendered, markdown, true);
        let mut other_urls = Vec::new();
        if markdown {
            super::native_markdown::visit_inline_destinations(&other_rendered, true, |_, url| {
                other_urls.push(url.to_string());
            });
        }
        let covered = p_cov.covers(
            &primary_rendered,
            &other_rendered,
            &other_tokens,
            &other_urls,
        ) || kept_extra_covs.iter().any(|(in_before, idx, cov)| {
            let kept = if *in_before {
                &before_primary[*idx]
            } else {
                &after_primary[*idx]
            };
            cov.covers(kept, &other_rendered, &other_tokens, &other_urls)
        });
        if covered {
            let preserve_find_match = find_query.is_some_and(|query| {
                super::focus::has_find_match(&other_rendered, query, markdown)
                    && !(*primary_has_find_match.get_or_insert_with(|| {
                        super::focus::has_find_match(&primary_rendered, query, markdown)
                    }) || before_primary
                        .iter()
                        .chain(&after_primary)
                        .any(|kept| super::focus::has_find_match(kept, query, markdown)))
            });
            if !preserve_find_match {
                continue;
            }
        }
        if prefer_full_body {
            let cov = ordered[primary_idx + 1 + rel_idx + 1..]
                .iter()
                .any(|(_, next)| next.is_some())
                .then(|| BodyCoverage::from_rendered(&other_rendered, markdown));
            let stored_idx = if prepend_if_kept {
                let idx = before_primary.len();
                before_primary.push(other_rendered);
                idx
            } else {
                let idx = after_primary.len();
                after_primary.push(other_rendered);
                idx
            };
            if let Some(cov) = cov {
                kept_extra_covs.push((prepend_if_kept, stored_idx, cov));
            }
        } else {
            omitted = true;
            break;
        }
    }

    if !prefer_full_body || (before_primary.is_empty() && after_primary.is_empty()) {
        return (primary_rendered, omitted);
    }

    let mut parts = before_primary;
    parts.push(primary_rendered);
    parts.extend(after_primary);
    (parts.join("\n\n"), false)
}

fn render_feed_markdown(
    feed: &ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
    find_query: Option<&str>,
) -> (Vec<String>, bool) {
    let prefer_full_body = find_query.is_some();
    let render_body = |body: &FeedBody| match body {
        FeedBody::Html(html) => clean_fragment_markdown(html, true, page_url, options),
        FeedBody::Plain(text) => clean_fragment_markdown(text, false, page_url, options),
    };
    let mut parts: Vec<String> = Vec::new();
    let mut any_omitted = false;
    if let Some(title) = &feed.title {
        parts.push(format!("# {}", super::escape_md_link_brackets(title)));
    }
    if let Some(desc) = &feed.description {
        let cleaned = render_body(desc);
        if !cleaned.is_empty() && feed.title.as_deref() != Some(cleaned.as_str()) {
            parts.push(cleaned);
        }
    }

    for item in &feed.items {
        let mut section = String::new();
        let resolved_link =
            item.link
                .as_deref()
                .and_then(|raw| match resolve_and_clean_url(raw, page_url) {
                    ResolvedUrl::Resolved(u) => Some(u),
                    ResolvedUrl::Drop | ResolvedUrl::UnwrapText => None,
                });

        let escaped_title = super::escape_md_link_brackets(&item.title);
        if options.include_links {
            if let Some(url) = resolved_link {
                section.push_str(&format!(
                    "## [{}]({})",
                    escaped_title,
                    format_destination(&url)
                ));
            } else {
                section.push_str(&format!("## {escaped_title}"));
            }
        } else {
            section.push_str(&format!("## {escaped_title}"));
        }

        if let Some(published) = &item.published {
            section.push_str(&format!("\n*{published}*"));
        }

        let (rendered_body, omitted_full) =
            select_and_render_item_body(item, true, find_query, render_body);
        any_omitted |= omitted_full;
        if !rendered_body.is_empty() {
            section.push_str("\n\n");
            if prefer_full_body {
                section.push_str(&rendered_body);
            } else {
                let (excerpted_body, excerpted) = excerpt(rendered_body, true);
                any_omitted |= excerpted;
                section.push_str(&excerpted_body);
            }
        }
        parts.push(section);
    }

    (parts, any_omitted)
}

fn render_feed_text(
    feed: &ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
    find_query: Option<&str>,
) -> (Vec<String>, bool) {
    let prefer_full_body = find_query.is_some();
    let render_body = |body: &FeedBody| match body {
        FeedBody::Html(html) => clean_fragment_text(html, true),
        FeedBody::Plain(plain) => clean_fragment_text(plain, false),
    };
    let mut parts: Vec<String> = Vec::new();
    let mut any_omitted = false;
    if let Some(title) = &feed.title {
        parts.push(title.clone());
    }
    if let Some(desc) = &feed.description {
        let cleaned = render_body(desc);
        if !cleaned.is_empty() && feed.title.as_deref() != Some(cleaned.as_str()) {
            parts.push(cleaned);
        }
    }

    for item in &feed.items {
        let mut lines: Vec<String> = Vec::new();
        lines.push(item.title.clone());
        if options.include_links {
            if let Some(raw) = item.link.as_deref() {
                if let ResolvedUrl::Resolved(u) = resolve_and_clean_url(raw, page_url) {
                    lines.push(u);
                }
            }
        }
        if let Some(published) = &item.published {
            lines.push(published.clone());
        }
        let (text, omitted_full) =
            select_and_render_item_body(item, false, find_query, render_body);
        any_omitted |= omitted_full;
        if !text.is_empty() {
            if prefer_full_body {
                lines.push(text);
            } else {
                let (excerpted_body, excerpted) = excerpt(text, false);
                any_omitted |= excerpted;
                lines.push(excerpted_body);
            }
        }
        parts.push(lines.join("\n"));
    }

    (parts, any_omitted)
}

fn clean_fragment_markdown(
    fragment: &str,
    may_be_html: bool,
    page_url: &Url,
    options: &ExtractOptions,
) -> String {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let body = if may_be_html && (looks_like_html_fragment(trimmed) || trimmed.contains('&')) {
        let wrapped = format!("<html><body>{trimmed}</body></html>");
        let (md, _, _, _) = ParsedHtml::parse(&wrapped).into_markdown_with_gates(
            ExtractionScope::Clean,
            super::RevealPolicy::None,
            page_url,
            options.include_images,
            options.include_links,
        );
        md
    } else {
        let escaped = super::escape_md_link_brackets(trimmed);
        compact_markdown(&escaped)
    };
    super::markdown::demote_nested_headings(body.trim())
}

fn clean_fragment_text(fragment: &str, may_be_html: bool) -> String {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if may_be_html && (looks_like_html_fragment(trimmed) || trimmed.contains('&')) {
        let wrapped = format!("<html><body>{trimmed}</body></html>");
        ParsedHtml::parse(&wrapped)
            .into_plain_text(ExtractionScope::Clean)
            .trim()
            .to_string()
    } else {
        trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn looks_like_html_fragment(s: &str) -> bool {
    let Some(lt) = s.find('<') else {
        return false;
    };
    let rest = &s[lt + 1..];
    rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/') && rest.contains('>')
}

fn json_trimmed_str(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    obj.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_json_feed(body: &str, limit: usize, require_version: bool) -> Option<ParsedFeed> {
    if require_version && !body.contains("jsonfeed.org/version/1") {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;
    if require_version {
        let ver = obj.get("version")?.as_str()?;
        if !ver.starts_with("https://jsonfeed.org/version/1")
            && !ver.starts_with("http://jsonfeed.org/version/1")
        {
            return None;
        }
    }
    let arr = obj.get("items")?.as_array()?;
    let title = json_trimmed_str(obj, "title").map(|s| collapse_inline(&s));
    let description = json_trimmed_str(obj, "description").map(FeedBody::Plain);

    let mut items = Vec::new();
    let entries = arr.iter().filter_map(serde_json::Value::as_object);
    let total_entries = entries.clone().count();
    for item_obj in entries.take(limit) {
        let item_title = json_trimmed_str(item_obj, "title")
            .map(|s| collapse_inline(&s))
            .unwrap_or_else(|| "Untitled".to_string());
        let link = json_trimmed_str(item_obj, "url")
            .or_else(|| json_trimmed_str(item_obj, "external_url"));
        let published = json_trimmed_str(item_obj, "date_published")
            .or_else(|| json_trimmed_str(item_obj, "date_modified"));
        let summary = json_trimmed_str(item_obj, "summary").map(FeedBody::Plain);
        let content_html = json_trimmed_str(item_obj, "content_html").map(FeedBody::Html);
        let content_text = json_trimmed_str(item_obj, "content_text").map(FeedBody::Plain);
        let (content, alt_content) = match (content_html, content_text) {
            (Some(html), alt) => (Some(html), alt),
            (None, text) => (text, None),
        };

        items.push(FeedItem {
            title: item_title,
            link,
            published,
            summary,
            content,
            alt_content,
            prefer_content_primary: false,
        });
    }

    Some(ParsedFeed {
        total_entries,
        title,
        description,
        items,
        incomplete: false,
    })
}

fn find_xml_decl_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 2usize;
    let mut in_subset = false;
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if in_subset && bytes[i..].starts_with(b"<!--") {
            let end = s[i + 4..].find("-->")?;
            i += 4 + end + 3;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'[' if !in_subset => in_subset = true,
            b']' if in_subset && depth == 0 => in_subset = false,
            b'<' if in_subset => depth += 1,
            b'>' if in_subset && depth > 0 => depth -= 1,
            b'>' if !in_subset => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn detect_xml_feed_root(body: &str) -> Option<&'static str> {
    let mut s = body.trim_start_matches('\u{FEFF}');
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("<?") {
            let end = rest.find("?>")?;
            s = &rest[end + 2..];
        } else if let Some(rest) = s.strip_prefix("<!--") {
            let end = rest.find("-->")?;
            s = &rest[end + 3..];
        } else if s
            .as_bytes()
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"<!doctype"))
        {
            let end = find_xml_decl_end(s)?;
            s = &s[end + 1..];
        } else {
            break;
        }
    }

    let rest = s.strip_prefix('<')?;
    let name_end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        .unwrap_or(rest.len());
    let root = rest[..name_end].to_ascii_lowercase();
    match root.as_str() {
        "rss" => Some("rss"),
        "feed" => Some("feed"),
        "rdf:rdf" => Some("rdf:rdf"),
        _ => None,
    }
}

fn is_parseable_xml_feed(body: &str) -> bool {
    let Some(expected) = detect_xml_feed_root(body) else {
        return false;
    };
    let Some(parsed) = parse_xml_root(body, true) else {
        return false;
    };
    parsed.closed_explicitly
        && !parsed.incomplete
        && parsed.root.name.eq_ignore_ascii_case(expected)
        && (expected != "rss" || parsed.root.child("channel").is_some())
}

fn parse_xml_feed(body: &str, limit: usize) -> Option<ParsedFeed> {
    detect_xml_feed_root(body)?;
    let XmlParseResult {
        root, incomplete, ..
    } = parse_xml_root(body, false)?;
    let root_name = root.name.to_ascii_lowercase();

    if root_name == "rss" {
        let channel = root.child("channel")?;
        return Some(parse_rss_channel(channel, channel, limit, incomplete));
    }

    if root_name == "rdf:rdf" {
        let channel = root.child("channel").unwrap_or(&root);
        return Some(parse_rss_channel(channel, &root, limit, incomplete));
    }

    if root_name == "feed" {
        let title = root
            .child_descendant_text("title")
            .map(|s| collapse_inline(&s))
            .filter(|s| !s.is_empty());
        let description = root
            .child("subtitle")
            .and_then(|el| extract_xml_body(el, true));

        let mut items = Vec::new();
        for entry in root.children_named("entry").take(limit) {
            let item_title = entry
                .child_descendant_text("title")
                .map(|s| collapse_inline(&s))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Untitled".to_string());
            let link = extract_atom_link(entry);
            let published = entry
                .child_descendant_text("published")
                .or_else(|| entry.child_descendant_text("updated"))
                .map(|s| collapse_inline(&s))
                .filter(|s| !s.is_empty());
            let summary = entry
                .child("summary")
                .and_then(|el| extract_xml_body(el, true));
            let content = entry
                .child("content")
                .and_then(|el| extract_xml_body(el, true));

            items.push(FeedItem {
                title: item_title,
                link,
                published,
                summary,
                content,
                alt_content: None,
                prefer_content_primary: false,
            });
        }

        return Some(ParsedFeed {
            total_entries: root.children_named("entry").count(),
            title,
            description,
            items,
            incomplete,
        });
    }

    None
}

fn parse_rss_channel(
    channel: &XmlElement,
    item_container: &XmlElement,
    limit: usize,
    incomplete: bool,
) -> ParsedFeed {
    let title = channel
        .child_descendant_text("title")
        .map(|s| collapse_inline(&s))
        .filter(|s| !s.is_empty());
    let description = channel
        .child("description")
        .and_then(|el| extract_xml_body(el, false));

    let mut items = Vec::new();
    for item in item_container.children_named("item").take(limit) {
        let item_title = item
            .child_descendant_text("title")
            .map(|s| collapse_inline(&s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Untitled".to_string());
        let link = item
            .child_text("link")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                item.child("guid").and_then(|g| {
                    let is_perm = g
                        .attr("isPermaLink")
                        .map(|v| !v.eq_ignore_ascii_case("false"))
                        .unwrap_or(true);
                    let raw = g.text();
                    let txt = raw.trim();
                    (is_perm && (txt.starts_with("http://") || txt.starts_with("https://")))
                        .then(|| txt.to_string())
                })
            });
        let published = item
            .child_descendant_text("pubdate")
            .or_else(|| item.child_descendant_text("dc:date"))
            .or_else(|| item.child_descendant_text("published"))
            .or_else(|| item.child_descendant_text("updated"))
            .map(|s| collapse_inline(&s))
            .filter(|s| !s.is_empty());
        let summary = item
            .child("description")
            .and_then(|el| extract_xml_body(el, false));
        let content = item
            .child("content:encoded")
            .and_then(|el| extract_xml_body(el, false));

        items.push(FeedItem {
            title: item_title,
            link,
            published,
            summary,
            content,
            alt_content: None,
            prefer_content_primary: true,
        });
    }

    ParsedFeed {
        total_entries: item_container.children_named("item").count(),
        title,
        description,
        items,
        incomplete,
    }
}

fn push_html_escaped(out: &mut String, s: &str, attr: bool) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

fn serialize_xhtml_nodes(nodes: &[XmlNode], out: &mut String) {
    for node in nodes {
        match node {
            XmlNode::Text(text) => push_html_escaped(out, text, false),
            XmlNode::Element(el) => {
                let tag = el
                    .name
                    .rsplit_once(':')
                    .map_or(el.name.as_str(), |(_, local)| local);
                out.push('<');
                out.push_str(tag);
                for (k, v) in &el.attrs {
                    out.push(' ');
                    out.push_str(k);
                    out.push_str("=\"");
                    push_html_escaped(out, v, true);
                    out.push('"');
                }
                let is_void = matches!(
                    tag.to_ascii_lowercase().as_str(),
                    "area"
                        | "base"
                        | "br"
                        | "col"
                        | "embed"
                        | "hr"
                        | "img"
                        | "input"
                        | "link"
                        | "meta"
                        | "param"
                        | "source"
                        | "track"
                        | "wbr"
                );
                out.push('>');
                if !(el.nodes.is_empty() && is_void) {
                    serialize_xhtml_nodes(&el.nodes, out);
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
            }
        }
    }
}

fn extract_xml_body(el: &XmlElement, honor_type_attr: bool) -> Option<FeedBody> {
    if el.has_child_elements() {
        let mut html = String::new();
        serialize_xhtml_nodes(&el.nodes, &mut html);
        let trimmed = html.trim();
        return (!trimmed.is_empty()).then(|| FeedBody::Html(trimmed.to_string()));
    }
    let text = el.text();
    let raw = text.trim();
    if raw.is_empty() {
        return None;
    }
    let is_plain = honor_type_attr
        && el
            .attr("type")
            .map(str::trim)
            .is_none_or(|t| t.eq_ignore_ascii_case("text"));
    Some(if is_plain {
        FeedBody::Plain(raw.to_string())
    } else {
        FeedBody::Html(raw.to_string())
    })
}

fn is_xml_block_or_break(name: &str) -> bool {
    let local = name.rsplit_once(':').map_or(name, |(_, l)| l);
    matches!(
        local.to_ascii_lowercase().as_str(),
        "br" | "p"
            | "div"
            | "li"
            | "tr"
            | "td"
            | "th"
            | "dt"
            | "dd"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "blockquote"
            | "pre"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "hr"
    )
}

fn collect_descendant_text(nodes: &[XmlNode], out: &mut String, pending_space: &mut bool) {
    for node in nodes {
        match node {
            XmlNode::Text(text) => {
                if text.is_empty() {
                    continue;
                }
                if *pending_space
                    && !out.is_empty()
                    && !out.ends_with(char::is_whitespace)
                    && !text.starts_with(char::is_whitespace)
                {
                    out.push(' ');
                }
                *pending_space = false;
                out.push_str(text);
            }
            XmlNode::Element(el) => {
                let block = is_xml_block_or_break(&el.name);
                if block && !out.is_empty() {
                    *pending_space = true;
                }
                collect_descendant_text(&el.nodes, out, pending_space);
                if block && !out.is_empty() {
                    *pending_space = true;
                }
            }
        }
    }
}

fn extract_atom_link(entry: &XmlElement) -> Option<String> {
    let mut fallback = None;
    for link in entry.children_named("link") {
        let Some(href) = link.attr("href").map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let rel = link.attr("rel").map(str::trim);
        if rel.is_none() || rel.is_some_and(|r| r.eq_ignore_ascii_case("alternate")) {
            return Some(href.to_string());
        }
        if fallback.is_none() {
            fallback = Some(href.to_string());
        }
    }
    fallback
}

enum XmlNode {
    Text(String),
    Element(XmlElement),
}

struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    nodes: Vec<XmlNode>,
}

impl XmlElement {
    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(XmlNode::Text(existing)) = self.nodes.last_mut() {
            existing.push_str(text);
        } else {
            self.nodes.push(XmlNode::Text(text.to_string()));
        }
    }

    fn child(&self, name: &str) -> Option<&XmlElement> {
        self.nodes.iter().find_map(|n| match n {
            XmlNode::Element(c) if c.name.eq_ignore_ascii_case(name) => Some(c),
            _ => None,
        })
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlElement> {
        self.nodes.iter().filter_map(move |n| match n {
            XmlNode::Element(c) if c.name.eq_ignore_ascii_case(name) => Some(c),
            _ => None,
        })
    }

    fn text(&self) -> std::borrow::Cow<'_, str> {
        let mut iter = self.nodes.iter().filter_map(|n| match n {
            XmlNode::Text(t) => Some(t.as_str()),
            XmlNode::Element(_) => None,
        });
        let Some(first) = iter.next() else {
            return std::borrow::Cow::Borrowed("");
        };
        let Some(second) = iter.next() else {
            return std::borrow::Cow::Borrowed(first);
        };
        let mut out = String::with_capacity(first.len() + second.len());
        out.push_str(first);
        out.push_str(second);
        for part in iter {
            out.push_str(part);
        }
        std::borrow::Cow::Owned(out)
    }

    fn child_text(&self, name: &str) -> Option<std::borrow::Cow<'_, str>> {
        self.child(name).map(XmlElement::text)
    }

    fn descendant_text(&self) -> std::borrow::Cow<'_, str> {
        if !self.has_child_elements() {
            return self.text();
        }
        let mut out = String::new();
        let mut pending_space = false;
        collect_descendant_text(&self.nodes, &mut out, &mut pending_space);
        std::borrow::Cow::Owned(out)
    }

    fn child_descendant_text(&self, name: &str) -> Option<std::borrow::Cow<'_, str>> {
        self.child(name).map(XmlElement::descendant_text)
    }

    fn has_child_elements(&self) -> bool {
        self.nodes.iter().any(|n| matches!(n, XmlNode::Element(_)))
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct XmlParseResult {
    root: XmlElement,
    closed_explicitly: bool,
    incomplete: bool,
}

fn push_child_node(stack: &mut [XmlElement], child: XmlElement, validate_only: bool) {
    let depth = stack.len();
    if let Some(parent) = stack.last_mut() {
        if !validate_only
            || (depth == 1
                && child.name.eq_ignore_ascii_case("channel")
                && parent.child("channel").is_none())
        {
            parent.nodes.push(XmlNode::Element(child));
        }
    }
}

fn parse_xml_root(input: &str, validate_only: bool) -> Option<XmlParseResult> {
    let mut pos = 0usize;
    let s = input.trim_start_matches('\u{FEFF}');
    let bytes = s.as_bytes();
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;
    let mut closed_explicitly = false;
    let mut incomplete = false;

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            let rest = &s[pos..];
            if rest.starts_with("<!--") {
                if let Some(end) = rest.find("-->") {
                    pos += end + 3;
                    continue;
                }
                incomplete = true;
                break;
            }
            if rest.starts_with("<![CDATA[") {
                let content_start = pos + 9;
                if let Some(end) = s[content_start..].find("]]>") {
                    if !validate_only {
                        if let Some(top) = stack.last_mut() {
                            top.push_text(&s[content_start..content_start + end]);
                        }
                    }
                    pos = content_start + end + 3;
                    continue;
                }
                incomplete = true;
                break;
            }
            if rest.starts_with("<?") {
                if let Some(end) = rest.find("?>") {
                    pos += end + 2;
                    continue;
                }
                incomplete = true;
                break;
            }
            if rest.starts_with("<!") {
                if let Some(end) = find_xml_decl_end(rest) {
                    pos += end + 1;
                    continue;
                }
                incomplete = true;
                break;
            }
            if rest.starts_with("</") {
                let Some(end) = rest.find('>') else {
                    incomplete = true;
                    break;
                };
                let close_name = rest[2..end].trim();
                pos += end + 1;

                if let Some(idx) = stack
                    .iter()
                    .rposition(|el| el.name.eq_ignore_ascii_case(close_name))
                {
                    if idx + 1 < stack.len() {
                        incomplete = true;
                    }
                    while stack.len() > idx {
                        let finished = stack.pop().unwrap();
                        if stack.is_empty() {
                            root = Some(finished);
                        } else {
                            push_child_node(&mut stack, finished, validate_only);
                        }
                    }
                    if root.is_some() {
                        closed_explicitly = true;
                        break;
                    }
                } else {
                    incomplete = true;
                }
                continue;
            }

            // Opening or self-closing tag.
            let Some(tag_end_rel) = find_tag_end(rest) else {
                incomplete = true;
                break;
            };
            let tag_inner = &rest[1..tag_end_rel];
            pos += tag_end_rel + 1;

            let (tag_body, self_closing) = match tag_inner.strip_suffix('/') {
                Some(stripped) => (stripped.trim_end(), true),
                None => (tag_inner, false),
            };
            let (name, attrs) = if validate_only {
                let trimmed = tag_body.trim();
                if trimmed.is_empty() {
                    incomplete = true;
                    continue;
                }
                let name_end = trimmed
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(trimmed.len());
                (trimmed[..name_end].to_string(), Vec::new())
            } else {
                let Some(parsed) = parse_tag_name_and_attrs(tag_body) else {
                    incomplete = true;
                    continue;
                };
                parsed
            };
            let el = XmlElement {
                name,
                attrs,
                nodes: Vec::new(),
            };
            if self_closing {
                if stack.is_empty() {
                    root = Some(el);
                    break;
                }
                push_child_node(&mut stack, el, validate_only);
            } else if stack.len() < MAX_XML_DEPTH {
                stack.push(el);
            } else {
                incomplete = true;
            }
        } else {
            let next_lt = s[pos..]
                .find('<')
                .map(|rel| pos + rel)
                .unwrap_or(bytes.len());
            if !validate_only {
                if let Some(top) = stack.last_mut() {
                    let decoded = decode_xml_entities(&s[pos..next_lt]);
                    top.push_text(&decoded);
                }
            }
            pos = next_lt;
        }
    }

    if root.is_some() && has_trailing_xml_content(&s[pos..]) {
        incomplete = true;
    }

    if root.is_none() && !stack.is_empty() {
        incomplete = true;
        while let Some(finished) = stack.pop() {
            if stack.is_empty() {
                root = Some(finished);
            } else {
                push_child_node(&mut stack, finished, validate_only);
            }
        }
    }

    root.map(|root| XmlParseResult {
        root,
        closed_explicitly,
        incomplete,
    })
}

fn has_trailing_xml_content(mut rest: &str) -> bool {
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return false;
        }
        if let Some(after) = rest.strip_prefix("<!--") {
            let Some(end) = after.find("-->") else {
                return true;
            };
            rest = &after[end + 3..];
        } else if let Some(after) = rest.strip_prefix("<?") {
            let Some(end) = after.find("?>") else {
                return true;
            };
            rest = &after[end + 2..];
        } else {
            return true;
        }
    }
}

pub(crate) fn find_tag_end(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut quote: Option<u8> = None;
    for (idx, &b) in bytes.iter().enumerate().skip(1) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }
    }
    None
}

fn parse_tag_name_and_attrs(tag_body: &str) -> Option<(String, Vec<(String, String)>)> {
    let trimmed = tag_body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name_end = trimmed
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    let name = trimmed[..name_end].to_string();
    let mut attrs = Vec::new();
    let mut rest = trimmed[name_end..].trim_start();

    while !rest.is_empty() {
        let key_end = rest
            .find(|c: char| c == '=' || c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let key = &rest[..key_end];
        if key.is_empty() {
            break;
        }
        rest = rest[key_end..].trim_start();
        let Some(after_eq) = rest.strip_prefix('=') else {
            continue;
        };
        rest = after_eq.trim_start();
        if rest.is_empty() {
            break;
        }
        let first = rest.as_bytes()[0];
        let (raw_val, consumed) = if first == b'"' || first == b'\'' {
            let quote = first as char;
            if let Some(end) = rest[1..].find(quote) {
                (&rest[1..1 + end], 2 + end)
            } else {
                (&rest[1..], rest.len())
            }
        } else {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(rest.len());
            (&rest[..end], end)
        };
        attrs.push((key.to_string(), decode_xml_entities(raw_val)));
        rest = rest[consumed..].trim_start();
    }

    Some((name, attrs))
}

pub(crate) fn decode_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp
            .find([';', '&'])
            .filter(|&i| after_amp.as_bytes()[i] == b';')
        {
            let entity = &after_amp[..semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" => Some("'".to_string()),
        "nbsp" => Some(" ".to_string()),
        "hellip" => Some("…".to_string()),
        _ => {
            if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                let code = u32::from_str_radix(hex, 16).ok()?;
                char::from_u32(code).map(|c| c.to_string())
            } else if let Some(dec) = entity.strip_prefix('#') {
                let code = dec.parse::<u32>().ok()?;
                char::from_u32(code).map(|c| c.to_string())
            } else {
                None
            }
        }
    }
}

fn collapse_inline(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_feed_queries_require_literal_entries() {
        let url = Url::parse("https://example.org/rss").unwrap();
        for (mime, body) in [
            (
                "application/rss+xml",
                "<rss><channel><item><title>Python version TT now</title></item></channel></rss>",
            ),
            (
                "application/atom+xml",
                "<feed><entry><title>Python version TT now</title></entry></feed>",
            ),
            (
                "application/feed+json",
                r#"{"items":[{"title":"Python version TT now"}]}"#,
            ),
        ] {
            for query in [
                ".python-version",
                "TT.now",
                "python_version",
                "PythonVersion",
            ] {
                let options = ExtractOptions {
                    focus: Some(query.into()),
                    ..Default::default()
                };
                let mut doc = extract_feed(body, &url, Some(mime), &options).unwrap();
                project(&mut doc, &options, false);
                assert!(doc.warning.unwrap().contains("matched no entries"));
            }
        }
    }

    #[test]
    fn digest_limits_entries_and_summary_bytes_in_all_feed_formats() {
        let url = Url::parse("https://example.org/rss").unwrap();
        let long = "猫".repeat(300);
        let rss_item = format!(
            "<item><title>Story</title><description><![CDATA[<h1>Inner</h1><p>猫猫</p><p>{long}</p>]]></description></item>"
        );
        let atom_entry = format!(
            r#"<entry><title>Story</title><content type="text">## Extra

猫猫

{long}</content></entry>"#
        );
        let json_item = serde_json::json!({"title":"Story","summary":long});
        let rss = format!("<rss><channel>{}</channel></rss>", rss_item.repeat(51));
        let atom = format!("<feed>{}</feed>", atom_entry.repeat(51));
        let json = serde_json::json!({"items":vec![json_item;51]}).to_string();
        for (mime, body, nested) in [
            ("application/rss+xml", rss, Some("### Inner")),
            ("application/atom+xml", atom, Some("#### Extra")),
            ("application/feed+json", json, None),
        ] {
            let doc = extract_feed(&body, &url, Some(mime), &ExtractOptions::default()).unwrap();
            for format in [OutputFormat::Markdown, OutputFormat::Text] {
                let mut options = ExtractOptions {
                    format,
                    max_entries: Some(1),
                    ..Default::default()
                };
                let one = extract_feed(&body, &url, Some(mime), &options).unwrap();
                assert!(one.truncated && one.warning.is_none());
                assert_eq!(one.content.matches("Story").count(), 1);
                options.max_entries = Some(51);
                let entry = one.content.split("\n\n_Showing ").next().unwrap();
                options.max_bytes = Some(entry.len() + 4);
                let cut = extract_feed(&body, &url, Some(mime), &options).unwrap();
                assert!(cut.truncated && cut.content == entry, "{}", cut.content);
            }
            assert!(doc.truncated && doc.warning.unwrap().contains("51"));
            assert!(doc.content.contains("_Showing 50 of 51 entries._"));
            assert_eq!(doc.content.matches("## Story").count(), 50);
            assert!(doc.content.contains("猫猫") && !doc.content.contains(&long));
            if let Some(heading) = nested {
                assert_eq!(
                    doc.content.lines().filter(|&line| line == heading).count(),
                    50
                );
                assert!(doc
                    .content
                    .lines()
                    .filter(|line| line.starts_with("## "))
                    .all(|line| line == "## Story"));
            }
            let options = ExtractOptions {
                scope: ExtractionScope::Full,
                ..Default::default()
            };
            let full = extract_feed(&body, &url, Some(mime), &options).unwrap();
            assert_eq!(full.content, body);
        }
    }

    #[test]
    fn detect_xml_feed_root_handles_multibyte_utf8_at_doctype_boundary() {
        // Byte 9 falls inside '語' (bytes 7..10); previously panicked on &s[..9].
        let xml = "<日本語>hi</日本語>";
        assert_eq!(detect_xml_feed_root(xml), None);
        assert!(!is_parseable_feed(xml, Some("application/xml")));

        let xml2 = "<ééééé/>";
        assert_eq!(detect_xml_feed_root(xml2), None);
    }

    #[test]
    fn find_skips_360b_excerpt_and_max_bytes_preclip_while_excerpted_feed_marks_source_incomplete()
    {
        let url = Url::parse("https://example.org/rss.xml").unwrap();
        let long_prefix = "Routine changelog context about transport improvements. ".repeat(12);
        let rss = format!(
            "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>Releases</title>\
             <item><title>First</title><description>Introductory note.</description></item>\
             <item><title>Second</title><description>{long_prefix} Deep token deep_needle_past_360 appears here.</description></item>\
             </channel></rss>"
        );

        // 1. Ordinary feed fetch excerpts >360B entry and sets `source_incomplete = true`
        //    without flipping `truncated` on an otherwise-unclipped feed.
        let ordinary = extract_feed(
            &rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!ordinary.truncated);
        assert!(ordinary.source_incomplete);
        assert!(!ordinary.content.contains("deep_needle_past_360"));

        // 2. Direct `extract_feed` with `--find` and tight `--max-bytes` neither pre-clips entries
        //    nor clips entry bodies at 360 bytes.
        let find_opts = ExtractOptions {
            find: Some("deep_needle_past_360".into()),
            max_bytes: Some(200),
            ..Default::default()
        };
        let raw_find = extract_feed(&rss, &url, Some("application/rss+xml"), &find_opts).unwrap();
        assert!(!raw_find.source_incomplete);
        assert!(raw_find.content.contains("deep_needle_past_360"));

        // End-to-end `extract_document` finds the needle past byte 360 and bounds output to max_bytes.
        let doc_find =
            crate::extract::extract_document(&rss, &url, Some("application/rss+xml"), &find_opts)
                .unwrap();
        let fr = doc_find.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && !fr.certified_absent);
        assert!(doc_find.content.len() <= 200);
        assert!(doc_find.content.contains("deep_needle_past_360"));

        // 3. `--focus` on excerpted feed refuses whole-document absence claim for clipped token.
        let focus_doc = crate::extract::extract_document(
            &rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions {
                focus: Some("Routine deep_needle_past_360".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let warn = focus_doc.warning.as_deref().unwrap_or("");
        assert!(
            warn.contains("focus literal missing from excerpt")
                && !warn.contains("absent from entire extracted document"),
            "{warn:?}"
        );
    }

    #[test]
    fn is_parseable_feed_rejects_html_and_malformed_payloads() {
        let valid_rss = "<rss version=\"2.0\"><channel><title>T</title><item><title>A</title></item></channel></rss>";
        let valid_atom = "<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>T</title></feed>";
        let valid_json = r#"{"version":"https://jsonfeed.org/version/1.1","title":"T","items":[]}"#;

        assert!(is_parseable_feed(
            valid_rss,
            Some("application/rss+xml; charset=utf-8")
        ));
        assert!(is_parseable_feed(valid_atom, Some("application/atom+xml")));
        assert!(is_parseable_feed(valid_json, Some("application/feed+json")));
        assert!(is_parseable_feed(valid_json, Some("application/json")));
        assert!(is_parseable_feed(valid_rss, None));
        assert!(is_parseable_feed(valid_json, None));

        // HTML error page or broken XML served with feed MIME must be rejected.
        assert!(!is_parseable_feed(
            "<!doctype html><html><body>502 Bad Gateway</body></html>",
            Some("application/rss+xml")
        ));
        assert!(!is_parseable_feed(
            "<rss></rss>",
            Some("application/rss+xml")
        ));
        assert!(!is_parseable_feed(
            "not xml at all",
            Some("application/atom+xml")
        ));
        assert!(!is_parseable_feed(
            r#"{"error":"not a feed"}"#,
            Some("application/feed+json")
        ));
        assert!(!is_parseable_feed(
            r#"{"items":[{"title":"plain api"}]}"#,
            Some("application/json")
        ));
        assert!(!is_parseable_feed(valid_rss, Some("text/html")));

        // Truncated XML (EOF recovery), commented closing tags, and self-closing roots are rejected.
        assert!(!is_parseable_feed(
            "<feed><title>T</title><entry><title>A</title></entry>",
            Some("application/atom+xml")
        ));
        assert!(!is_parseable_feed(
            "<feed><title>T</title><!-- </feed> -->",
            Some("application/atom+xml")
        ));
        assert!(!is_parseable_feed("<feed/>", Some("application/atom+xml")));
        assert!(!is_parseable_feed(
            "<rss version=\"2.0\"><channel><title>T</title><item><title>A</title></item></channel>",
            Some("application/rss+xml")
        ));
    }

    #[test]
    fn atom_and_json_feed_full_body_find_and_summary_incomplete_honesty() {
        let url = Url::parse("https://example.org/feed").unwrap();
        let atom = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom">
            <title>Engineering</title>
            <entry>
                <title>Mutex Update</title>
                <summary>Short summary about locks.</summary>
                <content type="html">&lt;p&gt;Full article mentioning clear_poison_token in detail.&lt;/p&gt;</content>
            </entry>
            <entry>
                <title>Summary Only</title>
                <summary>Fallback summary_only_token works when content is absent.</summary>
            </entry>
        </feed>"#;
        let json_feed = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Engineering",
            "items": [
                {
                    "title": "Mutex Update",
                    "summary": "Short summary about locks.",
                    "content_html": "<p>Full article mentioning clear_poison_token in detail.</p>"
                },
                {
                    "title": "Summary Only",
                    "summary": "Fallback summary_only_token works when content is absent."
                }
            ]
        })
        .to_string();

        for (mime, body) in [
            ("application/atom+xml", atom),
            ("application/feed+json", json_feed.as_str()),
            ("application/json", json_feed.as_str()),
        ] {
            // Ordinary projection renders summary-first and marks `source_incomplete = true`.
            let ordinary = crate::extract::extract_document(
                body,
                &url,
                Some(mime),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert!(
                ordinary.source_incomplete,
                "{mime}: expected source_incomplete when full body omitted"
            );
            assert!(
                ordinary.content.contains("Short summary about locks.")
                    && !ordinary.content.contains("clear_poison_token"),
                "{mime}: {}",
                ordinary.content
            );

            // `--focus` refuses whole-document absence claim when full body was omitted.
            let focus_doc = crate::extract::extract_document(
                body,
                &url,
                Some(mime),
                &ExtractOptions {
                    focus: Some("locks clear_poison_token".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let warn = focus_doc.warning.as_deref().unwrap_or("");
            assert!(
                warn.contains("focus literal missing from excerpt")
                    && !warn.contains("absent from entire extracted document"),
                "{mime}: {warn:?}"
            );

            // `--find` searches full body when available, falls back to summary when absent,
            // and certifies absence when absent from full content.
            let found_full = crate::extract::extract_document(
                body,
                &url,
                Some(mime),
                &ExtractOptions {
                    find: Some("clear_poison_token".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr_full = found_full.find_result.as_ref().unwrap();
            assert_eq!(fr_full.total_matches, 1, "{mime}");
            assert!(fr_full.complete && !fr_full.certified_absent, "{mime}");
            assert!(
                found_full.content.contains("clear_poison_token")
                    || found_full.content.contains("clear\\_poison\\_token"),
                "{mime}: {}",
                found_full.content
            );

            let found_fallback = crate::extract::extract_document(
                body,
                &url,
                Some(mime),
                &ExtractOptions {
                    find: Some("summary_only_token".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                found_fallback.find_result.as_ref().unwrap().total_matches,
                1,
                "{mime}"
            );

            let absent = crate::extract::extract_document(
                body,
                &url,
                Some(mime),
                &ExtractOptions {
                    find: Some("never_present_token".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr_abs = absent.find_result.as_ref().unwrap();
            assert_eq!(fr_abs.total_matches, 0, "{mime}");
            assert!(fr_abs.complete && fr_abs.certified_absent, "{mime}");

            // `--find` also retains distinct summary text alongside full content so it never
            // falsely certifies text absent that ordinary extraction shows.
            let found_summary = crate::extract::extract_document(
                body,
                &url,
                Some(mime),
                &ExtractOptions {
                    find: Some("Short summary about locks.".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr_sum = found_summary.find_result.as_ref().unwrap();
            assert_eq!(fr_sum.total_matches, 1, "{mime}");
            assert!(fr_sum.complete && !fr_sum.certified_absent, "{mime}");
        }
    }

    #[test]
    fn xml_dtd_subset_incomplete_recovery_and_atom_xhtml_support() {
        let url = Url::parse("https://example.org/feed.xml").unwrap();

        // 1. Inline DOCTYPE internal DTD subset is skipped cleanly by both root detection and parsing.
        let dtd_rss = r#"<?xml version="1.0"?>
<!DOCTYPE rss [<!ENTITY nbsp "&#160;"> <!ENTITY gt ">">]>
<rss version="2.0"><channel><title>DTD Feed</title><item><title>Alpha</title><description>Body text.</description></item></channel></rss>"#;
        assert_eq!(detect_xml_feed_root(dtd_rss), Some("rss"));
        assert!(is_parseable_feed(dtd_rss, Some("application/xml")));
        let dtd_doc = extract_feed(
            dtd_rss,
            &url,
            Some("application/xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!dtd_doc.source_incomplete);
        assert!(dtd_doc.content.contains("Alpha") && dtd_doc.content.contains("Body text."));

        // 2. Truncated/unclosed CDATA or unclosed tags mark `source_incomplete` so `--find`
        //    never certifies absence on recovered XML feeds.
        for broken in [
            "<rss><channel><item><title>A</title><description><![CDATA[unfinished",
            "<rss><channel><item><title>A</title><description>ok</item></channel></rss>",
            "<rss><channel><item><title>A</title></item></channel>",
        ] {
            let doc = crate::extract::extract_document(
                broken,
                &url,
                Some("application/rss+xml"),
                &ExtractOptions {
                    find: Some("missing_token".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(doc.source_incomplete, "broken={broken}");
            let fr = doc.find_result.as_ref().unwrap();
            assert_eq!(fr.total_matches, 0);
            assert!(!fr.certified_absent, "broken={broken}");
        }

        // 3. Atom `<content type="xhtml">` and `<summary type="xhtml">` preserve nested tags,
        //    attributes, and mixed-content document order.
        let xhtml_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>XHTML Feed</title>
  <entry>
    <title>Post</title>
    <summary type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml"><p>Summary <em>lead</em>.</p></div></summary>
    <content type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml"><p>Before <strong>needle</strong> and <a href="https://example.org/doc">link</a> after.</p></div></content>
  </entry>
</feed>"#;
        let xhtml_ordinary = extract_feed(
            xhtml_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(
            xhtml_ordinary.content.contains("Summary *lead*.")
                || xhtml_ordinary.content.contains("Summary _lead_."),
            "{}",
            xhtml_ordinary.content
        );
        let xhtml_find = crate::extract::extract_document(
            xhtml_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("Before needle and link after.".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(xhtml_find.find_result.as_ref().unwrap().total_matches, 1);
        assert!(
            xhtml_find
                .content
                .contains("[link](https://example.org/doc)"),
            "{}",
            xhtml_find.content
        );

        // 4. Streaming `is_parseable_feed` validates large XML feeds without DOM allocation.
        let large_rss = format!(
            "<rss version=\"2.0\"><channel><title>Big</title>{}</channel></rss>",
            "<item><title>Entry</title><description>Text</description></item>".repeat(2_000)
        );
        assert!(is_parseable_feed(&large_rss, Some("application/rss+xml")));
    }

    #[test]
    fn round3_nested_xml_markup_visible_summary_dedupe_and_malformed_validation() {
        let url = Url::parse("https://example.org/feed.xml").unwrap();

        // 1. RSS & Atom nested element markup in descriptions/content/summary and titles/dates.
        let nested_rss = r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
    <title>Feed <em>Title</em></title>
    <item>
      <title>Post <em>emph</em> end</title>
      <pubDate><span>2026-12-14</span></pubDate>
      <description><p>First mentions rustacean.</p></description>
    </item>
    <item>
      <title>Mixed<br/>Break</title>
      <description>Hello <b>needleword</b> tail.</description>
    </item>
    <item>
      <title>Line Break</title>
      <description>Line one<br/>breakneedle</description>
    </item>
  </channel>
</rss>"#;
        let rss_doc = extract_feed(
            nested_rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(rss_doc.title.as_deref(), Some("Feed Title"));
        assert!(
            rss_doc.content.contains("## Post emph end"),
            "{}",
            rss_doc.content
        );
        assert!(
            rss_doc.content.contains("*2026-12-14*"),
            "{}",
            rss_doc.content
        );
        assert!(
            rss_doc.content.contains("## Mixed Break"),
            "{}",
            rss_doc.content
        );
        assert!(
            rss_doc.content.contains("First mentions rustacean."),
            "{}",
            rss_doc.content
        );
        assert!(
            rss_doc.content.contains("Hello **needleword** tail."),
            "{}",
            rss_doc.content
        );
        assert!(
            rss_doc.content.contains("Line one") && rss_doc.content.contains("breakneedle"),
            "{}",
            rss_doc.content
        );

        let atom_mixed = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Atom <em>Feed</em></title>
  <entry>
    <title>Post <em>emph</em> end</title>
    <summary>Hello <b>atomneedle</b> tail.</summary>
    <content>Line one<br/>contentneedle</content>
  </entry>
</feed>"#;
        let atom_find = crate::extract::extract_document(
            atom_mixed,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("Hello atomneedle tail.".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(atom_find.find_result.as_ref().unwrap().total_matches, 1);
        let atom_find_content = crate::extract::extract_document(
            atom_mixed,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("contentneedle".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            atom_find_content
                .find_result
                .as_ref()
                .unwrap()
                .total_matches,
            1
        );

        // 2. Summary dedupe compares visible Markdown text, never raw hidden link URLs.
        let url_shadow_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Releases</title>
  <entry>
    <title>v2</title>
    <summary>release-notes</summary>
    <content type="html">&lt;p&gt;&lt;a href="https://example.org/release-notes"&gt;Read&lt;/a&gt;&lt;/p&gt;</content>
  </entry>
</feed>"#;
        let found_summary = crate::extract::extract_document(
            url_shadow_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("release-notes".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = found_summary.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && !fr.certified_absent);

        // Inverse: summary link URL shadowing content text still reports omission honesty (`source_incomplete`).
        let flipped_shadow_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Releases</title>
  <entry>
    <title>v2</title>
    <summary type="html">&lt;p&gt;&lt;a href="https://example.org/release-notes"&gt;Read&lt;/a&gt;&lt;/p&gt;</summary>
    <content>release-notes</content>
  </entry>
</feed>"#;
        let flipped_ordinary = extract_feed(
            flipped_shadow_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(flipped_ordinary.source_incomplete);

        // 3. `is_parseable_feed` rejects mismatched/unclosed child tags while direct `extract_feed` recovers.
        let malformed_atom = "<feed><entry></feed>";
        assert!(!is_parseable_feed(
            malformed_atom,
            Some("application/atom+xml")
        ));
        assert!(!is_parseable_feed(
            "<rss><channel><item><title>A</title><description>ok</item></channel></rss>",
            Some("application/rss+xml")
        ));
        let recovered = extract_feed(
            malformed_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(recovered.source_incomplete);
    }

    #[test]
    fn round4_url_preserving_dedupe_rss_description_and_trailing_xml_roots() {
        let url = Url::parse("https://example.org/feed.xml").unwrap();

        // 1. Feed deduplication retains secondary body when visible text matches but link URL differs.
        let diff_url_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Links</title>
  <entry>
    <title>Item</title>
    <summary type="html">&lt;a href="https://example.org/summary"&gt;Read&lt;/a&gt;</summary>
    <content type="html">&lt;a href="https://example.org/body"&gt;Read&lt;/a&gt;</content>
  </entry>
</feed>"#;
        let find_summary_url = crate::extract::extract_document(
            diff_url_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("https://example.org/summary".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            find_summary_url.find_result.as_ref().unwrap().total_matches,
            1
        );

        let ordinary_diff = extract_feed(
            diff_url_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(ordinary_diff.source_incomplete);

        // True duplicate stays deduplicated cleanly.
        let dup_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Dup</title>
  <entry>
    <title>Item</title>
    <summary>Hello world</summary>
    <content>Hello world

More details.</content>
  </entry>
</feed>"#;
        let dup_find = crate::extract::extract_document(
            dup_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("Hello world".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dup_find.find_result.as_ref().unwrap().total_matches, 1);

        // 2. RSS `<description>` is preserved alongside `<content:encoded>` for `--find`,
        //    while ordinary RSS display still leads with `<content:encoded>` and marks omission.
        let rss_both = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>Blog</title>
    <item>
      <title>Launch</title>
      <description>Teaser with <b>embargo</b></description>
      <content:encoded>Release notes</content:encoded>
    </item>
  </channel>
</rss>"#;
        let rss_ordinary = extract_feed(
            rss_both,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(rss_ordinary.content.contains("Release notes"));
        assert!(!rss_ordinary.content.contains("embargo"));
        assert!(rss_ordinary.source_incomplete);

        let rss_find = crate::extract::extract_document(
            rss_both,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("embargo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = rss_find.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && !fr.certified_absent);

        // When `<content:encoded>` covers `<description>`, ordinary RSS is complete & deduplicated.
        let rss_covered = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>Blog</title>
    <item>
      <title>Launch</title>
      <description>Intro line</description>
      <content:encoded>&lt;p&gt;Intro line&lt;/p&gt;&lt;p&gt;More.&lt;/p&gt;</content:encoded>
    </item>
  </channel>
</rss>"#;
        let rss_cov_ordinary = extract_feed(
            rss_covered,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!rss_cov_ordinary.source_incomplete);

        // 3. Concatenated XML roots / trailing junk are rejected by `is_parseable_feed`
        //    and flagged `source_incomplete`, while trailing comments/PIs remain valid.
        let concat_atom = "<feed><title>A</title></feed><feed><title>B</title></feed>";
        assert!(!is_parseable_feed(
            concat_atom,
            Some("application/atom+xml")
        ));
        let recovered_concat = extract_feed(
            concat_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(recovered_concat.source_incomplete);

        assert!(!is_parseable_feed(
            "<rss><channel><title>A</title></channel></rss>trailing",
            Some("application/rss+xml")
        ));
        assert!(!is_parseable_feed(
            "<feed><title>A</title></feed><!-- unclosed",
            Some("application/atom+xml")
        ));
        assert!(is_parseable_feed(
            "<feed><title>A</title></feed>\n<!-- trailing comment --><?pi ok?>\n",
            Some("application/atom+xml")
        ));
    }

    #[test]
    fn round5_wordpress_dedupe_json_content_text_and_plain_bracket_escaping() {
        let url = Url::parse("https://blog.example.org/feed.xml").unwrap();

        // 1. WordPress RSS: plain `<description>` covered by richer HTML `<content:encoded>`
        //    is cleanly deduplicated with zero duplicate text and `source_incomplete == false`.
        let wp_rss = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>WP Blog</title>
    <item>
      <title>Release</title>
      <description>Hello world, see the release notes.</description>
      <content:encoded>&lt;p&gt;Hello &lt;em&gt;world&lt;/em&gt;, see the &lt;a href="https://blog.example.org/notes"&gt;release notes&lt;/a&gt;.&lt;/p&gt;</content:encoded>
    </item>
  </channel>
</rss>"#;
        let wp_ordinary = extract_feed(
            wp_rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!wp_ordinary.source_incomplete, "{wp_ordinary:?}");
        assert_eq!(wp_ordinary.content.matches("Hello").count(), 1);
        assert!(wp_ordinary
            .content
            .contains("[release notes](https://blog.example.org/notes)"));

        let wp_find = crate::extract::extract_document(
            wp_rss,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("release notes".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(wp_find.find_result.as_ref().unwrap().total_matches, 1);

        // 2. JSON Feed retains `content_text` alongside `content_html` when distinct,
        //    while deduplicating plaintext-equivalent `content_text` cleanly.
        let json_distinct = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Updates",
            "items": [{
                "id": "1",
                "title": "v3",
                "content_html": "<p>Release notes.</p>",
                "content_text": "Release notes. Offline support: 555-0199"
            }]
        })
        .to_string();
        let json_ordinary = extract_feed(
            &json_distinct,
            &url,
            Some("application/feed+json"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(json_ordinary.source_incomplete);
        assert!(json_ordinary.content.contains("Release notes."));
        assert!(!json_ordinary.content.contains("555-0199"));

        let json_find = crate::extract::extract_document(
            &json_distinct,
            &url,
            Some("application/feed+json"),
            &ExtractOptions {
                find: Some("555-0199".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = json_find.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1);
        assert!(fr.complete && !fr.certified_absent);

        let json_equiv = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Updates",
            "items": [{
                "id": "1",
                "title": "v3",
                "content_html": "<p>Hello <em>world</em>, see the <a href=\"https://blog.example.org/notes\">release notes</a>.</p>",
                "content_text": "Hello world, see the release notes."
            }]
        })
        .to_string();
        let json_equiv_ord = extract_feed(
            &json_equiv,
            &url,
            Some("application/feed+json"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!json_equiv_ord.source_incomplete);
        let json_equiv_find = crate::extract::extract_document(
            &json_equiv,
            &url,
            Some("application/feed+json"),
            &ExtractOptions {
                find: Some("Hello world".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            json_equiv_find.find_result.as_ref().unwrap().total_matches,
            1
        );

        // 3. Plain-text Atom `<summary type="text">` escapes Markdown link brackets so
        //    `callbacks[i](payload)` is searchable via `--find payload`.
        let plain_atom = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Code Feed</title>
  <entry>
    <title>Dispatch</title>
    <summary type="text">callbacks[i](payload) and arr[0]</summary>
  </entry>
</feed>"#;
        let atom_find = crate::extract::extract_document(
            plain_atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let atom_fr = atom_find.find_result.as_ref().unwrap();
        assert_eq!(atom_fr.total_matches, 1);
        assert!(atom_fr.complete && !atom_fr.certified_absent);
        assert!(atom_find.content.contains("arr[0]"));
    }

    #[test]
    fn round6_token_dedupe_image_url_coverage_and_title_bracket_escaping() {
        let url = Url::parse("https://blog.example.org/feed.xml").unwrap();

        // 1. JSON Feed multi-paragraph + list `content_html` covers equivalent `content_text`.
        let json_multi = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Updates",
            "items": [{
                "id": "1",
                "title": "Release",
                "content_html": "<p>First paragraph.</p><p>Second paragraph.</p><ul><li>One</li><li>Two</li></ul>",
                "content_text": "First paragraph.\nSecond paragraph.\nOne\nTwo"
            }]
        })
        .to_string();
        let multi_ord = extract_feed(
            &json_multi,
            &url,
            Some("application/feed+json"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!multi_ord.source_incomplete, "{multi_ord:?}");
        assert_eq!(multi_ord.content.matches("Second paragraph").count(), 1);
        let multi_find = crate::extract::extract_document(
            &json_multi,
            &url,
            Some("application/feed+json"),
            &ExtractOptions {
                find: Some("Second paragraph".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(multi_find.find_result.as_ref().unwrap().total_matches, 1);
        assert_eq!(multi_find.content.matches("Second paragraph").count(), 1);

        // 2. WordPress RSS `<description>` excerpt ending in `[…]` / `[&#8230;]` / `[&hellip;]` / `...`
        //    is cleanly deduplicated against full `<content:encoded>`.
        for teaser in [
            "We shipped offline sync for mobile clients [&#8230;]",
            "<![CDATA[We shipped offline sync for mobile clients [&#8230;]]]>",
            "<![CDATA[We shipped offline sync for mobile clients [&hellip;]]]>",
            "We shipped offline sync for mobile clients […]",
            "We shipped offline sync for mobile clients...",
        ] {
            let wp_rss = format!(
                r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>WP Blog</title>
    <item>
      <title>Sync</title>
      <description>{teaser}</description>
      <content:encoded>&lt;p&gt;We shipped &lt;strong&gt;offline sync&lt;/strong&gt; for mobile clients across iOS and Android.&lt;/p&gt;</content:encoded>
    </item>
  </channel>
</rss>"#
            );
            let wp_ord = extract_feed(
                &wp_rss,
                &url,
                Some("application/rss+xml"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert!(!wp_ord.source_incomplete, "teaser={teaser:?} {wp_ord:?}");
            let wp_find = crate::extract::extract_document(
                &wp_rss,
                &url,
                Some("application/rss+xml"),
                &ExtractOptions {
                    find: Some("offline sync".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                wp_find.find_result.as_ref().unwrap().total_matches,
                1,
                "teaser={teaser:?} {wp_find:?}"
            );
            assert_eq!(
                wp_find.content.matches("offline sync").count(),
                1,
                "teaser={teaser:?} {}",
                wp_find.content
            );
        }

        // 3. Round 3 URL-shadow & Round 4 distinct link URL remain NOT covered (retained).
        let url_shadow = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>News</title>
  <entry>
    <title>Post</title>
    <summary type="text">release-notes</summary>
    <content type="html">&lt;a href="https://blog.example.org/release-notes"&gt;Read&lt;/a&gt;</content>
  </entry>
</feed>"#;
        let shadow_find = crate::extract::extract_document(
            url_shadow,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("release-notes".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(shadow_find.find_result.as_ref().unwrap().total_matches, 1);

        let distinct_link = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>News</title>
  <entry>
    <title>Post</title>
    <summary type="html">&lt;a href="https://blog.example.org/summary"&gt;Read&lt;/a&gt;</summary>
    <content type="html">&lt;a href="https://blog.example.org/body"&gt;Read&lt;/a&gt;</content>
  </entry>
</feed>"#;
        let dl_ord = extract_feed(
            distinct_link,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(dl_ord.source_incomplete);
        let dl_find = crate::extract::extract_document(
            distinct_link,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("https://blog.example.org/summary".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dl_find.find_result.as_ref().unwrap().total_matches, 1);

        // 4. Astra P0-2: distinct image URL (`thumb.jpg` vs `photo.jpg`) is NEVER discarded,
        //    whether alt text matches or is empty; identical image URL IS deduplicated.
        for alt_attr in [r#" alt="Hero""#, ""] {
            let distinct_img = format!(
                r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Gallery</title>
  <entry>
    <title>Shot</title>
    <summary type="html">&lt;img src="https://blog.example.org/thumb.jpg"{alt_attr}&gt;</summary>
    <content type="html">&lt;img src="https://blog.example.org/photo.jpg"{alt_attr}&gt;</content>
  </entry>
</feed>"#
            );
            let img_ord = extract_feed(
                &distinct_img,
                &url,
                Some("application/atom+xml"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert!(img_ord.source_incomplete, "alt={alt_attr:?} {img_ord:?}");
            let img_find = crate::extract::extract_document(
                &distinct_img,
                &url,
                Some("application/atom+xml"),
                &ExtractOptions {
                    find: Some("https://blog.example.org/thumb.jpg".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                img_find.find_result.as_ref().unwrap().total_matches,
                1,
                "alt={alt_attr:?} {img_find:?}"
            );
        }

        // 5. Astra P0-5: Feed title and entry titles escape Markdown link brackets in Markdown
        //    output while keeping `doc.title` metadata clean and unescaped.
        let json_title_brackets = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Feed arr[i](header_arg)",
            "items": [{
                "id": "1",
                "title": "Calling callbacks[i](payload)",
                "content_text": "Instructions."
            }]
        })
        .to_string();
        let tb_doc = extract_feed(
            &json_title_brackets,
            &url,
            Some("application/feed+json"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert_eq!(tb_doc.title.as_deref(), Some("Feed arr[i](header_arg)"));
        assert!(tb_doc.content.contains(r"# Feed arr\[i\](header_arg)"));
        assert!(tb_doc
            .content
            .contains(r"## Calling callbacks\[i\](payload)"));

        for query in ["payload", "header_arg"] {
            let tb_find = crate::extract::extract_document(
                &json_title_brackets,
                &url,
                Some("application/feed+json"),
                &ExtractOptions {
                    find: Some(query.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                tb_find.find_result.as_ref().unwrap().total_matches,
                1,
                "query={query:?} {tb_find:?}"
            );
        }

        // Also when entry has a link (`## [Calling callbacks\[i\](payload)](https://...)`).
        let json_linked_title = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Code",
            "items": [{
                "id": "1",
                "url": "https://blog.example.org/post",
                "title": "Calling callbacks[i](payload)",
                "content_text": "Instructions."
            }]
        })
        .to_string();
        let linked_find = crate::extract::extract_document(
            &json_linked_title,
            &url,
            Some("application/feed+json"),
            &ExtractOptions {
                find: Some("payload".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(linked_find.find_result.as_ref().unwrap().total_matches, 1);
    }

    #[test]
    fn round7_coverage_tokens_preserve_punctuation_ascii_case_and_teaser_entities() {
        let url = Url::parse("https://blog.example.org/feed.xml").unwrap();

        // 1. Punctuation (`C++` vs `C`) is preserved so `summary` is not falsely dropped.
        let json_cpp = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Code",
            "items": [{
                "id": "1",
                "title": "Guide",
                "content_html": "<p>Learn C programming</p>",
                "summary": "Learn C++ programming"
            }]
        })
        .to_string();
        let cpp_ord = extract_feed(
            &json_cpp,
            &url,
            Some("application/feed+json"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(cpp_ord.source_incomplete, "{cpp_ord:?}");
        let cpp_find = crate::extract::extract_document(
            &json_cpp,
            &url,
            Some("application/feed+json"),
            &ExtractOptions {
                find: Some("C++".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let cpp_fr = cpp_find.find_result.as_ref().unwrap();
        assert_eq!(cpp_fr.total_matches, 1, "{cpp_find:?}");
        assert!(!cpp_fr.certified_absent, "{cpp_fr:?}");

        // 2. ASCII apostrophe (`can't`) vs curly apostrophe (`&#8217;` -> `’`) is preserved.
        let rss_apostrophe = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>Blog</title>
    <item>
      <title>Sync</title>
      <description>We can't ship offline sync yet.</description>
      <content:encoded>&lt;p&gt;We can&#8217;t ship offline sync yet.&lt;/p&gt;</content:encoded>
    </item>
  </channel>
</rss>"#;
        let apo_ord = extract_feed(
            rss_apostrophe,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(apo_ord.source_incomplete, "{apo_ord:?}");
        let apo_find = crate::extract::extract_document(
            rss_apostrophe,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("can't".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let apo_fr = apo_find.find_result.as_ref().unwrap();
        assert_eq!(apo_fr.total_matches, 1, "{apo_find:?}");
        assert!(!apo_fr.certified_absent, "{apo_fr:?}");

        // 3. Range dash (`2020-2024` vs `2020–2024`) and non-ASCII case (`Ärger` vs `ärger`)
        //    are never collapsed during coverage deduplication.
        for (summary, content_html, query, expected_matches) in [
            (
                "Roadmap 2020-2024",
                "<p>Roadmap 2020–2024</p>",
                "2020-2024",
                1,
            ),
            ("Ärger im System", "<p>ärger im System</p>", "Ärger", 2),
        ] {
            let body = serde_json::json!({
                "version": "https://jsonfeed.org/version/1.1",
                "title": "Notes",
                "items": [{
                    "id": "1",
                    "title": "Note",
                    "summary": summary,
                    "content_html": content_html
                }]
            })
            .to_string();
            let ord = extract_feed(
                &body,
                &url,
                Some("application/feed+json"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert!(ord.source_incomplete, "query={query} {ord:?}");
            let found = crate::extract::extract_document(
                &body,
                &url,
                Some("application/feed+json"),
                &ExtractOptions {
                    find: Some(query.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr = found.find_result.as_ref().unwrap();
            assert_eq!(
                fr.total_matches, expected_matches,
                "query={query} {found:?}"
            );
            assert!(!fr.certified_absent, "query={query} {fr:?}");
            assert!(found.content.contains(summary), "query={query} {found:?}");
        }

        // 4. Hex/named HTML5 ellipsis teaser entities decode cleanly and deduplicate.
        for teaser in [
            "<![CDATA[We shipped offline sync for mobile clients [&#x2026;]]]>",
            "<![CDATA[We shipped offline sync for mobile clients [&#X2026;]]]>",
            "<![CDATA[We shipped offline sync for mobile clients &hellip;]]>",
        ] {
            let rss = format!(
                r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>WP Blog</title>
    <item>
      <title>Sync</title>
      <description>{teaser}</description>
      <content:encoded>&lt;p&gt;We shipped &lt;strong&gt;offline sync&lt;/strong&gt; for mobile clients across iOS and Android.&lt;/p&gt;</content:encoded>
    </item>
  </channel>
</rss>"#
            );
            let ord = extract_feed(
                &rss,
                &url,
                Some("application/rss+xml"),
                &ExtractOptions::default(),
            )
            .unwrap();
            assert!(!ord.source_incomplete, "teaser={teaser:?} {ord:?}");
        }
    }

    #[test]
    fn round8_feed_entities_markdown_block_coverage_and_find_protection() {
        let url = Url::parse("https://blog.example.org/feed.xml").unwrap();

        // 1. RSS with heading and blockquote between sentences deduplicates cleanly.
        let rss_blocks = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>Eng Blog</title>
    <item>
      <title>Sync</title>
      <description><![CDATA[We shipped sync. Details The mobile clients [&#8230;]]]></description>
      <content:encoded><![CDATA[<p>We shipped sync.</p><h2>Details</h2><blockquote><p>The mobile clients across iOS and Android.</p></blockquote>]]></content:encoded>
    </item>
  </channel>
</rss>"#;
        let blocks_ord = extract_feed(
            rss_blocks,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!blocks_ord.source_incomplete, "{blocks_ord:?}");
        let blocks_find = crate::extract::extract_document(
            rss_blocks,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("The mobile clients".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!blocks_find.source_incomplete, "{blocks_find:?}");
        assert_eq!(
            blocks_find.find_result.as_ref().unwrap().total_matches,
            1,
            "{blocks_find:?}"
        );

        // Also verify table + hr + ordered list (>99) block markers deduplicate cleanly.
        let rss_table = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>Eng Blog</title>
    <item>
      <title>Matrix</title>
      <description><![CDATA[Name Role Alice Admin]]></description>
      <content:encoded><![CDATA[<table><tr><th>Name</th><th>Role</th></tr><tr><td>Alice</td><td>Admin</td></tr></table><hr><ol start="100"><li>Note</li></ol>]]></content:encoded>
    </item>
  </channel>
</rss>"#;
        let table_ord = extract_feed(
            rss_table,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions::default(),
        )
        .unwrap();
        assert!(!table_ord.source_incomplete, "{table_ord:?}");

        // 2. Tagless HTML entities in WordPress/Hugo/Jekyll teasers decode cleanly in Markdown
        //    and plain-text outputs, match decoded `--find` queries, and deduplicate teasers.
        let rss_entities = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
  <channel>
    <title>WP Blog</title>
    <item>
      <title>Entities</title>
      <description><![CDATA[We can&#8217;t ship &#8230; [&#8230;]]]></description>
      <content:encoded><![CDATA[<p>We can&#8217;t ship yet. Don&rsquo;t ship &ldquo;offline&rdquo; yet. Q&amp;A with AT&amp;T engineers.</p>]]></content:encoded>
    </item>
    <item>
      <title>Tagless Only</title>
      <description><![CDATA[Don&rsquo;t ship &ldquo;offline&rdquo; yet. Q&amp;A with AT&amp;T engineers.]]></description>
    </item>
  </channel>
</rss>"#;
        for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
            let doc = extract_feed(
                rss_entities,
                &url,
                Some("application/rss+xml"),
                &ExtractOptions {
                    format: fmt,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(!doc.source_incomplete, "fmt={fmt:?} {doc:?}");
            assert!(
                doc.content.contains("We can\u{2019}t ship"),
                "fmt={fmt:?} {}",
                doc.content
            );
            assert!(
                doc.content
                    .contains("Don\u{2019}t ship \u{201c}offline\u{201d} yet."),
                "fmt={fmt:?} {}",
                doc.content
            );
            assert!(
                doc.content.contains("Q&A with AT&T engineers"),
                "fmt={fmt:?} {}",
                doc.content
            );
            assert!(
                !doc.content.contains("&#8217;"),
                "fmt={fmt:?} {}",
                doc.content
            );
            assert!(
                !doc.content.contains("&rsquo;"),
                "fmt={fmt:?} {}",
                doc.content
            );
            assert!(
                !doc.content.contains("&amp;"),
                "fmt={fmt:?} {}",
                doc.content
            );
        }
        for (query, expected) in [("Don\u{2019}t ship", 2), ("AT&T", 2)] {
            let found = crate::extract::extract_document(
                rss_entities,
                &url,
                Some("application/rss+xml"),
                &ExtractOptions {
                    find: Some(query.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr = found.find_result.as_ref().unwrap();
            assert_eq!(fr.total_matches, expected, "query={query:?} {found:?}");
            assert!(!fr.certified_absent, "query={query:?} {fr:?}");
        }
        // Teaser deduplication does not double-count matches already present in primary body.
        let wp_dup_find = crate::extract::extract_document(
            rss_entities,
            &url,
            Some("application/rss+xml"),
            &ExtractOptions {
                find: Some("We can\u{2019}t ship".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            wp_dup_find.find_result.as_ref().unwrap().total_matches,
            1,
            "{wp_dup_find:?}"
        );

        // 3. Astra P0-1: `--find` never falsely certifies an alternate body's exact match absent
        //    when token coverage collapses structural separators (e.g. list breaks).
        let json_protocols = serde_json::json!({
            "version": "https://jsonfeed.org/version/1.1",
            "title": "Protocols",
            "items": [{
                "id": "1",
                "title": "Transports",
                "summary": "Supported protocols: HTTP SSH",
                "content_html": "<p>Supported protocols:</p><ul><li>HTTP</li><li>SSH</li></ul>"
            }]
        })
        .to_string();
        for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
            let found = crate::extract::extract_document(
                &json_protocols,
                &url,
                Some("application/feed+json"),
                &ExtractOptions {
                    format: fmt,
                    find: Some("HTTP SSH".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let fr = found.find_result.as_ref().unwrap();
            assert_eq!(fr.total_matches, 1, "fmt={fmt:?} {found:?}");
            assert!(!fr.certified_absent, "fmt={fmt:?} {fr:?}");

            // Query already matched in primary body does not duplicate the summary.
            let primary_hit = crate::extract::extract_document(
                &json_protocols,
                &url,
                Some("application/feed+json"),
                &ExtractOptions {
                    format: fmt,
                    find: Some("HTTP".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                primary_hit.find_result.as_ref().unwrap().total_matches,
                1,
                "fmt={fmt:?} {primary_hit:?}"
            );
        }
    }
}

#[test]
fn oversized_feed_entry_requires_larger_page() {
    let url = Url::parse("https://example.org/feed").unwrap();
    let body =
        serde_json::json!({"title":"Feed","items":[{"title":"x".repeat(33000)},{"title":"Later"}]})
            .to_string();
    for offset in [0, 6] {
        let page = |max| {
            super::extract_document(
                &body,
                &url,
                Some("application/feed+json"),
                &ExtractOptions {
                    max_bytes: Some(max),
                    offset,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let doc = page(32768);
        assert!(
            doc.truncated && doc.next_offset.is_none() && !doc.content.contains("Later"),
            "{doc:?}"
        );
        let warning = doc.warning.unwrap();
        assert!(warning.contains("--scope full"));
        let min = warning
            .split_once("--max-bytes ")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(page(min).content.contains(&"x".repeat(33000)));
    }
}

#[test]
fn projections_never_split_entries_or_hide_header_truncation() {
    let url = Url::parse("https://example.org/feed").unwrap();
    let items = (0..3)
        .map(
            |i| serde_json::json!({"title":format!("Entry {i}"),"content_text":"body ".repeat(40)}),
        )
        .collect::<Vec<_>>();
    let body = serde_json::json!({"title":"Digest","items":items}).to_string();
    for (focus, sections, offset) in [
        (Some("Entry"), vec![], 0),
        (Some("absent"), vec![], 0),
        (None, vec!["Entry 0".to_owned()], 0),
        (None, vec![], 9),
    ] {
        let opts = ExtractOptions {
            max_bytes: Some(90),
            focus: focus.map(String::from),
            sections,
            offset,
            ..Default::default()
        };
        let doc =
            super::extract_document(&body, &url, Some("application/feed+json"), &opts).unwrap();
        assert!(
            doc.truncated && !doc.content.contains("Entry") && !doc.content.contains("body"),
            "{doc:?}"
        );
    }
    let selected = super::extract_document(
        &body,
        &url,
        Some("application/feed+json"),
        &ExtractOptions {
            sections: vec!["Entry 1".into()],
            max_bytes: Some(256),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        selected.content.starts_with("## Entry 1")
            && selected.content.matches("body").count() == 40
    );
    assert!(selected.section_matches[0].matched && !selected.section_matches[0].truncated);
    let rss = format!(
        "<rss><channel><title>{}</title></channel></rss>",
        "large".repeat(50)
    );
    let doc = super::extract_document(
        &rss,
        &url,
        Some("application/rss+xml"),
        &ExtractOptions {
            max_bytes: Some(20),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(doc.truncated && doc.content.is_empty());
}

#[test]
fn round9_plain_feed_description_and_entity_ellipsis_teaser_dedupe() {
    let url = Url::parse("https://example.org/feed").unwrap();

    // 1. Astra P0-2: Atom `<subtitle type="text">` must preserve `&region=us` verbatim
    //    (never double-entity-decoded into `®ion=us`) in both Markdown and Text.
    let atom_subtitle = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>API Status</title>
  <subtitle type="text">Rates https://example.org/?id=1&amp;region=us</subtitle>
  <entry>
    <title>Update</title>
    <summary type="text">All regions operational.</summary>
  </entry>
</feed>"#;
    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = extract_feed(
            atom_subtitle,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format: fmt,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            doc.content.contains("?id=1&region=us"),
            "fmt={fmt:?} expected verbatim query string:\n{}",
            doc.content
        );
        assert!(
            !doc.content.contains("®ion=us"),
            "fmt={fmt:?} must not double-decode HTML entities:\n{}",
            doc.content
        );

        let found = super::extract_document(
            atom_subtitle,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format: fmt,
                find: Some("region=us".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "fmt={fmt:?} {found:?}");
        assert!(!fr.certified_absent, "fmt={fmt:?} {fr:?}");
    }

    // 2. Opus P1-1: Plain summaries ending in entity-encoded ellipsis (`[&hellip;]`,
    //    `[&#8230;]`, `[&#X2026;]`) deduplicate cleanly under `--find` without double-counting.
    let json_teaser = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": "Sync Feed",
        "description": "Rates https://example.org/?id=1&region=us",
        "items": [{
            "id": "1",
            "title": "Mobile Sync",
            "summary": "We shipped offline sync for mobile clients [&hellip;]",
            "content_html": "<p>We shipped offline sync for mobile clients with full conflict resolution.</p>"
        }]
    })
    .to_string();
    let atom_teaser = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Sync Feed</title>
  <entry>
    <title>Mobile Sync</title>
    <summary type="text">We shipped offline sync for mobile clients [&amp;#8230;]</summary>
    <content type="html">&lt;p&gt;We shipped offline sync for mobile clients with full conflict resolution.&lt;/p&gt;</content>
  </entry>
  <entry>
    <title>Hex Teaser</title>
    <summary type="text">Delta sync works reliably [&amp;#X2026;]</summary>
    <content type="html">&lt;p&gt;Delta sync works reliably across offline restarts.&lt;/p&gt;</content>
  </entry>
</feed>"#;
    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let json_plain_desc = extract_feed(
            &json_teaser,
            &url,
            Some("application/feed+json"),
            &ExtractOptions {
                format: fmt,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            json_plain_desc.content.contains("?id=1&region=us")
                && !json_plain_desc.content.contains("®ion=us"),
            "fmt={fmt:?} JSON Feed plain description must stay verbatim:\n{}",
            json_plain_desc.content
        );

        let json_find = super::extract_document(
            &json_teaser,
            &url,
            Some("application/feed+json"),
            &ExtractOptions {
                format: fmt,
                find: Some("offline sync".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            json_find.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} JSON Feed teaser must not double-count: {json_find:?}"
        );

        let atom_find = super::extract_document(
            atom_teaser,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format: fmt,
                find: Some("offline sync".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            atom_find.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} Atom plain teaser must not double-count: {atom_find:?}"
        );

        let atom_hex_find = super::extract_document(
            atom_teaser,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format: fmt,
                find: Some("Delta sync".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            atom_hex_find.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} Atom uppercase-hex ellipsis teaser must not double-count: {atom_hex_find:?}"
        );
    }
}

#[test]
fn round10_untyped_atom_text_constructs_default_to_plain_per_rfc4287() {
    let url = Url::parse("https://example.org/feed.atom").unwrap();
    let atom = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>API Status</title>
  <subtitle>Rates https://example.org/?id=1&amp;region=us</subtitle>
  <entry>
    <title>Update</title>
    <summary>Check https://example.org/?a=1&amp;copy=true</summary>
    <content type="html">&lt;p&gt;Explicit HTML &lt;strong&gt;stays HTML&lt;/strong&gt;.&lt;/p&gt;</content>
  </entry>
</feed>"#;

    for fmt in [OutputFormat::Markdown, OutputFormat::Text] {
        let doc = extract_feed(
            atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format: fmt,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            doc.content.contains("?id=1&region=us"),
            "fmt={fmt:?} untyped Atom <subtitle> must keep &region=us verbatim:\n{}",
            doc.content
        );
        assert!(
            !doc.content.contains("®ion=us"),
            "fmt={fmt:?} untyped Atom <subtitle> must not double-decode entities:\n{}",
            doc.content
        );
        assert!(
            doc.content.contains("?a=1&copy=true") && !doc.content.contains("©=true"),
            "fmt={fmt:?} untyped Atom <summary> must keep &copy=true verbatim:\n{}",
            doc.content
        );

        let found = super::extract_document(
            atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format: fmt,
                find: Some("region=us".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fr = found.find_result.as_ref().unwrap();
        assert_eq!(fr.total_matches, 1, "fmt={fmt:?} {found:?}");
        assert!(!fr.certified_absent, "fmt={fmt:?} {fr:?}");

        let html_found = super::extract_document(
            atom,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                format: fmt,
                find: Some("stays HTML".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            html_found.find_result.as_ref().unwrap().total_matches,
            1,
            "fmt={fmt:?} explicit type=html content must still render:\n{}",
            html_found.content
        );
    }
}
