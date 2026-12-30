//! Integration tests for Wave C4a (wrapped PDF table row-label merging) and
//! Wave C4b (mathematical letter exponents with footnote and `10x` guards).
mod common;

use common::{build_minimal_text_pdf, TempStateDir};
use pleb::extract::pdf::extract_pdf_supervised;
use pleb::extract::structure::StructureOrigin;
use pleb::extract::{ExtractOptions, ExtractedDocument};
use std::path::Path;

fn page_pdf(streams: &[&str]) -> Vec<u8> {
    let fillers = streams
        .iter()
        .map(|s| "x".repeat(s.len()))
        .collect::<Vec<_>>();
    let mut bytes = build_minimal_text_pdf(&fillers.iter().map(String::as_str).collect::<Vec<_>>());
    let mut start = 0;
    for stream in streams {
        let prefix = b"stream\nBT ";
        let at = bytes[start..]
            .windows(prefix.len())
            .position(|w| w == prefix)
            .unwrap()
            + start
            + 7;
        let len = bytes[at..]
            .windows(10)
            .position(|w| w == b"\nendstream")
            .unwrap();
        bytes[at..at + len].fill(b' ');
        bytes[at..at + stream.len()].copy_from_slice(stream.as_bytes());
        start = at + len;
    }
    bytes
}

async fn extract(streams: &[&str]) -> ExtractedDocument {
    let dir = TempStateDir::new();
    let path = dir.write_file("wave3_layout.pdf", page_pdf(streams));
    extract_pdf_supervised(
        &std::fs::read(path).unwrap(),
        &ExtractOptions::default(),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap()
    .document
}

fn row_6(y: usize, vals: [&str; 6]) -> String {
    let xs = [54, 160, 250, 315, 405, 475];
    let mut out = String::new();
    for (x, v) in xs.into_iter().zip(vals) {
        out.push_str(&format!("BT /F1 9 Tf {x} {y} Td ({v}) Tj ET\n"));
    }
    out
}

#[tokio::test]
async fn rp2350_table_1688_merges_wrapped_row_labels_and_keeps_structure() {
    let mut stream = String::new();
    stream.push_str(&row_6(
        700,
        ["Power Supply", "Supplies", "Min", "Typ", "Max", "Units"],
    ));
    stream.push_str(
        "BT /F1 9 Tf 54 680 Td (IOVDD) Tj /F1 6 Tf 4 Ts (a) Tj 0 Ts ET\n\
         BT /F1 9 Tf 160 680 Td (Digital IO) Tj ET\n\
         BT /F1 9 Tf 250 680 Td (1.62) Tj ET\n\
         BT /F1 9 Tf 315 680 Td (1.8 / 3.3) Tj ET\n\
         BT /F1 9 Tf 405 680 Td (3.63) Tj ET\n\
         BT /F1 9 Tf 475 680 Td (V) Tj ET\n",
    );
    stream.push_str(&row_6(
        660,
        ["QSPI_IOVDD", "Digital IO", "1.62", "1.8 / 3.3", "3.63", "V"],
    ));
    stream.push_str("BT /F1 9 Tf 54 648 Td (\\(RP2350 only\\)) Tj /F1 6 Tf 4 Ts (a) Tj 0 Ts ET\n");
    stream.push_str(&row_6(
        628,
        ["QSPI_IOVDD", "Digital IO", "2.97", "3.3", "3.63", "V"],
    ));
    stream.push_str("BT /F1 9 Tf 54 616 Td (\\(RP2354 only\\)) Tj ET\n");
    stream.push_str("BT /F1 9 Tf 54 520 Td (Electrical and mechanical) Tj ET\n");
    stream.push_str("BT /F1 9 Tf 475 520 Td (1340) Tj ET\n");

    let doc = extract(&[&stream]).await;
    assert!(
        doc.content
            .contains("IOVDDa\tDigital IO\t1.62\t1.8 / 3.3\t3.63\tV"),
        "{}",
        doc.content
    );
    assert!(
        doc.content
            .contains("QSPI_IOVDD (RP2350 only)a\tDigital IO\t1.62\t1.8 / 3.3\t3.63\tV"),
        "{}",
        doc.content
    );
    assert!(
        doc.content
            .contains("QSPI_IOVDD (RP2354 only)\tDigital IO\t2.97\t3.3\t3.63\tV"),
        "{}",
        doc.content
    );
    assert!(!doc.content.contains("\na\nIOVDD"), "{}", doc.content);
    assert!(
        !doc.content.contains("\na\n(RP2350 only)"),
        "{}",
        doc.content
    );

    let index = doc
        .structure
        .as_ref()
        .unwrap_or_else(|| panic!("missing structure index: {}", doc.content));
    index.validate(&doc.content).unwrap();
    // `index.partial` is expectedly true because the 2-column footer line is withheld;
    // the 6-column Table 1688 itself must be complete and unpartial.
    assert_eq!(index.tables.len(), 1);
    let table = &index.tables[0];
    assert!(!table.partial, "{}", doc.content);
    assert_eq!(table.origin, StructureOrigin::InferredPdfLayout);
    assert_eq!((table.rows, table.columns), (4, 6));
    let cell_text = |r: usize, c: usize| {
        let cell = table
            .cells
            .iter()
            .find(|cell| cell.row == r && cell.column == c)
            .unwrap();
        &doc.content[cell.byte_start..cell.byte_end]
    };
    assert_eq!(cell_text(1, 0), "IOVDDa");
    assert_eq!(cell_text(2, 0), "QSPI_IOVDD (RP2350 only)a");
    assert_eq!(cell_text(2, 2), "1.62");
    assert_eq!(cell_text(3, 0), "QSPI_IOVDD (RP2354 only)");
    assert_eq!(cell_text(3, 2), "2.97");
}

#[tokio::test]
async fn wrapped_row_label_inverse_guards_do_not_merge_unrelated_lines() {
    let mut stream = String::new();
    stream.push_str(&row_6(
        700,
        ["Supply", "Desc", "Min", "Typ", "Max", "Units"],
    ));
    stream.push_str(&row_6(680, ["RailA", "Desc A", "1.0", "1.1", "1.2", "V"]));
    // Evenly spaced single-column row (12pt above, 12pt below).
    stream.push_str("BT /F1 9 Tf 54 668 Td (Analog) Tj ET\n");
    stream.push_str(&row_6(656, ["RailB", "Desc B", "2.0", "2.1", "2.2", "V"]));
    // Non-continuation value sitting under column 1.
    stream.push_str("BT /F1 9 Tf 160 644 Td (detail) Tj ET\n");
    stream.push_str(&row_6(624, ["RailC", "Desc C", "3.0", "3.1", "3.2", "V"]));
    // Footnote definition below the table at the left margin.
    stream.push_str("BT /F1 6 Tf 54 585 Td (a) Tj ET\n");
    stream.push_str("BT /F1 9 Tf 60 580 Td (If IOVDD < 2.5V, adjust registers.) Tj ET\n");

    let doc = extract(&[&stream]).await;
    assert!(!doc.content.contains("RailA Analog"), "{}", doc.content);
    assert!(!doc.content.contains("RailB detail"), "{}", doc.content);
    assert!(
        doc.content.contains("a\nIf IOVDD < 2.5V"),
        "{}",
        doc.content
    );
}

#[tokio::test]
async fn math_letter_exponents_format_cleanly_without_breaking_10x_or_footnotes() {
    let stream = concat!(
        "BT /F1 10 Tf 54 700 Td (States: 2) Tj /F1 7 Tf 4 Ts (n) Tj 0 Ts /F1 10 Tf ( and O\\(2) Tj /F1 7 Tf 4 Ts (n) Tj 0 Ts /F1 10 Tf (\\)) Tj ET\n",
        "BT /F1 10 Tf 54 680 Td (Decay: e) Tj /F1 7 Tf 4 Ts (-x) Tj 0 Ts /F1 10 Tf ( and 2) Tj /F1 7 Tf 4 Ts (-) Tj (n) Tj 0 Ts /F1 10 Tf ( and 10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf ( = 100) Tj ET\n",
        "BT /F1 10 Tf 54 660 Td (Speed: 10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf ( faster, 10) Tj /F1 7 Tf 4 Ts (x) Tj 0 Ts /F1 10 Tf (-bit, ref 2) Tj /F1 7 Tf 4 Ts (a) Tj 0 Ts /F1 10 Tf (, Table 12) Tj /F1 7 Tf 4 Ts (n) Tj 0 Ts ET\n",
        "BT /F1 10 Tf 54 640 Td (```) Tj 0 -12 Td (2) Tj /F1 7 Tf 4 Ts (n) Tj 0 Ts /F1 10 Tf 0 -12 Td (```) Tj ET\n",
    );
    let doc = extract(&[stream]).await;
    assert!(
        doc.content.contains("States: 2^n and O(2^n)"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("Decay: e^-x and 2^-n and 10^x = 100"),
        "{}",
        doc.content
    );
    assert!(
        doc.content
            .contains("Speed: 10x faster, 10x-bit, ref 2a, Table 12n"),
        "{}",
        doc.content
    );
    assert!(
        doc.content.contains("```\n2n\n\n```") && !doc.content.contains("2^n\n"),
        "{}",
        doc.content
    );
}

fn build_type0_tw_pdf(stream: &str) -> Vec<u8> {
    let cmap = concat!(
        "/CIDInit /ProcSet findresource begin\n",
        "12 dict begin\n",
        "begincmap\n",
        "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n",
        "/CMapName /Adobe-Identity-UCS def\n",
        "/CMapType 2 def\n",
        "1 begincodespacerange\n",
        "<0000> <FFFF>\n",
        "endcodespacerange\n",
        "5 beginbfchar\n",
        "<0003> <0020>\n",
        "<0008> <0025>\n",
        "<0010> <002D>\n",
        "<0011> <002E>\n",
        "<00B7> <2019>\n",
        "endbfchar\n",
        "3 beginbfrange\n",
        "<0013> <001C> <0030>\n",
        "<0024> <003D> <0041>\n",
        "<0044> <005D> <0061>\n",
        "endbfrange\n",
        "endcmap\n",
        "CMapName currentdict /CMap defineresource pop\n",
        "end\n",
        "end\n",
    );
    let widths = concat!(
        "[3 [274] 8 [818] 16 [400] 17 [217] 19 28 539 ",
        "36 [645] 37 [573] 42 [686] 44 [266] 54 [531] 55 [524] 57 [621] ",
        "68 [509] 69 [588] 70 [462] 71 [589] 72 [523] 73 [313] 74 [589] 75 [566] ",
        "76 77 242 79 [242] 81 [566] 82 [586] 83 [588] 85 [348] 86 [424] 87 [339] ",
        "88 [566] 89 [479] 90 [723] 92 [484] 183 [229]]",
    );
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R /F2 8 0 R >> >> /Contents 4 0 R >>".to_string(),
        format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        "<< /Type /Font /Subtype /Type0 /BaseFont /TestSegoe /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>".to_string(),
        format!("<< /Type /Font /Subtype /CIDFontType2 /BaseFont /TestSegoe /DW 1000 /W {widths} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>"),
        format!("<< /Length {} >>\nstream\n{cmap}endstream", cmap.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = Vec::from(&b"%PDF-1.4\n"[..]);
    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
    }
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[tokio::test]
async fn type0_tw_word_spacing_preserves_spaces_and_order_without_splitting_kerns() {
    let cid_hex = |s: &str| -> String {
        let mut out = String::from("<");
        for c in s.chars() {
            let code: u16 = match c {
                ' ' => 0x0003,
                '%' => 0x0008,
                '-' => 0x0010,
                '.' => 0x0011,
                '’' => 0x00B7,
                '0'..='9' => 0x0013 + (c as u16 - b'0' as u16),
                'A'..='Z' => 0x0024 + (c as u16 - b'A' as u16),
                'a'..='z' => 0x0044 + (c as u16 - b'a' as u16),
                other => panic!("unmapped test char {other:?}"),
            };
            out.push_str(&format!("{code:04X}"));
        }
        out.push('>');
        out
    };
    let tj_with_space_adj = |s: &str, adj: &str| -> String {
        let mut out = String::from("[");
        for c in s.chars() {
            out.push_str(&cid_hex(&c.to_string()));
            if c == ' ' {
                out.push(' ');
                out.push_str(adj);
                out.push(' ');
            }
        }
        out.push(']');
        out
    };
    let w_em = |c: char| -> f32 {
        let w = match c {
            ' ' => 274.0,
            '%' => 818.0,
            '-' => 400.0,
            '.' => 217.0,
            '’' => 229.0,
            '0'..='9' => 539.0,
            'A' => 645.0,
            'B' => 573.0,
            'G' => 686.0,
            'I' => 266.0,
            'S' => 531.0,
            'T' => 524.0,
            'V' => 621.0,
            'a' => 509.0,
            'b' => 588.0,
            'c' => 462.0,
            'd' => 589.0,
            'e' => 523.0,
            'f' => 313.0,
            'g' => 589.0,
            'h' => 566.0,
            'i' | 'j' | 'l' => 242.0,
            'n' => 566.0,
            'o' => 586.0,
            'p' => 588.0,
            'r' => 348.0,
            's' => 424.0,
            't' => 339.0,
            'u' => 566.0,
            'v' => 479.0,
            'w' => 723.0,
            'y' => 484.0,
            other => panic!("missing width for {other:?}"),
        };
        w / 1000.0
    };

    let line1 = tj_with_space_adj("1.06 scaling factor that applies to the", "64");
    let prefix = "The leverage ratio buffer will be set at 50% of a G";
    let line2 = tj_with_space_adj(prefix, "-103");
    let mut td_hyphen = 0.0f32;
    for c in prefix.chars() {
        td_hyphen += w_em(c) - 0.003;
        if c == ' ' {
            td_hyphen += 0.103;
        }
    }
    td_hyphen += 0.0034;

    let stream = format!(
        "BT /F1 1 Tf -0.001 Tc -0.064 Tw 8.04 0 0 8.04 59.4 720 Tm {line1} TJ ET\n\
         BT /F1 1 Tf -0.003 Tc 0.103 Tw 9.96 0 0 9.96 76.56 680 Tm {line2} TJ 0 Tc 0 Tw {td_hyphen:.4} 0 Td <0010> Tj 0.398 0 Td {} Tj ET\n\
         BT /F1 1 Tf 0 Tc 0.25 Tw 10 0 0 10 60 640 Tm [<0024> 80 <0039> -300 <0037> 80 <0052>] TJ ET\n\
         BT /F2 10 Tf 0 Tc 0 Tw 60 620 Td [(A) 80 (V) -300 (T) 80 (o)] TJ ET\n",
        cid_hex("SIB’s higher-loss absorbency"),
    );

    let dir = TempStateDir::new();
    let path = dir.write_file("bis_type0_tw.pdf", build_type0_tw_pdf(&stream));
    let doc = extract_pdf_supervised(
        &std::fs::read(path).unwrap(),
        &ExtractOptions::default(),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap()
    .document;
    assert!(
        doc.content
            .contains("1.06 scaling factor that applies to the"),
        "{}",
        doc.content
    );
    assert!(
        doc.content
            .contains("50% of a G-SIB’s higher-loss absorbency"),
        "{}",
        doc.content
    );
    assert!(doc.content.contains("\nAV To\n\nAV To"), "{}", doc.content);
}
