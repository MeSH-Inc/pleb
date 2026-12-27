//! Bind original DOM cells to the exact bytes emitted by the Markdown writer.
//! Never search the projection for a value. A repeated value, an empty source
//! cell and a covered position must remain distinguishable after compaction.

mod headers;

use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use super::{has_role_token, Element, Node, NodeId, NodeRef, TableLayout, TableRows};
use crate::extract::structure::{
    CellRole, DocumentStructure, StructureOrigin, StructuredCell, StructuredTable, MAX_CELLS,
    MAX_COLUMNS, MAX_HEADER_REFS, MAX_ROWS, MAX_SLOTS, MAX_TABLES,
};

#[derive(Default)]
pub(in crate::extract) struct SourceTables {
    tables: HashMap<NodeId, SourceTable>,
    cells: usize,
}

struct SourceTable {
    rows: Vec<usize>,
    row_groups: Vec<Option<NodeId>>,
    column_groups: Option<Vec<NodeId>>,
    cells: Vec<(NodeId, bool)>,
}

fn exact_index(el: &Element, name: &str, position: usize) -> bool {
    el.attr(name)
        .is_none_or(|s| s.trim().parse::<usize>() == Ok(position))
}

// The structural subset has no role fallback or external ownership
// model. The ordinary text renderer can still show those controls.
fn supported_role(el: &Element, required: bool, roles: &[&str]) -> bool {
    if el.attr("aria-owns").is_some() {
        return false;
    }
    match el.attr("role") {
        Some(role) => roles.iter().any(|r| role.trim().eq_ignore_ascii_case(r)),
        None => !required,
    }
}

// An image, hidden text or an unsupported control that failed to produce
// text is not a genuine blank. Accept whitespace and empty formatting only.
fn source_blank(cell: NodeRef<'_>) -> bool {
    if cell.value().as_element().is_some_and(|el| {
        ["aria-label", "aria-labelledby", "title"]
            .iter()
            .any(|key| el.attr(key).is_some_and(|v| !v.trim().is_empty()))
    }) {
        return false;
    }
    cell.descendants().skip(1).enumerate().all(|(i, node)| {
        i < 256
            && match node.value() {
                Node::Text(text) => text.trim().is_empty(),
                Node::Element(el) => {
                    matches!(
                        el.name(),
                        "span" | "br" | "p" | "div" | "b" | "strong" | "i" | "em" | "small"
                    ) && el.attr("aria-label").is_none()
                }
                _ => true,
            }
    })
}

impl SourceTables {
    /// This runs during the existing pre-prune table walk. If a whole row
    /// or cell disappears, the post-prune grid must not shift data under a
    /// different header while claiming it is the original relationship.
    pub(super) fn remember(&mut self, table: &TableRows<'_>) {
        let Some(el) = table.node.value().as_element() else {
            return;
        };
        let rows = table.rows.len();
        let aria = el.name() != "table";
        if table.invalid_row
            || rows > MAX_ROWS
            || self.tables.len() >= MAX_TABLES
            || !supported_role(el, aria, &["table", "grid"])
            || !exact_index(el, "aria-rowcount", rows)
        {
            return;
        }
        let count: usize = table.rows.iter().map(|row| row.cells.len()).sum();
        if count > MAX_CELLS - self.cells {
            return;
        }
        // ARIA rendering skips hidden cells before building the grid. If
        // different rows hide different columns, equal widths alone would
        // falsely pair the remaining values with visible labels.
        if aria
            && table.node.descendants().skip(1).any(|n| {
                n.value().as_element().is_some_and(|e| {
                    e.attr("aria-hidden")
                        .is_some_and(|s| s.eq_ignore_ascii_case("true"))
                        && has_role_token(
                            e,
                            &[
                                "rowgroup",
                                "row",
                                "cell",
                                "gridcell",
                                "rowheader",
                                "columnheader",
                            ],
                        )
                })
            })
        {
            return;
        }
        let mut source = SourceTable {
            rows: Vec::with_capacity(rows),
            row_groups: Vec::with_capacity(rows),
            column_groups: headers::column_groups(table.node),
            cells: Vec::with_capacity(count),
        };
        for (r, row) in table.rows.iter().enumerate() {
            let Some(tr) = row.node.value().as_element() else {
                return;
            };
            if !supported_role(tr, aria, &["row"])
                || !exact_index(tr, "aria-rowindex", r + 1)
                || !exact_index(tr, "aria-colindex", 1)
            {
                return;
            }
            source.rows.push(row.cells.len());
            source.row_groups.push(
                row.node
                    .parent()
                    .filter(|p| {
                        p.value()
                            .as_element()
                            .is_some_and(|e| matches!(e.name(), "thead" | "tbody" | "tfoot"))
                    })
                    .map(|p| p.id()),
            );
            for cell in &row.cells {
                let Some(element) = cell.node.value().as_element() else {
                    return;
                };
                let last = (r + cell.rowspan - 1).min(rows - 1);
                if !exact_index(element, "aria-rowindex", r + 1)
                    || !exact_index(element, "rowspan", cell.rowspan)
                    || !exact_index(element, "colspan", cell.colspan)
                    || !supported_role(
                        element,
                        aria,
                        &["cell", "gridcell", "columnheader", "rowheader"],
                    )
                    || (cell.rowspan > 1 && row.node.parent() != table.rows[last].node.parent())
                    || element.attr("aria-rowspan").is_some()
                    || element.attr("aria-colspan").is_some()
                {
                    return;
                }
                source.cells.push((cell.node.id(), source_blank(cell.node)));
            }
        }
        self.cells += count;
        self.tables.insert(table.node.id(), source);
    }
}

#[derive(Default)]
pub(in crate::extract) struct TableTrace {
    // Table numbers identify an original source prefix. A failed witness
    // must never renumber a later table into the missing position.
    pending: VecDeque<(usize, PendingTable)>,
    stopped: bool,
    document: DocumentStructure,
    cells: usize,
    slots: usize,
    header_refs: usize,
    header_visits: usize,
}

/// Offsets relative to the formatted block, before the final Markdown
/// compactor. The body excludes the caption, marker and trailing newline.
#[derive(Default)]
pub(in crate::extract) struct FormattedTable {
    pub(in crate::extract) text: String,
    pub(in crate::extract) body: Range<usize>,
    pub(in crate::extract) skipped: usize,
    pub(in crate::extract) synthetic_header: bool,
    pub(in crate::extract) clipped: bool,
}

struct CellMarker {
    blank: bool,
    bold: bool,
}

struct Line {
    row: Option<usize>,
    columns: usize,
    separator: bool,
}

pub(in crate::extract) struct PendingTable {
    table: StructuredTable,
    markers: Vec<CellMarker>,
    lines: Vec<Line>,
    raw_end: usize,
    next: usize,
    valid: bool,
}

fn role(el: &Element) -> CellRole {
    if el.name() == "th" {
        match el.attr("scope").map(str::trim) {
            Some(scope) if scope.eq_ignore_ascii_case("rowgroup") => {
                return CellRole::RowGroupHeader
            }
            Some(scope) if scope.eq_ignore_ascii_case("colgroup") => {
                return CellRole::ColumnGroupHeader
            }
            _ => {}
        }
    }
    if has_role_token(el, &["columnheader"]) {
        CellRole::ColumnHeader
    } else if has_role_token(el, &["rowheader"]) {
        CellRole::RowHeader
    } else if el.name() != "th" {
        CellRole::Data
    } else {
        match el.attr("scope").map(str::trim) {
            Some(scope) if scope.eq_ignore_ascii_case("col") => CellRole::ColumnHeader,
            Some(scope) if scope.eq_ignore_ascii_case("row") => CellRole::RowHeader,
            _ => CellRole::Header,
        }
    }
}

impl TableTrace {
    pub(in crate::extract) fn omit(&mut self) {
        self.stopped = true;
        self.document.partial = true;
    }

    pub(in crate::extract) fn capture(
        &mut self,
        witnesses: &SourceTables,
        layout: &TableLayout<'_>,
        rendered: &FormattedTable,
        output_end: usize,
    ) {
        if self.stopped {
            return;
        }
        let rows = layout.rows.len();
        let cols = layout.width;
        let Some(source) = witnesses.tables.get(&layout.node.id()) else {
            return self.omit();
        };
        let Some(el) = layout.node.value().as_element() else {
            return self.omit();
        };
        if rendered.clipped
            || rendered.body.is_empty()
            || self.pending.len() >= MAX_TABLES
            || !(1..=MAX_ROWS).contains(&rows)
            || !(1..=MAX_COLUMNS).contains(&cols)
            || !exact_index(el, "aria-colcount", cols)
            || rows * cols > MAX_SLOTS - self.slots
            || source.cells.len() > MAX_CELLS - self.cells
            || source
                .rows
                .iter()
                .copied()
                .ne(layout.rows.iter().map(|r| r.cells.len()))
        {
            return self.omit();
        }
        let origin = if el.name() == "table" {
            StructureOrigin::HtmlTable
        } else {
            StructureOrigin::AriaTable
        };
        // append_normalized can only remove leading newlines from this
        // block, so measure backwards from the actual committed suffix.
        let raw_start = output_end - (rendered.text.len() - rendered.body.start);
        let raw_end = output_end - (rendered.text.len() - rendered.body.end);
        let mut cells = Vec::with_capacity(source.cells.len());
        let mut markers = Vec::with_capacity(source.cells.len());
        let mut lines = Vec::with_capacity(rows + 2);
        let mut ids = HashMap::new();
        if rendered.synthetic_header {
            lines.push(Line {
                row: None,
                columns: cols,
                separator: false,
            });
            lines.push(Line {
                row: None,
                columns: cols,
                separator: true,
            });
        }
        let mut next = 0;
        for (r, row) in layout.rows.iter().enumerate() {
            for cell in &row.cells {
                let index = cells.len();
                let (node, blank) = source.cells[index];
                let Some(el) = cell.source.node.value().as_element() else {
                    return self.omit();
                };
                if node != cell.source.node.id()
                    || !exact_index(el, "aria-colindex", cell.column + 1)
                    || (r < rendered.skipped && !blank)
                {
                    return self.omit();
                }
                if let Some(id) = el.attr("id").filter(|s| !s.is_empty()) {
                    ids.entry(id)
                        .and_modify(|value| *value = None)
                        .or_insert(Some(index));
                }
                cells.push(StructuredCell {
                    row: r,
                    column: cell.column,
                    row_span: cell.source.rowspan,
                    column_span: cell.source.colspan,
                    role: role(el),
                    byte_start: 0,
                    byte_end: 0,
                    header_indices: None,
                    inferred_headers: Vec::new(),
                });
                markers.push(CellMarker {
                    blank,
                    bold: cell.source.is_th && !row.column_header,
                });
            }
            if r < rendered.skipped {
                next = cells.len();
                continue;
            }
            let header = r == rendered.skipped && row.column_header;
            lines.push(Line {
                row: Some(r),
                columns: if header { cols } else { row.width },
                separator: false,
            });
            if header {
                lines.push(Line {
                    row: None,
                    columns: cols,
                    separator: true,
                });
            }
        }

        // 'headers' is a list of explicit same-table TH ids. Never infer an
        // association from visual alignment, identical text, or a missing id.
        // A ragged row is missing evidence. Its absent positions must not be
        // treated as explicitly empty source cells.
        let mut partial = cells
            .iter()
            .map(|c| c.row_span * c.column_span)
            .sum::<usize>()
            != rows * cols;
        let mut referenced_by = vec![usize::MAX; cells.len()];
        for (index, cell) in layout.rows.iter().flat_map(|row| &row.cells).enumerate() {
            let Some(headers) = cell
                .source
                .node
                .value()
                .as_element()
                .and_then(|el| el.attr("headers"))
            else {
                continue;
            };
            let mut declared = Vec::new();
            for id in headers.split_ascii_whitespace() {
                if self.header_refs == MAX_HEADER_REFS {
                    partial = true;
                    break;
                }
                self.header_refs += 1;
                let Some(&Some(header)) = ids.get(id) else {
                    partial = true;
                    continue;
                };
                if header == index || cells[header].role == CellRole::Data {
                    partial = true;
                } else if !source.cells[header].1 && referenced_by[header] != index {
                    declared.push(header);
                    referenced_by[header] = index;
                }
            }
            cells[index].header_indices = Some(declared);
        }
        if !partial {
            partial = headers::assign(
                source,
                cols,
                &mut cells,
                &mut self.header_refs,
                &mut self.header_visits,
            )
            .is_none();
        }
        self.cells += cells.len();
        self.slots += rows * cols;
        self.document.partial |= partial;
        self.pending.push_back((
            raw_start,
            PendingTable {
                table: StructuredTable {
                    origin,
                    page: None,
                    byte_start: 0,
                    byte_end: 0,
                    rows,
                    columns: cols,
                    partial,
                    cells,
                },
                markers,
                lines,
                raw_end,
                next,
                valid: true,
            },
        ));
    }

    pub(in crate::extract) fn begin(
        &mut self,
        raw: Range<usize>,
        lines: usize,
        output_start: usize,
    ) -> Option<PendingTable> {
        if raw.start < self.pending.front()?.0 {
            // A literal pipe-delimited paragraph before the next DOM table.
            return None;
        }
        let (start, mut pending) = self.pending.pop_front()?;
        if start != raw.start || pending.raw_end != raw.end || pending.lines.len() != lines {
            self.pending.clear();
            self.omit();
            return None;
        }
        pending.table.byte_start = output_start;
        for cell in &mut pending.table.cells[..pending.next] {
            cell.byte_start = output_start;
            cell.byte_end = output_start;
        }
        Some(pending)
    }

    pub(in crate::extract) fn commit(&mut self, mut pending: PendingTable, output_end: usize) {
        if !pending.valid || pending.next != pending.table.cells.len() {
            self.pending.clear();
            return self.omit();
        }
        pending.table.byte_end = output_end;
        self.document.tables.push(pending.table);
    }

    pub(in crate::extract) fn finish(mut self) -> Option<DocumentStructure> {
        self.document.partial |= !self.pending.is_empty();
        (self.document.partial || !self.document.tables.is_empty()).then_some(self.document)
    }
}

impl PendingTable {
    pub(in crate::extract) fn check_line(&mut self, line: usize, columns: usize, separator: bool) {
        let expected = &self.lines[line];
        self.valid &= expected.columns == columns && expected.separator == separator;
    }

    pub(in crate::extract) fn cell(
        &mut self,
        line: usize,
        column: usize,
        text: &str,
        offset: usize,
    ) {
        let Some(row) = self.lines[line].row else {
            return;
        };
        let Some(cell) = self.table.cells.get_mut(self.next) else {
            return;
        };
        if (row, column) != (cell.row, cell.column) {
            return; // a carried cell, or a trailing GFM placeholder
        }
        let marker = &self.markers[self.next];
        self.next += 1;
        if text.is_empty() && !marker.blank {
            self.valid = false;
            return;
        }
        let bold = marker.bold && !text.is_empty();
        if bold && !(text.len() >= 4 && text.starts_with("**") && text.ends_with("**")) {
            self.valid = false;
            return;
        }
        // Exclude emphasis added by the renderer to a row heading.
        let pad = if bold { 2 } else { 0 };
        cell.byte_start = offset + pad;
        cell.byte_end = offset + text.len() - pad;
    }
}

/// Rebase the compactor's ordered ranges onto the final pre-slice content.
/// Title insertion, a removed masthead and clean-scope sanitization can all
/// change byte offsets. If a transform crosses a boundary, withhold the trace.
pub(in crate::extract) fn bind_projection(
    structure: &mut DocumentStructure,
    content: &str,
    removed: usize,
    inserted: usize,
    sanitize: bool,
) {
    if structure.tables.is_empty() {
        return;
    }
    use crate::extract::strip_concealed_unicode_cow;
    let canonical = if sanitize {
        strip_concealed_unicode_cow(content)
    } else {
        std::borrow::Cow::Borrowed(content)
    };
    let mut raw_cursor = 0;
    let mut clean_cursor = 0usize;
    let mut rebase = |offset: &mut usize| -> Option<()> {
        let next = offset.checked_sub(removed)?.checked_add(inserted)?;
        if canonical.len() == content.len() {
            *offset = next;
        } else {
            let piece = strip_concealed_unicode_cow(content.get(raw_cursor..next)?);
            let end = clean_cursor.checked_add(piece.len())?;
            if canonical.get(clean_cursor..end)? != piece {
                return None;
            }
            *offset = end;
            raw_cursor = next;
            clean_cursor = end;
        }
        Some(())
    };
    let complete = structure.tables.iter_mut().try_for_each(|table| {
        rebase(&mut table.byte_start)?;
        for cell in &mut table.cells {
            let had_content = cell.byte_start < cell.byte_end;
            rebase(&mut cell.byte_start)?;
            rebase(&mut cell.byte_end)?;
            if had_content && cell.byte_start == cell.byte_end {
                return None;
            }
        }
        rebase(&mut table.byte_end)
    });
    if complete.is_none() || structure.validate(&canonical).is_err() {
        structure.tables.clear();
        structure.partial = true;
    }
}

/// Heading nesting adds hashes but never moves a table to another line.
/// Match the original and nested buffers by line position, then verify the
/// entire block before translating any quote. This also handles repeated
/// identical tables in distinct panels without searching by value.
pub(in crate::extract) fn merge_panel(
    target: &mut Option<DocumentStructure>,
    panel: DocumentStructure,
    original: &str,
    nested: &str,
    prefix: usize,
) {
    let target = target.get_or_insert_with(DocumentStructure::default);
    if target.partial {
        return;
    }
    // The public merge entry point accepts a caller-provided document.
    // Check dimensions and ordering before multiplying or adding counts.
    if target.tables.len() > MAX_TABLES
        || target.tables.iter().any(|t| {
            !(1..=MAX_COLUMNS).contains(&t.columns)
                || !(1..=MAX_ROWS).contains(&t.rows)
                || t.cells.len() > MAX_CELLS
                || t.byte_start >= t.byte_end
                || t.byte_end > prefix
        })
    {
        target.tables.clear();
        target.partial = true;
        return;
    }
    target.partial |= panel.partial;
    let mut tables = panel.tables.into_iter().peekable();
    let mut raw = 0;
    let mut output = 0;
    let mut cells: usize = target.tables.iter().map(|t| t.cells.len()).sum();
    let mut slots: usize = target.tables.iter().map(|t| t.rows * t.columns).sum();
    let headers = |table: &StructuredTable| {
        table
            .cells
            .iter()
            .map(|c| c.direct_headers().len())
            .sum::<usize>()
    };
    let mut references: usize = target.tables.iter().map(headers).sum();
    for (before, after) in original
        .split_inclusive('\n')
        .zip(nested.split_inclusive('\n'))
    {
        if tables.peek().is_none() {
            return;
        }
        if let Some(mut table) = tables.next_if(|t| t.byte_start == raw) {
            let bytes = table.byte_end - table.byte_start;
            let refs = headers(&table);
            if target.tables.len() == MAX_TABLES
                || cells + table.cells.len() > MAX_CELLS
                || slots + table.rows * table.columns > MAX_SLOTS
                || references + refs > MAX_HEADER_REFS
                || output < raw
                || nested.get(output..output + bytes) != original.get(raw..table.byte_end)
            {
                target.partial = true;
                return;
            } else {
                cells += table.cells.len();
                slots += table.rows * table.columns;
                references += refs;
                let delta = prefix + output - raw;
                table.byte_start += delta;
                table.byte_end += delta;
                for cell in &mut table.cells {
                    cell.byte_start += delta;
                    cell.byte_end += delta;
                }
                target.tables.push(table);
            }
        }
        raw += before.len();
        output += after.len();
    }
    target.partial |= tables.peek().is_some();
}
