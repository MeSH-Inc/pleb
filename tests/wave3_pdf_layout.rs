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
