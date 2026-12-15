use std::borrow::Cow;

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;

/// Create a `quick-xml` reader over `input` (stripping a leading UTF-8 BOM).
/// DTDs are ignored by callers (`Event::DocType`) so no entity expansion occurs.
pub(crate) fn new_reader(input: &str, strict_end_names: bool) -> Reader<&[u8]> {
    let mut reader = Reader::from_str(input.trim_start_matches('\u{FEFF}'));
    let cfg = reader.config_mut();
    cfg.allow_dangling_amp = true;
    cfg.check_end_names = strict_end_names;
    cfg.check_comments = false;
    reader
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

/// Look up an attribute value case-insensitively on a `quick-xml` start/empty tag.
pub(crate) fn attr_value_ci(tag: &BytesStart<'_>, name: &str) -> Option<String> {
    tag.html_attributes()
        .flatten()
        .find(|a| a.key.into_inner().eq_ignore_ascii_case(name))
        .map(|a| decode_xml_entities(&a.value).into_owned())
}

/// Collect all attributes on a `quick-xml` start/empty tag; sets `incomplete` on any error.
pub(crate) fn collect_attrs(tag: &BytesStart<'_>, incomplete: &mut bool) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    for res in tag.html_attributes() {
        match res {
            Ok(a) => attrs.push((
                a.key.into_inner().to_string(),
                decode_xml_entities(&a.value).into_owned(),
            )),
            Err(_) => *incomplete = true,
        }
    }
    attrs
}
