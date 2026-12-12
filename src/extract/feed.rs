use anyhow::Result;
use url::Url;

use super::dom::ParsedHtml;
use super::markdown::{compact_markdown, format_destination};
use super::url::{resolve_and_clean_url, ResolvedUrl};
use super::{ExtractOptions, ExtractedDocument, ExtractionScope, OutputFormat};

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
        Some("application/json") => looks_like_json_feed(body),
        _ => false,
    }
}

fn looks_like_json_feed(body: &str) -> bool {
    body.contains("jsonfeed.org/version/1")
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| {
                let obj = v.as_object()?;
                let ver = obj.get("version")?.as_str()?;
                let valid = ver.starts_with("https://jsonfeed.org/version/1")
                    || ver.starts_with("http://jsonfeed.org/version/1");
                Some(valid && obj.get("items").is_some_and(serde_json::Value::is_array))
            })
            .unwrap_or(false)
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

    let parsed = if matches!(mime, Some("application/feed+json" | "application/json")) {
        parse_json_feed(body)
    } else {
        parse_xml_feed(body)
    };

    let Some(feed) = parsed else {
        return Ok(ExtractedDocument::plain(None, body.to_string(), false));
    };

    let shown = feed.items.len();
    let total = feed.total_entries;
    let truncated = total > MAX_FEED_ITEMS;
    let mut rendered = match options.format {
        // Fragments are compacted separately so adjacent equal entry titles survive.
        OutputFormat::Markdown => render_feed_markdown(&feed, page_url, options)?,
        OutputFormat::Text => render_feed_text(&feed, page_url, options),
        OutputFormat::Html | OutputFormat::Axtree => unreachable!(),
    };
    let warning = truncated.then(|| {
        if options.format == OutputFormat::Markdown {
            rendered.push_str(&format!("\n\n_Showing {shown} of {total} entries._"));
        }
        format!("feed contains {total} entries; showing first {shown}")
    });
    Ok(ExtractedDocument::plain(feed.title, rendered, truncated).with_warning(warning))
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
    body: Option<FeedBody>,
}

enum FeedBody {
    Html(String),
    Plain(String),
}

fn excerpt(mut body: String, markdown: bool) -> String {
    if body.len() <= MAX_FEED_EXCERPT_BYTES {
        return body;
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
    body
}

fn render_feed_markdown(
    feed: &ParsedFeed,
    page_url: &Url,
    options: &ExtractOptions,
) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(title) = &feed.title {
        parts.push(format!("# {title}"));
    }
    if let Some(desc) = &feed.description {
        let cleaned = clean_fragment_markdown(desc, true, page_url, options)?;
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

        if let Some(body) = &item.body {
            let rendered_body = match body {
                FeedBody::Html(html) => clean_fragment_markdown(html, true, page_url, options)?,
                FeedBody::Plain(text) => clean_fragment_markdown(text, false, page_url, options)?,
            };
            if !rendered_body.is_empty() {
                section.push_str("\n\n");
                section.push_str(&excerpt(rendered_body, true));
            }
        }
        parts.push(section);
    }

    Ok(parts.join("\n\n"))
}

fn render_feed_text(feed: &ParsedFeed, page_url: &Url, options: &ExtractOptions) -> String {
    let mut parts: Vec<String> = Vec::new();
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
        if let Some(body) = &item.body {
            let text = match body {
                FeedBody::Html(html) => clean_fragment_text(html, true),
                FeedBody::Plain(plain) => clean_fragment_text(plain, false),
            };
            if !text.is_empty() {
                lines.push(excerpt(text, false));
            }
        }
        parts.push(lines.join("\n"));
    }

    parts.join("\n\n")
}

fn clean_fragment_markdown(
    fragment: &str,
    may_be_html: bool,
    page_url: &Url,
    options: &ExtractOptions,
) -> Result<String> {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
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
    Ok(super::markdown::demote_nested_headings(body.trim()))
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

fn parse_json_feed(body: &str) -> Option<ParsedFeed> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;
    let title = json_trimmed_str(obj, "title").map(|s| collapse_inline(&s));
    let description = json_trimmed_str(obj, "description");

    let mut items = Vec::new();
    let arr = obj.get("items")?.as_array()?;
    let entries = arr.iter().filter_map(serde_json::Value::as_object);
    let total_entries = entries.clone().count();
    for item_obj in entries.take(MAX_FEED_ITEMS) {
        let item_title = json_trimmed_str(item_obj, "title")
            .map(|s| collapse_inline(&s))
            .unwrap_or_else(|| "Untitled".to_string());
        let link = json_trimmed_str(item_obj, "url")
            .or_else(|| json_trimmed_str(item_obj, "external_url"));
        let published = json_trimmed_str(item_obj, "date_published")
            .or_else(|| json_trimmed_str(item_obj, "date_modified"));
        let summary = json_trimmed_str(item_obj, "summary").map(FeedBody::Plain);
        let body = summary
            .or_else(|| json_trimmed_str(item_obj, "content_html").map(FeedBody::Html))
            .or_else(|| json_trimmed_str(item_obj, "content_text").map(FeedBody::Plain));

        items.push(FeedItem {
            title: item_title,
            link,
            published,
            body,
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

fn parse_xml_feed(body: &str) -> Option<ParsedFeed> {
    let root = parse_xml_root(body)?;
    let root_name = root.name.to_ascii_lowercase();

    if root_name == "rss" {
        let channel = root.child("channel")?;
        return Some(parse_rss_channel(channel, channel));
    }

    if root_name == "rdf:rdf" {
        let channel = root.child("channel").unwrap_or(&root);
        return Some(parse_rss_channel(channel, &root));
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
        for entry in root.children_named("entry").take(MAX_FEED_ITEMS) {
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
            let body = summary.or_else(|| entry.child("content").and_then(extract_atom_body));

            items.push(FeedItem {
                title: item_title,
                link,
                published,
                body,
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

fn parse_rss_channel(channel: &XmlElement, item_container: &XmlElement) -> ParsedFeed {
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
    for item in item_container.children_named("item").take(MAX_FEED_ITEMS) {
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
            .filter(|s| !s.trim().is_empty());
        let body = content
            .or_else(|| item.child_text("description"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| FeedBody::Html(s.to_owned()));

        items.push(FeedItem {
            title: item_title,
            link,
            published,
            body,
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

fn parse_xml_root(input: &str) -> Option<XmlElement> {
    let mut pos = 0usize;
    let s = input.trim_start_matches('\u{FEFF}');
    let bytes = s.as_bytes();
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;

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

    root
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
}
