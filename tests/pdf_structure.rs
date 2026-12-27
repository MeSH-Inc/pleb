//! Independent positioned-text fixtures. Expected rows come from the coordinates
//! below, never from re-parsing the worker's rendered Markdown.
mod common;

use common::{build_minimal_text_pdf, TempStateDir};
use pleb::extract::pdf::extract_pdf_supervised;
use pleb::extract::structure::{CellRole, StructureOrigin, MAX_TABLES};
use pleb::extract::{ExtractOptions, ExtractedDocument, OutputFormat};
use std::path::Path;

fn page_pdf(streams: &[&str]) -> Vec<u8> {
    // Keep common's valid xref and object lengths by replacing whole streams
    // with positioned instructions and a little trailing PDF whitespace.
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

async fn extract(streams: &[&str], options: ExtractOptions) -> ExtractedDocument {
    let dir = TempStateDir::new();
    let path = dir.write_file("layout.pdf", page_pdf(streams));
    extract_pdf_supervised(
        &std::fs::read(path).unwrap(),
        &options,
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap()
    .document
}

fn line(x: usize, y: usize, text: &str) -> String {
    format!("BT /F1 11 Tf {x} {y} Td ({text}) Tj ET\n")
}

fn grid(rows: &[[&str; 3]]) -> String {
    let mut stream = String::new();
    for (r, row) in rows.iter().enumerate() {
        for (x, text) in [54, 220, 380].into_iter().zip(row) {
            stream.push_str(&line(x, 720 - r * 22, text));
        }
    }
    stream
}

const ENGINE_ROWS: [[&str; 3]; 3] = [
    ["Engine", "Latency", "Throughput"],
    ["Turbo-A", "14 ms", "920 MB/s"],
    ["Turbo-B", "29 ms", "410 MB/s"],
];

#[tokio::test]
async fn pdf_grid_quotes_the_positioned_cell_even_if_other_values_are_identical() {
    for swapped in [false, true] {
        let mut rows = ENGINE_ROWS;
        if swapped {
            rows[1][1] = "29 ms";
            rows[2][1] = "14 ms";
        }
        let mut input = rows;
        input[0][0] = r"Engin\351";
        rows[0][0] = "Enginé";
        input[1][0] = "Turbo-B";
        rows[1][0] = "Turbo-B";
        let stream = grid(&input);
        let doc = extract(
            &[&line(54, 720, "Preface"), &stream],
            ExtractOptions::default(),
        )
        .await;
        let index = doc
            .structure
            .as_ref()
            .unwrap_or_else(|| panic!("missing index for {:?}", doc.content));
        index.validate(&doc.content).unwrap();
        assert!(!index.partial);
        assert_eq!(index.tables.len(), 1);
        let table = &index.tables[0];
        assert_eq!(table.origin, StructureOrigin::InferredPdfLayout);
        assert_eq!(table.page, Some(2));
        assert_eq!((table.rows, table.columns, table.partial), (3, 3, false));
        assert_eq!(table.cells.len(), 9);
        for (i, cell) in table.cells.iter().enumerate() {
            assert_eq!((cell.row, cell.column), (i / 3, i % 3));
            assert_eq!((cell.row_span, cell.column_span), (1, 1));
            assert_eq!(cell.role, CellRole::Data);
            assert!(cell.header_indices.is_empty());
            assert_eq!(
                &doc.content[cell.byte_start..cell.byte_end],
                rows[cell.row][cell.column]
            );
        }
    }
}

#[tokio::test]
async fn pdf_geometry_preserves_pre_selection_offsets_only_in_markdown() {
    let grid = grid(&ENGINE_ROWS);
    let complete = extract(&[&grid], ExtractOptions::default()).await;
    let index = complete.structure.as_ref().expect("aligned rows");
    index.validate(&complete.content).unwrap();
    assert_eq!(index.tables[0].cells.len(), 9);
    let cut = extract(
        &[&grid],
        ExtractOptions {
            max_bytes: Some(40),
            ..Default::default()
        },
    )
    .await;
    assert!(cut.truncated);
    assert_eq!(cut.structure, complete.structure);
    for format in [OutputFormat::Text, OutputFormat::Html] {
        let plain = extract(
            &[&grid],
            ExtractOptions {
                format,
                ..Default::default()
            },
        )
        .await;
        assert!(plain.structure.is_none());
    }
}

#[tokio::test]
async fn pdf_prose_two_rows_and_code_do_not_declare_tables() {
    let prose = line(
        54,
        720,
        "A text paragraph with columns of prose, not a grid.",
    );
    let two = grid(&ENGINE_ROWS[..2]);
    let fenced = format!(
        "{}{}{}",
        line(54, 754, "~~~"),
        grid(&ENGINE_ROWS),
        line(54, 650, "~~~")
    );
    let rotated = "BT /F1 11 Tf 0 1 -1 0 80 500 Tm (Rotated label) Tj ET".to_owned();
    for (stream, partial) in [
        (prose, false),
        (two, true),
        (fenced, false),
        (rotated, true),
    ] {
        let doc = extract(&[&stream], ExtractOptions::default()).await;
        assert_eq!(
            doc.structure.as_ref().unwrap().partial,
            partial,
            "{}",
            doc.content
        );
        assert!(
            !doc.is_source_incomplete(),
            "withheld geometry must not make the text incomplete"
        );
        assert!(
            doc.structure.is_none_or(|index| index.tables.is_empty()),
            "{}",
            doc.content
        );
    }
}

#[tokio::test]
async fn pdf_retrieval_wraps_leave_inline_compounds_and_projected_bytes_unchanged() {
    let stream = [
        line(54, 720, "The deterministic algo-"),
        line(54, 704, "rithm validates every specifi-"),
        line(54, 688, "cation rule for end-to-end integrity."),
        line(54, 655, "A cost-"),
        line(54, 641, "effective approach."),
        line(54, 609, "~~~"),
        line(54, 595, "code algo-"),
        line(54, 581, "rithm"),
        line(54, 567, "~~~"),
    ]
    .concat();
    let doc = extract(&[&stream], ExtractOptions::default()).await;
    let index = doc
        .structure
        .as_ref()
        .unwrap_or_else(|| panic!("missing joins for {:?}", doc.content));
    index.validate(&doc.content).unwrap();
    assert_eq!(doc.content, "## Page 1\n\nThe deterministic algo-\n\nrithm validates every specifi-\n\ncation rule for end-to-end integrity.\n\nA cost-effective approach.\n\n~~~\ncode algo-\nrithm\n~~~");
    assert_eq!(index.word_joins.len(), 2);
    for (joined, (left, right)) in index
        .word_joins
        .iter()
        .zip([("algo", "rithm"), ("specifi", "cation")])
    {
        assert_eq!(&doc.content[joined.byte_start..joined.left_end], left);
        assert_eq!(&doc.content[joined.right_start..joined.byte_end], right);
        assert_eq!(&doc.content[joined.left_end..joined.right_start], "-\n\n");
    }
}

#[tokio::test]
async fn pdf_index_caps_tables_without_clipping_the_document() {
    let stream = grid(&ENGINE_ROWS);
    let doc = extract(
        &vec![stream.as_str(); MAX_TABLES + 1],
        ExtractOptions::default(),
    )
    .await;
    let index = doc.structure.as_ref().expect("bounded structure");
    index.validate(&doc.content).unwrap();
    assert!(index.partial);
    assert_eq!(index.tables.len(), MAX_TABLES);
    assert!(!doc.truncated);
    assert!(doc.content.contains(&format!("## Page {}", MAX_TABLES + 1)));
}

#[tokio::test]
async fn pdf_geometry_stays_aligned_under_demoted_headings_and_markdown_escapes() {
    let mut rows = ENGINE_ROWS;
    rows[1][0] = "[Model A][spec]";
    let page = format!("BT /F1 22 Tf 54 755 Td (Review) Tj ET\n{}", grid(&rows));
    let doc = extract(&[&page], ExtractOptions::default()).await;
    let index = doc.structure.as_ref().unwrap();
    index.validate(&doc.content).unwrap();
    assert!(doc.content.contains("###"), "{}", doc.content);
    let row = &index.tables[0].cells[3..6];
    let quote = |i: usize| &doc.content[row[i].byte_start..row[i].byte_end];
    assert_eq!(quote(0), r"\[Model A\][spec]");
    assert_eq!(quote(1), "14 ms");
    assert_eq!(quote(2), "920 MB/s");
}

#[tokio::test]
async fn pdf_retrieval_index_stops_before_the_word_join_cap_can_grow_metadata() {
    use pleb::extract::structure::MAX_WORD_JOINS;
    let mut stream = String::new();
    for n in 0..18 {
        stream.push_str(&line(54, 680 - 32 * n, "A deterministic algo-"));
        stream.push_str(&line(54, 664 - 32 * n, "rithm remains."));
    }
    let doc = extract(&vec![stream.as_str(); 65], ExtractOptions::default()).await;
    let index = doc.structure.as_ref().unwrap();
    index.validate(&doc.content).unwrap();
    assert!(index.partial);
    assert_eq!(index.word_joins.len(), MAX_WORD_JOINS);
    assert!(doc.content.contains("## Page 65"));
    assert!(!doc.truncated);
}

#[tokio::test]
async fn pdf_rows_are_all_or_nothing_at_the_cell_budget() {
    use pleb::extract::structure::MAX_CELLS;
    let data = ENGINE_ROWS.repeat(8);
    let page = grid(&data);
    let large_capacity = MAX_CELLS / (data.len() * 3);
    let small = [
        grid(&ENGINE_ROWS),
        line(54, 500, "A deterministic algo-"),
        line(54, 484, "rithm remains."),
    ]
    .concat();
    let mut pages = vec![page.as_str(); large_capacity + 1];
    // There is capacity for this smaller final grid. It still must not take
    // the ordinal already occupied by the first withheld large grid.
    assert!(MAX_CELLS % (data.len() * 3) >= 9);
    pages.push(&small);
    let doc = extract(&pages, ExtractOptions::default()).await;
    let index = doc.structure.as_ref().unwrap();
    index.validate(&doc.content).unwrap();
    assert!(index.partial);
    assert_eq!(index.tables.len(), large_capacity);
    assert_eq!(index.word_joins.len(), 1);
    let join = &index.word_joins[0];
    assert_eq!(
        &doc.content[join.byte_start..join.byte_end],
        "algo-\n\nrithm"
    );
    assert!(index
        .tables
        .iter()
        .all(|table| !table.partial && table.cells.len() == data.len() * 3));
    assert!(!doc.truncated);
}

#[tokio::test]
async fn relative_positioning_and_reverse_paint_order_preserve_visual_row_bindings() {
    // This producer advances down each column before painting the next one,
    // moving from right to left. Each TJ array is split into multiple runs.
    let mut columns = String::new();
    for (col, x) in [(2, 380), (1, 220), (0, 54)] {
        columns.push_str(&format!("BT /F1 11 Tf {x} 720 Td "));
        for (i, row) in ENGINE_ROWS.iter().enumerate() {
            if i > 0 {
                columns.push_str("0 -22 Td ");
            }
            let (a, b) = row[col].split_at(2);
            columns.push_str(&format!("[({a}) 0 ({b})] TJ "));
        }
        columns.push_str("ET\n");
    }
    let expected = extract(&[&grid(&ENGINE_ROWS)], ExtractOptions::default()).await;
    let reverse = extract(&[&columns], ExtractOptions::default()).await;
    assert_eq!(reverse.content, expected.content);
    assert_eq!(reverse.structure, expected.structure);
    let table = &reverse.structure.as_ref().unwrap().tables[0];
    for cell in &table.cells {
        assert_eq!(
            &reverse.content[cell.byte_start..cell.byte_end],
            ENGINE_ROWS[cell.row][cell.column]
        );
    }
}

#[tokio::test]
async fn joined_spelling_requires_a_physical_wrap_even_when_markdown_is_identical() {
    let wrapped = [
        line(54, 500, "A deterministic algo-"),
        line(54, 487, "rithm remains."),
    ]
    .concat();
    let inline = line(54, 500, "A deterministic algo-rithm remains.");
    let first = extract(&[&wrapped], ExtractOptions::default()).await;
    let second = extract(&[&inline], ExtractOptions::default()).await;
    assert_eq!(first.content, second.content);
    assert_eq!(first.structure.unwrap().word_joins.len(), 1);
    assert!(second.structure.unwrap().word_joins.is_empty());
}

#[tokio::test]
async fn unsupported_geometry_does_not_invalidate_literal_absence() {
    let ambiguous = grid(&ENGINE_ROWS[..2]);
    let doc = extract(
        &[&ambiguous],
        ExtractOptions {
            find: Some("absent-phrase".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(doc.structure.unwrap().partial);
    let result = doc.find_result.unwrap();
    assert!(result.complete && result.certified_absent);
}

#[tokio::test]
async fn ambiguous_columns_do_not_consume_a_known_grid_ordinal() {
    let two_rows = grid(&ENGINE_ROWS[..2]);
    let mut two_columns = String::new();
    for (r, row) in ENGINE_ROWS.iter().enumerate() {
        two_columns.push_str(&line(54, 720 - r * 22, row[0]));
        two_columns.push_str(&line(220, 720 - r * 22, row[1]));
    }
    let complete = grid(&ENGINE_ROWS);
    let doc = extract(
        &[&two_rows, &two_columns, &complete],
        ExtractOptions::default(),
    )
    .await;
    let index = doc.structure.as_ref().unwrap();
    assert!(index.partial);
    assert_eq!(index.tables.len(), 1);
    assert_eq!(index.tables[0].page, Some(3));
    index.validate(&doc.content).unwrap();
}
