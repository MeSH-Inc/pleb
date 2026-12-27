use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use hayro_cmap::{BfString, CMap, CMapName, CidFamily};
use hayro_syntax::object::dict::keys;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::xref::XRef;

use super::is_repaired;

#[derive(Default)]
pub(super) struct FontCache {
    pub(super) fonts: HashMap<FontKey, Arc<FontInfo>>,
    pub(super) cmaps: SharedParts<CMap>,
    cid_widths: SharedParts<CidWidths>,
    cid_width_work: usize,
}

/// Parsed objects that many fonts may refer to, or `None` where parsing failed. The key also
/// says whether the xref table had been rebuilt, because the same number may then name another
/// object.
type SharedParts<T> = HashMap<(ObjectIdentifier, bool), Option<Arc<T>>>;

/// Parses the value under `key` unless a font that refers to the same object already did.
fn shared_part<T>(
    parts: &mut SharedParts<T>,
    xref: &XRef,
    dict: &Dict<'_>,
    key: &[u8],
    parse: impl FnOnce() -> Option<T>,
) -> Option<Arc<T>> {
    let Some(reference) = dict.get_ref(key) else {
        return parse().map(Arc::new);
    };
    let repaired = is_repaired(xref);
    let key = (reference.into(), repaired);
    if let Some(part) = parts.get(&key) {
        return part.clone();
    }
    let part = parse().map(Arc::new);
    if is_repaired(xref) == repaired {
        parts.insert(key, part.clone());
    }
    part
}

/// Identifies a font without parsing its dictionary.
#[derive(PartialEq, Eq, Hash)]
pub(super) enum FontKey {
    Object(ObjectIdentifier),
    /// A font written inside its `/Font` dictionary has no object number of its own: hayro
    /// reports the enclosing object, which its siblings share. The address of the `/Font`
    /// dictionary, whose bytes live as long as the document, and the name are unique.
    Inline(*const u8, Vec<u8>),
}

// Restrict compatibility expansion to Latin presentation forms. Applying
// NFKC to the entire run would also flatten mathematical superscripts.
pub(in crate::extract) fn expand_ligatures_cow<'a>(text: Cow<'a, str>) -> Cow<'a, str> {
    if !text.contains(|c| ('ﬀ'..='ﬆ').contains(&c)) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            'ﬀ'..='ﬆ' => out
                .push_str(["ff", "fi", "fl", "ffi", "ffl", "st", "st"][c as usize - 'ﬀ' as usize]),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

pub(super) fn expand_ligatures(text: String) -> String {
    expand_ligatures_cow(Cow::Owned(text)).into_owned()
}

/// Decode a PDF text string (UTF-16BE with BOM, UTF-8 with BOM, or PDFDocEncoding).
pub(super) fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if let Some(utf16) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = utf16
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(utf8) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(utf8).into_owned();
    }
    // PDFDocEncoding: ASCII 0x00..=0x7F matches Unicode, 0xA0..=0xFF matches Latin-1,
    // plus standard PDFDoc punctuation in 0x80..=0x9F.
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let ch = match b {
            0x00..=0x7F | 0xA1..=0xFF => char::from(b),
            0x80 => '•',
            0x81 => '†',
            0x82 => '‡',
            0x83 => '…',
            0x84 => '—',
            0x85 => '–',
            0x86 => 'ƒ',
            0x87 => '⁄',
            0x88 => '‹',
            0x89 => '›',
            0x8A => '−',
            0x8B => '‰',
            0x8C => '„',
            0x8D => '“',
            0x8E => '”',
            0x8F => '‘',
            0x90 => '’',
            0x91 => '‚',
            0x92 => '™',
            0x93 => 'ﬁ',
            0x94 => 'ﬂ',
            0x95 => 'Ł',
            0x96 => 'Œ',
            0x97 => 'Š',
            0x98 => 'Ÿ',
            0x99 => 'Ž',
            0x9A => 'ı',
            0x9B => 'ł',
            0x9C => 'œ',
            0x9D => 'š',
            0x9E => 'ž',
            0x9F => continue,
            0xA0 => '€',
        };
        out.push(ch);
    }
    out
}

#[derive(Clone, Copy)]
pub(super) enum BaseEncoding {
    WinAnsi,
    MacRoman,
    /// Falls back to WinAnsi until a dedicated Adobe StandardEncoding table is needed.
    Standard,
}

#[derive(Clone)]
pub(super) struct FontInfo {
    to_unicode: Option<Arc<CMap>>,
    pub(super) encoding_cmap: Option<Arc<CMap>>,
    ucs2_cmap: Option<Arc<CMap>>,
    is_type0: bool,
    is_two_byte: bool,
    pub(super) is_bold: bool,
    base_encoding: BaseEncoding,
    encoding_diffs: HashMap<u8, String>,
    simple_widths: Option<(u32, Vec<f32>)>,
    pub(super) cid_widths: Option<Arc<CidWidths>>,
    default_width: f32,
}

pub(super) struct DecodedText {
    pub(super) text: String,
    pub(super) width_thousandths: f32,
    pub(super) glyphs: usize,
    pub(super) spaces: usize,
    pub(super) had_unmapped_glyph: bool,
}

impl FontInfo {
    pub(super) fn from_dict(dict: &Dict<'_>, xref: &XRef, cache: &mut FontCache) -> Self {
        let mut cmap = |key: &[u8]| {
            shared_part(&mut cache.cmaps, xref, dict, key, || {
                let bytes = dict.get::<Stream<'_>>(key)?.decoded().ok()?;
                CMap::parse(&bytes, super::super::pdf_cmaps::load_embedded)
            })
        };
        let subtype = dict.get::<Name<'_>>(keys::SUBTYPE);
        let is_type0 = subtype.as_ref().is_some_and(|n| n.as_str() == "Type0");

        let base_font = dict
            .get::<Name<'_>>(keys::BASE_FONT)
            .map(|n| n.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        let is_bold = base_font.contains("bold")
            || base_font.contains("-bd")
            || base_font.contains("black")
            || base_font.contains("heavy")
            || base_font.contains("semibold");

        let to_unicode = cmap(keys::TO_UNICODE);

        let mut encoding_cmap = None;
        let mut ucs2_cmap = None;
        let mut base_encoding = BaseEncoding::WinAnsi;
        let mut encoding_diffs = HashMap::new();
        let mut is_two_byte = is_type0;
        // Type 1 Computer Modern has built-in TeX math encodings. Seed the
        // fallback only; explicit Differences and ToUnicode still win.
        if subtype.as_ref().is_some_and(|n| n.as_str() == "Type1")
            && dict.get::<Name<'_>>(keys::ENCODING).is_none()
            && dict
                .get::<Dict<'_>>(keys::ENCODING)
                .and_then(|d| d.get::<Name<'_>>(keys::BASE_ENCODING))
                .is_none()
        {
            let family = base_font
                .rsplit('+')
                .next()
                .unwrap_or_default()
                .trim_end_matches(|c: char| c.is_ascii_digit());
            // OT1 roman and older Type 1 text subsets use different slots.
            // Never fill holes in a supplied Unicode map or assume symbolic
            // fonts use a Latin encoding.
            if !dict.contains_key(keys::TO_UNICODE) {
                let slots: &[(u8, &str)] = match family.split('~').next().unwrap_or_default() {
                    "cmr" | "cmbx" | "cmti" | "cmsl" | "cmss" => {
                        &[(11, "ff"), (12, "fi"), (13, "fl"), (14, "ffi"), (15, "ffl")]
                    }
                    name if name.starts_with("times")
                        || name.starts_with("helvetica")
                        || name.starts_with("nimbusrom") =>
                    {
                        &[(2, "fi"), (3, "fl")]
                    }
                    _ => &[],
                };
                encoding_diffs.extend(slots.iter().map(|&(code, text)| (code, text.to_owned())));
            }
            let ranges: &[(u8, &str)] = match family {
                "cmmi" => &[
                    (0, "ΓΔΘΛΞΠΣΥΦΨΩαβγδεζηθικλμνξπρστυφχψωϵϑϖϱςϕ"),
                    (40, "↼↽⇀⇁↩↪▷◁"),
                    (58, ".,<⁄>⋆∂"),
                    (91, "♭♮♯⌣⌢ℓ"),
                    (123, "ıȷ℘"),
                ],
                "cmsy" => &[
                    (
                        0,
                        "−·×∗÷⋄±∓⊕⊖⊗⊘⊙○∘∙≍≡⊆⊇≤≥≼≽∼≈⊂⊃≪≫≺≻←→↑↓↔↗↘≃⇐⇒⇑⇓⇔↖↙∝′∞∈∋△▽̸↦∀∃¬∅ℜℑ⊤⊥ℵ",
                    ),
                    (91, "∪∩⊎∧∨⊢⊣⌊⌋⌈⌉{}⟨⟩|∥↕⇕∖≀√∐∇∫⊔⊓⊑⊒§†‡¶♣♦♥♠"),
                ],
                _ => &[],
            };
            for &(start, glyphs) in ranges {
                encoding_diffs.extend((start..).zip(glyphs.chars().map(|c| c.to_string())));
            }
        }

        if is_type0 {
            if let Some(enc_name) = dict.get::<Name<'_>>(keys::ENCODING) {
                let s = enc_name.as_str();
                if s == "Identity-H" {
                    encoding_cmap = Some(Arc::new(CMap::identity_h()));
                } else if s == "Identity-V" {
                    encoding_cmap = Some(Arc::new(CMap::identity_v()));
                } else {
                    let name = CMapName::from_bytes(enc_name.as_ref());
                    encoding_cmap = super::super::pdf_cmaps::parsed(name);
                }
            } else {
                encoding_cmap = cmap(keys::ENCODING);
            }
        } else if let Some(enc_name) = dict.get::<Name<'_>>(keys::ENCODING) {
            base_encoding = match enc_name.as_str() {
                "MacRomanEncoding" => BaseEncoding::MacRoman,
                "StandardEncoding" => BaseEncoding::Standard,
                _ => BaseEncoding::WinAnsi,
            };
            if enc_name.as_str().starts_with("Identity") {
                is_two_byte = true;
            }
        } else if let Some(enc_dict) = dict.get::<Dict<'_>>(keys::ENCODING) {
            if let Some(bn) = enc_dict.get::<Name<'_>>(keys::BASE_ENCODING) {
                base_encoding = match bn.as_str() {
                    "MacRomanEncoding" => BaseEncoding::MacRoman,
                    "StandardEncoding" => BaseEncoding::Standard,
                    _ => BaseEncoding::WinAnsi,
                };
            }
            if let Some(diffs) = enc_dict.get::<Array<'_>>(keys::DIFFERENCES) {
                let mut code: u32 = 0;
                for item in diffs.iter::<Object<'_>>() {
                    match item {
                        Object::Number(n) => {
                            code = n.as_i64().max(0) as u32;
                        }
                        Object::Name(glyph) => {
                            if code <= 255 {
                                if let Some(s) = glyph_name_to_unicode(glyph.as_str()) {
                                    encoding_diffs.insert(code as u8, s);
                                } else {
                                    encoding_diffs.remove(&(code as u8));
                                }
                            }
                            code = code.saturating_add(1);
                        }
                        _ => {}
                    }
                }
            }
        }

        // Parse glyph advance widths (in 1/1000 text space units).
        let mut default_width = if is_type0 { 1000.0 } else { 520.0 };
        let mut simple_widths = None;
        let mut cid_widths = None;

        if is_type0 {
            if let Some(descendants) = dict.get::<Array<'_>>(keys::DESCENDANT_FONTS) {
                if let Some(cid_font) = descendants.iter::<Dict<'_>>().next() {
                    if let Some(dw) = cid_font.get::<f32>(keys::DW) {
                        if dw > 0.0 && dw.is_finite() {
                            default_width = dw;
                        }
                    }
                    cid_widths =
                        shared_part(&mut cache.cid_widths, xref, &cid_font, keys::W, || {
                            let entries = cid_font.get::<Array<'_>>(keys::W)?;
                            Some(parse_cid_widths(&entries, &mut cache.cid_width_work))
                        });
                    if to_unicode.is_none() {
                        if let Some(csi) = cid_font.get::<Dict<'_>>(keys::CIDSYSTEMINFO) {
                            if let (Some(reg), Some(ord)) = (
                                csi.get::<hayro_syntax::object::String<'_>>(b"Registry"),
                                csi.get::<hayro_syntax::object::String<'_>>(b"Ordering"),
                            ) {
                                let fam = CidFamily::from_registry_ordering(&reg, &ord);
                                ucs2_cmap =
                                    fam.ucs2_cmap().and_then(super::super::pdf_cmaps::parsed);
                            }
                        }
                    }
                }
            }
        } else {
            if let Some(fd) = dict.get::<Dict<'_>>(keys::FONT_DESC) {
                if let Some(mw) = fd.get::<f32>(keys::MISSING_WIDTH) {
                    if mw > 0.0 && mw.is_finite() {
                        default_width = mw;
                    }
                }
            }
            if let Some(widths_arr) = dict.get::<Array<'_>>(keys::WIDTHS) {
                let first_char = dict.get::<u32>(keys::FIRST_CHAR).unwrap_or(0);
                let widths: Vec<f32> = widths_arr
                    .iter::<f32>()
                    .map(|w| {
                        if w.is_finite() && w >= 0.0 {
                            w
                        } else {
                            default_width
                        }
                    })
                    .collect();
                if !widths.is_empty() {
                    simple_widths = Some((first_char, widths));
                }
            }
        }

        Self {
            to_unicode,
            encoding_cmap,
            ucs2_cmap,
            is_type0,
            is_two_byte,
            is_bold,
            base_encoding,
            encoding_diffs,
            simple_widths,
            cid_widths,
            default_width,
        }
    }

    pub(super) fn incomplete_widths(&self) -> bool {
        self.cid_widths.as_ref().is_some_and(|w| w.incomplete)
    }

    fn width_for_code(&self, code: u32) -> f32 {
        if self.is_type0 {
            self.cid_widths
                .as_ref()
                .and_then(|widths| widths.values.get(&code))
                .copied()
                .unwrap_or(self.default_width)
        } else if let Some((first, widths)) = &self.simple_widths {
            code.checked_sub(*first)
                .and_then(|idx| widths.get(idx as usize).copied())
                .unwrap_or(self.default_width)
        } else {
            self.default_width
        }
    }

    /// Decode raw PDF string bytes into Unicode text AND total glyph advance width
    /// (in 1/1000 text space units, plus char count, space count for Tc/Tw, and loss status).
    pub(super) fn decode_and_measure(&self, bytes: &[u8]) -> DecodedText {
        let mut out = String::with_capacity(bytes.len());
        let mut total_w = 0.0f32;
        let mut glyphs = 0usize;
        let mut spaces = 0usize;
        let mut had_unmapped_glyph = false;

        if let Some(cmap) = &self.to_unicode {
            let mut i = 0;
            while i < bytes.len() {
                let mut matched = false;
                if self.is_two_byte && i + 1 < bytes.len() {
                    let code2 = u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]]);
                    if let Some(bf) = cmap.lookup_bf_string(code2) {
                        let was_space = push_bf(&bf, &mut out);
                        total_w += self.width_for_code(code2);
                        glyphs += 1;
                        if was_space {
                            spaces += 1;
                        }
                        i += 2;
                        matched = true;
                    }
                }
                if !matched {
                    let code1 = u32::from(bytes[i]);
                    if let Some(bf) = cmap.lookup_bf_string(code1) {
                        let was_space = push_bf(&bf, &mut out);
                        total_w += self.width_for_code(code1);
                        glyphs += 1;
                        if was_space || code1 == 0x20 {
                            spaces += 1;
                        }
                        i += 1;
                        matched = true;
                    } else if !self.is_two_byte && i + 1 < bytes.len() {
                        let code2 = u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]]);
                        if let Some(bf) = cmap.lookup_bf_string(code2) {
                            let was_space = push_bf(&bf, &mut out);
                            total_w += self.width_for_code(code2);
                            glyphs += 1;
                            if was_space {
                                spaces += 1;
                            }
                            i += 2;
                            matched = true;
                        }
                    }
                }
                if !matched {
                    if self.is_two_byte && i + 1 < bytes.len() {
                        let code2 = u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]]);
                        total_w += self.width_for_code(code2);
                        glyphs += 1;
                        had_unmapped_glyph = true;
                        i += 2;
                    } else if self.is_two_byte {
                        total_w += self.width_for_code(u32::from(bytes[i]));
                        glyphs += 1;
                        had_unmapped_glyph = true;
                        i += 1;
                    } else {
                        let b = bytes[i];
                        if !push_single_byte_checked(
                            b,
                            &self.encoding_diffs,
                            self.base_encoding,
                            &mut out,
                        ) {
                            had_unmapped_glyph = true;
                        }
                        total_w += self.width_for_code(u32::from(b));
                        glyphs += 1;
                        if b == b' ' {
                            spaces += 1;
                        }
                        i += 1;
                    }
                }
            }
            return DecodedText {
                text: out,
                width_thousandths: total_w,
                glyphs,
                spaces,
                had_unmapped_glyph,
            };
        }

        // Type0 CID fallback via encoding CMap + Adobe UCS2 CMap.
        if self.is_type0 {
            if let (Some(enc), Some(ucs2)) = (&self.encoding_cmap, &self.ucs2_cmap) {
                let mut i = 0;
                while i < bytes.len() {
                    let mut decoded_step = None;
                    for len in [2u8, 1u8] {
                        let n = usize::from(len);
                        if i + n <= bytes.len() {
                            let code = if n == 2 {
                                u32::from_be_bytes([0, 0, bytes[i], bytes[i + 1]])
                            } else {
                                u32::from(bytes[i])
                            };
                            if let Some(cid) = enc.lookup_cid_code(code, len) {
                                if let Some(bf) = ucs2.lookup_bf_string(cid) {
                                    decoded_step = Some((n, cid, bf));
                                    break;
                                }
                            }
                        }
                    }
                    if let Some((n, cid, bf)) = decoded_step {
                        let was_space = push_bf(&bf, &mut out);
                        total_w += self.width_for_code(cid);
                        glyphs += 1;
                        if was_space {
                            spaces += 1;
                        }
                        i += n;
                    } else {
                        had_unmapped_glyph = true;
                        i += if i + 1 < bytes.len() { 2 } else { 1 };
                    }
                }
                return DecodedText {
                    text: out,
                    width_thousandths: total_w,
                    glyphs,
                    spaces,
                    had_unmapped_glyph,
                };
            }
        }

        if self.is_two_byte {
            let mut i = 0;
            while i + 1 < bytes.len() {
                let u = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                if let Some(ch) = char::from_u32(u32::from(u)) {
                    if !ch.is_control() || ch == '\t' {
                        out.push(ch);
                        if ch == ' ' {
                            spaces += 1;
                        }
                    } else {
                        had_unmapped_glyph = true;
                    }
                } else {
                    had_unmapped_glyph = true;
                }
                total_w += self.width_for_code(u32::from(u));
                glyphs += 1;
                i += 2;
            }
            if i < bytes.len() {
                had_unmapped_glyph = true;
            }
            return DecodedText {
                text: out,
                width_thousandths: total_w,
                glyphs,
                spaces,
                had_unmapped_glyph,
            };
        }

        for &b in bytes {
            if !push_single_byte_checked(b, &self.encoding_diffs, self.base_encoding, &mut out) {
                had_unmapped_glyph = true;
            }
            total_w += self.width_for_code(u32::from(b));
            glyphs += 1;
            if b == b' ' {
                spaces += 1;
            }
        }
        DecodedText {
            text: out,
            width_thousandths: total_w,
            glyphs,
            spaces,
            had_unmapped_glyph,
        }
    }
}

// A width program can cover the same small set of CIDs repeatedly. Charge
// attempted expansions across the document, including overwritten entries.
// A shared font or width array pays once when its cache entry is created.
const MAX_CID_WIDTH_WORK: usize = 1_048_576;
const MAX_CID_WIDTHS: usize = 65_536;

#[derive(Default)]
pub(super) struct CidWidths {
    values: HashMap<u32, f32>,
    incomplete: bool,
}

impl CidWidths {
    fn charge(&mut self, work: &mut usize, count: usize) -> bool {
        if count > MAX_CID_WIDTH_WORK.saturating_sub(*work) {
            self.incomplete = true;
            return false;
        }
        *work += count;
        true
    }

    fn range(&mut self, work: &mut usize, first: u32, last: u32, width: f32) -> bool {
        if last < first || last >= MAX_CID_WIDTHS as u32 || !width.is_finite() || width < 0.0 {
            self.incomplete = true;
            return true;
        }
        if !self.charge(work, (last - first + 1) as usize) {
            return false;
        }
        for cid in first..=last {
            self.values.insert(cid, width);
        }
        true
    }
}

fn parse_cid_widths<'a>(arr: &Array<'a>, work: &mut usize) -> CidWidths {
    let mut out = CidWidths::default();
    let mut iter = arr.iter::<Object<'a>>();
    let mut buf: VecDeque<Object<'a>> = VecDeque::with_capacity(3);
    while let Some(obj) = buf.pop_front().or_else(|| iter.next()) {
        if !out.charge(work, 1) {
            break;
        }
        let Some(first) = obj.into_i32().filter(|&n| n >= 0) else {
            continue;
        };
        let first_cid = first as u32;
        let Some(second) = buf.pop_front().or_else(|| iter.next()) else {
            break;
        };
        match second {
            Object::Array(widths) => {
                for (offset, w) in widths.iter::<Object<'_>>().enumerate() {
                    if !out.charge(work, 1) {
                        return out;
                    }
                    let cid = first_cid.saturating_add(offset as u32);
                    if cid >= MAX_CID_WIDTHS as u32 {
                        out.incomplete = true;
                        break;
                    }
                    match w {
                        Object::Number(n) if n.as_f32().is_finite() && n.as_f32() >= 0.0 => {
                            out.values.insert(cid, n.as_f32());
                        }
                        _ => out.incomplete = true,
                    }
                }
            }
            Object::Number(last_n) => {
                let Some(third) = buf.pop_front().or_else(|| iter.next()) else {
                    break;
                };
                if let Object::Number(w_n) = third {
                    let last = u32::try_from(last_n.as_i64()).unwrap_or(u32::MAX);
                    if !out.range(work, first_cid, last, w_n.as_f32()) {
                        break;
                    }
                } else {
                    buf.push_front(third);
                    buf.push_front(Object::Number(last_n));
                }
            }
            other => {
                buf.push_front(other);
            }
        }
    }
    out
}

#[cfg(test)]
#[test]
fn repeated_cid_ranges_share_work_across_fonts_and_stop_before_partial_expansion() {
    let mut work = MAX_CID_WIDTH_WORK - 12;
    let mut first = CidWidths::default();
    assert!(first.range(&mut work, 1, 4, 500.0));
    assert!(first.range(&mut work, 1, 4, 700.0));
    assert_eq!(first.values.len(), 4);
    assert_eq!(first.values[&3], 700.0);
    assert!(!first.incomplete);

    let mut second = CidWidths::default();
    assert!(!second.range(&mut work, 8, 12, 1000.0));
    assert!(second.values.is_empty() && second.incomplete);
    assert!(first.range(&mut work, 8, 11, 900.0));
    assert_eq!(work, MAX_CID_WIDTH_WORK);
    assert!(!first.range(&mut work, 8, 8, 300.0));
    assert_eq!(first.values[&8], 900.0);
}

fn push_bf(bf: &BfString, out: &mut String) -> bool {
    match bf {
        BfString::Char(c) => {
            if *c != '\0' {
                out.push(*c);
            }
            *c == ' '
        }
        BfString::String(s) => {
            for ch in s.chars() {
                if ch != '\0' {
                    out.push(ch);
                }
            }
            s.as_str() == " "
        }
    }
}

/// Complete ISO 32000-1 Table D.2 PDF MacRomanEncoding mapping for `0x80..=0xFF`.
/// `0xCA` (non-breaking space) maps to ASCII space `' '`; undefined code `0xF0` maps to `'\0'`.
const MAC_ROMAN_80_FF: [char; 128] = [
    'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é',
    'è', // 0x80..=0x8F
    'ê', 'ë', 'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û',
    'ü', // 0x90..=0x9F
    '†', '°', '¢', '£', '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ',
    'Ø', // 0xA0..=0xAF
    '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ',
    'ø', // 0xB0..=0xBF
    '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…', ' ', 'À', 'Ã', 'Õ', 'Œ',
    'œ', // 0xC0..=0xCF
    '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄', '€', '‹', '›', 'ﬁ',
    'ﬂ', // 0xD0..=0xDF
    '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì', 'Ó',
    'Ô', // 0xE0..=0xEF
    '\0', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛',
    'ˇ', // 0xF0..=0xFF
];

fn push_single_byte_checked(
    b: u8,
    diffs: &HashMap<u8, String>,
    enc: BaseEncoding,
    out: &mut String,
) -> bool {
    if let Some(s) = diffs.get(&b) {
        out.push_str(s);
        return true;
    }
    if (0x20..=0x7E).contains(&b) {
        out.push(b as char);
        return true;
    }
    let ch = match enc {
        BaseEncoding::WinAnsi | BaseEncoding::Standard => match b {
            0x81 | 0x8D | 0x8F | 0x90 | 0x9D => return false,
            0x80..=0x9F => super::super::charset::WINDOWS_1252_80_9F[(b - 0x80) as usize],
            0xA0 => ' ',
            0xA1..=0xFF => char::from(b),
            _ => return false,
        },
        BaseEncoding::MacRoman => match b {
            0x80..=0xFF => {
                let mapped = MAC_ROMAN_80_FF[(b - 0x80) as usize];
                if mapped == '\0' {
                    return false;
                }
                mapped
            }
            _ => return false,
        },
    };
    out.push(ch);
    true
}

#[cfg(test)]
pub(super) fn push_single_byte(
    b: u8,
    diffs: &HashMap<u8, String>,
    enc: BaseEncoding,
    out: &mut String,
) {
    let _ = push_single_byte_checked(b, diffs, enc, out);
}

pub(super) fn glyph_name_to_unicode(raw: &str) -> Option<String> {
    // Strip Adobe suffix extensions like `.oldstyle`, `.sc`, `.alt`.
    let name = raw.split('.').next().unwrap_or(raw);
    if name.len() == 1 && name.as_bytes()[0].is_ascii_graphic() {
        return Some(name.to_string());
    }
    // `uniXXXX` or `uXXXX` Adobe Glyph List convention.
    if let Some(hex) = name.strip_prefix("uni") {
        if hex.len() >= 4 && hex.len() % 4 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut units = Vec::with_capacity(hex.len() / 4);
            for chunk in hex.as_bytes().as_chunks::<4>().0 {
                if let Ok(s) = std::str::from_utf8(chunk) {
                    if let Ok(v) = u16::from_str_radix(s, 16) {
                        units.push(v);
                    }
                }
            }
            if !units.is_empty() {
                return Some(String::from_utf16_lossy(&units));
            }
        }
    }
    if let Some(hex) = name.strip_prefix('u') {
        if (4..=6).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(cp) = u32::from_str_radix(hex, 16) {
                if let Some(ch) = char::from_u32(cp) {
                    return Some(ch.to_string());
                }
            }
        }
    }

    let mapped: &str = match name {
        "space" | "nbspace" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        "quotesingle" => "'",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" => "-",
        "sfthyphen" => "\u{ad}",
        "macron" => "¯",
        "minus" => "−",
        "period" => ".",
        "slash" => "/",
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "at" => "@",
        "bracketleft" => "[",
        "backslash" => "\\",
        "bracketright" => "]",
        "asciicircum" => "^",
        "underscore" => "_",
        "grave" => "`",
        "braceleft" => "{",
        "bar" => "|",
        "braceright" => "}",
        "asciitilde" => "~",
        // Ligatures & typographic punctuation
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        "endash" => "–",
        "emdash" => "—",
        "quoteleft" => "‘",
        "quoteright" => "’",
        "quotedblleft" => "“",
        "quotedblright" => "”",
        "quotesinglbase" => "‚",
        "quotedblbase" => "„",
        "guillemotleft" => "«",
        "guillemotright" => "»",
        "guilsinglleft" => "‹",
        "guilsinglright" => "›",
        "bullet" => "•",
        "ellipsis" => "…",
        "dagger" => "†",
        "daggerdbl" => "‡",
        "section" => "§",
        "paragraph" => "¶",
        "copyright" => "©",
        "registered" => "®",
        "trademark" => "™",
        "degree" => "°",
        "plusminus" => "±",
        "multiply" => "×",
        "divide" => "÷",
        "fraction" => "/",
        "periodcentered" | "middot" => "·",
        "Euro" => "€",
        "sterling" => "£",
        "yen" => "¥",
        "cent" => "¢",
        // Common accented Latin
        "Agrave" => "À",
        "Aacute" => "Á",
        "Acircumflex" => "Â",
        "Atilde" => "Ã",
        "Adieresis" => "Ä",
        "Aring" => "Å",
        "AE" => "Æ",
        "Ccedilla" => "Ç",
        "Egrave" => "È",
        "Eacute" => "É",
        "Ecircumflex" => "Ê",
        "Edieresis" => "Ë",
        "Igrave" => "Ì",
        "Iacute" => "Í",
        "Icircumflex" => "Î",
        "Idieresis" => "Ï",
        "Ntilde" => "Ñ",
        "Ograve" => "Ò",
        "Oacute" => "Ó",
        "Ocircumflex" => "Ô",
        "Otilde" => "Õ",
        "Odieresis" => "Ö",
        "Oslash" => "Ø",
        "Ugrave" => "Ù",
        "Uacute" => "Ú",
        "Ucircumflex" => "Û",
        "Udieresis" => "Ü",
        "Yacute" => "Ý",
        "Ydieresis" => "Ÿ",
        "Lslash" => "Ł",
        "OE" => "Œ",
        "Scaron" => "Š",
        "Zcaron" => "Ž",
        "germandbls" => "ß",
        "agrave" => "à",
        "aacute" => "á",
        "acircumflex" => "â",
        "atilde" => "ã",
        "adieresis" => "ä",
        "aring" => "å",
        "ae" => "æ",
        "ccedilla" => "ç",
        "egrave" => "è",
        "eacute" => "é",
        "ecircumflex" => "ê",
        "edieresis" => "ë",
        "igrave" => "ì",
        "iacute" => "í",
        "icircumflex" => "î",
        "idieresis" => "ï",
        "ntilde" => "ñ",
        "ograve" => "ò",
        "oacute" => "ó",
        "ocircumflex" => "ô",
        "otilde" => "õ",
        "odieresis" => "ö",
        "oslash" => "ø",
        "ugrave" => "ù",
        "uacute" => "ú",
        "ucircumflex" => "û",
        "udieresis" => "ü",
        "yacute" => "ý",
        "ydieresis" => "ÿ",
        "lslash" => "ł",
        "oe" => "œ",
        "scaron" => "š",
        "zcaron" => "ž",
        "dotlessi" => "ı",
        // Greek & math symbols (crucial for scientific/arXiv PDFs)
        "Alpha" => "Α",
        "Beta" => "Β",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Epsilon" => "Ε",
        "Zeta" => "Ζ",
        "Eta" => "Η",
        "Theta" => "Θ",
        "Iota" => "Ι",
        "Kappa" => "Κ",
        "Lambda" => "Λ",
        "Mu" => "Μ",
        "Nu" => "Ν",
        "Xi" => "Ξ",
        "Omicron" => "Ο",
        "Pi" => "Π",
        "Rho" => "Ρ",
        "Sigma" => "Σ",
        "Tau" => "Τ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Chi" => "Χ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "epsilon1" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "theta1" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "sigma1" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "phi1" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "infinity" => "∞",
        "summation" => "∑",
        "product" => "∏",
        "integral" => "∫",
        "partialdiff" => "∂",
        "lessequal" => "≤",
        "greaterequal" => "≥",
        "notequal" => "≠",
        "approxequal" => "≈",
        "equivalence" => "≡",
        "similar" => "∼",
        "proportional" => "∝",
        "element" => "∈",
        "notelement" => "∉",
        "propersubset" => "⊂",
        "propersuperset" => "⊃",
        "reflexsubset" => "⊆",
        "reflexsuperset" => "⊇",
        "union" => "∪",
        "intersection" => "∩",
        "emptyset" => "∅",
        "universal" => "∀",
        "existential" => "∃",
        "logicaland" => "∧",
        "logicalor" => "∨",
        "logicalnot" => "¬",
        "arrowright" => "→",
        "arrowleft" => "←",
        "arrowboth" => "↔",
        "arrowdblright" => "⇒",
        "arrowdblleft" => "⇐",
        "arrowdblboth" => "⇔",
        "radical" => "√",
        "perpendicular" => "⊥",
        "therefore" => "∴",
        "asteriskmath" => "∗",
        "circleplus" => "⊕",
        "circlemultiply" => "⊗",
        _ => return None,
    };
    Some(mapped.to_string())
}
