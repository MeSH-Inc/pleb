use flate2::read::GzDecoder;
use hayro_cmap::{CMap, CMapName};
use std::fmt::Write as _;
use std::io::Read as _;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

const EMBEDDED_CMAPS_GZ: &[u8] = include_bytes!("../../data/pdf_cmaps.bin.gz");
const CMAP_COUNT: usize = 65;

struct Bundle {
    data: Vec<u8>,
    entries: Vec<Range<usize>>,
}

static BUNDLE: OnceLock<Bundle> = OnceLock::new();
static RENDERED: [OnceLock<Vec<u8>>; CMAP_COUNT] = [const { OnceLock::new() }; CMAP_COUNT];

static PARSED: [OnceLock<Option<Arc<CMap>>>; CMAP_COUNT] = [const { OnceLock::new() }; CMAP_COUNT];

fn bundle() -> &'static Bundle {
    BUNDLE.get_or_init(|| {
        let mut decoder = GzDecoder::new(EMBEDDED_CMAPS_GZ);
        let mut raw = Vec::new();
        decoder
            .read_to_end(&mut raw)
            .expect("embedded PDF CMap bundle gzip must decode cleanly");

        assert!(raw.len() >= 4, "truncated PDF CMap bundle header");
        let count = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
        assert_eq!(count, CMAP_COUNT, "unexpected PDF CMap entry count");

        let table_end = 4 + (count + 1) * 4;
        assert!(raw.len() >= table_end, "truncated PDF CMap offset table");

        let mut offsets = Vec::with_capacity(count + 1);
        for i in 0..=count {
            let pos = 4 + i * 4;
            let off = u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap()) as usize;
            offsets.push(off);
        }

        let entries = offsets
            .windows(2)
            .map(|pair| table_end + pair[0]..table_end + pair[1])
            .collect();
        Bundle { data: raw, entries }
    })
}

fn cmap_index(name: CMapName<'_>) -> Option<usize> {
    let idx = match name {
        CMapName::N83pvRksjH => 0,
        CMapName::N90msRksjH => 1,
        CMapName::N90msRksjV => 2,
        CMapName::N90mspRksjH => 3,
        CMapName::N90mspRksjV => 4,
        CMapName::N90pvRksjH => 5,
        CMapName::AddRksjH => 6,
        CMapName::AddRksjV => 7,
        CMapName::AdobeCns1Ucs2 => 8,
        CMapName::AdobeGb1Ucs2 => 9,
        CMapName::AdobeJapan1Ucs2 => 10,
        CMapName::AdobeKorea1Ucs2 => 11,
        CMapName::B5pcH => 12,
        CMapName::B5pcV => 13,
        CMapName::CnsEucH => 14,
        CMapName::CnsEucV => 15,
        CMapName::ETenB5H => 16,
        CMapName::ETenB5V => 17,
        CMapName::ETenmsB5H => 18,
        CMapName::ETenmsB5V => 19,
        CMapName::EucH => 20,
        CMapName::EucV => 21,
        CMapName::ExtRksjH => 22,
        CMapName::ExtRksjV => 23,
        CMapName::GbEucH => 24,
        CMapName::GbEucV => 25,
        CMapName::GbkEucH => 26,
        CMapName::GbkEucV => 27,
        CMapName::Gbk2kH => 28,
        CMapName::Gbk2kV => 29,
        CMapName::GbkpEucH => 30,
        CMapName::GbkpEucV => 31,
        CMapName::GbpcEucH => 32,
        CMapName::GbpcEucV => 33,
        CMapName::H => 34,
        CMapName::HKscsB5H => 35,
        CMapName::HKscsB5V => 36,
        CMapName::IdentityH => 37,
        CMapName::IdentityV => 38,
        CMapName::KscEucH => 39,
        CMapName::KscEucV => 40,
        CMapName::KscmsUhcH => 41,
        CMapName::KscmsUhcHwH => 42,
        CMapName::KscmsUhcHwV => 43,
        CMapName::KscmsUhcV => 44,
        CMapName::KscpcEucH => 45,
        CMapName::UniCnsUcs2H => 46,
        CMapName::UniCnsUcs2V => 47,
        CMapName::UniCnsUtf16H => 48,
        CMapName::UniCnsUtf16V => 49,
        CMapName::UniGbUcs2H => 50,
        CMapName::UniGbUcs2V => 51,
        CMapName::UniGbUtf16H => 52,
        CMapName::UniGbUtf16V => 53,
        CMapName::UniJisUcs2H => 54,
        CMapName::UniJisUcs2HwH => 55,
        CMapName::UniJisUcs2HwV => 56,
        CMapName::UniJisUcs2V => 57,
        CMapName::UniJisUtf16H => 58,
        CMapName::UniJisUtf16V => 59,
        CMapName::UniKsUcs2H => 60,
        CMapName::UniKsUcs2V => 61,
        CMapName::UniKsUtf16H => 62,
        CMapName::UniKsUtf16V => 63,
        CMapName::V => 64,
        CMapName::Custom(_) => return None,
    };
    Some(idx)
}

/// Lazily materialize an embedded Adobe CJK CMap in PostScript text form for `hayro_cmap::CMap::parse`.
pub(super) fn load_embedded(name: CMapName<'_>) -> Option<&'static [u8]> {
    let idx = cmap_index(name)?;
    let bytes = RENDERED[idx].get_or_init(|| {
        let b = bundle();
        let slice = &b.data[b.entries[idx].clone()];
        decode_to_postscript(slice).expect("embedded PDF CMap entry must decode cleanly")
    });
    Some(bytes.as_slice())
}

/// An embedded CMap, parsed once for all the fonts that name it. One can take a megabyte.
pub(super) fn parsed(name: CMapName<'_>) -> Option<Arc<CMap>> {
    PARSED[cmap_index(name)?]
        .get_or_init(|| CMap::parse(load_embedded(name)?, load_embedded).map(Arc::new))
        .clone()
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn read_bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn read_varint(&mut self) -> Option<u32> {
        let mut out = 0u32;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            out |= u32::from(b & 0x7F).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
            if shift >= 35 {
                return None;
            }
        }
    }
}

fn push_hex(out: &mut String, val: u32, bw: usize) {
    let _ = write!(out, "<{:0width$X}>", val, width = bw * 2);
}

fn push_ps_string(out: &mut String, bytes: &[u8]) {
    out.push('(');
    for &b in bytes {
        if matches!(b, b'(' | b')' | b'\\') {
            out.push('\\');
        }
        out.push(b as char);
    }
    out.push(')');
}

fn zigzag_decode(zz: u32) -> i32 {
    ((zz >> 1) as i32) ^ -((zz & 1) as i32)
}

fn decode_to_postscript(data: &[u8]) -> Option<Vec<u8>> {
    let mut r = Cursor::new(data);
    let mut out = String::with_capacity(data.len() * 4);

    loop {
        let tag = r.read_u8()?;
        match tag {
            0 => break,
            1 => {
                let len = r.read_varint()? as usize;
                let name = r.read_bytes(len)?;
                out.push_str("/CMapName /");
                for &b in name {
                    out.push(b as char);
                }
                out.push('\n');
            }
            2 => {
                let reg_len = r.read_varint()? as usize;
                let reg = r.read_bytes(reg_len)?;
                let ord_len = r.read_varint()? as usize;
                let ord = r.read_bytes(ord_len)?;
                let supp = r.read_varint()?;
                out.push_str("/Registry ");
                push_ps_string(&mut out, reg);
                out.push_str(" /Ordering ");
                push_ps_string(&mut out, ord);
                let _ = writeln!(out, " /Supplement {supp}");
            }
            3 => {
                let len = r.read_varint()? as usize;
                let base = r.read_bytes(len)?;
                out.push('/');
                for &b in base {
                    out.push(b as char);
                }
                out.push_str(" usecmap\n");
            }
            4 => {
                let wmode = r.read_u8()?;
                let _ = writeln!(out, "/WMode {wmode}");
            }
            5 => {
                let n = r.read_u8()? as usize;
                out.push_str("begincodespacerange\n");
                for _ in 0..n {
                    let bw = r.read_u8()? as usize;
                    let lo = r.read_varint()?;
                    let hi = r.read_varint()?;
                    push_hex(&mut out, lo, bw);
                    push_hex(&mut out, hi, bw);
                    out.push('\n');
                }
                out.push_str("endcodespacerange\n");
            }
            6 => {
                let bw = r.read_u8()? as usize;
                let n = r.read_varint()? as usize;
                out.push_str("beginnotdefrange\n");
                for _ in 0..n {
                    let start = r.read_varint()?;
                    let end = r.read_varint()?;
                    let cid = r.read_varint()?;
                    push_hex(&mut out, start, bw);
                    push_hex(&mut out, end, bw);
                    let _ = writeln!(out, " {cid}");
                }
                out.push_str("endnotdefrange\n");
            }
            7 | 8 => {
                let is_range = tag == 7;
                let bw = r.read_u8()? as usize;
                let n = r.read_varint()? as usize;
                let mut deltas = Vec::with_capacity(n);
                for _ in 0..n {
                    deltas.push(r.read_varint()?);
                }
                let mut counts = Vec::new();
                if is_range {
                    counts.reserve(n);
                    for _ in 0..n {
                        counts.push(r.read_varint()?);
                    }
                }
                let mut raw_cids = Vec::with_capacity(n);
                for _ in 0..n {
                    raw_cids.push(r.read_varint()?);
                }

                out.push_str(if is_range {
                    "begincidrange\n"
                } else {
                    "begincidchar\n"
                });
                let mut prev_end: Option<u32> = None;
                let mut prev_cid: Option<u32> = None;
                let mut prev_rlen = 0u32;
                for i in 0..n {
                    let start = prev_end.map_or(deltas[i], |pe| pe + 1 + deltas[i]);
                    let end = if is_range {
                        start + counts[i] + 1
                    } else {
                        start
                    };
                    let cid = if raw_cids[i] == 0 {
                        prev_cid.map_or(0, |pc| pc + prev_rlen + 1)
                    } else {
                        raw_cids[i]
                    };
                    push_hex(&mut out, start, bw);
                    if is_range {
                        push_hex(&mut out, end, bw);
                    }
                    let _ = writeln!(out, " {cid}");
                    prev_end = Some(end);
                    prev_cid = Some(cid);
                    prev_rlen = end - start;
                }
                out.push_str(if is_range {
                    "endcidrange\n"
                } else {
                    "endcidchar\n"
                });
            }
            9 | 10 => {
                let is_range = tag == 9;
                let n = r.read_varint()? as usize;
                let mut deltas = Vec::with_capacity(n);
                for _ in 0..n {
                    deltas.push(r.read_varint()?);
                }
                let mut counts = Vec::new();
                if is_range {
                    counts.reserve(n);
                    for _ in 0..n {
                        counts.push(r.read_varint()?);
                    }
                }
                let mut unit_counts = Vec::with_capacity(n);
                for _ in 0..n {
                    unit_counts.push(r.read_u8()? as usize);
                }

                out.push_str(if is_range {
                    "beginbfrange\n"
                } else {
                    "beginbfchar\n"
                });
                let mut prev_end: Option<u32> = None;
                let mut prev_u = 0i32;
                for i in 0..n {
                    let start = prev_end.map_or(deltas[i], |pe| pe + 1 + deltas[i]);
                    let end = if is_range {
                        start + counts[i] + 1
                    } else {
                        start
                    };
                    let bw = if end <= 0xFFFF { 2 } else { 4 };
                    push_hex(&mut out, start, bw);
                    if is_range {
                        push_hex(&mut out, end, bw);
                    }
                    out.push('<');
                    for unit_idx in 0..unit_counts[i] {
                        let unit = if unit_idx == 0 {
                            let val = prev_u + zigzag_decode(r.read_varint()?);
                            prev_u = val;
                            u16::try_from(val).ok()?
                        } else {
                            u16::try_from(r.read_varint()?).ok()?
                        };
                        let _ = write!(out, "{unit:04X}");
                    }
                    out.push_str(">\n");
                    prev_end = Some(end);
                }
                out.push_str(if is_range {
                    "endbfrange\n"
                } else {
                    "endbfchar\n"
                });
            }
            _ => return None,
        }
    }

    Some(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hayro_cmap::BfString;

    const ALL_NAMES: &[CMapName<'static>] = &[
        CMapName::N83pvRksjH,
        CMapName::N90msRksjH,
        CMapName::N90msRksjV,
        CMapName::N90mspRksjH,
        CMapName::N90mspRksjV,
        CMapName::N90pvRksjH,
        CMapName::AddRksjH,
        CMapName::AddRksjV,
        CMapName::AdobeCns1Ucs2,
        CMapName::AdobeGb1Ucs2,
        CMapName::AdobeJapan1Ucs2,
        CMapName::AdobeKorea1Ucs2,
        CMapName::B5pcH,
        CMapName::B5pcV,
        CMapName::CnsEucH,
        CMapName::CnsEucV,
        CMapName::ETenB5H,
        CMapName::ETenB5V,
        CMapName::ETenmsB5H,
        CMapName::ETenmsB5V,
        CMapName::EucH,
        CMapName::EucV,
        CMapName::ExtRksjH,
        CMapName::ExtRksjV,
        CMapName::GbEucH,
        CMapName::GbEucV,
        CMapName::GbkEucH,
        CMapName::GbkEucV,
        CMapName::Gbk2kH,
        CMapName::Gbk2kV,
        CMapName::GbkpEucH,
        CMapName::GbkpEucV,
        CMapName::GbpcEucH,
        CMapName::GbpcEucV,
        CMapName::H,
        CMapName::HKscsB5H,
        CMapName::HKscsB5V,
        CMapName::IdentityH,
        CMapName::IdentityV,
        CMapName::KscEucH,
        CMapName::KscEucV,
        CMapName::KscmsUhcH,
        CMapName::KscmsUhcHwH,
        CMapName::KscmsUhcHwV,
        CMapName::KscmsUhcV,
        CMapName::KscpcEucH,
        CMapName::UniCnsUcs2H,
        CMapName::UniCnsUcs2V,
        CMapName::UniCnsUtf16H,
        CMapName::UniCnsUtf16V,
        CMapName::UniGbUcs2H,
        CMapName::UniGbUcs2V,
        CMapName::UniGbUtf16H,
        CMapName::UniGbUtf16V,
        CMapName::UniJisUcs2H,
        CMapName::UniJisUcs2HwH,
        CMapName::UniJisUcs2HwV,
        CMapName::UniJisUcs2V,
        CMapName::UniJisUtf16H,
        CMapName::UniJisUtf16V,
        CMapName::UniKsUcs2H,
        CMapName::UniKsUcs2V,
        CMapName::UniKsUtf16H,
        CMapName::UniKsUtf16V,
        CMapName::V,
    ];

    #[test]
    fn all_65_embedded_cmaps_parse_and_resolve_cjk_mappings() {
        assert_eq!(ALL_NAMES.len(), CMAP_COUNT);
        for &name in ALL_NAMES {
            let raw = load_embedded(name).unwrap_or_else(|| panic!("missing CMap {name:?}"));
            let parsed = CMap::parse(raw, load_embedded)
                .unwrap_or_else(|| panic!("failed to parse CMap {name:?}"));
            assert!(
                !parsed.codespace_ranges().is_empty() || parsed.base().is_some(),
                "CMap {name:?} has neither codespace ranges nor base"
            );
        }

        // Verify representative CJK CID + UCS2 round-trips (Japan1, GB1, Korea1, CNS1).
        let unijis = CMap::parse(
            load_embedded(CMapName::UniJisUtf16H).unwrap(),
            load_embedded,
        )
        .unwrap();
        let japan_ucs2 = CMap::parse(
            load_embedded(CMapName::AdobeJapan1Ucs2).unwrap(),
            load_embedded,
        )
        .unwrap();
        // 'A' (U+0041) -> CID -> U+0041
        let cid_a = unijis.lookup_cid_code(0x0041, 2).unwrap();
        assert_eq!(
            japan_ucs2.lookup_bf_string(cid_a),
            Some(BfString::Char('A'))
        );
        // 'あ' (U+3042) -> CID -> 'あ'
        let cid_hira = unijis.lookup_cid_code(0x3042, 2).unwrap();
        assert_eq!(
            japan_ucs2.lookup_bf_string(cid_hira),
            Some(BfString::Char('あ'))
        );

        let gb_ucs2 = CMap::parse(
            load_embedded(CMapName::AdobeGb1Ucs2).unwrap(),
            load_embedded,
        )
        .unwrap();
        assert_eq!(gb_ucs2.lookup_bf_string(34), Some(BfString::Char('A')));
    }
}
