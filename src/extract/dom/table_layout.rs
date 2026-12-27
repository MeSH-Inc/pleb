//! HTML and accepted ARIA tables share this sparse original-cell layout.
//! Cell coordinates are zero-based. A span names a rectangle rooted at the
//! source cell. No synthetic source cell is created for a covered position.

use super::{NodeRef, RawCell, TableRows};
use std::cell::Cell;

pub(in crate::extract) const MAX_TABLE_CELLS: usize = 262_144;
pub(in crate::extract) const MAX_TABLE_BYTES: usize = 4 * 1024 * 1024;
pub(in crate::extract) const MAX_TABLE_WORK: usize = 1_048_576;
const NOTICE: &str = "\n\n[... table content omitted at expansion limit]\n\n";

/// Shared by all table and nested-cell renders in one document. Charge a
/// rectangle before scheduling any of its work and formatting before writing.
pub(in crate::extract) struct TableBudget {
    cells: Cell<usize>,
    work: Cell<usize>,
    bytes: Cell<usize>,
    clipped: Cell<bool>,
    marker: Cell<bool>,
}

impl Default for TableBudget {
    fn default() -> Self {
        Self {
            cells: Cell::new(MAX_TABLE_CELLS),
            work: Cell::new(MAX_TABLE_WORK),
            bytes: Cell::new(MAX_TABLE_BYTES - NOTICE.len()),
            clipped: Cell::new(false),
            marker: Cell::new(false),
        }
    }
}

impl TableBudget {
    fn charge(&self, remaining: &Cell<usize>, cost: usize) -> bool {
        let Some(left) = remaining.get().checked_sub(cost) else {
            self.clipped.set(true);
            return false;
        };
        remaining.set(left);
        true
    }

    pub(in crate::extract) fn reserve_text(&self, bytes: usize) -> bool {
        self.charge(&self.bytes, bytes)
    }

    pub(in crate::extract) fn reserve_row(&self, width: usize, header: bool) -> bool {
        // "|" + width × "  |" + newline. A header also has a separator
        // made of "|" + width × " --- |" + newline.
        let slots = if header { width * 2 } else { width };
        let bytes = width * 3 + 2 + if header { width * 6 + 2 } else { 0 };
        self.charge(&self.work, slots) && self.reserve_text(bytes)
    }

    pub(in crate::extract) fn clipped(&self) -> bool {
        self.clipped.get()
    }

    pub(in crate::extract) fn mark_omission(&self, out: &mut String) {
        self.clipped.set(true);
        if !self.marker.replace(true) {
            out.push_str(NOTICE);
        }
    }
}

pub(in crate::extract) struct PlacedCell<'a> {
    pub(in crate::extract) column: usize,
    pub(in crate::extract) source: RawCell<'a>,
}

pub(in crate::extract) struct PlacedRow<'a> {
    pub(in crate::extract) cells: Vec<PlacedCell<'a>>,
    pub(in crate::extract) width: usize,
    pub(in crate::extract) column_header: bool,
}

pub(in crate::extract) struct TableLayout<'a> {
    pub(in crate::extract) node: NodeRef<'a>,
    pub(in crate::extract) rows: Vec<PlacedRow<'a>>,
    pub(in crate::extract) caption_node: Option<NodeRef<'a>>,
    pub(in crate::extract) width: usize,
    pub(in crate::extract) has_header: bool,
    pub(in crate::extract) normalized_header: bool,
    pub(in crate::extract) clipped: bool,
}

struct Carry {
    start: usize,
    end: usize,
    until: usize,
}

fn consume_carried(
    column: &mut usize,
    active: &mut std::iter::Peekable<impl Iterator<Item = Carry>>,
    next: &mut Vec<Carry>,
) {
    while let Some(span) = active.next_if(|span| span.start == *column) {
        *column = span.end;
        next.push(span);
    }
}

/// The renderer supports positive spans through 32 in either dimension.
/// Existing parsing clamps oversized attributes for layout heuristics. Never
/// treat that clamp as a complete source relationship in rendered evidence.
fn unsupported_span(cell: &RawCell<'_>) -> bool {
    let Some(el) = cell.node.value().as_element() else {
        return false;
    };
    ["colspan", "rowspan"].into_iter().any(|attr| {
        let Some(raw) = el.attr(attr).map(str::trim) else {
            return false;
        };
        let raw = raw.strip_prefix('+').unwrap_or(raw);
        !raw.is_empty()
            && raw.bytes().all(|b| b.is_ascii_digit())
            && raw
                .parse::<usize>()
                .map_or(true, |n| n > 32 || (n == 0 && attr == "rowspan"))
    })
}

pub(in crate::extract) fn layout_table<'a>(
    table: TableRows<'a>,
    budget: &TableBudget,
) -> TableLayout<'a> {
    let row_count = table.rows.len();
    let first = &table.rows[0];
    let has_header = table.has_any_th || table.has_any_thead;
    let normalized_header = has_header
        && (table.has_spans
            || !first.column_header()
            || table
                .rows
                .iter()
                .any(|row| row.cells.len() != first.cells.len()));
    let mut layout = TableLayout {
        node: table.node,
        rows: Vec::new(),
        caption_node: table.caption_node,
        width: 0,
        has_header,
        normalized_header,
        clipped: false,
    };
    let mut active: Vec<Carry> = Vec::new();
    for (row_index, row) in table.rows.into_iter().enumerate() {
        if !budget.charge(&budget.work, 1 + active.len()) {
            layout.clipped = true;
            break;
        }
        let column_header = row.column_header();
        let mut previous = active
            .into_iter()
            .filter(|span| span.until > row_index)
            .peekable();
        active = Vec::new();
        let mut cells = Vec::new();
        let mut column = 0;
        for mut cell in row.cells {
            consume_carried(&mut column, &mut previous, &mut active);
            let end = column + cell.colspan;
            let height = cell.rowspan.min(row_count - row_index);
            // Overlapping declarations have no unambiguous original-cell
            // interpretation. Keep only the already resolved prefix.
            if !budget.charge(&budget.work, 1)
                || unsupported_span(&cell)
                || previous.peek().is_some_and(|span| span.start < end)
                || !budget.charge(&budget.cells, cell.colspan * height)
            {
                layout.clipped = true;
                break;
            }
            cell.rowspan = height;
            if height > 1 {
                active.push(Carry {
                    start: column,
                    end,
                    until: row_index + height,
                });
            }
            cells.push(PlacedCell {
                column,
                source: cell,
            });
            column = end;
        }
        consume_carried(&mut column, &mut previous, &mut active);
        if !cells.is_empty() {
            layout.width = layout.width.max(column);
            layout.rows.push(PlacedRow {
                cells,
                width: column,
                column_header,
            });
        }
        if layout.clipped {
            break;
        }
        // A ragged row need not extend to a distant carried cell. Its
        // interval still expires on the correct future source row.
        active.extend(previous);
    }
    if layout.clipped {
        budget.clipped.set(true);
    }
    layout
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::dom::{table_rows, ParsedHtml};
    use std::fmt::Write;

    fn layout<'a>(doc: &'a ParsedHtml, budget: &TableBudget) -> TableLayout<'a> {
        let node = doc
            .html()
            .elements()
            .find(|(_, el)| el.name() == "table")
            .unwrap()
            .0;
        layout_table(table_rows(node).unwrap(), budget)
    }

    fn wide_table(count: usize, span: bool) -> String {
        let mut html = String::from("<table><tr>");
        let attr = if span { " rowspan=32 colspan=32" } else { "" };
        for i in 0..count {
            write!(html, "<th{attr}>H{i}</th>").unwrap();
        }
        html.push_str("</tr>");
        for i in 1..32 {
            write!(html, "<tr><td>r{i}</td></tr>").unwrap();
        }
        html.push_str("</table>");
        html
    }

    #[test]
    fn rectangles_are_charged_before_expansion_and_sparse_rows_remain_sparse() {
        // Only the first row has many source cells. Its spans would occupy
        // 32,768,000 positions in the old expanded grid.
        let expanded = ParsedHtml::parse(&wide_table(32_000, true));
        let budget = TableBudget::default();
        let table = layout(&expanded, &budget);
        assert!(table.clipped && budget.clipped());
        assert_eq!(budget.cells.get(), 0);
        assert_eq!(table.rows.len(), 1);
        assert_eq!(table.rows[0].cells.len(), MAX_TABLE_CELLS / 1024);
        assert_eq!(table.width, MAX_TABLE_CELLS / 32);
        assert_eq!(
            MAX_TABLE_WORK - budget.work.get(),
            2 + MAX_TABLE_CELLS / 1024
        );

        let sparse = ParsedHtml::parse(&wide_table(32_000, false));
        let budget = TableBudget::default();
        let table = layout(&sparse, &budget);
        assert!(!table.clipped && !budget.clipped());
        assert_eq!(table.rows.len(), 32);
        assert_eq!(table.width, 32_000);
        assert!(table.rows[1..]
            .iter()
            .all(|row| row.cells.len() == 1 && row.width == 1));
        assert_eq!(MAX_TABLE_CELLS - budget.cells.get(), 32_031);
    }

    #[test]
    fn sparse_source_cells_retain_origin_rectangles_and_real_blanks() {
        let doc = ParsedHtml::parse(
            "<table><tr><th rowspan=2>A</th><th colspan=2>B</th></tr>\
             <tr><td></td><td>C</td></tr><tr><td>D</td></tr></table>",
        );
        let budget = TableBudget::default();
        let table = layout(&doc, &budget);
        assert!(!table.clipped);
        // A covers (1,0) and B covers (0,2). Neither is represented as
        // a source blank. The actual empty cell starts at (1,1).
        assert_eq!(table.width, 3);
        assert_eq!(table.rows[0].cells.len(), 2);
        assert_eq!(table.rows[0].cells[0].source.rowspan, 2);
        assert_eq!(table.rows[0].cells[1].source.colspan, 2);
        assert_eq!(table.rows[1].cells.len(), 2);
        assert_eq!(table.rows[1].cells[0].column, 1);
        assert!(table.rows[1].cells[0].source.node.first_child().is_none());
        assert_eq!(table.rows[1].cells[1].column, 2);
        assert_eq!(table.rows[2].width, 1);
        assert_eq!(MAX_TABLE_CELLS - budget.cells.get(), 7);
    }

    #[test]
    fn carry_and_formatting_costs_deplete_one_document_budget() {
        let doc = ParsedHtml::parse(&wide_table(255, true));
        let budget = TableBudget::default();
        let table = layout(&doc, &budget);
        assert!(!table.clipped);
        assert_eq!(table.rows.len(), 32);
        for row in &table.rows[1..] {
            assert_eq!(row.cells.len(), 1);
            assert_eq!(row.cells[0].column, 255 * 32);
        }
        assert_eq!(MAX_TABLE_CELLS - budget.cells.get(), 255 * 1024 + 31);
        assert!(layout(&doc, &budget).clipped);

        // The first row consumes a row visit and 255 source visits.
        // The second row cannot afford even a scan of the active intervals.
        let budget = TableBudget::default();
        budget.work.set(256);
        let prefix = layout(&doc, &budget);
        assert!(prefix.clipped && budget.clipped());
        assert_eq!(prefix.rows.len(), 1);
        assert_eq!(budget.work.get(), 0);
        let budget = TableBudget::default();
        budget.work.set(9);
        assert!(!budget.reserve_row(5, true));
        assert!(budget.clipped());
        assert_eq!(budget.bytes.get(), MAX_TABLE_BYTES - NOTICE.len());
    }

    #[test]
    fn ambiguous_or_unrepresentable_spans_do_not_shift_later_cells() {
        for html in [
            "<tr><td colspan=33>wide</td><td>second</td></tr>",
            "<tr><td rowspan=0>rest</td><td>second</td></tr>",
            "<tr><td colspan=+33>wide</td></tr>",
            "<tr><td rowspan=999999999999999999999>overflow</td></tr>",
            "<tr><td>first</td><td rowspan=2>carry</td></tr><tr><td colspan=2>overlap</td></tr>",
        ] {
            let doc = ParsedHtml::parse(&format!("<table>{html}</table>"));
            let table = layout(&doc, &TableBudget::default());
            assert!(table.clipped, "{html}");
            assert_eq!(table.rows.len(), usize::from(html.contains("carry")));
        }
    }
}
