//! Archive and worker-boundary invariants. The fixtures are handwritten to
//! avoid validating the producer against a second copy of its own output.
use pleb::extract::structure::{
    CellRole, DocumentStructure, StructureOrigin, StructuredCell, StructuredTable, WordJoin,
    MAX_CELLS, MAX_HEADER_REFS, MAX_SLOTS,
};

const TEXT: &str = "前 | Étage | 値 |\n| β | 7 |\n| | 9 |";

fn cell(row: usize, column: usize, role: CellRole, quote: &str) -> StructuredCell {
    let start = TEXT.find(quote).unwrap();
    StructuredCell {
        row,
        column,
        row_span: 1,
        column_span: 1,
        role,
        byte_start: start,
        byte_end: start + quote.len(),
        header_indices: None,
        inferred_headers: Vec::new(),
    }
}

fn example() -> DocumentStructure {
    let mut cells = vec![
        cell(0, 0, CellRole::ColumnHeader, "Étage"),
        cell(0, 1, CellRole::ColumnHeader, "値"),
        cell(1, 0, CellRole::RowHeader, "β"),
        cell(1, 1, CellRole::Data, "7"),
        cell(2, 1, CellRole::Data, "9"),
    ];
    cells[2].row_span = 2;
    cells[3].header_indices = Some(vec![1, 2]);
    cells[4].header_indices = Some(vec![1, 2]);
    DocumentStructure {
        tables: vec![StructuredTable {
            origin: StructureOrigin::HtmlTable,
            page: None,
            byte_start: TEXT.find('|').unwrap(),
            byte_end: TEXT.len(),
            rows: 3,
            columns: 2,
            partial: false,
            cells,
        }],
        ..Default::default()
    }
}

#[test]
fn valid_sources_round_trip_and_keep_blank_distinct_from_missing() {
    let inherited = example();
    let mut sparse = inherited.clone();
    let table = &mut sparse.tables[0];
    table.cells[2].row_span = 1;
    table.cells[4].header_indices = Some(vec![1]);
    table.partial = true;
    sparse.partial = true;
    let mut blank = sparse.clone();
    let mut empty = cell(2, 0, CellRole::Data, "| | 9");
    empty.byte_start += 1;
    empty.byte_end = empty.byte_start;
    blank.tables[0].cells.insert(4, empty);
    blank.tables[0].partial = false;
    blank.partial = false;

    let mut encodings = std::collections::BTreeSet::new();
    let mut explicit_empty = blank.clone();
    explicit_empty.tables[0].cells[4].header_indices = Some(vec![]);
    for source in [inherited, sparse, blank, explicit_empty] {
        source.validate(TEXT).unwrap();
        let bytes = serde_json::to_vec(&source).unwrap();
        assert_eq!(
            serde_json::from_slice::<DocumentStructure>(&bytes).unwrap(),
            source
        );
        assert!(encodings.insert(bytes));
    }
}

#[test]
fn reject_untrusted_ranges_coordinates_and_semantic_references() {
    fn reject(edit: impl FnOnce(&mut StructuredTable)) {
        let mut source = example();
        edit(&mut source.tables[0]);
        assert!(source.validate(TEXT).is_err(), "{source:?}");
    }
    reject(|t| t.byte_start = 1); // mid-codepoint
    reject(|t| t.byte_start = t.cells[0].byte_start + 2);
    reject(|t| t.byte_end = usize::MAX);
    reject(|t| t.cells[1].byte_end -= 1);
    reject(|t| t.cells[2].byte_start = t.cells[1].byte_start);
    reject(|t| t.cells[3].byte_start = t.cells[3].byte_end + 1);
    reject(|t| t.cells[4].column = 0); // occupied by row span
    reject(|t| t.cells[0].column_span = 2);
    reject(|t| t.cells[3].row_span = 0);
    reject(|t| t.cells[4].column_span = usize::MAX);
    reject(|t| t.cells[0].row = usize::MAX);
    reject(|t| t.cells[3].inferred_headers = vec![1]); // explicit and inferred
    reject(|t| t.cells[1].inferred_headers = vec![0]); // header, not data
    for invalid in [vec![1, 1], vec![4], vec![3], vec![usize::MAX]] {
        reject(|t| {
            t.cells[3].header_indices = None;
            t.cells[3].inferred_headers = invalid;
        });
    }
    reject(|t| t.cells[3].header_indices = Some(vec![1, 1]));
    reject(|t| t.cells[3].header_indices = Some(vec![4])); // data target
    reject(|t| t.cells[0].header_indices = Some(vec![0])); // self
    reject(|t| t.cells[3].header_indices = Some(vec![usize::MAX]));
    reject(|t| t.page = Some(1));
    reject(|t| t.origin = StructureOrigin::InferredPdfLayout);
    let mut source = example();
    source.tables.push(source.tables[0].clone());
    assert!(source.validate(TEXT).is_err());
}

#[test]
fn pdf_layout_needs_a_real_page_and_cannot_assert_native_semantics() {
    let mut source = example();
    source.tables[0].origin = StructureOrigin::InferredPdfLayout;
    source.tables[0].page = Some(2);
    assert!(source.validate(TEXT).is_err());
    for c in &mut source.tables[0].cells {
        c.role = CellRole::Data;
        c.header_indices = None;
    }
    source.validate(TEXT).unwrap();
    source.tables[0].cells[0].header_indices = Some(vec![]);
    assert!(source.validate(TEXT).is_err());
    source.tables[0].cells[0].header_indices = None;
    source.tables[0].page = Some(0);
    assert!(source.validate(TEXT).is_err());
}

#[test]
fn geometry_and_reference_budgets_apply_across_tables() {
    // Each sparse table has just one origin but occupies half the slot budget.
    let mut doc = example();
    let mut t = doc.tables.pop().unwrap();
    t.columns = 128;
    t.rows = MAX_SLOTS / (2 * t.columns);
    t.cells.truncate(1);
    t.cells[0].row_span = t.rows;
    t.cells[0].column_span = t.columns;
    let mut second = t.clone();
    second.byte_start += TEXT.len();
    second.byte_end += TEXT.len();
    second.cells[0].byte_start += TEXT.len();
    second.cells[0].byte_end += TEXT.len();
    doc.tables = vec![t, second];
    let text = TEXT.repeat(2);
    doc.validate(&text).unwrap();
    doc.tables[1].rows += 1;
    doc.tables[1].cells[0].row_span += 1;
    assert!(doc.validate(&text).is_err());

    // A compact section with many source cells and independent references.
    let mut doc = example();
    let t = &mut doc.tables[0];
    t.columns = 64;
    t.rows = MAX_CELLS / t.columns;
    let mut empty = cell(0, 0, CellRole::Data, "|");
    empty.byte_end = empty.byte_start;
    t.cells = (0..MAX_CELLS)
        .map(|n| StructuredCell {
            row: n / 64,
            column: n % 64,
            role: if n < 4 {
                CellRole::Header
            } else {
                CellRole::Data
            },
            header_indices: if (4..4 + MAX_HEADER_REFS / 4).contains(&n) {
                Some(vec![0, 1, 2, 3])
            } else {
                None
            },
            ..empty.clone()
        })
        .collect();
    doc.validate(TEXT).unwrap();
    doc.tables[0].cells.last_mut().unwrap().header_indices = Some(vec![0]);
    assert!(doc.validate(TEXT).is_err());
    doc.tables[0].cells.last_mut().unwrap().header_indices = None;
    doc.tables[0]
        .cells
        .last_mut()
        .unwrap()
        .inferred_headers
        .push(0);
    assert!(doc.validate(TEXT).is_err());
    doc.tables[0]
        .cells
        .last_mut()
        .unwrap()
        .inferred_headers
        .clear();
    doc.validate(TEXT).unwrap();
    empty.row = doc.tables[0].rows;
    doc.tables[0].rows += 1;
    doc.tables[0].cells.push(empty);
    assert!(doc.validate(TEXT).is_err());
}

#[test]
fn unknown_schema_and_invalid_word_join_do_not_reinterpret_literal_bytes() {
    let mut doc = DocumentStructure::default();
    let source = "pré‐\nfixe";
    doc.word_joins.push(WordJoin {
        byte_start: 0,
        left_end: "pré".len(),
        right_start: "pré‐\n".len(),
        byte_end: source.len(),
    });
    doc.validate(source).unwrap();
    assert!(doc.validate("pré   \nfixe").is_err());
    assert!(doc.validate("préx  \nfixe").is_err());
    doc.word_joins.push(doc.word_joins[0]);
    assert!(doc.validate(source).is_err());
    doc.word_joins.clear();
    doc.schema_version += 1;
    assert!(doc.validate(source).is_err());

    let mut unknown = serde_json::to_value(example()).unwrap();
    unknown["tables"][0]["cells"][0]["origin"] = "other".into();
    assert!(serde_json::from_value::<DocumentStructure>(unknown).is_err());
}
