use anyhow::Result;
use quick_xml::events::Event;
use url::Url;

use super::cmark::collapse_ws as collapse_inline;
use super::dom::{ExpansionBudget, ParsedHtml};
use super::markdown::{compact_markdown, format_destination};
use super::url::ResolvedUrl;
use super::xml::{self, XmlElement, XmlNode};
use super::{
    CompletenessFlags, ExtractOptions, ExtractedDocument, ExtractedDocumentDraft, ExtractionScope,
    FeedBoundary, OutputFormat,
};

const MAX_FEED_ITEMS: usize = 50;
const MAX_FEED_EXCERPT_BYTES: usize = 360;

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
    let literal = |flags| {
        let mut doc = ExtractedDocument::plain(None, body.to_string(), false);
        doc.mark_incomplete(flags);
        Some(ExtractedDocumentDraft::literal(doc))
    };
    let passthrough =
        options.scope == ExtractionScope::Full || options.format == OutputFormat::Html;
    if passthrough && fallback_plain {
        return literal(CompletenessFlags::empty());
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
        Some(_) if passthrough => literal(CompletenessFlags::empty()),
        Some(feed) => Some(render_parsed_feed(feed, page_url, options)),
        None if fallback_plain => literal(CompletenessFlags::MALFORMED_RECORD),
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

pub(super) struct FeedMeta {
    pub(super) total: usize,
    pub(super) rendered_entries: usize,
    header_parts: usize,
    pub(super) has_max_entries: bool,
    pub(super) history_content: Option<String>,
}

pub fn extract_feed(
    body: &str,
    page_url: &Url,
    mime: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocument> {
    Ok(extract_feed_inner(body, page_url, mime, options, true)
        .expect("fallback_plain always yields a document")
        .finalize(options, false))
}

fn render_parsed_feed(
    feed: ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
) -> ExtractedDocumentDraft {
    let inner = options.without_projection_or_slice();
    let total = feed.total_entries;
    debug_assert!(matches!(
        options.format,
        OutputFormat::Markdown | OutputFormat::Text
    ));
    let markdown = options.format == OutputFormat::Markdown;
    let build_outline = options.outline && markdown;
    // Fragments are compacted separately so adjacent equal entry titles survive.
    let expansion = ExpansionBudget::default();
    let (parts, ordinary_parts, omitted_flags) = render_feed_parts(
        &feed,
        page_url,
        &inner,
        options.find.as_ref(),
        markdown,
        &expansion,
    );
    let header = parts.len() - feed.items.len();
    let strip_concealed = super::strips_concealed_unicode(options);
    let history_content = ordinary_parts.map(|ord_parts| {
        let mut ord_rendered = String::new();
        for mut part in ord_parts {
            if strip_concealed {
                super::strip_concealed_unicode(&mut part);
            }
            if part.is_empty() {
                continue;
            }
            if !ord_rendered.is_empty() {
                ord_rendered.push_str("\n\n");
            }
            ord_rendered.push_str(&part);
        }
        ord_rendered
    });
    let mut rendered = String::new();
    let mut ends = Vec::new();
    let mut outline_notes = build_outline.then(std::collections::HashMap::new);
    let mut title_start = None;
    let mut header_parts = 0;
    let mut shown = 0;
    for (i, mut part) in parts.into_iter().enumerate() {
        if strip_concealed {
            super::strip_concealed_unicode(&mut part);
        }
        if part.is_empty() {
            continue;
        }
        let separator = if rendered.is_empty() { "" } else { "\n\n" };
        let part_start = rendered.len() + separator.len();
        rendered.push_str(separator);
        rendered.push_str(&part);
        ends.push(FeedBoundary {
            end: rendered.len(),
            next_offset: Some(rendered.len()),
        });
        if let Some(notes) = outline_notes.as_mut() {
            if i == 0 && feed.title.is_some() {
                title_start = Some(part_start);
            } else if i >= header {
                if let Some(published) = feed.items[i - header].published.as_deref() {
                    let mut clean = published.to_string();
                    if super::strips_concealed_unicode(options) {
                        super::strip_concealed_unicode(&mut clean);
                    }
                    let clean = super::sanitize_collapsed_text(&clean, 64);
                    if !clean.is_empty() {
                        notes.insert(
                            part_start,
                            super::escape_md_link_brackets(&clean).into_owned(),
                        );
                    }
                }
            }
        }
        if i < header {
            header_parts += 1;
        } else {
            shown += 1;
        }
    }
    if let (Some(notes), Some(start)) = (outline_notes.as_mut(), title_start) {
        let unit = if total == 1 { "entry" } else { "entries" };
        let note = if shown < total {
            format!("feed, {shown} of {total} {unit}")
        } else {
            format!("feed, {total} {unit}")
        };
        notes.insert(start, note);
    }
    let mut doc = ExtractedDocument::plain(feed.title, rendered, shown < total);
    doc.mark_incomplete_if(feed.incomplete, CompletenessFlags::MALFORMED_RECORD);
    doc.mark_incomplete(omitted_flags);
    expansion.note_limits(&mut doc);
    doc.feed_ends = Some(ends);
    ExtractedDocumentDraft {
        outline_notes,
        feed_meta: Some(FeedMeta {
            total,
            rendered_entries: shown,
            header_parts,
            has_max_entries: options.max_entries.is_some(),
            history_content,
        }),
        ..doc.into()
    }
}

// Keep expansion warnings visible even if a later entry or byte cut
// also needs to explain why the next item was withheld.
fn append_feed_warning(doc: &mut ExtractedDocument, message: String) {
    doc.warning = Some(match doc.warning.take() {
        Some(previous) => format!("{previous}; {message}"),
        None => message,
    });
}

/// Apply atomic entry-level byte budgeting and footer/warning emission after pre-slice
/// digest and headings have been captured.
pub(super) fn project_body(doc: &mut ExtractedDocument, meta: FeedMeta, options: &ExtractOptions) {
    let budget = options.max_bytes.unwrap_or(usize::MAX);
    let mut ends = doc.feed_ends.take().unwrap_or_default();
    let mut clipped = false;
    let mut blocked = None;
    let mut shown = meta.rendered_entries;
    if doc.content.len() > budget {
        let mut keep_len = 0;
        let mut keep_parts = 0;
        shown = 0;
        for (idx, boundary) in ends.iter().enumerate() {
            let part_start = idx.checked_sub(1).map_or(0, |prev| ends[prev].end + 2);
            if boundary.end > budget {
                clipped = true;
                if boundary.end - part_start > budget {
                    blocked = Some(boundary.end);
                }
                break;
            }
            keep_len = boundary.end;
            keep_parts = idx + 1;
            shown += usize::from(idx >= meta.header_parts);
        }
        doc.content.truncate(keep_len);
        ends.truncate(keep_parts);
    }
    let resume =
        (clipped && blocked.is_none() && !doc.content.is_empty()).then_some(doc.content.len());
    // A downstream cut can discard just the synthetic entry-count note.
    // The preceding real part must carry the same continuation as the note.
    if blocked.is_some() || (!clipped && shown < meta.total) {
        if let Some(last) = ends.last_mut() {
            last.next_offset = None;
        }
    }
    let total = meta.total;
    if options.format == OutputFormat::Markdown && shown < total {
        let separator = if doc.content.is_empty() { "" } else { "\n\n" };
        let note = format!("{separator}_Showing {shown} of {total} entries._");
        if doc.content.len() + note.len() <= budget {
            doc.content.push_str(&note);
            ends.push(FeedBoundary {
                end: doc.content.len(),
                next_offset: resume,
            });
        }
    }
    let truncated = clipped || shown < total;
    if truncated && (clipped || !meta.has_max_entries) {
        let mut message = format!("feed contains {total} entries; showing first {shown}");
        if let Some(minimum) = blocked {
            message.push_str(&format!("; {}", oversized_part(minimum)));
        }
        append_feed_warning(doc, message);
    }
    doc.truncated |= clipped;
    doc.next_offset = resume;
    doc.slice_origin.source_bytes = doc.content.len();
    doc.feed_ends = Some(ends);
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
        let query_terms = focus::scoring_terms(query);
        let index = focus::QueryTermIndex::new(&query_terms);
        let phrase = focus::priority_phrase(query);
        let is_markdown = options.format == OutputFormat::Markdown;
        let mut best = 0;
        for (mask, (_, part)) in masks.iter_mut().zip(&parts) {
            *mask = 0;
            focus::for_each_term_span(part, |_, _, term| {
                if index.lookup(term).is_some() {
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
            append_feed_warning(
                doc,
                "focus query matched no entries, showing feed prefix".into(),
            );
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
        append_feed_warning(doc, oversized_part(minimum));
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

fn strip_plain_list_marker(line: &str) -> &str {
    if let Some(rest) = line
        .strip_prefix(['-', '*', '+'])
        .filter(|r| r.starts_with([' ', '\t']))
    {
        return rest.trim_start();
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        if let Some(rest) = line[digits..]
            .strip_prefix(['.', ')'])
            .filter(|r| r.starts_with([' ', '\t']))
        {
            return rest.trim_start();
        }
    }
    line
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
        std::borrow::Cow::Owned(super::native_markdown::markdown_to_plain_text_with_sep(
            rendered, " ",
        ))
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
        let content = strip_plain_list_marker(line.trim_start());
        tokens.extend(content.split_whitespace().map(str::to_ascii_lowercase));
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
    let lps = super::find::kmp_lps(needle);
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
    fn from_rendered(rendered: &str, markdown: bool, strip_teaser_tail: bool) -> Self {
        let tokens = normalized_coverage_tokens(rendered, markdown, strip_teaser_tail);
        let mut urls = std::collections::HashSet::new();
        if markdown {
            super::native_markdown::visit_inline_destinations(rendered, true, |_, url| {
                urls.insert(url.to_string());
            });
        }
        Self { tokens, urls }
    }

    fn covers(&self, primary_rendered: &str, other_rendered: &str, other: &Self) -> bool {
        if !other.urls.iter().all(|url| self.urls.contains(url)) {
            return false;
        }
        if other.tokens.is_empty() {
            return !other.urls.is_empty() || primary_rendered.contains(other_rendered);
        }
        contains_token_slice(&self.tokens, &other.tokens)
    }
}

fn select_and_render_item_body(
    item: &FeedItem,
    markdown: bool,
    find: Option<&super::FindTerms>,
    mut render: impl FnMut(&FeedBody) -> String,
) -> (String, bool) {
    let prefer_full_body = find.is_some();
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

    let Some((primary_idx, primary_body, primary_rendered)) =
        ordered.iter().enumerate().find_map(|(idx, &(_, cand))| {
            let body = cand?;
            let rendered = render(body);
            (!rendered.is_empty()).then_some((idx, body, rendered))
        })
    else {
        return (String::new(), false);
    };

    let mut kept: Vec<(bool, String, Option<BodyCoverage>)> = Vec::new();
    let mut primary_cov: Option<BodyCoverage> = None;
    let mut omitted = false;

    for (rel_idx, &(prepend_if_kept, candidate)) in ordered[primary_idx + 1..].iter().enumerate() {
        let Some(other) = candidate.filter(|&b| b != primary_body) else {
            continue;
        };
        let other_rendered = render(other);
        if other_rendered.is_empty() || other_rendered == primary_rendered {
            continue;
        }
        let p_cov = primary_cov
            .get_or_insert_with(|| BodyCoverage::from_rendered(&primary_rendered, markdown, false));
        let other_cov = BodyCoverage::from_rendered(&other_rendered, markdown, true);
        let covered = p_cov.covers(&primary_rendered, &other_rendered, &other_cov)
            || kept.iter().any(|(_, text, cov)| {
                cov.as_ref()
                    .is_some_and(|c| c.covers(text, &other_rendered, &other_cov))
            });
        if covered {
            let matches = |text: &str, term| super::find::has_find_match(text, term, markdown);
            let preserve_find_match = find.is_some_and(|terms| {
                terms.iter().any(|term| {
                    matches(&other_rendered, term)
                        && !matches(&primary_rendered, term)
                        && !kept.iter().any(|(_, text, _)| matches(text, term))
                })
            });
            if !preserve_find_match {
                continue;
            }
        }
        if prefer_full_body {
            let cov = ordered[primary_idx + 2 + rel_idx..]
                .iter()
                .any(|(_, next)| next.is_some())
                .then(|| BodyCoverage::from_rendered(&other_rendered, markdown, false));
            kept.push((prepend_if_kept, other_rendered, cov));
        } else {
            omitted = true;
            break;
        }
    }

    if !prefer_full_body || kept.is_empty() {
        return (primary_rendered, omitted);
    }
    let mut parts: Vec<String> = kept
        .iter()
        .filter(|(pre, _, _)| *pre)
        .map(|(_, s, _)| s.clone())
        .collect();
    parts.push(primary_rendered);
    parts.extend(
        kept.into_iter()
            .filter(|(pre, _, _)| !*pre)
            .map(|(_, s, _)| s),
    );
    (parts.join("\n\n"), false)
}

fn format_feed_item(
    item: &FeedItem,
    resolved_link: Option<&str>,
    final_body: &str,
    markdown: bool,
) -> String {
    if markdown {
        let escaped = super::escape_md_link_brackets(&item.title);
        let mut section = match resolved_link {
            Some(url) => format!("## [{escaped}]({})", format_destination(url)),
            None => format!("## {escaped}"),
        };
        if let Some(published) = &item.published {
            section.push_str(&format!("\n*{published}*"));
        }
        if !final_body.is_empty() {
            section.push_str("\n\n");
            section.push_str(final_body);
        }
        section
    } else {
        let mut lines = vec![item.title.clone()];
        if let Some(url) = resolved_link {
            lines.push(url.to_string());
        }
        if let Some(published) = &item.published {
            lines.push(published.clone());
        }
        if !final_body.is_empty() {
            lines.push(final_body.to_string());
        }
        lines.join("\n")
    }
}

fn render_feed_parts(
    feed: &ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
    find: Option<&super::FindTerms>,
    markdown: bool,
    expansion: &ExpansionBudget,
) -> (Vec<String>, Option<Vec<String>>, CompletenessFlags) {
    let prefer_full_body = find.is_some();
    let strip_concealed = super::strips_concealed_unicode(options);
    let render_body = |body: &FeedBody| {
        let mut s = match body {
            FeedBody::Html(s) => clean_fragment(s, true, markdown, page_url, options, expansion),
            FeedBody::Plain(s) => clean_fragment(s, false, markdown, page_url, options, expansion),
        };
        if strip_concealed {
            super::strip_concealed_unicode(&mut s);
        }
        s
    };
    let mut parts = Vec::new();
    let mut ordinary_parts = prefer_full_body.then(Vec::new);
    let mut history_diverged = false;
    let mut flags = CompletenessFlags::empty();
    if let Some(title) = &feed.title {
        let part = if markdown {
            format!("# {}", super::escape_md_link_brackets(title))
        } else {
            title.clone()
        };
        if let Some(ord) = ordinary_parts.as_mut() {
            ord.push(part.clone());
        }
        parts.push(part);
    }
    if let Some(desc) = &feed.description {
        let cleaned = render_body(desc);
        if !cleaned.is_empty() && feed.title.as_deref() != Some(cleaned.as_str()) {
            if let Some(ord) = ordinary_parts.as_mut() {
                ord.push(cleaned.clone());
            }
            parts.push(cleaned);
        }
    }

    for item in &feed.items {
        let resolved_link = options
            .include_links
            .then_some(item.link.as_deref())
            .flatten()
            .and_then(|raw| match expansion.urls.resolve(raw, page_url) {
                ResolvedUrl::Resolved(u) => Some(u),
                ResolvedUrl::Drop | ResolvedUrl::UnwrapText => None,
            });
        // Resolve fragments in stable order even when --find changes
        // selection. Otherwise the budget could change the ordinary
        // projection and its history digest for the same captured input.
        let mut rendered_slots = Vec::with_capacity(3);
        let mut candidates = [&item.summary, &item.content, &item.alt_content];
        if item.prefer_content_primary {
            candidates.swap(0, 1);
        }
        for candidate in candidates.into_iter().flatten() {
            if !rendered_slots.iter().any(|(body, _)| *body == candidate) {
                rendered_slots.push((candidate, render_body(candidate)));
            }
        }
        let mut memo_render = |body: &FeedBody| {
            rendered_slots
                .iter()
                .find(|(candidate, _)| *candidate == body)
                .map(|(_, rendered)| rendered.clone())
                .unwrap_or_default()
        };
        let (rendered_body, omitted_full) =
            select_and_render_item_body(item, markdown, find, &mut memo_render);
        if omitted_full {
            flags |= CompletenessFlags::ALTERNATE_OMITTED;
        }
        let final_body = if rendered_body.is_empty() || prefer_full_body {
            rendered_body
        } else {
            let (ex, cut) = excerpt(rendered_body, markdown);
            if cut {
                flags |= CompletenessFlags::EXCERPT_CLIPPED;
            }
            ex
        };
        let section = format_feed_item(item, resolved_link.as_deref(), &final_body, markdown);
        if let Some(ord) = ordinary_parts.as_mut() {
            let (ord_rendered, _) =
                select_and_render_item_body(item, markdown, None, &mut memo_render);
            let ord_final = if ord_rendered.is_empty() {
                ord_rendered
            } else {
                excerpt(ord_rendered, markdown).0
            };
            if ord_final != final_body {
                history_diverged = true;
                ord.push(format_feed_item(
                    item,
                    resolved_link.as_deref(),
                    &ord_final,
                    markdown,
                ));
            } else {
                ord.push(section.clone());
            }
        }
        parts.push(section);
    }

    (
        parts,
        history_diverged.then_some(ordinary_parts).flatten(),
        flags,
    )
}

fn clean_fragment(
    fragment: &str,
    may_be_html: bool,
    markdown: bool,
    page_url: &Url,
    options: &ExtractOptions,
    expansion: &ExpansionBudget,
) -> String {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let as_html = may_be_html && (looks_like_html_fragment(trimmed) || trimmed.contains('&'));
    if !markdown {
        return if as_html {
            ParsedHtml::parse(&format!("<html><body>{trimmed}</body></html>"))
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
        };
    }
    let body = if as_html {
        ParsedHtml::parse(&format!("<html><body>{trimmed}</body></html>")).into_markdown_fragment(
            ExtractionScope::Clean,
            page_url,
            options.include_images,
            options.include_links,
            expansion,
        )
    } else {
        compact_markdown(&super::escape_md_link_brackets(trimmed))
    };
    super::markdown::demote_nested_headings(body.trim())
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
    // Non-object `items` elements are skipped rather than rendered; mark the feed
    // incomplete so `--find`/`--focus` never certify absence across dropped entries.
    let incomplete = total_entries < arr.len();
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
        incomplete,
    })
}

const ATOM_NS: &str = "http://www.w3.org/2005/Atom";

fn feed_root_kind(name: &str, ns: Option<&str>) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("rss") {
        Some("rss")
    } else if name.eq_ignore_ascii_case("rdf:rdf") {
        Some("rdf:rdf")
    } else if name.eq_ignore_ascii_case("feed")
        || (ns == Some(ATOM_NS)
            && name
                .rsplit_once(':')
                .is_some_and(|(_, l)| l.eq_ignore_ascii_case("feed")))
    {
        Some("feed")
    } else {
        None
    }
}

fn detect_xml_feed_root(body: &str) -> Option<&'static str> {
    let mut reader = xml::new_ns_reader(body, false);
    loop {
        match reader.read_resolved_event() {
            Ok((_, Event::Decl(_) | Event::PI(_) | Event::Comment(_) | Event::DocType(_))) => {}
            Ok((_, Event::Text(t))) if t.trim().is_empty() => {}
            Ok((ns, Event::Start(e) | Event::Empty(e))) => {
                return feed_root_kind(
                    e.name().into_inner(),
                    xml::NsRef::from_resolve(ns).bound_uri(),
                );
            }
            _ => return None,
        }
    }
}

fn is_parseable_xml_feed(body: &str) -> bool {
    let mut kind = None;
    let Some(parsed) = xml::parse_xml_root(body, true, &mut |name, ns| {
        kind = feed_root_kind(name, ns);
        kind.is_some()
    }) else {
        return false;
    };
    parsed.closed && !parsed.incomplete && (kind != Some("rss") || parsed.has_channel)
}

fn feed_children<'a, 'b>(
    el: &'a XmlElement,
    name: &'b str,
    is_atom: bool,
) -> impl Iterator<Item = &'a XmlElement> + use<'a, 'b> {
    el.nodes.iter().filter_map(move |n| match n {
        XmlNode::Element(c) => {
            let matched = if is_atom {
                c.in_root_ns && c.local_name().eq_ignore_ascii_case(name)
            } else {
                c.name.eq_ignore_ascii_case(name)
            };
            matched.then_some(c)
        }
        _ => None,
    })
}

fn feed_child<'a>(el: &'a XmlElement, name: &str, is_atom: bool) -> Option<&'a XmlElement> {
    feed_children(el, name, is_atom).next()
}

fn feed_child_inline_text(el: &XmlElement, name: &str, is_atom: bool) -> Option<String> {
    let mut out = String::new();
    collect_descendant_text(&feed_child(el, name, is_atom)?.nodes, &mut out);
    let s = collapse_inline(&out);
    (!s.is_empty()).then_some(s)
}

fn xml_el_to_body(el: &XmlElement, honor_type_attr: bool) -> Option<FeedBody> {
    if el.nodes.iter().any(|n| matches!(n, XmlNode::Element(_))) {
        let mut html = String::new();
        serialize_xhtml_nodes(&el.nodes, &mut html);
        let t = html.trim();
        return (!t.is_empty()).then(|| FeedBody::Html(t.to_string()));
    }
    let text = el.direct_text();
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

fn parse_xml_feed(body: &str, limit: usize) -> Option<ParsedFeed> {
    let mut kind = None;
    let parsed = xml::parse_xml_root(body, false, &mut |name, ns| {
        kind = feed_root_kind(name, ns);
        kind.is_some()
    })?;
    let kind = kind?;
    let root = &parsed.root;
    let is_atom = kind == "feed";
    let (header, container) = match kind {
        "rss" => {
            let ch = feed_child(root, "channel", false)?;
            (ch, ch)
        }
        "rdf:rdf" => (feed_child(root, "channel", false).unwrap_or(root), root),
        _ => (root, root),
    };
    let title = feed_child_inline_text(header, "title", is_atom);
    let description = feed_child(
        header,
        if is_atom { "subtitle" } else { "description" },
        is_atom,
    )
    .and_then(|el| xml_el_to_body(el, is_atom));
    let entry_tag = if is_atom { "entry" } else { "item" };
    let total_entries = feed_children(container, entry_tag, is_atom).count();
    let items = feed_children(container, entry_tag, is_atom)
        .take(limit)
        .map(|entry| {
            let item_title = feed_child_inline_text(entry, "title", is_atom)
                .unwrap_or_else(|| "Untitled".to_string());
            let link = if is_atom {
                let mut fallback = None;
                let mut primary = None;
                for link in feed_children(entry, "link", is_atom) {
                    let Some(href) = link.attr("href").map(str::trim).filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if link
                        .attr("rel")
                        .map(str::trim)
                        .is_none_or(|r| r.eq_ignore_ascii_case("alternate"))
                    {
                        primary = Some(href.to_string());
                        break;
                    }
                    fallback.get_or_insert_with(|| href.to_string());
                }
                primary.or(fallback)
            } else {
                feed_child(entry, "link", false)
                    .map(|el| el.direct_text().trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let g = feed_child(entry, "guid", false)?;
                        let perm = g
                            .attr("isPermaLink")
                            .is_none_or(|v| !v.eq_ignore_ascii_case("false"));
                        let raw = g.direct_text();
                        let t = raw.trim();
                        (perm && (t.starts_with("http://") || t.starts_with("https://")))
                            .then(|| t.to_string())
                    })
            };
            let date_tags: &[&str] = if is_atom {
                &["published", "updated"]
            } else {
                &["pubdate", "dc:date", "published", "updated"]
            };
            let published = date_tags
                .iter()
                .find_map(|&t| feed_child_inline_text(entry, t, is_atom));
            let summary = feed_child(
                entry,
                if is_atom { "summary" } else { "description" },
                is_atom,
            )
            .and_then(|el| xml_el_to_body(el, is_atom));
            let content = feed_child(
                entry,
                if is_atom {
                    "content"
                } else {
                    "content:encoded"
                },
                is_atom,
            )
            .and_then(|el| xml_el_to_body(el, is_atom));
            FeedItem {
                title: item_title,
                link,
                published,
                summary,
                content,
                alt_content: None,
                prefer_content_primary: !is_atom,
            }
        })
        .collect();
    Some(ParsedFeed {
        total_entries,
        title,
        description,
        items,
        incomplete: parsed.incomplete,
    })
}

fn serialize_xhtml_nodes(nodes: &[XmlNode], out: &mut String) {
    use std::fmt::Write as _;
    const VOID: &str = "area base br col embed hr img input link meta param source track wbr";
    for node in nodes {
        match node {
            XmlNode::Text(text) => out.push_str(&quick_xml::escape::partial_escape(text)),
            XmlNode::Element(el) => {
                let tag = el.local_name();
                let _ = write!(out, "<{tag}");
                for (k, v) in &el.attrs {
                    let _ = write!(out, " {k}=\"{}\"", quick_xml::escape::escape(v));
                }
                out.push('>');
                let lower = tag.to_ascii_lowercase();
                if !(el.nodes.is_empty() && VOID.split(' ').any(|v| v == lower)) {
                    serialize_xhtml_nodes(&el.nodes, out);
                    let _ = write!(out, "</{tag}>");
                }
            }
        }
    }
}

fn collect_descendant_text(nodes: &[XmlNode], out: &mut String) {
    const BLOCKS: &str = "br p div li tr td th dt dd h1 h2 h3 h4 h5 h6 blockquote pre section article header footer hr";
    for node in nodes {
        match node {
            XmlNode::Text(text) => out.push_str(text),
            XmlNode::Element(el) => {
                let lower = el.local_name().to_ascii_lowercase();
                let block = BLOCKS.split(' ').any(|b| b == lower);
                if block {
                    out.push(' ');
                }
                collect_descendant_text(&el.nodes, out);
                if block {
                    out.push(' ');
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod tests;
