//! Source relationships in the *complete* pre-selection projection.
//! Store a cell once, even when many coordinates inherit its value.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const STRUCTURE_VERSION: u32 = 1;
pub const MAX_TABLES: usize = 64;
pub const MAX_CELLS: usize = 4096;
pub const MAX_SLOTS: usize = 65_536;
pub const MAX_HEADER_REFS: usize = 8192;
pub const MAX_WORD_JOINS: usize = 1024;
pub const MAX_COLUMNS: usize = 256;
pub const MAX_ROWS: usize = 4096;
pub const MAX_STRUCTURE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StructureOrigin {
    HtmlTable,
    AriaTable,
    InferredPdfLayout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CellRole {
    Data,
    Header,
    ColumnHeader,
    RowHeader,
    RowGroupHeader,
    ColumnGroupHeader,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredCell {
    pub row: usize,
    pub column: usize,
    pub row_span: usize,
    pub column_span: usize,
    pub role: CellRole,
    pub byte_start: usize,
    pub byte_end: usize,
    /// Zero-based references to explicit source headers within this table.
    /// An explicit empty list suppresses inference. Missing means undeclared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_indices: Option<Vec<usize>>,
    /// Direct zero-based associations resolved in the original DOM. The
    /// projection alone cannot recover row and column group boundaries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inferred_headers: Vec<usize>,
}

impl StructuredCell {
    pub(super) fn direct_headers(&self) -> &[usize] {
        self.header_indices
            .as_deref()
            .unwrap_or(&self.inferred_headers)
    }
}

/// A display cue only. It must never become part of a projection, quote, or
/// completeness decision. The document can also have unsupported tables.
pub(crate) const TABLE_ADVISORY: &str = "Table layout may mislead. Check --structure tables.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuredTable {
    pub origin: StructureOrigin,
    /// One-based source page. Only PDF layout has a page number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    pub byte_start: usize,
    pub byte_end: usize,
    pub rows: usize,
    pub columns: usize,
    pub partial: bool,
    pub cells: Vec<StructuredCell>,
}

impl StructuredTable {
    /// Compare the captured links with the labels a reader could see on the
    /// top and left edges. Never use those positions to assign a header.
    fn needs_context(&self) -> bool {
        use CellRole::*;
        if self.origin == StructureOrigin::InferredPdfLayout {
            return false;
        }
        if self.partial {
            return true;
        }
        let mut columns = BTreeSet::new();
        let mut rows = BTreeSet::new();
        for cell in &self.cells {
            if cell.row_span > 1 || cell.column_span > 1 {
                return true;
            }
            if cell.role == Data || cell.byte_start == cell.byte_end {
                continue;
            }
            match cell.role {
                ColumnHeader | Header if cell.row == 0 => {
                    columns.insert(cell.column);
                }
                RowHeader | Header if cell.column == 0 => {
                    rows.insert(cell.row);
                }
                _ => return true,
            }
        }
        self.cells.iter().any(|cell| {
            let headers = cell.direct_headers();
            if cell.role != Data {
                return !headers.is_empty();
            }
            // An explicit empty list can suppress even an aligned label.
            let expected =
                usize::from(columns.contains(&cell.column)) + usize::from(rows.contains(&cell.row));
            headers.len() != expected
                || headers.iter().any(|&i| {
                    self.cells.get(i).is_none_or(|h| {
                        !(h.row == 0 && h.column == cell.column
                            || h.column == 0 && h.row == cell.row)
                    })
                })
        })
    }
}

/// A retrieval variant justified by a line break observed by the PDF
/// engine. Both original spellings and quote ranges remain unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WordJoin {
    pub byte_start: usize,
    pub left_end: usize,
    pub right_start: usize,
    pub byte_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentStructure {
    pub schema_version: u32,
    pub tables: Vec<StructuredTable>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub word_joins: Vec<WordJoin>,
    pub partial: bool,
}

impl Default for DocumentStructure {
    fn default() -> Self {
        Self {
            schema_version: STRUCTURE_VERSION,
            tables: Vec::new(),
            word_joins: Vec::new(),
            partial: false,
        }
    }
}

impl DocumentStructure {
    pub(crate) fn needs_table_context(&self, range: std::ops::Range<usize>) -> bool {
        !range.is_empty()
            && self.tables.iter().any(|table| {
                table.byte_start < range.end
                    && range.start < table.byte_end
                    && table.needs_context()
            })
    }

    /// A rejected table has no trusted coordinates. Never use the next
    /// retained table to identify its rows or its headers.
    pub(crate) fn has_unindexed_rows(&self, content: &str) -> bool {
        self.partial
            && !self
                .tables
                .iter()
                .any(|t| t.origin == StructureOrigin::InferredPdfLayout)
            && content.lines().any(|line| {
                let row = line.trim();
                row.len() > 2 && row.starts_with('|') && row.ends_with('|')
            })
    }

    /// A focus, section union or find result can reorder disjoint passages.
    /// Check for visible source rows, ignoring Markdown separator lines that
    /// all tables share. An identical row may warrant a conservative warning,
    /// but it never establishes a source coordinate or heading association.
    pub(super) fn excerpt_needs_context(&self, original: &str, excerpt: &str) -> bool {
        let row = |line: &&str| {
            line.starts_with('|')
                && line
                    .bytes()
                    .any(|b| !matches!(b, b'|' | b' ' | b'-' | b':'))
        };
        let mut lines = excerpt.lines().map(str::trim).filter(row).peekable();
        if lines.peek().is_none() {
            return false;
        }
        let risky = self
            .tables
            .iter()
            .filter(|table| table.needs_context())
            .filter_map(|table| original.get(table.byte_start..table.byte_end))
            .flat_map(str::lines)
            .map(str::trim)
            .filter(row)
            .collect::<BTreeSet<_>>();
        lines.any(|line| risky.contains(line))
    }

    /// Called only on shapes which have passed the resource and range checks.
    pub(crate) fn digest(&self) -> String {
        crate::sha256_hex(&serde_json::to_vec(self).expect("structure fields are JSON values"))
    }

    /// Check untrusted worker and archive input before resolving references or
    /// indexing any text. Every allocation is bounded by checked dimensions.
    pub fn validate(&self, projection: &str) -> Result<(), &'static str> {
        if self.schema_version != STRUCTURE_VERSION || self.tables.len() > MAX_TABLES {
            return Err("unsupported or oversized document structure");
        }
        if self.word_joins.len() > MAX_WORD_JOINS {
            return Err("word join limit");
        }
        let mut previous = None;
        for join in &self.word_joins {
            if previous.is_some_and(|n| n >= join.byte_start)
                || join.byte_start >= join.left_end
                || join.left_end >= join.right_start
                || join.right_start >= join.byte_end
                || join.byte_end - join.byte_start > 256
                || projection.get(join.byte_start..join.left_end).is_none()
                || projection.get(join.right_start..join.byte_end).is_none()
                || projection
                    .get(join.left_end..join.right_start)
                    .is_none_or(|gap| !matches!(gap.trim(), "-" | "\u{2010}" | "\u{00ad}"))
            {
                return Err("invalid word join");
            }
            previous = Some(join.byte_start);
        }
        let (mut slots, mut cells, mut headers) = (MAX_SLOTS, MAX_CELLS, MAX_HEADER_REFS);
        let mut previous_end = 0;
        for table in &self.tables {
            if !(1..=MAX_ROWS).contains(&table.rows)
                || !(1..=MAX_COLUMNS).contains(&table.columns)
                || table.cells.is_empty()
                || table.page == Some(0)
                || (table.origin == StructureOrigin::InferredPdfLayout) != table.page.is_some()
                || table.byte_start < previous_end
                || table.byte_start >= table.byte_end
                || projection.get(table.byte_start..table.byte_end).is_none()
            {
                return Err("invalid table dimensions or projection range");
            }
            previous_end = table.byte_end;
            let area = table.rows * table.columns;
            slots = slots.checked_sub(area).ok_or("table area limit")?;
            cells = cells
                .checked_sub(table.cells.len())
                .ok_or("cell count limit")?;
            let mut occupied = vec![false; area];
            let mut ranges = Vec::with_capacity(table.cells.len());
            for (index, cell) in table.cells.iter().enumerate() {
                if cell.row >= table.rows
                    || cell.column >= table.columns
                    || !(1..=table.rows - cell.row).contains(&cell.row_span)
                    || !(1..=table.columns - cell.column).contains(&cell.column_span)
                    || cell.byte_start < table.byte_start
                    || cell.byte_end > table.byte_end
                    || projection.get(cell.byte_start..cell.byte_end).is_none()
                {
                    return Err("invalid cell dimensions or quote range");
                }
                if !cell.inferred_headers.is_empty()
                    && (cell.header_indices.is_some() || cell.role != CellRole::Data)
                {
                    return Err("ambiguous inferred headers");
                }
                if table.origin == StructureOrigin::InferredPdfLayout
                    && (cell.role != CellRole::Data
                        || cell.header_indices.is_some()
                        || !cell.inferred_headers.is_empty())
                {
                    return Err("PDF geometry cannot declare semantic headers");
                }
                for row in cell.row..cell.row + cell.row_span {
                    let start = row * table.columns + cell.column;
                    let span = &mut occupied[start..start + cell.column_span];
                    if span.contains(&true) {
                        return Err("overlapping source cells");
                    }
                    span.fill(true);
                }
                if cell.byte_start != cell.byte_end {
                    ranges.push((cell.byte_start, cell.byte_end));
                }
                let references = cell.direct_headers();
                headers = headers
                    .checked_sub(references.len())
                    .ok_or("header reference limit")?;
                let mut seen = BTreeSet::new();
                for &header in references {
                    if header == index
                        || !seen.insert(header)
                        || table
                            .cells
                            .get(header)
                            .is_none_or(|h| h.role == CellRole::Data)
                    {
                        return Err("invalid header reference");
                    }
                }
            }
            ranges.sort_unstable();
            if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
                return Err("source cell quote ranges overlap");
            }
        }
        // Bounded by the counts above, including all integer and enum fields.
        if serde_json::to_vec(self)
            .map_err(|_| "cannot encode structure")?
            .len()
            > MAX_STRUCTURE_BYTES
        {
            return Err("serialized structure limit");
        }
        Ok(())
    }
}
