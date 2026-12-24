//! Zero-dependency charset-aware text decoding for HTML and text payloads.

/// WHATWG Windows-1252 mapping for byte range `0x80..=0x9F`.
/// Undefined code points (`0x81`, `0x8D`, `0x8F`, `0x90`, `0x9D`) map to their
/// corresponding C1 control characters per the WHATWG Encoding Standard.
pub(crate) const WINDOWS_1252_80_9F: [char; 32] = [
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

/// Decode raw HTTP response bytes using BOMs, declared `Content-Type` charsets,
/// XML declarations (for XML/feed/absent MIME types), or HTML `<meta>` tags.
///
/// Per WHATWG encoding rules, `iso-8859-1`, `latin1`, `latin-1`, `cp1252`, and
/// `windows-1252` are decoded with the Windows-1252 table, and ASCII-sniffed
/// `utf-16*` declarations map to UTF-8. Unknown encodings fall back to lossy
/// UTF-8 decoding.
pub fn decode_text_bytes(body: &[u8], content_type: Option<&str>) -> String {
    decode_text_bytes_with_status(body, content_type)
        .0
        .into_owned()
}

/// Zero-copy variant of [`decode_text_bytes`] that borrows `body` when it is valid UTF-8.
pub fn decode_text_bytes_cow<'a>(body: &'a [u8], content_type: Option<&str>) -> Cow<'a, str> {
    decode_text_bytes_with_status(body, content_type).0
}

/// Decode raw HTTP response bytes and report whether decoding was lossy or fell back
/// from an unsupported charset on non-ASCII bytes (`lossy_or_unsupported == true`).
///
/// Pure ASCII payloads decoded under any ASCII-compatible charset (even unsupported
/// labels like `windows-1251` or `shift_jis`) decode losslessly with `false`.
pub fn decode_text_bytes_with_status<'a>(
    bytes: &'a [u8],
    content_type: Option<&str>,
) -> (Cow<'a, str>, bool) {
    // 1. BOMs always take highest precedence (WHATWG Encoding Standard + XML 1.0).
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return decode_utf8_with_status(rest);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (decoded, lossy) = decode_utf16_with_status(rest, u16::from_le_bytes);
        return (Cow::Owned(decoded), lossy);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (decoded, lossy) = decode_utf16_with_status(rest, u16::from_be_bytes);
        return (Cow::Owned(decoded), lossy);
    }

    // 2. Authoritative Content-Type charset takes precedence over UTF-8 sniffing,
    //    so declared windows-1252 / iso-8859-1 / UTF-16* payloads are never misread.
    if let Some(declared) = extract_charset_from_content_type(content_type) {
        return decode_with_charset(bytes, &declared);
    }

    // 3. Pure ASCII with no BOM and no Content-Type charset decodes identically
    //    under UTF-8 and every ASCII-compatible charset (and ASCII-sniffed UTF-16 maps to UTF-8).
    if bytes.is_ascii() {
        return (
            Cow::Borrowed(std::str::from_utf8(bytes).expect("ASCII is valid UTF-8")),
            false,
        );
    }

    // 4. Sniff embedded declarations by MIME type:
    //    - XML / feed / absent Content-Type: `<?xml encoding="...">` (authoritative for XML),
    //      falling back to `<meta charset>` for XHTML or absent Content-Type.
    //    - `text/html`: `<meta charset>` only (never `<?xml encoding="...">`, per WHATWG HTML).
    let mime = super::extract_mime(content_type);
    let sniffed = if is_xml_or_absent_mime(mime.as_deref()) {
        sniff_xml_encoding(bytes).or_else(|| {
            if matches!(mime.as_deref(), None | Some("application/xhtml+xml")) {
                sniff_meta_charset(bytes)
            } else {
                None
            }
        })
    } else if mime.as_deref() == Some("text/html") {
        sniff_meta_charset(bytes)
    } else {
        None
    };

    if let Some(label) = sniffed.map(normalize_ascii_sniffed_charset) {
        return decode_with_charset(bytes, &label);
    }

    // 5. Default to UTF-8 (lossy fallback flags incomplete decoding).
    decode_utf8_with_status(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownCharset {
    Utf8,
    Windows1252,
    Utf16Le,
    Utf16Be,
}

fn is_utf16_le_label(label: &str) -> bool {
    matches!(
        label,
        "utf-16"
            | "utf-16le"
            | "ucs-2"
            | "csunicode"
            | "iso-10646-ucs-2"
            | "unicode"
            | "unicodefeff"
    )
}

fn is_utf16_be_label(label: &str) -> bool {
    matches!(label, "utf-16be" | "unicodefffe")
}

pub(super) fn is_utf16_label(label: &str) -> bool {
    is_utf16_le_label(label) || is_utf16_be_label(label)
}

fn classify_charset(label: &str) -> Option<KnownCharset> {
    match label {
        "utf-8" | "utf8" | "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8"
        | "x-unicode20utf8" => Some(KnownCharset::Utf8),
        "windows-1252" | "cp1252" | "x-cp1252" | "iso-8859-1" | "iso_8859-1" | "iso-ir-100"
        | "iso8859-1" | "iso88591" | "iso_8859-1:1987" | "latin1" | "latin-1" | "l1"
        | "us-ascii" | "ascii" | "ansi_x3.4-1968" | "cp819" | "ibm819" => {
            Some(KnownCharset::Windows1252)
        }
        l if is_utf16_le_label(l) => Some(KnownCharset::Utf16Le),
        l if is_utf16_be_label(l) => Some(KnownCharset::Utf16Be),
        _ => None,
    }
}

fn decode_with_charset<'a>(bytes: &'a [u8], label: &str) -> (Cow<'a, str>, bool) {
    match classify_charset(label) {
        Some(KnownCharset::Utf16Le) => {
            let (decoded, lossy) = decode_utf16_with_status(bytes, u16::from_le_bytes);
            (Cow::Owned(decoded), lossy)
        }
        Some(KnownCharset::Utf16Be) => {
            let (decoded, lossy) = decode_utf16_with_status(bytes, u16::from_be_bytes);
            (Cow::Owned(decoded), lossy)
        }
        Some(KnownCharset::Windows1252) => {
            if bytes.is_ascii() {
                (
                    Cow::Borrowed(std::str::from_utf8(bytes).expect("ASCII is valid UTF-8")),
                    false,
                )
            } else {
                (Cow::Owned(decode_windows_1252(bytes)), false)
            }
        }
        Some(KnownCharset::Utf8) => decode_utf8_with_status(bytes),
        None => {
            if bytes.is_ascii() {
                (
                    Cow::Borrowed(std::str::from_utf8(bytes).expect("ASCII is valid UTF-8")),
                    false,
                )
            } else {
                (String::from_utf8_lossy(bytes), true)
            }
        }
    }
}

fn decode_utf8_with_status<'a>(bytes: &'a [u8]) -> (Cow<'a, str>, bool) {
    match std::str::from_utf8(bytes) {
        Ok(s) => (Cow::Borrowed(s), false),
        Err(_) => (String::from_utf8_lossy(bytes), true),
    }
}

fn is_xml_or_absent_mime(mime: Option<&str>) -> bool {
    match mime {
        None => true,
        Some("text/xml" | "application/xml") => true,
        Some(mime) => mime.ends_with("+xml"),
    }
}

/// Per the WHATWG Encoding Standard, a byte stream readable as ASCII `<meta>` or
/// `<?xml>` cannot be UTF-16, so ASCII-sniffed `utf-16*` declarations map to UTF-8.
fn normalize_ascii_sniffed_charset(charset: String) -> String {
    if is_utf16_label(&charset) {
        "utf-8".to_string()
    } else {
        charset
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

fn decode_utf16_with_status(bytes: &[u8], from_bytes: fn([u8; 2]) -> u16) -> (String, bool) {
    let (chunks, rem) = bytes.as_chunks::<2>();
    let iter = chunks.iter().copied().map(from_bytes);
    let mut lossy = false;
    let mut out = String::with_capacity(chunks.len());
    for res in char::decode_utf16(iter) {
        match res {
            Ok(ch) => out.push(ch),
            Err(_) => {
                lossy = true;
                out.push(char::REPLACEMENT_CHARACTER);
            }
        }
    }
    if !rem.is_empty() {
        lossy = true;
        out.push(char::REPLACEMENT_CHARACTER);
    }
    (out, lossy)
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
            let Some((charset, tag_end_rel)) = parse_meta_tag_charset(&head[tag_start..]) else {
                break;
            };
            if let Some(charset) = charset {
                return Some(charset);
            }
            i = tag_start + tag_end_rel + 1;
            continue;
        }

        i += 1;
    }

    None
}

fn next_ascii_attr<'a>(bytes: &'a [u8], i: &mut usize, delim: u8) -> Option<(&'a [u8], &'a [u8])> {
    let stop_at_gt = delim == b'/';
    while *i < bytes.len() {
        while *i < bytes.len() && (bytes[*i].is_ascii_whitespace() || bytes[*i] == delim) {
            *i += 1;
        }
        if *i >= bytes.len() || (stop_at_gt && bytes[*i] == b'>') {
            return None;
        }
        let name_start = *i;
        while *i < bytes.len()
            && !bytes[*i].is_ascii_whitespace()
            && bytes[*i] != b'='
            && bytes[*i] != delim
            && !(stop_at_gt && bytes[*i] == b'>')
        {
            *i += 1;
        }
        let name = &bytes[name_start..*i];
        if name.is_empty() {
            *i += 1;
            continue;
        }
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
        if *i >= bytes.len() || bytes[*i] != b'=' {
            continue;
        }
        *i += 1; // skip '='
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
        if *i >= bytes.len() || (stop_at_gt && bytes[*i] == b'>') {
            return None;
        }
        let val = if bytes[*i] == b'"' || bytes[*i] == b'\'' {
            let quote = bytes[*i];
            *i += 1;
            let start = *i;
            while *i < bytes.len() && bytes[*i] != quote {
                *i += 1;
            }
            let slice = &bytes[start..*i];
            if *i < bytes.len() {
                *i += 1;
            }
            slice
        } else {
            let start = *i;
            while *i < bytes.len()
                && !bytes[*i].is_ascii_whitespace()
                && !(stop_at_gt && bytes[*i] == b'>')
            {
                *i += 1;
            }
            &bytes[start..*i]
        };
        return Some((name, val));
    }
    None
}

fn parse_meta_tag_charset(rest: &[u8]) -> Option<(Option<String>, usize)> {
    let mut i = 0;
    let mut direct_charset: Option<String> = None;
    let mut is_content_type = false;
    let mut content_value: Option<&str> = None;

    while let Some((name, val_bytes)) = next_ascii_attr(rest, &mut i, b'/') {
        if name.eq_ignore_ascii_case(b"charset") {
            if direct_charset.is_none() {
                if let Ok(val) = std::str::from_utf8(val_bytes) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        direct_charset = Some(trimmed.to_ascii_lowercase());
                    }
                }
            }
        } else if name.eq_ignore_ascii_case(b"http-equiv") {
            if std::str::from_utf8(val_bytes)
                .is_ok_and(|val| val.trim().eq_ignore_ascii_case("content-type"))
            {
                is_content_type = true;
            }
        } else if name.eq_ignore_ascii_case(b"content") {
            if let Ok(val) = std::str::from_utf8(val_bytes) {
                content_value = Some(val);
            }
        }
    }

    if rest.get(i) != Some(&b'>') {
        return None;
    }
    let charset = direct_charset.or_else(|| {
        is_content_type
            .then_some(content_value)
            .flatten()
            .and_then(|content| extract_charset_from_content_type(Some(content)))
    });
    Some((charset, i))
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
    while let Some((name, val_bytes)) = next_ascii_attr(decl, &mut i, b'?') {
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

        // `text/html` MUST NOT sniff `<?xml encoding=...>`; HTML `<meta charset>` takes precedence.
        assert!(
            decode_text_bytes(&xml, Some("text/html")).contains("<title>Caf\u{FFFD}"),
            "text/html must not sniff XML declaration"
        );
        let html_with_xml_prolog =
            b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><meta charset=\"utf-8\"><p>Caf\xC3\xA9</p>";
        let (decoded_html, lossy_html) =
            decode_text_bytes_with_status(html_with_xml_prolog, Some("text/html"));
        assert!(
            !lossy_html && decoded_html.contains("<p>Café</p>"),
            "{decoded_html:?}"
        );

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

    #[test]
    fn explicit_legacy_charset_precedes_utf8_fast_path_and_reports_lossy_status() {
        // Valid-UTF-8 byte sequence `\xC2\xA3` under explicit windows-1252 / iso-8859-1 must
        // decode as `Â£` rather than silently short-circuiting as UTF-8 `£`.
        let xml_win1252 = b"<?xml version='1.0' encoding='windows-1252'?><x>\xC2\xA3</x>";
        let (decoded_xml, lossy_xml) =
            decode_text_bytes_with_status(xml_win1252, Some("application/xml"));
        assert!(!lossy_xml);
        assert_eq!(
            decoded_xml,
            "<?xml version='1.0' encoding='windows-1252'?><x>Â£</x>"
        );

        let (decoded_hdr, lossy_hdr) = decode_text_bytes_with_status(
            b"<p>\xC2\xA3</p>",
            Some("text/html; charset=iso-8859-1"),
        );
        assert!(!lossy_hdr);
        assert_eq!(decoded_hdr, "<p>Â£</p>");

        // BOM still beats declared legacy Content-Type charset.
        let (decoded_bom, lossy_bom) = decode_text_bytes_with_status(
            b"\xEF\xBB\xBF<p>\xC2\xA3</p>",
            Some("text/html; charset=windows-1252"),
        );
        assert!(!lossy_bom);
        assert_eq!(decoded_bom, "<p>£</p>");

        // WHATWG UTF-16 aliases (`ucs-2`, `csunicode`, `unicodefffe`).
        let le_raw = b"<\x00p\x00>\x00h\x00i\x00<\x00/\x00p\x00>\x00";
        for ct in [
            "text/html; charset=ucs-2",
            "text/html; charset=csunicode",
            "text/html; charset=iso-10646-ucs-2",
        ] {
            let (decoded, lossy) = decode_text_bytes_with_status(le_raw, Some(ct));
            assert!(!lossy, "{ct}");
            assert_eq!(decoded, "<p>hi</p>", "{ct}");
        }
        let be_raw = b"\x00<\x00p\x00>\x00h\x00i\x00<\x00/\x00p\x00>";
        let (decoded_be, lossy_be) =
            decode_text_bytes_with_status(be_raw, Some("text/html; charset=unicodefffe"));
        assert!(!lossy_be);
        assert_eq!(decoded_be, "<p>hi</p>");

        // ASCII-sniffed UTF-16 alias in `<meta>` maps to UTF-8.
        let meta_ucs2 = b"<!doctype html><meta charset=\"ucs-2\"><p>Caf\xC3\xA9</p>";
        let (decoded_meta_ucs2, lossy_meta_ucs2) =
            decode_text_bytes_with_status(meta_ucs2, Some("text/html"));
        assert!(!lossy_meta_ucs2);
        assert_eq!(
            decoded_meta_ucs2,
            "<!doctype html><meta charset=\"ucs-2\"><p>Café</p>"
        );

        // Lossy / unsupported status flags:
        // Pure ASCII under unsupported charset is lossless (`false`).
        let (ascii_dec, ascii_lossy) = decode_text_bytes_with_status(
            b"<p>Hello ASCII</p>",
            Some("text/html; charset=shift_jis"),
        );
        assert!(!ascii_lossy && ascii_dec == "<p>Hello ASCII</p>");

        // Non-ASCII bytes under unsupported charset (`windows-1251`, `shift_jis`, `gbk`) flag `true`,
        // even if the bytes happen to be valid UTF-8.
        let (_, cp1251_invalid_lossy) =
            decode_text_bytes_with_status(b"Caf\xE9", Some("text/html; charset=windows-1251"));
        assert!(cp1251_invalid_lossy);
        let (_, cp1251_utf8_like_lossy) =
            decode_text_bytes_with_status(b"\xD0\x90", Some("text/html; charset=windows-1251"));
        assert!(cp1251_utf8_like_lossy);

        // Invalid UTF-8 under default/UTF-8 flags `true`.
        let (bad_utf8, bad_utf8_lossy) =
            decode_text_bytes_with_status(b"Caf\xE9", Some("text/plain"));
        assert!(bad_utf8_lossy && bad_utf8.contains('\u{FFFD}'));
    }

    #[test]
    fn meta_charset_sniffing_ignores_gt_inside_quoted_attributes() {
        for raw in [
            b"<meta data-note='>' charset=windows-1252><p>caf\xe9</p>".as_slice(),
            b"<meta data-note=\"a>b\" charset=\"windows-1252\"><p>caf\xe9</p>".as_slice(),
            b"<meta data-note=don't charset=windows-1252><p>caf\xe9</p>".as_slice(),
        ] {
            let (decoded, lossy) = decode_text_bytes_with_status(raw, Some("text/html"));
            assert!(!lossy, "{decoded:?}");
            assert!(decoded.ends_with("<p>café</p>"), "{decoded:?}");
        }
    }
}
