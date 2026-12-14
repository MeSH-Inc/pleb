use anyhow::Result;
use url::Url;

use super::dom::ParsedHtml;
use super::markdown::{compact_markdown, format_destination};
use super::url::{resolve_and_clean_url, ResolvedUrl};
use super::{ExtractOptions, ExtractedDocument, ExtractionScope, FeedBoundary, OutputFormat};

const MAX_FEED_ITEMS: usize = 50;
const MAX_FEED_EXCERPT_BYTES: usize = 360;
const MAX_XML_DEPTH: usize = 64;

pub fn is_feed_document(mime: Option<&str>, body: &str) -> bool {
    match mime {
        Some(
            "application/rss+xml"
            | "application/atom+xml"
            | "application/rdf+xml"
            | "application/feed+json",
        ) => true,
        Some("application/xml" | "text/xml") => detect_xml_feed_root(body).is_some(),
        Some("application/json") => parse_json_feed(body, 0, true).is_some(),
        _ => false,
    }
}

/// Returns `true` only when `body` actually parses as a supported XML (RSS/Atom/RDF,
/// with an explicitly closed root element) or JSON Feed for the given `Content-Type`
/// header (or when `content_type` is absent).
pub(crate) fn is_parseable_feed(body: &str, content_type: Option<&str>) -> bool {
    let mime = super::extract_mime(content_type);
    match mime.as_deref() {
        Some("application/feed+json") => parse_json_feed(body, 1, false).is_some(),
        Some("application/json") => parse_json_feed(body, 1, true).is_some(),
        Some(
            "application/rss+xml"
            | "application/atom+xml"
            | "application/rdf+xml"
            | "application/xml"
            | "text/xml",
        ) => parse_xml_feed(body, 1, true).is_some(),
        None => parse_xml_feed(body, 1, true).is_some() || parse_json_feed(body, 1, true).is_some(),
        _ => false,
    }
}

/// Single-pass feed detection and extraction used by `extract_document_core` so
/// `application/json` JSON Feeds are never parsed more than once.
pub(super) fn try_extract_feed(
    body: &str,
    page_url: &Url,
    mime: Option<&str>,
    options: &ExtractOptions,
) -> Result<Option<ExtractedDocument>> {
    match mime {
        Some(
            "application/rss+xml"
            | "application/atom+xml"
            | "application/rdf+xml"
            | "application/feed+json",
        ) => Ok(Some(extract_feed(body, page_url, mime, options)?)),
        Some("application/xml" | "text/xml") if detect_xml_feed_root(body).is_some() => {
            Ok(Some(extract_feed(body, page_url, mime, options)?))
        }
        Some("application/json") => {
            let passthrough =
                options.scope == ExtractionScope::Full || options.format == OutputFormat::Html;
            let limit = if passthrough {
                0
            } else {
                options.max_entries.unwrap_or(MAX_FEED_ITEMS)
            };
            let Some(feed) = parse_json_feed(body, limit, true) else {
                return Ok(None);
            };
            Ok(Some(if passthrough {
                ExtractedDocument::plain(None, body.to_string(), false)
            } else {
                render_parsed_feed(feed, page_url, options)
            }))
        }
        _ => Ok(None),
    }
}

pub fn extract_feed(
    body: &str,
    page_url: &Url,
    mime: Option<&str>,
    options: &ExtractOptions,
) -> Result<ExtractedDocument> {
    if options.scope == ExtractionScope::Full || options.format == OutputFormat::Html {
        return Ok(ExtractedDocument::plain(None, body.to_string(), false));
    }

    let limit = options.max_entries.unwrap_or(MAX_FEED_ITEMS);
    let parsed = match mime {
        Some("application/feed+json") => parse_json_feed(body, limit, false),
        Some("application/json") => parse_json_feed(body, limit, true),
        _ => parse_xml_feed(body, limit, false),
    };

    Ok(match parsed {
        Some(feed) => render_parsed_feed(feed, page_url, options),
        None => ExtractedDocument::plain(None, body.to_string(), false),
    })
}

fn render_parsed_feed(
    feed: ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
) -> ExtractedDocument {
    let inner = options.without_projection_or_slice();
    let prefer_full_body = options.find.is_some();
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
        OutputFormat::Markdown => render_feed_markdown(&feed, page_url, &inner, prefer_full_body),
        OutputFormat::Text => render_feed_text(&feed, page_url, &inner, prefer_full_body),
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
    doc.source_incomplete |= any_omitted;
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
                            && focus::phrase_span(part, Some(word)).is_some()
                    })
            }) {
                *mask = 1;
            }
            if focus::phrase_span(part, phrase.as_deref()).is_some() {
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
    description: Option<String>,
    items: Vec<FeedItem>,
    total_entries: usize,
}

struct FeedItem {
    title: String,
    link: Option<String>,
    published: Option<String>,
    summary: Option<FeedBody>,
    content: Option<FeedBody>,
}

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
        if let Some((ch, len, start, end)) = super::markdown::open_fence_at(prefix, cut) {
            if start > 0 {
                cut = start;
            } else {
                let close = ch.to_string().repeat(len);
                cut = super::floor_char_boundary(
                    prefix,
                    cut.min(limit.saturating_sub(close.len() + 2)),
                );
                if cut < end {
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

fn select_and_render_item_body(
    item: &FeedItem,
    prefer_full_body: bool,
    mut render: impl FnMut(&FeedBody) -> String,
) -> (String, bool) {
    let (primary, secondary) = if prefer_full_body {
        (item.content.as_ref(), item.summary.as_ref())
    } else {
        (item.summary.as_ref(), item.content.as_ref())
    };
    let primary_rendered = primary.map(&mut render).unwrap_or_default();
    if !primary_rendered.is_empty() {
        let omitted_full = !prefer_full_body
            && secondary.is_some_and(|full| {
                let full_rendered = render(full);
                !full_rendered.is_empty()
                    && full_rendered != primary_rendered
                    && !primary_rendered.contains(full_rendered.as_str())
            });
        return (primary_rendered, omitted_full);
    }
    (secondary.map(render).unwrap_or_default(), false)
}

fn render_feed_markdown(
    feed: &ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
    prefer_full_body: bool,
) -> (Vec<String>, bool) {
    let mut parts: Vec<String> = Vec::new();
    let mut any_omitted = false;
    if let Some(title) = &feed.title {
        parts.push(format!("# {title}"));
    }
    if let Some(desc) = &feed.description {
        let cleaned = clean_fragment_markdown(desc, true, page_url, options);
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

        if options.include_links {
            if let Some(url) = resolved_link {
                section.push_str(&format!(
                    "## [{}]({})",
                    item.title,
                    format_destination(&url)
                ));
            } else {
                section.push_str(&format!("## {}", item.title));
            }
        } else {
            section.push_str(&format!("## {}", item.title));
        }

        if let Some(published) = &item.published {
            section.push_str(&format!("\n*{published}*"));
        }

        let (rendered_body, omitted_full) =
            select_and_render_item_body(item, prefer_full_body, |body| match body {
                FeedBody::Html(html) => clean_fragment_markdown(html, true, page_url, options),
                FeedBody::Plain(text) => clean_fragment_markdown(text, false, page_url, options),
            });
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
    prefer_full_body: bool,
) -> (Vec<String>, bool) {
    let mut parts: Vec<String> = Vec::new();
    let mut any_omitted = false;
    if let Some(title) = &feed.title {
        parts.push(title.clone());
    }
    if let Some(desc) = &feed.description {
        let cleaned = clean_fragment_text(desc, true);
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
            select_and_render_item_body(item, prefer_full_body, |body| match body {
                FeedBody::Html(html) => clean_fragment_text(html, true),
                FeedBody::Plain(plain) => clean_fragment_text(plain, false),
            });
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
    let body = if may_be_html && looks_like_html_fragment(trimmed) {
        let wrapped = format!("<html><body>{trimmed}</body></html>");
        let (md, _, _) = ParsedHtml::parse(&wrapped).into_markdown_with_gates(
            ExtractionScope::Clean,
            super::RevealPolicy::None,
            page_url,
            options.include_images,
            options.include_links,
        );
        md
    } else {
        compact_markdown(trimmed)
    };
    super::markdown::demote_nested_headings(body.trim())
}

fn clean_fragment_text(fragment: &str, may_be_html: bool) -> String {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if may_be_html && looks_like_html_fragment(trimmed) {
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
    let description = json_trimmed_str(obj, "description");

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
        let content = json_trimmed_str(item_obj, "content_html")
            .map(FeedBody::Html)
            .or_else(|| json_trimmed_str(item_obj, "content_text").map(FeedBody::Plain));

        items.push(FeedItem {
            title: item_title,
            link,
            published,
            summary,
            content,
        });
    }

    Some(ParsedFeed {
        total_entries,
        title,
        description,
        items,
    })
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
            let end = s.find('>')?;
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

fn parse_xml_feed(body: &str, limit: usize, require_explicit_close: bool) -> Option<ParsedFeed> {
    detect_xml_feed_root(body)?;
    let (root, closed_explicitly) = parse_xml_root(body)?;
    if require_explicit_close && !closed_explicitly {
        return None;
    }
    let root_name = root.name.to_ascii_lowercase();

    if root_name == "rss" {
        let channel = root.child("channel")?;
        return Some(parse_rss_channel(channel, channel, limit));
    }

    if root_name == "rdf:rdf" {
        let channel = root.child("channel").unwrap_or(&root);
        return Some(parse_rss_channel(channel, &root, limit));
    }

    if root_name == "feed" {
        let title = root
            .child_text("title")
            .map(collapse_inline)
            .filter(|s| !s.is_empty());
        let description = root
            .child_text("subtitle")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut items = Vec::new();
        for entry in root.children_named("entry").take(limit) {
            let item_title = entry
                .child_text("title")
                .map(collapse_inline)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Untitled".to_string());
            let link = extract_atom_link(entry);
            let published = entry
                .child_text("published")
                .or_else(|| entry.child_text("updated"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let summary = entry.child("summary").and_then(extract_atom_body);
            let content = entry.child("content").and_then(extract_atom_body);

            items.push(FeedItem {
                title: item_title,
                link,
                published,
                summary,
                content,
            });
        }

        return Some(ParsedFeed {
            total_entries: root.children_named("entry").count(),
            title,
            description,
            items,
        });
    }

    None
}

fn parse_rss_channel(
    channel: &XmlElement,
    item_container: &XmlElement,
    limit: usize,
) -> ParsedFeed {
    let title = channel
        .child_text("title")
        .map(collapse_inline)
        .filter(|s| !s.is_empty());
    let description = channel
        .child_text("description")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut items = Vec::new();
    for item in item_container.children_named("item").take(limit) {
        let item_title = item
            .child_text("title")
            .map(collapse_inline)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Untitled".to_string());
        let link = item
            .child_text("link")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                item.child("guid").and_then(|g| {
                    let is_perm = g
                        .attr("isPermaLink")
                        .map(|v| !v.eq_ignore_ascii_case("false"))
                        .unwrap_or(true);
                    let txt = g.text.trim();
                    (is_perm && (txt.starts_with("http://") || txt.starts_with("https://")))
                        .then(|| txt.to_string())
                })
            });
        let published = item
            .child_text("pubdate")
            .or_else(|| item.child_text("dc:date"))
            .or_else(|| item.child_text("published"))
            .or_else(|| item.child_text("updated"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let content = item
            .child_text("content:encoded")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| item.child_text("description"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| FeedBody::Html(s.to_owned()));

        items.push(FeedItem {
            title: item_title,
            link,
            published,
            summary: None,
            content,
        });
    }

    ParsedFeed {
        total_entries: item_container.children_named("item").count(),
        title,
        description,
        items,
    }
}

fn extract_atom_body(el: &XmlElement) -> Option<FeedBody> {
    let raw = el.text.trim();
    if raw.is_empty() {
        return None;
    }
    let is_plain = el
        .attr("type")
        .is_some_and(|t| t.eq_ignore_ascii_case("text"));
    Some(if is_plain {
        FeedBody::Plain(raw.to_string())
    } else {
        FeedBody::Html(raw.to_string())
    })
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

struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlElement>,
}

impl XmlElement {
    fn child(&self, name: &str) -> Option<&XmlElement> {
        self.children
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlElement> {
        self.children
            .iter()
            .filter(move |c| c.name.eq_ignore_ascii_case(name))
    }

    fn child_text(&self, name: &str) -> Option<&str> {
        self.child(name).map(|c| c.text.as_str())
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn parse_xml_root(input: &str) -> Option<(XmlElement, bool)> {
    let mut pos = 0usize;
    let s = input.trim_start_matches('\u{FEFF}');
    let bytes = s.as_bytes();
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;
    let mut closed_explicitly = false;

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            let rest = &s[pos..];
            if rest.starts_with("<!--") {
                if let Some(end) = rest.find("-->") {
                    pos += end + 3;
                    continue;
                }
                break;
            }
            if rest.starts_with("<![CDATA[") {
                let content_start = pos + 9;
                if let Some(end) = s[content_start..].find("]]>") {
                    if let Some(top) = stack.last_mut() {
                        top.text.push_str(&s[content_start..content_start + end]);
                    }
                    pos = content_start + end + 3;
                    continue;
                }
                break;
            }
            if rest.starts_with("<?") {
                if let Some(end) = rest.find("?>") {
                    pos += end + 2;
                    continue;
                }
                break;
            }
            if rest.starts_with("<!") {
                if let Some(end) = rest.find('>') {
                    pos += end + 1;
                    continue;
                }
                break;
            }
            if rest.starts_with("</") {
                let Some(end) = rest.find('>') else {
                    break;
                };
                let close_name = rest[2..end].trim();
                pos += end + 1;

                if let Some(idx) = stack
                    .iter()
                    .rposition(|el| el.name.eq_ignore_ascii_case(close_name))
                {
                    while stack.len() > idx {
                        let finished = stack.pop().unwrap();
                        if let Some(parent) = stack.last_mut() {
                            parent.children.push(finished);
                        } else {
                            root = Some(finished);
                        }
                    }
                    if root.is_some() {
                        closed_explicitly = true;
                        break;
                    }
                }
                continue;
            }

            // Opening or self-closing tag.
            let Some(tag_end_rel) = find_tag_end(rest) else {
                break;
            };
            let tag_inner = &rest[1..tag_end_rel];
            pos += tag_end_rel + 1;

            let (tag_body, self_closing) = match tag_inner.strip_suffix('/') {
                Some(stripped) => (stripped.trim_end(), true),
                None => (tag_inner, false),
            };
            let Some((name, attrs)) = parse_tag_name_and_attrs(tag_body) else {
                continue;
            };
            let el = XmlElement {
                name,
                attrs,
                text: String::new(),
                children: Vec::new(),
            };
            if self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(el);
                } else {
                    root = Some(el);
                    break;
                }
            } else if stack.len() < MAX_XML_DEPTH {
                stack.push(el);
            }
        } else {
            let next_lt = s[pos..]
                .find('<')
                .map(|rel| pos + rel)
                .unwrap_or(bytes.len());
            if let Some(top) = stack.last_mut() {
                let decoded = decode_xml_entities(&s[pos..next_lt]);
                top.text.push_str(&decoded);
            }
            pos = next_lt;
        }
    }

    if root.is_none() {
        while let Some(finished) = stack.pop() {
            if let Some(parent) = stack.last_mut() {
                parent.children.push(finished);
            } else {
                root = Some(finished);
            }
        }
    }

    root.map(|el| (el, closed_explicitly))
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
        assert!(!is_feed_document(Some("application/xml"), xml));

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
