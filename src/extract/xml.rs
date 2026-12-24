use std::borrow::Cow;
use std::collections::HashSet;

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

pub(crate) const MAX_XML_DEPTH: usize = 64;
pub(crate) const MAX_NS_URI_BYTES: usize = 256;

/// Create a namespace-aware `quick-xml` reader over `input` (stripping leading UTF-8 BOMs).
/// DTDs are ignored by callers (`Event::DocType`) so no entity expansion occurs.
pub(crate) fn new_ns_reader(input: &str, strict_end_names: bool) -> NsReader<&[u8]> {
    let mut reader = NsReader::from_str(input.trim_start_matches('\u{FEFF}'));
    let cfg = reader.config_mut();
    cfg.allow_dangling_amp = true;
    cfg.check_comments = true;
    cfg.check_end_names = strict_end_names;
    reader
}

/// Borrowed, length-bounded namespace reference derived from `quick_xml::ResolveResult`.
/// URIs or prefixes exceeding `MAX_NS_URI_BYTES` collapse to `Oversized` without allocating
/// and never match any known namespace or root namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NsRef<'a> {
    Unbound,
    Bound(&'a str),
    Unknown(String),
    Oversized,
}

impl<'a> NsRef<'a> {
    pub(crate) fn from_resolve(res: ResolveResult<'a>) -> Self {
        match res {
            ResolveResult::Bound(ns) => {
                let trimmed = ns.into_inner().trim();
                if trimmed.len() > MAX_NS_URI_BYTES {
                    Self::Oversized
                } else {
                    Self::Bound(trimmed)
                }
            }
            ResolveResult::Unknown(prefix) => {
                if prefix.len() > MAX_NS_URI_BYTES {
                    Self::Oversized
                } else {
                    Self::Unknown(prefix)
                }
            }
            ResolveResult::Unbound => Self::Unbound,
        }
    }

    pub(crate) fn bound_uri(&self) -> Option<&'a str> {
        match self {
            Self::Bound(uri) => Some(uri),
            _ => None,
        }
    }
}

/// Owned, length-bounded namespace key stored at most once per parsed XML/sitemap root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootNs {
    Unbound,
    Bound(String),
    Unknown(String),
    Oversized,
}

impl RootNs {
    pub(crate) fn from_ref(ns: NsRef<'_>) -> Self {
        match ns {
            NsRef::Unbound => Self::Unbound,
            NsRef::Bound(uri) => Self::Bound(uri.to_string()),
            NsRef::Unknown(prefix) => Self::Unknown(prefix),
            NsRef::Oversized => Self::Oversized,
        }
    }

    pub(crate) fn matches(&self, ns: &NsRef<'_>) -> bool {
        match (self, ns) {
            (Self::Unbound, NsRef::Unbound) => true,
            (Self::Bound(a), NsRef::Bound(b)) => a == b,
            (Self::Unknown(a), NsRef::Unknown(b)) => a == b,
            _ => false,
        }
    }
}

/// Resolve an XML entity name or numeric character reference (including uppercase `#X` hex
/// seen in feeds) without expanding HTML5 named entities beyond `&nbsp;` / `&hellip;`.
pub(crate) fn decode_ref_str(ent: &str) -> Option<Cow<'static, str>> {
    if let Some(rest) = ent.strip_prefix('#') {
        let (radix, digits) = rest
            .strip_prefix(['x', 'X'])
            .map_or((10, rest), |h| (16, h));
        return (!digits.starts_with(['+', '-']))
            .then(|| u32::from_str_radix(digits, radix).ok())
            .flatten()
            .filter(|&c| c != 0)
            .and_then(char::from_u32)
            .map(|c| Cow::Owned(c.to_string()));
    }
    match ent {
        "nbsp" => Some(Cow::Borrowed(" ")),
        "hellip" => Some(Cow::Borrowed("…")),
        _ => resolve_xml_entity(ent).map(Cow::Borrowed),
    }
}

/// Extract decoded text from `Event::Text`, `Event::CData`, or `Event::GeneralRef`.
pub(crate) fn event_text<'a>(ev: &'a Event<'a>) -> Option<Cow<'a, str>> {
    match ev {
        Event::Text(t) => Some(t.xml10_content()),
        Event::CData(c) => Some(c.xml10_content()),
        Event::GeneralRef(r) => {
            Some(decode_ref_str(r).unwrap_or_else(|| Cow::Owned(format!("&{};", &**r))))
        }
        _ => None,
    }
}

/// Decode XML entities in `s`, preserving bare `&` and unrecognized entities verbatim.
pub(crate) fn decode_xml_entities(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after
            .find([';', '&'])
            .filter(|&i| after.as_bytes()[i] == b';')
        {
            if let Some(decoded) = decode_ref_str(&after[..semi]) {
                out.push_str(&decoded);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Validate (and optionally collect) attributes in O(n) time; sets `incomplete` on
/// non-XML syntax or duplicate attribute keys.
fn scan_attrs(tag: &BytesStart<'_>, collect: bool, incomplete: &mut bool) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let mut seen = HashSet::new();
    for res in tag.attributes().with_checks(false) {
        let Ok(a) = res else {
            *incomplete = true;
            if collect {
                attrs.clear();
                for r in tag.html_attributes().with_checks(false) {
                    match r {
                        Ok(a) => attrs.push((
                            a.key.into_inner().to_string(),
                            decode_xml_entities(&a.value).into_owned(),
                        )),
                        Err(_) => *incomplete = true,
                    }
                }
            }
            return attrs;
        };
        let key = a.key.into_inner();
        if !seen.insert(key) {
            *incomplete = true;
            if !collect {
                return attrs;
            }
        }
        if collect {
            attrs.push((key.to_string(), decode_xml_entities(&a.value).into_owned()));
        }
    }
    attrs
}

pub(crate) enum XmlNode {
    Text(String),
    Element(XmlElement),
}

pub(crate) struct XmlElement {
    pub(crate) name: String,
    pub(crate) in_root_ns: bool,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) nodes: Vec<XmlNode>,
}

impl XmlElement {
    fn push_text(&mut self, text: &str) {
        if !text.is_empty() {
            match self.nodes.last_mut() {
                Some(XmlNode::Text(existing)) => existing.push_str(text),
                _ => self.nodes.push(XmlNode::Text(text.to_string())),
            }
        }
    }

    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn local_name(&self) -> &str {
        self.name
            .rsplit_once(':')
            .map_or(self.name.as_str(), |(_, l)| l)
    }

    pub(crate) fn direct_text(&self) -> String {
        self.nodes
            .iter()
            .filter_map(|n| match n {
                XmlNode::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }
}

pub(crate) struct ParsedXmlRoot {
    pub(crate) root: XmlElement,
    pub(crate) closed: bool,
    pub(crate) incomplete: bool,
    pub(crate) has_channel: bool,
}

/// Shared non-generic XML parser over `quick_xml::NsReader` for feeds and TimedText XML.
/// Enforces `MAX_XML_DEPTH` (bounding both DOM and `quick-xml` internal stack), strict XML
/// attributes in O(n) time, DTD non-expansion, and fail-closed `incomplete` recovery.
pub(crate) fn parse_xml_root(
    input: &str,
    validate_only: bool,
    accept_root: &mut dyn FnMut(&str, Option<&str>) -> bool,
) -> Option<ParsedXmlRoot> {
    let mut reader = new_ns_reader(input, false);
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut root: Option<XmlElement> = None;
    let mut root_ns: Option<RootNs> = None;
    let (mut closed, mut incomplete, mut has_channel) = (false, false, false);

    let attach = |stack: &mut [XmlElement], root: &mut Option<XmlElement>, el: XmlElement| {
        if let Some(parent) = stack.last_mut() {
            if !validate_only {
                parent.nodes.push(XmlNode::Element(el));
            }
        } else {
            *root = Some(el);
        }
    };

    loop {
        match reader.read_resolved_event() {
            Ok((_, Event::Decl(_) | Event::DocType(_))) if root.is_some() || !stack.is_empty() => {
                incomplete = true;
                if root.is_some() || validate_only {
                    break;
                }
            }
            Ok((_, Event::Decl(_) | Event::DocType(_) | Event::PI(_) | Event::Comment(_))) => {}
            Ok((ns, ref ev @ (Event::Start(ref e) | Event::Empty(ref e)))) => {
                let name = e.name().into_inner();
                let ns_ref = NsRef::from_resolve(ns);
                let in_root_ns = if root.is_none() && stack.is_empty() {
                    if !accept_root(name, ns_ref.bound_uri()) {
                        return None;
                    }
                    let owned = RootNs::from_ref(ns_ref);
                    let matches = !matches!(owned, RootNs::Oversized);
                    root_ns = Some(owned);
                    matches
                } else {
                    root_ns.as_ref().is_some_and(|r| r.matches(&ns_ref))
                };
                if root.is_some() || stack.len() >= MAX_XML_DEPTH {
                    incomplete = true;
                    break;
                }
                has_channel |= stack.len() == 1 && name.eq_ignore_ascii_case("channel");
                let attrs = scan_attrs(e, !validate_only, &mut incomplete);
                if validate_only && incomplete {
                    break;
                }
                let el = XmlElement {
                    name: name.to_string(),
                    in_root_ns,
                    attrs,
                    nodes: Vec::new(),
                };
                if matches!(ev, Event::Empty(_)) {
                    attach(&mut stack, &mut root, el);
                } else {
                    stack.push(el);
                }
            }
            Ok((_, Event::End(e))) => {
                if root.is_some() {
                    incomplete = true;
                    break;
                }
                let close = e.name().into_inner();
                if let Some(idx) = stack
                    .iter()
                    .rposition(|el| el.name.eq_ignore_ascii_case(close))
                {
                    if idx + 1 < stack.len() || stack[idx].name != close {
                        incomplete = true;
                        if validate_only {
                            break;
                        }
                    }
                    while stack.len() > idx {
                        let finished = stack.pop().unwrap();
                        if stack.is_empty() {
                            closed = true;
                        }
                        attach(&mut stack, &mut root, finished);
                    }
                } else {
                    incomplete = true;
                    if validate_only {
                        break;
                    }
                }
                // NsReader defers popping the End event's level until the next read call.
                reader.resolver_mut().set_level((stack.len() + 1) as u16);
            }
            Ok((_, ref ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_)))) => {
                if root.is_some() || stack.is_empty() {
                    if !matches!(ev, Event::Text(t) if t.trim().is_empty()) {
                        root.as_ref()?;
                        incomplete = true;
                        break;
                    }
                } else if !validate_only {
                    if let Some(txt) = event_text(ev) {
                        stack.last_mut().unwrap().push_text(&txt);
                    }
                }
            }
            Ok((_, Event::Eof)) => break,
            Err(_) => {
                incomplete = true;
                break;
            }
        }
    }
    if root.is_none() && !stack.is_empty() {
        incomplete = true;
        while let Some(finished) = stack.pop() {
            attach(&mut stack, &mut root, finished);
        }
    }
    Some(ParsedXmlRoot {
        root: root?,
        closed,
        incomplete,
        has_channel,
    })
}

#[cfg(test)]
mod tests {
    use url::Url;

    use crate::extract::{
        extract_document, feed::is_parseable_feed, transcript::extract_validated_transcript,
        ExtractOptions, OutputFormat,
    };

    #[test]
    fn wave3_astra_xml_feed_and_transcript_regressions() {
        let url = Url::parse("https://example.org/feed.xml").unwrap();
        let find_needle = ExtractOptions {
            find: Some("needle".into()),
            ..Default::default()
        };

        // 1. Malformed TimedText XML (unclosed root, mismatched tag/orphan text, trailing text)
        //    must mark source_incomplete and refuse certified_absent.
        for bad in [
            r#"<transcript><text start="0">ok</text>"#,
            r#"<transcript><text start="0"><b>ok</text>needle</b></transcript>"#,
            r#"<transcript><text start="0">ok</text></transcript>needle"#,
        ] {
            let (doc, _) =
                extract_validated_transcript(bad.as_bytes(), Some("application/xml"), &find_needle)
                    .unwrap_or_else(|| panic!("expected transcript for {bad}"));
            assert!(doc.is_source_incomplete(), "must be incomplete: {bad}");
            let fr = doc.find_result.as_ref().unwrap();
            assert!(!fr.certified_absent, "must not certify absent: {bad}");
        }

        // 2. Markdown dedupe preserves literal pipes outside tables and strips concealed Unicode
        //    before alternate-match protection runs.
        let pipe_feed = "<feed><entry><summary>foo&#x202E;bar | baz</summary>\
            <content>foo&#x202E;bar baz</content></entry></feed>";
        let pipe_doc = extract_document(
            pipe_feed,
            &url,
            Some("application/atom+xml"),
            &ExtractOptions {
                find: Some("foobar | baz".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let pipe_fr = pipe_doc.find_result.as_ref().unwrap();
        assert_eq!(pipe_fr.total_matches, 1);
        assert!(!pipe_fr.certified_absent);

        // 3. Duplicate XML attributes stay O(n) and mark source_incomplete.
        let n = 1024;
        let attrs: String = (0..n).map(|k| format!(r#" a{k:05}="x""#)).collect();
        let dup_tail = format!(r#" a{:05}="x""#, n - 1).repeat(n);
        let dup_xml = format!("<feed{attrs}{dup_tail}><title>ok</title></feed>");
        assert!(!is_parseable_feed(&dup_xml, Some("application/atom+xml")));
        let dup_doc =
            extract_document(&dup_xml, &url, Some("application/atom+xml"), &find_needle).unwrap();
        assert!(dup_doc.is_source_incomplete());
        assert!(!dup_doc.find_result.as_ref().unwrap().certified_absent);

        // 4. Malformed XML feeds (case-mismatched end tag, inner DOCTYPE, `--` in comment,
        //    valueless HTML attribute) fail strict validation and refuse certified_absent.
        for bad in [
            "<feed><title>ok</TITLE></feed>",
            "<feed><title>ok</title><!DOCTYPE feed></feed>",
            "<feed><title>ok</title><!-- a -- b --></feed>",
            "<feed><title>ok</title><entry bad></entry></feed>",
        ] {
            assert!(
                !is_parseable_feed(bad, Some("application/atom+xml")),
                "{bad}"
            );
            let doc =
                extract_document(bad, &url, Some("application/atom+xml"), &find_needle).unwrap();
            assert!(doc.is_source_incomplete(), "{bad}");
            assert!(!doc.find_result.as_ref().unwrap().certified_absent, "{bad}");
        }

        // 5. Truncated RSS fallback preserves source_incomplete so --find refuses certified_absent.
        let trunc_doc = extract_document(
            "<rss><channel",
            &url,
            Some("application/rss+xml"),
            &find_needle,
        )
        .unwrap();
        assert!(trunc_doc.is_source_incomplete());
        assert!(!trunc_doc.find_result.as_ref().unwrap().certified_absent);

        // 6. Namespace-qualified Atom entries and roots are preserved for extraction & --find.
        for ns_atom in [
            r#"<feed xmlns="http://www.w3.org/2005/Atom" xmlns:a="http://www.w3.org/2005/Atom"><title>ok</title><a:entry><a:title>needle</a:title></a:entry></feed>"#,
            r#"<a:feed xmlns:a="http://www.w3.org/2005/Atom"><a:entry><a:title>needle</a:title></a:entry></a:feed>"#,
        ] {
            let doc = extract_document(ns_atom, &url, Some("application/atom+xml"), &find_needle)
                .unwrap();
            let fr = doc.find_result.as_ref().unwrap();
            assert_eq!(fr.total_matches, 1, "{ns_atom}");
            assert!(!doc.is_source_incomplete(), "{ns_atom}");
        }

        // 7. Plain-text teaser dedupe strips `1)`, `*`, `+`, and tab-separated list markers.
        for teaser in ["1) Alpha beta…", "* Alpha beta…", "+\tAlpha beta…"] {
            let feed = format!(
                "<feed><entry><content>Alpha beta gamma</content><summary>{teaser}</summary></entry></feed>"
            );
            let doc = extract_document(
                &feed,
                &url,
                Some("application/atom+xml"),
                &ExtractOptions {
                    format: OutputFormat::Text,
                    find: Some("Alpha beta".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                doc.find_result.as_ref().unwrap().total_matches,
                1,
                "teaser={teaser}"
            );
        }

        // 8. TimedText excludes inert descendants (`<style>`, `<script>`, etc.).
        let styled =
            r#"<transcript><text start="0"><style>needle</style>shown</text></transcript>"#;
        let (styled_doc, _) =
            extract_validated_transcript(styled.as_bytes(), Some("application/xml"), &find_needle)
                .unwrap();
        assert!(!styled_doc.is_source_incomplete());
        let styled_fr = styled_doc.find_result.as_ref().unwrap();
        assert_eq!(styled_fr.total_matches, 0);
        assert!(styled_fr.certified_absent);

        // 10. Deep nesting (> MAX_XML_DEPTH) aborts promptly and marks incomplete in both parsers.
        let deep_feed = format!(
            "<feed><title>ok</title>{}{}</feed>",
            "<x>".repeat(512),
            "</x>".repeat(512)
        );
        let deep_doc =
            extract_document(&deep_feed, &url, Some("application/atom+xml"), &find_needle).unwrap();
        assert!(deep_doc.is_source_incomplete());
        let deep_tt = format!(
            r#"<transcript><text start="0">ok</text>{}{}</transcript>"#,
            "<x>".repeat(512),
            "</x>".repeat(512)
        );
        let (deep_tt_doc, _) =
            extract_validated_transcript(deep_tt.as_bytes(), Some("application/xml"), &find_needle)
                .unwrap();
        assert!(deep_tt_doc.is_source_incomplete());
    }

    #[test]
    fn oversized_xmlns_uri_is_bounded_and_non_matching() {
        let huge_ns = format!("https://example.org/{}", "a".repeat(8192));
        let children = "<entry><title>item</title></entry>".repeat(2000);
        let xml = format!(r#"<feed xmlns="{huge_ns}">{children}</feed>"#);
        let mut root_accepted = false;
        let parsed = super::parse_xml_root(&xml, false, &mut |name, ns| {
            assert_eq!(ns, None, "oversized xmlns must not be exposed as a URI");
            root_accepted = name == "feed";
            root_accepted
        })
        .expect("feed root with oversized xmlns should parse");
        assert!(root_accepted);
        assert!(parsed.closed && !parsed.incomplete);
        assert!(!parsed.root.in_root_ns);
        let child_count = parsed
            .root
            .nodes
            .iter()
            .filter(|n| matches!(n, super::XmlNode::Element(el) if !el.in_root_ns))
            .count();
        assert_eq!(child_count, 2000);
        assert!(std::mem::size_of::<super::XmlElement>() <= 88);
    }
}
