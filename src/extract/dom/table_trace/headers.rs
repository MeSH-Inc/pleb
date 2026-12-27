//! Freeze the supported HTML header associations before the DOM disappears.
//! See docs/74-structured-document-reads.md. Only a complete, nonoverlapping
//! grid reaches this pass. ARIA contributes explicit row/column roles only.

use std::collections::{BTreeSet, HashMap};

use super::{
    CellRole, Element, NodeId, NodeRef, SourceTable, StructuredCell, MAX_COLUMNS, MAX_HEADER_REFS,
};

fn span(el: &Element) -> Option<usize> {
    let raw = el.attr("span").unwrap_or("1").trim();
    let n = raw.parse().ok()?;
    (1..=MAX_COLUMNS).contains(&n).then_some(n)
}

/// Capture declarations from the parsed tree, including any implicit
/// colgroup supplied by the HTML parser, before pruning empty elements.
pub(super) fn column_groups(table: NodeRef<'_>) -> Option<Vec<NodeId>> {
    let mut groups = Vec::new();
    for node in table.children() {
        let Some(group) = node.value().as_element().filter(|e| e.name() == "colgroup") else {
            continue;
        };
        let mut width = 0;
        for col in node
            .children()
            .filter_map(|n| n.value().as_element())
            .filter(|e| e.name() == "col")
        {
            width += span(col)?;
            if width > MAX_COLUMNS {
                return None;
            }
        }
        if width == 0 {
            width = span(group)?;
        } else if group.attr("span").is_some() {
            return None;
        }
        if width > MAX_COLUMNS - groups.len() {
            return None;
        }
        groups.resize(groups.len() + width, node.id());
    }
    Some(groups)
}

#[derive(Clone, Default)]
struct Line {
    has_data: bool,
    headers: Vec<LineHeader>,
}

#[derive(Clone, Copy)]
struct LineHeader {
    index: usize,
    start: usize,
    end: usize,
    // A block of headers separated by data hides older headers with this
    // same perpendicular origin and span. Adjacent levels remain visible.
    extent: (usize, usize),
    eligible: bool,
}

struct Assignment<'a> {
    source: &'a SourceTable,
    visits: &'a mut usize,
    references: &'a mut usize,
    links: BTreeSet<usize>,
}

impl Assignment<'_> {
    fn visit(&mut self) -> Option<()> {
        if *self.visits >= 1_048_576 {
            return None;
        }
        *self.visits += 1;
        Some(())
    }

    fn include(&mut self, i: usize) -> Option<()> {
        if !self.source.cells[i].1 && self.links.insert(i) {
            if *self.references >= MAX_HEADER_REFS {
                return None;
            }
            *self.references += 1;
        }
        Some(())
    }

    // A gap between consecutive headers in this dense line means at
    // least one intervening data cell. Skip whole runs of data in O(1).
    fn scan(&mut self, line: &Line, before: usize) -> Option<()> {
        let end = line.headers.partition_point(|h| h.start < before);
        let mut nearest_block = HashMap::new();
        let mut block = 0;
        let mut next = before;
        for h in line.headers[..end].iter().rev() {
            self.visit()?;
            block += usize::from(h.end < next);
            next = h.start;
            if *nearest_block.entry(h.extent).or_insert(block) == block && h.eligible {
                self.include(h.index)?;
            }
        }
        Some(())
    }
}

pub(super) fn assign(
    source: &SourceTable,
    width: usize,
    cells: &mut [StructuredCell],
    references: &mut usize,
    visits: &mut usize,
) -> Option<()> {
    use CellRole::*;
    let mut rows = vec![Line::default(); source.rows.len()];
    let mut cols = vec![Line::default(); width];
    for c in cells.iter().filter(|c| c.role == Data) {
        for line in rows[c.row..c.row + c.row_span]
            .iter_mut()
            .chain(&mut cols[c.column..c.column + c.column_span])
        {
            line.has_data = true;
        }
    }
    let mut groups = Vec::new();
    for (index, h) in cells.iter().enumerate().filter(|(_, c)| c.role != Data) {
        let band = &mut rows[h.row..h.row + h.row_span];
        let strip = &mut cols[h.column..h.column + h.column_span];
        match h.role {
            RowGroupHeader => {
                source.row_groups[h.row]?;
                groups.push(index);
            }
            ColumnGroupHeader => {
                let declared = source.column_groups.as_ref()?;
                let group = declared.get(h.column..h.column + h.column_span)?;
                if declared.len() > width || group.first() != group.last() {
                    return None;
                }
                groups.push(index);
            }
            _ => {}
        }
        let vertical =
            h.role == ColumnHeader || (h.role == Header && !band.iter().any(|line| line.has_data));
        let horizontal = h.role == RowHeader
            || (h.role == Header && !vertical && !strip.iter().any(|line| line.has_data));
        for line in band {
            line.headers.push(LineHeader {
                index,
                start: h.column,
                end: h.column + h.column_span,
                extent: (h.row, h.row_span),
                eligible: horizontal,
            });
        }
        for line in strip {
            line.headers.push(LineHeader {
                index,
                start: h.row,
                end: h.row + h.row_span,
                extent: (h.column, h.column_span),
                eligible: vertical,
            });
        }
    }
    for line in &mut rows {
        // Carried spans can precede the current row's first authored cell
        // in source order while occupying a later column.
        line.headers.sort_unstable_by_key(|h| h.start);
    }
    for i in 0..cells.len() {
        let c = &cells[i];
        if c.role != Data || c.header_indices.is_some() {
            continue;
        }
        let mut assignment = Assignment {
            source,
            visits,
            references,
            links: BTreeSet::new(),
        };
        for line in &rows[c.row..c.row + c.row_span] {
            assignment.scan(line, c.column)?;
        }
        for line in &cols[c.column..c.column + c.column_span] {
            assignment.scan(line, c.row)?;
        }
        for &index in &groups {
            assignment.visit()?;
            let h = &cells[index];
            if h.column >= c.column + c.column_span || h.row >= c.row + c.row_span {
                continue;
            }
            let same = if h.role == RowGroupHeader {
                source.row_groups[h.row] == source.row_groups[c.row]
            } else {
                let declared = source.column_groups.as_ref()?;
                declared.get(h.column) == declared.get(c.column)
            };
            if same {
                assignment.include(index)?;
            }
        }
        cells[i].inferred_headers = assignment.links.into_iter().collect();
    }
    Some(())
}
