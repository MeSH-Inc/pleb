use crate::extract::structure::{
    CellRole, DocumentStructure, StructureOrigin, StructuredCell, StructuredTable, MAX_CELLS,
    MAX_COLUMNS, MAX_HEADER_REFS, MAX_TABLES,
};
use crate::extract::{extract_document, ExtractOptions, ExtractedDocument, ExtractionScope};
use std::fmt::Write;
use url::Url;

fn project(html: &str, options: &ExtractOptions) -> ExtractedDocument {
    extract_document(
        html,
        &Url::parse("https://source.example/report").unwrap(),
        Some("text/html"),
        options,
    )
    .unwrap()
}

fn structure(doc: &ExtractedDocument) -> &DocumentStructure {
    let trace = doc
        .structure
        .as_ref()
        .unwrap_or_else(|| panic!("no trace for {:?}", doc.content));
    trace.validate(&doc.content).unwrap();
    trace
}

fn cell(table: &StructuredTable, row: usize, col: usize) -> Option<&StructuredCell> {
    table.cells.iter().find(|c| c.row == row && c.column == col)
}

fn quote<'a>(doc: &'a ExtractedDocument, table: &StructuredTable, r: usize, c: usize) -> &'a str {
    let cell = cell(table, r, c).unwrap();
    &doc.content[cell.byte_start..cell.byte_end]
}

const REPORT: &str = "<html><head><title>旅程 • 2026</title></head><body><main>\
    <p>Prior text with €14 and €14.</p>\
    <table><caption>Fares</caption><thead>\
    <tr><th scope=col rowspan=2 id=route>Route</th><th id=zone colspan=2>Region</th></tr>\
    <tr><th scope=col id=n>North</th><th scope=col id=s>South</th></tr></thead>\
    <tbody><tr><th scope=row id=bus rowspan=2>Bus</th><td headers='bus zone n'>€14</td>\
    <td headers='bus zone s'></td></tr><tr><td>€14</td><td>€19</td></tr></tbody></table>\
    <p>Afterward €14.</p></main></body></html>";

#[test]
fn original_headers_spans_and_blanks_bind_to_real_utf8_quotes() {
    for scope in [
        ExtractionScope::Clean,
        ExtractionScope::Full,
        ExtractionScope::Article,
    ] {
        let doc = project(
            REPORT,
            &ExtractOptions {
                scope,
                ..Default::default()
            },
        );
        let trace = structure(&doc);
        assert!(!trace.partial, "{trace:?} {:?}", doc.content);
        assert_eq!(trace.tables.len(), 1);
        let table = &trace.tables[0];
        assert_eq!(table.origin, StructureOrigin::HtmlTable);
        assert_eq!(table.page, None);
        assert!(!table.partial);
        assert_eq!((table.rows, table.columns, table.cells.len()), (4, 3, 9));
        let block = &doc.content[table.byte_start..table.byte_end];
        assert!(
            block.starts_with("| Route") && block.ends_with("€19 |"),
            "{block:?}"
        );
        assert_eq!(table.cells[0].role, CellRole::ColumnHeader);
        assert_eq!(table.cells[0].row_span, 2);
        assert_eq!(table.cells[1].role, CellRole::Header);
        assert_eq!(table.cells[1].column_span, 2);
        assert_eq!(table.cells[4].role, CellRole::RowHeader);
        assert_eq!(table.cells[4].row_span, 2);
        assert_eq!(table.cells[5].header_indices, Some(vec![4, 1, 2]));
        assert_eq!(table.cells[6].header_indices, Some(vec![4, 1, 3]));
        assert!(cell(table, 1, 0).is_none());
        assert!(cell(table, 0, 2).is_none());
        assert!(cell(table, 3, 0).is_none());
        assert_eq!(quote(&doc, table, 2, 0), "Bus");
        assert_eq!(quote(&doc, table, 2, 1), "€14");
        assert_eq!(quote(&doc, table, 2, 2), "");
        assert_eq!(quote(&doc, table, 3, 1), "€14");
        assert_eq!(quote(&doc, table, 3, 2), "€19");
        assert!(table.cells[5].byte_end < table.cells[7].byte_start);
    }
}

#[test]
fn compacted_empty_columns_and_ragged_rows_do_not_fabricate_cells() {
    let html = "<main><table><tr><th>A</th><th></th><th>C</th><th></th></tr>\
        <tr><td>11</td><td> </td><td>13</td><td>&nbsp;</td></tr></table>\
        <table><tr><th>City</th><th>Low</th><th>High</th></tr>\
        <tr><td>Oslo</td><td>4</td></tr></table></main>";
    let doc = project(html, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(trace.partial);
    assert_eq!(trace.tables.len(), 2, "{trace:?} {:?}", doc.content);
    let complete = &trace.tables[0];
    assert!(!complete.partial);
    assert_eq!(complete.columns, 4);
    assert_eq!(complete.cells.len(), 8);
    assert!(doc.content.contains("| 11 | 13 |"));
    assert_eq!(quote(&doc, complete, 1, 1), "");
    assert_eq!(quote(&doc, complete, 1, 2), "13");
    assert_eq!(quote(&doc, complete, 1, 3), "");
    let short = &trace.tables[1];
    assert!(short.partial);
    assert_eq!(short.columns, 3);
    assert_eq!(quote(&doc, short, 1, 1), "4");
    assert!(cell(short, 1, 2).is_none());
}

#[test]
fn genuine_aria_grid_does_not_borrow_roles_from_visual_styling() {
    let page = "<main><div role=grid aria-colcount=2 aria-rowcount=2>\
        <div role=rowgroup><div role=row aria-rowindex=1>\
        <div role=columnheader>Place</div><div role=columnheader>Rooms</div></div></div>\
        <div role=row aria-rowindex=2><div role=rowheader>京都</div>\
        <div role=gridcell aria-colindex=2>12</div></div></div></main>";
    let doc = project(page, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(!trace.partial, "{trace:?} {:?}", doc.content);
    let grid = &trace.tables[0];
    assert_eq!(grid.origin, StructureOrigin::AriaTable);
    assert_eq!(
        grid.cells.iter().map(|c| c.role).collect::<Vec<_>>(),
        vec![
            CellRole::ColumnHeader,
            CellRole::ColumnHeader,
            CellRole::RowHeader,
            CellRole::Data,
        ]
    );
    assert_eq!(quote(&doc, grid, 1, 0), "京都");
    assert_eq!(quote(&doc, grid, 1, 1), "12");
    for unsupported in [
        page.replace("aria-rowindex=2", "aria-rowindex=5"),
        page.replace("aria-colcount=2", "aria-colcount=4"),
        page.replace("aria-colindex=2", "aria-colindex=4"),
        page.replace("aria-colindex=2", "aria-colspan=2"),
    ] {
        let doc = project(&unsupported, &ExtractOptions::default());
        let trace = structure(&doc);
        assert!(trace.partial && trace.tables.is_empty());
        assert!(doc.content.contains("京都") && doc.content.contains("12"));
    }
}

#[test]
fn repeated_values_and_duplicate_tables_keep_distinct_ranges_across_projections() {
    let html = format!(
        "<title>Costs</title><main><h2>Outbound</h2>{0}<h2>Inbound</h2>{0}</main>",
        "<table><tr><th>Route</th><th>Fare</th></tr><tr><td>Town</td><td>€14</td></tr></table>"
    );
    let baseline = project(&html, &ExtractOptions::default());
    let original = structure(&baseline);
    assert_eq!(original.tables.len(), 2);
    assert!(original.tables[0].byte_end < original.tables[1].byte_start);
    for options in [
        ExtractOptions {
            find: Some("Town".into()),
            ..Default::default()
        },
        ExtractOptions {
            focus: Some("Inbound".into()),
            ..Default::default()
        },
        ExtractOptions {
            sections: vec!["Outbound".into()],
            ..Default::default()
        },
        ExtractOptions {
            max_bytes: Some(50),
            ..Default::default()
        },
        ExtractOptions {
            offset: 5,
            ..Default::default()
        },
    ] {
        let projected = project(&html, &options);
        assert_eq!(projected.structure.as_ref(), Some(original));
        assert_eq!(
            projected.projected_text_sha256,
            baseline.projected_text_sha256
        );
    }
}

#[test]
fn invisible_or_nested_cells_never_become_synthetic_blanks() {
    for middle in [
        "<td hidden>secret</td>",
        "<td><span hidden>secret</span></td>",
        "<td><table><tr><td>inner</td></tr></table></td>",
    ] {
        let html = format!(
            "<main><table><tr><th>Place</th><th>Low</th><th>High</th></tr>\
            <tr><td>York</td>{middle}<td>96</td></tr></table></main>"
        );
        let doc = project(&html, &ExtractOptions::default());
        let trace = structure(&doc);
        assert!(
            trace.partial && trace.tables.is_empty(),
            "{trace:?} {:?}",
            doc.content
        );
        assert!(doc.content.contains("York") && doc.content.contains("96"));
        assert!(!doc.content.contains("secret"));
    }
}

#[test]
fn only_declared_unambiguous_headers_can_be_referenced() {
    let html = "<main><table><tr><th id=duplicate>A</th><th id=duplicate>B</th><th id=c>C</th></tr>\
        <tr><td id=data>11</td><td>12</td><td headers='duplicate data other c c'>13</td></tr></table>\
        <table><tr><th id=other>Elsewhere</th></tr><tr><td>22</td></tr></table></main>";
    let doc = project(html, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(trace.partial && trace.tables[0].partial);
    assert_eq!(trace.tables[0].cells[5].header_indices, Some(vec![2]));
    assert!(trace.tables[0].cells[4].header_indices.is_none());

    let repeated = format!(
        "<table><tr><th id=h>Label</th></tr>\
        <tr><td headers='{}'>Test</td></tr></table>",
        "h ".repeat(MAX_HEADER_REFS + 1)
    );
    let doc = project(&repeated, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(trace.partial && trace.tables[0].partial);
    assert_eq!(trace.tables[0].cells[1].header_indices, Some(vec![0]));
}

#[test]
fn pure_data_tables_do_not_gain_invented_gfm_headers() {
    let html = "<main><table><tr><td>Unit</td><td>12</td></tr>\
        <tr><td>Pair</td><td>24</td></tr></table></main>";
    for scope in [ExtractionScope::Clean, ExtractionScope::Full] {
        let doc = project(
            html,
            &ExtractOptions {
                scope,
                ..Default::default()
            },
        );
        let trace = structure(&doc);
        assert!(!trace.partial);
        let table = &trace.tables[0];
        assert_eq!((table.rows, table.columns, table.cells.len()), (2, 2, 4));
        assert!(table.cells.iter().all(|c| c.role == CellRole::Data));
        assert_eq!(quote(&doc, table, 0, 0), "Unit");
        assert_eq!(quote(&doc, table, 1, 1), "24");
    }
}

#[test]
fn maximum_supported_spans_stay_sparse_and_bounds_apply_before_structure_allocation() {
    let mut html = String::from("<main><table><tr>");
    for i in 0..7 {
        write!(html, "<th rowspan=32 colspan=32>Group {i}</th>").unwrap();
    }
    html.push_str("<td>record 0</td></tr>");
    for row in 1..32 {
        write!(html, "<tr><td>record {row}</td></tr>").unwrap();
    }
    html.push_str("</table></main>");
    let doc = project(&html, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(!trace.partial);
    let table = &trace.tables[0];
    assert_eq!(table.columns, 225);
    assert_eq!(table.cells.len(), 39);
    assert_eq!(table.cells[0].row_span, 32);
    assert_eq!(table.cells[0].column_span, 32);
    assert_eq!(quote(&doc, table, 31, 224), "record 31");
    assert!(cell(table, 31, 223).is_none());

    let too_wide = format!(
        "<table><tr>{}</tr></table>",
        "<th>wide</th>".repeat(MAX_COLUMNS + 1)
    );
    let too_many = format!(
        "<table>{}</table>",
        "<tr><td>x</td><td>y</td></tr>".repeat(MAX_CELLS / 2 + 1)
    );
    let too_sparse = format!(
        "<table><tr>{}</tr>{}</table>",
        "<th>head</th>".repeat(MAX_COLUMNS),
        "<tr><td>body</td></tr>".repeat(256)
    );
    for unsupported in [too_wide, too_many, too_sparse] {
        let doc = project(&unsupported, &ExtractOptions::default());
        let trace = structure(&doc);
        assert!(trace.partial && trace.tables.is_empty());
        assert!(!doc.content.is_empty());
    }
    let repeated = "<table><tr><th>One</th><th>Two</th></tr><tr><td>1</td><td>2</td></tr></table>"
        .repeat(MAX_TABLES + 1);
    let doc = project(&repeated, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(trace.partial);
    assert_eq!(trace.tables.len(), MAX_TABLES);
}

#[test]
fn revealed_table_offsets_follow_nested_headings_and_deduplication() {
    use crate::extract::{merge_revealed_panels, RevealedPanelKind, RevealedPanelSnapshot};
    let panel = |label: &str| RevealedPanelSnapshot {
        kind: RevealedPanelKind::Tab,
        label: label.to_string(),
        section_heading: Some("Costs".to_string()),
        heading_level: 3,
        html: format!(
            "<h2>Origin {label}</h2><table><tr><th>Code</th><th>Price</th></tr>\
            <tr><td>€14</td><td>€14</td></tr></table>"
        ),
    };
    let options = ExtractOptions::default();
    for mut doc in [ExtractedDocument::default(), project(REPORT, &options)] {
        let before = doc.structure.as_ref().map_or(0, |s| s.tables.len());
        merge_revealed_panels(
            &mut doc,
            &[panel("日本"), panel("日本"), panel("France")],
            false,
            &Url::parse("https://source.example/report").unwrap(),
            &options,
        );
        let trace = structure(&doc);
        assert_eq!(
            trace.tables.len(),
            before + 2,
            "{trace:?} {:?}",
            doc.content
        );
        assert!(!trace.partial);
        for (i, label) in ["日本", "France"].into_iter().enumerate() {
            let table = &trace.tables[before + i];
            assert!(doc.content[..table.byte_start].ends_with(&format!("#### Origin {label}\n\n")));
            assert_eq!(quote(&doc, table, 1, 1), "€14");
            assert!(table.cells[2].byte_end < table.cells[3].byte_start);
        }
    }
}

#[test]
fn ambiguous_spans_and_virtualized_rows_cannot_create_header_assignments() {
    for html in [
        "<table><tr><th colspan='2oops'>Bad</th><th>Head</th></tr><tr><td>A</td><td>B</td></tr></table>",
        "<table><thead><tr><th rowspan=2>Head</th><th>Value</th></tr></thead><tbody><tr><td>5</td></tr></tbody></table>",
        "<table><tr><th>Head</th><th>Value</th></tr><tr aria-rowindex=400><td>A</td><td>5</td></tr></table>",
        "<table><tr><th>Place</th><th>Value</th></tr><tr><td>Town</td><td aria-label='Twelve'></td></tr></table>",
    ] {
        let doc = project(html, &ExtractOptions::default());
        let trace = structure(&doc);
        assert!(trace.partial && trace.tables.is_empty(), "{trace:?} {:?}", doc.content);
    }
}

#[test]
fn hidden_aria_cells_with_equal_widths_do_not_shift_the_visible_headers() {
    let html = "<main><div role=grid><div role=row><div role=columnheader>Item</div>\
        <div role=columnheader>Low</div><div role=columnheader aria-hidden=true>High</div></div>\
        <div role=row><div role=cell>Bus</div><div role=cell aria-hidden=true>11</div>\
        <div role=cell>99</div></div></div></main>";
    let doc = project(html, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(trace.partial && trace.tables.is_empty(), "{trace:?}");
    assert!(doc.content.contains("Bus") && doc.content.contains("99"));
    assert!(!doc.content.contains("High") && !doc.content.contains("11"));
    let visible = html.replace(" aria-hidden=true", "");
    let doc = project(&visible, &ExtractOptions::default());
    let trace = structure(&doc);
    assert!(!trace.partial);
    assert_eq!(quote(&doc, &trace.tables[0], 1, 2), "99");
    for unsupported in [
        visible.replace("role=grid", "role=treegrid"),
        visible.replace("role=grid", "role=grid aria-owns='extra-row'"),
        visible.replace("role=cell", "role='cell columnheader'"),
    ] {
        let doc = project(&unsupported, &ExtractOptions::default());
        let trace = structure(&doc);
        assert!(trace.partial && trace.tables.is_empty(), "{trace:?}");
    }
}

#[test]
fn malformed_existing_dimensions_do_not_overflow_during_panel_merge() {
    use crate::extract::{merge_revealed_panels, RevealedPanelKind, RevealedPanelSnapshot};
    let options = ExtractOptions::default();
    let mut doc = project(REPORT, &options);
    doc.structure.as_mut().unwrap().tables[0].columns = usize::MAX;
    merge_revealed_panels(
        &mut doc,
        &[RevealedPanelSnapshot {
            kind: RevealedPanelKind::Tab,
            label: "Details".into(),
            heading_level: 3,
            section_heading: None,
            html: "<table><tr><th>Currency</th><th>Value</th></tr><tr><td>EUR</td><td>22</td></tr></table>".into(),
        }],
        false,
        &Url::parse("https://source.example/report").unwrap(),
        &options,
    );
    let trace = structure(&doc);
    assert!(trace.partial && trace.tables.is_empty());
    assert!(doc.content.contains("EUR"));
}

#[test]
fn structural_omissions_keep_only_the_verified_table_number_prefix() {
    let table = |label: &str, cell: &str| {
        format!("<table><tr><th>Item</th><th>Qty</th></tr><tr><td>{label}</td>{cell}</tr></table>")
    };
    let first = table("Paper", "<td>12</td>");
    let last = table("Pencils", "<td>12</td>");
    for invalid in [
        "<td aria-colindex=8>12</td>",
        "<td><span hidden>12</span></td>",
    ] {
        let middle = table("Ink", invalid);
        for (prefix, count) in [("", 0), (first.as_str(), 1)] {
            let doc = project(
                &format!("<main>{prefix}{middle}{last}</main>"),
                &ExtractOptions::default(),
            );
            let trace = structure(&doc);
            assert!(trace.partial);
            assert_eq!(trace.tables.len(), count, "{trace:?}");
            if count == 1 {
                assert_eq!(quote(&doc, &trace.tables[0], 1, 0), "Paper");
            }
            assert!(doc.content.contains("Pencils"));
        }
    }
}
