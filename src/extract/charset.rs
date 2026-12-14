//! Zero-dependency charset-aware text decoding for HTML and text payloads.

/// WHATWG Windows-1252 mapping for byte range `0x80..=0x9F`.
/// Undefined code points (`0x81`, `0x8D`, `0x8F`, `0x90`, `0x9D`) map to their
/// corresponding C1 control characters per the WHATWG Encoding Standard.
const WINDOWS_1252_80_9F: [char; 32] = [
    '\u{20AC}', // 0x80 €
    '\u{0081}', // 0x81
    '\u{201A}', // 0x82 ‚
    '\u{0192}', // 0x83 ƒ
    '\u{201E}', // 0x84 „
    '\u{2026}', // 0x85 …
    '\u{2020}', // 0x86 †
    '\u{2021}', // 0x87 ‡
    '\u{02C6}', // 0x88 ˆ
    '\u{2030}', // 0x89 ‰
    '\u{0160}', // 0x8A Š
    '\u{2039}', // 0x8B ‹
    '\u{0152}', // 0x8C Œ
    '\u{008D}', // 0x8D
    '\u{017D}', // 0x8E Ž
    '\u{008F}', // 0x8F
    '\u{0090}', // 0x90
    '\u{2018}', // 0x91 ‘
    '\u{2019}', // 0x92 ’
    '\u{201C}', // 0x93 “
    '\u{201D}', // 0x94 ”
    '\u{2022}', // 0x95 •
    '\u{2013}', // 0x96 –
    '\u{2014}', // 0x97 —
    '\u{02DC}', // 0x98 ˜
    '\u{2122}', // 0x99 ™
    '\u{0161}', // 0x9A š
    '\u{203A}', // 0x9B ›
    '\u{0153}', // 0x9C œ
    '\u{009D}', // 0x9D
    '\u{017E}', // 0x9E ž
    '\u{0178}', // 0x9F Ÿ
];

const META_SNIFF_LIMIT: usize = 2048;
const XML_SNIFF_LIMIT: usize = 256;

use std::borrow::Cow;

/// Decode raw HTTP response bytes using BOMs, declared UTF-16, the UTF-8
/// fast path, or a charset from `Content-Type`, an XML declaration in the
/// first 256 bytes, or the first 2048 bytes of HTML `<meta>` tags.
///
/// Per WHATWG encoding rules, `iso-8859-1`, `latin1`, `latin-1`, `cp1252`, and
/// `windows-1252` are decoded with the Windows-1252 table, and ASCII-sniffed
/// `utf-16*` declarations map to UTF-8. Unknown encodings fall back to lossy
/// UTF-8 decoding.
pub fn decode_text_bytes(body: &[u8], content_type: Option<&str>) -> String {
    decode_text_bytes_cow(body, content_type).into_owned()
}

/// Zero-copy variant of [`decode_text_bytes`] that borrows `body` when it is valid UTF-8.
pub fn decode_text_bytes_cow<'a>(body: &'a [u8], content_type: Option<&str>) -> Cow<'a, str> {
    if let Some(rest) = body.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest);
    }
    if let Some(rest) = body.strip_prefix(&[0xFF, 0xFE]) {
        return Cow::Owned(decode_utf16(rest, u16::from_le_bytes));
    }
    if let Some(rest) = body.strip_prefix(&[0xFE, 0xFF]) {
        return Cow::Owned(decode_utf16(rest, u16::from_be_bytes));
    }

    let declared = extract_charset_from_content_type(content_type);
    // ASCII-range UTF-16 code units can pass UTF-8 validation.
    if !matches!(
        declared.as_deref(),
        Some("utf-16" | "utf-16le" | "utf-16be")
    ) {
        if let Ok(s) = std::str::from_utf8(body) {
            return Cow::Borrowed(s);
        }
    }

    let charset = declared.or_else(|| {
        let sniffed = if is_markup_or_absent_content_type(content_type) {
            sniff_xml_encoding(body).or_else(|| sniff_meta_charset(body))
        } else {
            sniff_meta_charset(body)
        };
        sniffed.map(normalize_ascii_sniffed_charset)
    });

    match charset.as_deref() {
        Some(
            "windows-1252" | "cp1252" | "x-cp1252" | "iso-8859-1" | "iso_8859-1" | "latin1"
            | "latin-1" | "l1" | "us-ascii" | "ascii" | "ansi_x3.4-1968",
        ) => Cow::Owned(decode_windows_1252(body)),
        Some("utf-16" | "utf-16le") => Cow::Owned(decode_utf16(body, u16::from_le_bytes)),
        Some("utf-16be") => Cow::Owned(decode_utf16(body, u16::from_be_bytes)),
        _ => String::from_utf8_lossy(body),
    }
}

fn is_markup_or_absent_content_type(content_type: Option<&str>) -> bool {
    match super::extract_mime(content_type).as_deref() {
        None => true,
        Some("text/html" | "text/xml" | "application/xml") => true,
        Some(mime) => mime.ends_with("+xml"),
    }
}

/// Per the WHATWG Encoding Standard, a byte stream readable as ASCII `<meta>` or
/// `<?xml>` cannot be UTF-16, so ASCII-sniffed `utf-16*` declarations map to UTF-8.
fn normalize_ascii_sniffed_charset(charset: String) -> String {
    match charset.as_str() {
        "utf-16" | "utf-16le" | "utf-16be" => "utf-8".to_string(),
        _ => charset,
    }
}

fn decode_windows_1252(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 8);
    for &b in bytes {
        if (0x80..=0x9F).contains(&b) {
            out.push(WINDOWS_1252_80_9F[(b - 0x80) as usize]);
        } else {
            out.push(char::from(b));
        }
    }
    out
}

fn decode_utf16(bytes: &[u8], from_bytes: fn([u8; 2]) -> u16) -> String {
    let (chunks, rem) = bytes.as_chunks::<2>();
    let iter = chunks.iter().copied().map(from_bytes);
    let mut out: String = char::decode_utf16(iter)
        .map(|res| res.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if !rem.is_empty() {
        out.push(char::REPLACEMENT_CHARACTER);
    }
    out
}

pub(crate) fn extract_charset_from_content_type(content_type: Option<&str>) -> Option<String> {
    let ct = content_type?;
    for param in ct.split(';').skip(1) {
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("charset") {
            let unquoted = strip_quotes(val.trim()).trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_ascii_lowercase());
            }
        }
    }
    None
}

fn strip_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Sniff `<meta charset="...">` or `<meta http-equiv="Content-Type" content="...charset=...">`
/// within the first `META_SNIFF_LIMIT` bytes, skipping HTML comments.
fn sniff_meta_charset(body: &[u8]) -> Option<String> {
    let head = &body[..body.len().min(META_SNIFF_LIMIT)];
    let mut i = 0;

    while i < head.len() {
        if head[i] != b'<' {
            i += 1;
            continue;
        }

        if head[i..].starts_with(b"<!--") {
            if let Some(rel) = find_subslice(&head[i + 4..], b"-->") {
                i += 4 + rel + 3;
                continue;
            } else {
                break;
            }
        }

        if head.len() - i >= 5
            && head[i + 1..i + 5].eq_ignore_ascii_case(b"meta")
            && (i + 5 == head.len() || head[i + 5].is_ascii_whitespace() || head[i + 5] == b'/')
        {
            let tag_start = i + 5;
            let Some(tag_end_rel) = head[tag_start..].iter().position(|&b| b == b'>') else {
                break;
            };
            let tag_bytes = &head[tag_start..tag_start + tag_end_rel];
            if let Some(charset) = parse_meta_tag_charset(tag_bytes) {
                return Some(charset);
            }
            i = tag_start + tag_end_rel + 1;
            continue;
        }

        i += 1;
    }

    None
}

fn parse_meta_tag_charset(tag: &[u8]) -> Option<String> {
    let mut i = 0;
    let mut is_content_type = false;
    let mut content_value: Option<String> = None;

    while i < tag.len() {
        while i < tag.len() && (tag[i].is_ascii_whitespace() || tag[i] == b'/') {
            i += 1;
        }
        if i >= tag.len() {
            break;
        }

        let name_start = i;
        while i < tag.len() && !tag[i].is_ascii_whitespace() && tag[i] != b'=' && tag[i] != b'/' {
            i += 1;
        }
        let name = &tag[name_start..i];

        while i < tag.len() && tag[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= tag.len() || tag[i] != b'=' {
            continue;
        }
        i += 1; // skip '='

        while i < tag.len() && tag[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= tag.len() {
            break;
        }

        let val_bytes = if tag[i] == b'"' || tag[i] == b'\'' {
            let quote = tag[i];
            i += 1;
            let start = i;
            while i < tag.len() && tag[i] != quote {
                i += 1;
            }
            let slice = &tag[start..i];
            if i < tag.len() {
                i += 1;
            }
            slice
        } else {
            let start = i;
            while i < tag.len() && !tag[i].is_ascii_whitespace() {
                i += 1;
            }
            &tag[start..i]
        };

        if name.eq_ignore_ascii_case(b"charset") {
            let val = std::str::from_utf8(val_bytes).ok()?.trim();
            if !val.is_empty() {
                return Some(val.to_ascii_lowercase());
            }
        } else if name.eq_ignore_ascii_case(b"http-equiv") {
            if let Ok(val) = std::str::from_utf8(val_bytes) {
                if val.trim().eq_ignore_ascii_case("content-type") {
                    is_content_type = true;
                }
            }
        } else if name.eq_ignore_ascii_case(b"content") {
            if let Ok(val) = std::str::from_utf8(val_bytes) {
                content_value = Some(val.to_string());
            }
        }
    }

    if is_content_type {
        if let Some(ref content) = content_value {
            return extract_charset_from_content_type(Some(content));
        }
    }

    None
}

/// Sniff `<?xml ... encoding="..."?>` within the first `XML_SNIFF_LIMIT` bytes.
fn sniff_xml_encoding(body: &[u8]) -> Option<String> {
    let head = &body[..body.len().min(XML_SNIFF_LIMIT)];
    let trimmed = head.trim_ascii_start();
    if trimmed.len() < 6
        || !trimmed[..5].eq_ignore_ascii_case(b"<?xml")
        || !trimmed[5].is_ascii_whitespace()
    {
        return None;
    }
    let after_xml = &trimmed[6..];
    let decl_end = find_subslice(after_xml, b"?>")?;
    parse_xml_decl_encoding(&after_xml[..decl_end])
}

fn parse_xml_decl_encoding(decl: &[u8]) -> Option<String> {
    let mut i = 0;
    while i < decl.len() {
        while i < decl.len() && decl[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= decl.len() {
            break;
        }
        let name_start = i;
        while i < decl.len() && !decl[i].is_ascii_whitespace() && decl[i] != b'=' && decl[i] != b'?'
        {
            i += 1;
        }
        let name = &decl[name_start..i];
        if name.is_empty() {
            i += 1;
            continue;
        }
        while i < decl.len() && decl[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= decl.len() || decl[i] != b'=' {
            continue;
        }
        i += 1;
        while i < decl.len() && decl[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= decl.len() {
            break;
        }
        let val_bytes = if decl[i] == b'"' || decl[i] == b'\'' {
            let quote = decl[i];
            i += 1;
            let start = i;
            while i < decl.len() && decl[i] != quote {
                i += 1;
            }
            let slice = &decl[start..i];
            if i < decl.len() {
                i += 1;
            }
            slice
        } else {
            let start = i;
            while i < decl.len() && !decl[i].is_ascii_whitespace() {
                i += 1;
            }
            &decl[start..i]
        };
        if name.eq_ignore_ascii_case(b"encoding") {
            let val = std::str::from_utf8(val_bytes).ok()?.trim();
            if !val.is_empty() {
                return Some(val.to_ascii_lowercase());
            }
        }
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_sniffed_utf16_meta_maps_to_utf8() {
        for label in ["utf-16", "UTF-16LE", "utf-16be"] {
            let mut html =
                format!("<!doctype html><head><meta charset=\"{label}\"></head><body><p>Caf")
                    .into_bytes();
            html.push(0xE9);
            html.extend_from_slice(b"</p></body>");
            let decoded = decode_text_bytes(&html, Some("text/html"));
            assert!(
                decoded.starts_with("<!doctype html>") && decoded.contains("<p>Caf\u{FFFD}</p>"),
                "label={label}: {decoded:?}"
            );

            let mut equiv = format!(
                "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset={label}\"></head><body>Caf"
            )
            .into_bytes();
            equiv.push(0xFF);
            equiv.extend_from_slice(b"</body></html>");
            let decoded_equiv = decode_text_bytes(&equiv, None);
            assert!(
                decoded_equiv.starts_with("<html>") && decoded_equiv.contains("Caf\u{FFFD}"),
                "http-equiv label={label}: {decoded_equiv:?}"
            );
        }

        // Valid UTF-8 payload with misleading `<meta charset="utf-16">` stays borrowed UTF-8.
        let utf8_html = "<!doctype html><meta charset=\"utf-16\"><p>Café €12</p>".as_bytes();
        let decoded = decode_text_bytes_cow(utf8_html, Some("text/html"));
        assert!(matches!(decoded, Cow::Borrowed(_)));
        assert_eq!(
            decoded,
            "<!doctype html><meta charset=\"utf-16\"><p>Café €12</p>"
        );
    }

    #[test]
    fn xml_declaration_encoding_sniffing_and_utf16_ignore() {
        let mut xml = br#"<?xml version="1.0" encoding="windows-1252"?><rss><title>Caf"#.to_vec();
        xml.push(0xE9);
        xml.extend_from_slice(b" \x8010 \x93ok\x94</title></rss>");

        for ct in [
            None,
            Some("text/html"),
            Some("text/xml"),
            Some("application/xml"),
            Some("application/rss+xml"),
            Some("application/atom+xml; version=1"),
            Some("application/xhtml+xml"),
            Some("image/svg+xml"),
        ] {
            let decoded = decode_text_bytes(&xml, ct);
            assert!(
                decoded.contains("<title>Café €10 “ok”</title>"),
                "ct={ct:?}: {decoded:?}"
            );
        }

        // Single-quoted encoding and leading whitespace within 256 bytes also sniff.
        let mut single_quoted =
            b"  \n<?xml version='1.0' encoding = 'ISO-8859-1' standalone='yes'?><x>Caf".to_vec();
        single_quoted.push(0xE9);
        single_quoted.extend_from_slice(b"</x>");
        assert!(decode_text_bytes(&single_quoted, Some("application/xml")).contains("<x>Café</x>"));

        // Non-markup Content-Type does NOT sniff `<?xml encoding=...>`.
        assert!(
            decode_text_bytes(&xml, Some("text/plain")).contains("<title>Caf\u{FFFD}"),
            "text/plain must not sniff XML declaration"
        );
        assert!(
            decode_text_bytes(&xml, Some("application/json")).contains("<title>Caf\u{FFFD}"),
            "application/json must not sniff XML declaration"
        );

        // `<?xml encoding="utf-16*"?>` maps to UTF-8 instead of UTF-16 mojibake.
        for label in ["utf-16", "utf-16le", "UTF-16BE"] {
            let mut xml_u16 =
                format!("<?xml version=\"1.0\" encoding=\"{label}\"?><doc>Caf").into_bytes();
            xml_u16.push(0xE9);
            xml_u16.extend_from_slice(b"</doc>");
            let decoded = decode_text_bytes(&xml_u16, Some("application/xml"));
            assert!(
                decoded.starts_with("<?xml") && decoded.contains("<doc>Caf\u{FFFD}</doc>"),
                "xml label={label}: {decoded:?}"
            );
        }

        // Unclosed or >256-byte XML declaration does not sniff or panic.
        let mut late_xml = vec![b' '; 260];
        late_xml.extend_from_slice(&xml);
        assert!(decode_text_bytes(&late_xml, Some("application/xml")).contains("Caf\u{FFFD}"));

        let mut unclosed = b"<?xml version=\"1.0\" encoding=\"windows-1252\" Caf".to_vec();
        unclosed.push(0xE9);
        assert!(decode_text_bytes(&unclosed, Some("application/xml")).contains("Caf\u{FFFD}"));
    }

    #[test]
    fn utf16_bom_and_declared_header_and_json_charset_are_preserved() {
        // UTF-16LE and UTF-16BE BOMs.
        let le_bom = b"\xFF\xFE<\x00p\x00>\x00\xAC\x20<\x00/\x00p\x00>\x00";
        assert_eq!(decode_text_bytes(le_bom, None), "<p>€</p>");

        let be_bom = b"\xFE\xFF\x00<\x00p\x00>\x20\xAC\x00<\x00/\x00p\x00>";
        assert_eq!(decode_text_bytes(be_bom, None), "<p>€</p>");

        // Explicit Content-Type UTF-16LE / UTF-16BE without BOM (including pure ASCII).
        let le_raw = b"<\x00p\x00>\x00h\x00i\x00<\x00/\x00p\x00>\x00";
        assert_eq!(
            decode_text_bytes(le_raw, Some("text/html; charset=utf-16")),
            "<p>hi</p>"
        );
        assert_eq!(
            decode_text_bytes(le_raw, Some("text/html; charset=utf-16le")),
            "<p>hi</p>"
        );

        let be_raw = b"\x00<\x00p\x00>\x00h\x00i\x00<\x00/\x00p\x00>";
        assert_eq!(
            decode_text_bytes(be_raw, Some("text/html; charset=utf-16be")),
            "<p>hi</p>"
        );

        // Declared Content-Type charset on JSON is preserved (not ignored).
        let json_win1252 = b"{\"city\":\"Caf\xe9\",\"price\":\"\x8012\"}";
        assert_eq!(
            decode_text_bytes(json_win1252, Some("application/json; charset=windows-1252")),
            "{\"city\":\"Café\",\"price\":\"€12\"}"
        );
    }
}
