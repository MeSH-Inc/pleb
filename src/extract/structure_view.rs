//! Bounded, atomic public views of source relationships.
//! Source positions are zero-based UTF-8 offsets. Public table/row/column
//! numbers and cell indices start at one.
use super::structure::{
    CellRole, DocumentStructure, StructureOrigin, StructuredCell, StructuredTable,
};
use super::ExtractionScope;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::{self, Write};
use std::num::NonZeroUsize;
use std::str::FromStr;

const MAX_VIEW_BYTES: usize = 48 * 1024;
const MAX_VIEW_LINKS: usize = 2048;
const SELECTOR_ERROR: &str = "expected tables or TABLE:ROW with positive one-based numbers";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum StructureSelection {
    Tables,
    Row {
        table: NonZeroUsize,
        row: NonZeroUsize,
    },
}

impl fmt::Display for StructureSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tables => f.write_str("tables"),
            Self::Row { table, row } => write!(f, "{table}:{row}"),
        }
    }
}
impl From<StructureSelection> for String {
    fn from(s: StructureSelection) -> Self {
        s.to_string()
    }
}
impl TryFrom<String> for StructureSelection {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}
impl FromStr for StructureSelection {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "tables" {
            return Ok(Self::Tables);
        }
        let number = |s: &str| {
            if s.len() > 4 || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(SELECTOR_ERROR);
            }
            s.parse::<NonZeroUsize>().map_err(|_| SELECTOR_ERROR)
        };
        let (table, row) = value.split_once(':').ok_or(SELECTOR_ERROR)?;
        Ok(Self::Row {
            table: number(table)?,
            row: number(row)?,
        })
    }
}
impl JsonSchema for StructureSelection {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "StructureSelection".into()
    }
    fn inline_schema() -> bool {
        true
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type":"string","pattern":"^(tables|[1-9][0-9]{0,3}:[1-9][0-9]{0,3})$"})
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StructureStatus {
    Available,
    Partial,
    None,
    Limited,
    Unarchived,
    OutOfRange,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TableSummary {
    pub table: usize,
    pub origin: StructureOrigin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    pub rows: usize,
    pub columns: usize,
    pub partial: bool,
    pub byte_start: usize,
    pub byte_end: usize,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CellQuote {
    pub index: usize,
    pub row: usize,
    pub column: usize,
    pub row_span: usize,
    pub column_span: usize,
    pub inherited: bool,
    pub role: CellRole,
    pub text: String,
    pub byte_start: usize,
    pub byte_end: usize,
    /// One-based indices in the same table. Resolve in cells or context.
    pub headers: Vec<usize>,
    // Direct references are part of the wire contract. The flattened,
    // ancestor-first order is only for readable labels.
    #[serde(skip)]
    pub(super) label_headers: Vec<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub declared_headers: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citation: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RowView {
    pub table: usize,
    pub row: usize,
    pub cells: Vec<CellQuote>,
    /// Original header cells outside the requested row, emitted once each.
    pub context: Vec<CellQuote>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct StructureView {
    pub schema_version: u32,
    pub selector: StructureSelection,
    pub status: StructureStatus,
    pub scope: ExtractionScope,
    pub extractor_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acquired_sha256: Option<String>,
    pub projected_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structure_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_bytes: Option<usize>,
    pub tables: Vec<TableSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<RowView>,
}

pub(crate) struct StructureSource<'a> {
    pub projection: &'a str,
    pub index: Option<&'a DocumentStructure>,
    pub acquired_sha256: Option<&'a str>,
    pub scope: ExtractionScope,
    pub extractor_version: &'a str,
    pub citation: Option<&'a str>,
    pub incomplete: bool,
}

impl StructureSource<'_> {
    pub(crate) fn view(
        &self,
        selector: StructureSelection,
        max_bytes: Option<usize>,
    ) -> (StructureView, String) {
        use StructureStatus::*;
        let mut view = StructureView {
            schema_version: super::structure::STRUCTURE_VERSION,
            selector,
            status: Available,
            scope: self.scope,
            extractor_version: self.extractor_version.to_owned(),
            acquired_sha256: self.acquired_sha256.map(str::to_owned),
            projected_sha256: crate::sha256_hex(self.projection.as_bytes()),
            structure_sha256: Default::default(),
            citation: self.citation.map(str::to_owned),
            reason: Default::default(),
            required_bytes: Default::default(),
            tables: Vec::new(),
            row: Default::default(),
        };
        if let Some(index) = self.index {
            if index.validate(self.projection).is_err() {
                view.withhold(Partial, "unverified_projection");
            } else {
                view.structure_sha256 = Some(index.digest());
                match selector {
                    StructureSelection::Tables => {
                        for (i, table) in index.tables.iter().enumerate() {
                            view.tables.push(table.summary(i + 1));
                        }
                        if index.partial
                            || self.incomplete
                            || index.tables.iter().any(|t| t.partial)
                        {
                            view.status = Partial;
                            view.reason = Some("incomplete_structure");
                        } else if view.tables.is_empty() {
                            view.status = None;
                        }
                    }
                    StructureSelection::Row { table, row } => {
                        let ti = table.get();
                        let ri = row.get();
                        if let Some(t) = index.tables.get(ti - 1) {
                            view.tables.push(t.summary(ti));
                            if t.partial {
                                view.withhold(Partial, "incomplete_table");
                            } else if ri > t.rows {
                                view.withhold(OutOfRange, "unknown_row");
                            } else {
                                let quotes = RowQuotes {
                                    projection: self.projection,
                                    citation: self.citation,
                                };
                                match quotes.row(t, ti, ri) {
                                    Ok(data) => {
                                        view.row = Some(data);
                                        if index.partial || self.incomplete {
                                            view.status = Partial;
                                            view.reason = Some("incomplete_document");
                                        }
                                    }
                                    Err(reason) => view.withhold(
                                        if matches!(reason, "missing_cell" | "header_cycle") {
                                            Partial
                                        } else {
                                            Limited
                                        },
                                        reason,
                                    ),
                                }
                            }
                        } else if index.partial || self.incomplete {
                            view.withhold(Partial, "incomplete_structure");
                        } else {
                            view.withhold(OutOfRange, "unknown_table");
                        }
                    }
                }
            }
        } else if self.citation.is_some() {
            view.withhold(Unarchived, "legacy_snapshot");
        } else if self.incomplete {
            view.withhold(Partial, "incomplete_document");
        } else {
            view.status = None;
        }

        // Never deliver a dangling reference after the final fit. Reserve
        // headroom for document/provenance metadata in the MCP envelope.
        if serde_json::to_vec(&view).map_or(true, |v| v.len() > MAX_VIEW_BYTES) {
            view.withhold(Limited, "relationship_bytes");
        }
        let mut text = view.render();
        // A heading may recur in the rendered body many times. Bound
        // escaped bytes as well as raw bytes before the MCP envelope.
        if serde_json::to_vec(&text).map_or(true, |v| v.len() > 2 * MAX_VIEW_BYTES) {
            view.withhold(Limited, "relationship_bytes");
            text = view.render();
        }
        let max_bytes = max_bytes.unwrap_or(usize::MAX);
        if text.len() > max_bytes {
            let required = text.len();
            if view.row.is_some()
                || (matches!(selector, StructureSelection::Tables) && !view.tables.is_empty())
            {
                view.withhold(Limited, "max_bytes");
                text = view.render();
            }
            // Clipping a diagnostic must not replace an existing typed reason.
            view.required_bytes = Some(required);
            if text.len() > max_bytes {
                text.clear();
            }
        }
        (view, text)
    }
}

/// Resolve only source quotes and relationships. Focus and explicit reads
/// share this bounded operation without inventing acquisition metadata.
pub(super) struct RowQuotes<'a> {
    pub projection: &'a str,
    pub citation: Option<&'a str>,
}

impl RowQuotes<'_> {
    pub(super) fn row(
        &self,
        table: &StructuredTable,
        table_number: usize,
        row_number: usize,
    ) -> Result<RowView, &'static str> {
        let row = row_number - 1;
        let mut active = table
            .cells
            .iter()
            .enumerate()
            .filter(|(_, c)| c.row <= row && row < c.row + c.row_span)
            .collect::<Vec<_>>();
        active.sort_by_key(|(_, c)| c.column);
        // Sparse holes and authored empty cells have different meanings.
        if active.iter().map(|(_, c)| c.column_span).sum::<usize>() != table.columns {
            return Err("missing_cell");
        }
        let mut remaining = MAX_VIEW_BYTES;
        let mut links = MAX_VIEW_LINKS;
        let present: BTreeSet<_> = active.iter().map(|(i, _)| i + 1).collect();
        let mut context = BTreeSet::new();
        let mut cells = Vec::with_capacity(active.len());
        for (i, cell) in &active {
            let headers = table.headers(*i, row, cell, &mut links)?;
            let label_headers = table.header_path(&headers, &mut links)?;
            for &h in &label_headers {
                let header = &table.cells[h - 1];
                // The readable view repeats a heading for every association.
                // Charge those bytes even if JSON shares the quote.
                remaining = remaining
                    .checked_sub(header.byte_end - header.byte_start + 3)
                    .ok_or("relationship_bytes")?;
                if !present.contains(&h) {
                    context.insert(h - 1);
                }
            }
            let mut quote = self.quote(*i, cell, headers, cell.row < row, &mut remaining)?;
            quote.label_headers = label_headers;
            cells.push(quote);
        }
        let context = context
            .into_iter()
            .map(|i| {
                let header = &table.cells[i];
                let parents = header
                    .header_indices
                    .iter()
                    .flatten()
                    .map(|h| h + 1)
                    .collect();
                self.quote(i, header, parents, false, &mut remaining)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RowView {
            table: table_number,
            row: row_number,
            cells,
            context,
        })
    }

    fn quote(
        &self,
        index: usize,
        c: &StructuredCell,
        headers: Vec<usize>,
        inherited: bool,
        remaining: &mut usize,
    ) -> Result<CellQuote, &'static str> {
        let raw = &self.projection[c.byte_start..c.byte_end];
        *remaining = remaining
            .checked_sub(raw.len() + 96)
            .ok_or("relationship_bytes")?;
        Ok(CellQuote {
            index: index + 1,
            row: c.row + 1,
            column: c.column + 1,
            row_span: c.row_span,
            column_span: c.column_span,
            inherited,
            role: c.role,
            text: raw.to_owned(),
            byte_start: c.byte_start,
            byte_end: c.byte_end,
            declared_headers: c.header_indices.is_some(),
            headers,
            label_headers: Vec::new(),
            // Empty ranges have no byte quote. The row's document handle and
            // relationship digest distinguish an authored blank from a hole.
            citation: self
                .citation
                .filter(|_| !raw.is_empty())
                .map(|base| format!("{base}@{}..{}", c.byte_start, c.byte_end)),
        })
    }
}

impl StructuredTable {
    fn summary(&self, table: usize) -> TableSummary {
        TableSummary {
            table,
            origin: self.origin,
            page: self.page,
            rows: self.rows,
            columns: self.columns,
            byte_start: self.byte_start,
            byte_end: self.byte_end,
            partial: self.partial,
        }
    }

    pub(super) fn headers(
        &self,
        index: usize,
        row: usize,
        cell: &StructuredCell,
        links: &mut usize,
    ) -> Result<Vec<usize>, &'static str> {
        let mut out = Vec::new();
        let mut push = |i: usize| {
            *links = links.checked_sub(1).ok_or("header_reference_limit")?;
            out.push(i + 1);
            Ok::<_, &'static str>(())
        };
        if let Some(declared) = &cell.header_indices {
            for &i in declared {
                push(i)?;
            }
        } else if cell.role == CellRole::Data && self.origin != StructureOrigin::InferredPdfLayout {
            for (i, h) in self.cells.iter().enumerate() {
                if index == i || h.role == CellRole::Data {
                    continue;
                }
                let above = h.row + h.row_span <= cell.row
                    && h.column < cell.column + cell.column_span
                    && cell.column < h.column + h.column_span;
                let left = h.column + h.column_span <= cell.column
                    && h.row <= row
                    && row < h.row + h.row_span;
                if (above && matches!(h.role, CellRole::ColumnHeader | CellRole::Header))
                    || (left && matches!(h.role, CellRole::RowHeader | CellRole::Header))
                {
                    push(i)?;
                }
            }
        }
        Ok(out)
    }

    /// Follow declared header-to-header relationships, without guessing an
    /// ancestry between adjacent THs. Parent order follows the source token
    /// list. Each unique label is emitted once per cell. Shared subtrees are
    /// visited once, repeated references still consume the work budget.
    pub(super) fn header_path(
        &self,
        direct: &[usize],
        links: &mut usize,
    ) -> Result<Vec<usize>, &'static str> {
        let mut stack: Vec<_> = direct.iter().rev().map(|&h| (h, false)).collect();
        let mut open = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        while let Some((index, closing)) = stack.pop() {
            if closing {
                open.remove(&index);
                seen.insert(index);
                ordered.push(index);
                continue;
            }
            if seen.contains(&index) {
                continue;
            }
            if !open.insert(index) {
                return Err("header_cycle");
            }
            stack.push((index, true));
            if let Some(parents) = &self.cells[index - 1].header_indices {
                *links = links
                    .checked_sub(parents.len())
                    .ok_or("header_reference_limit")?;
                stack.extend(parents.iter().rev().map(|parent| (parent + 1, false)));
            }
        }
        Ok(ordered)
    }
}

impl StructureView {
    fn withhold(&mut self, status: StructureStatus, reason: &'static str) {
        self.status = status;
        self.row = None;
        self.reason = Some(reason);
        if self.tables.len() > 1 {
            self.tables.clear();
        }
    }

    /// Kept outside the bounded body so a tiny budget still gives the caller
    /// a way to recover the same representation.
    pub fn cue(&self, surface: crate::surface::Surface) -> String {
        use crate::surface::Surface;
        let mut cue = self.archive_cue();
        if self.citation.is_none() {
            if let Some(digest) = &self.acquired_sha256 {
                let pin = match surface {
                    Surface::CliFetch | Surface::CliExtract => "--expect-sha256 ",
                    Surface::McpFetch | Surface::McpExtract => "expected_sha256=",
                    _ => "SHA256 ",
                };
                let _ = write!(cue, " · {pin}{digest}");
            }
        }
        cue
    }

    pub fn archive_cue(&self) -> String {
        let mut cue = format!("Table selection {}", self.selector);
        if let Some(reason) = self.reason {
            let _ = write!(cue, " ({reason})");
        }
        if let Some(required) = self.required_bytes {
            let _ = write!(cue, " · requires {required} bytes");
        }
        if let Some(citation) = &self.citation {
            let _ = write!(cue, " · {citation}");
        }
        cue
    }

    pub fn incomplete(&self) -> bool {
        self.required_bytes.is_some()
            || matches!(
                self.status,
                StructureStatus::Limited | StructureStatus::Partial
            )
    }

    fn render(&self) -> String {
        let mut out = String::new();
        if let Some(reason) = self.reason {
            let _ = writeln!(out, "Structure unavailable or incomplete ({reason}).");
        }
        if self.status == StructureStatus::None {
            out.push_str("No supported tables detected.");
        }
        for t in &self.tables {
            let origin = match t.origin {
                StructureOrigin::HtmlTable => "HTML",
                StructureOrigin::AriaTable => "ARIA",
                StructureOrigin::InferredPdfLayout => "inferred PDF layout",
            };
            let _ = writeln!(
                out,
                "Table {} · {origin} · {} rows × {} columns · bytes {}..{}",
                t.table, t.rows, t.columns, t.byte_start, t.byte_end
            );
        }
        if let Some(row) = &self.row {
            let _ = writeln!(out, "Row {}", row.row);
            for c in &row.cells {
                let mut headings = Vec::new();
                for h in &c.label_headers {
                    if let Some(header) =
                        row.context.iter().chain(&row.cells).find(|v| v.index == *h)
                    {
                        headings.push(header.text.as_str());
                    }
                }
                let label = if headings.is_empty() {
                    format!("Column {}", c.column)
                } else {
                    headings.join(" / ")
                };
                let _ = writeln!(
                    out,
                    "{label} = {}{} ({}..{})",
                    if c.text.is_empty() {
                        "[empty]"
                    } else {
                        &c.text
                    },
                    if c.inherited { " [inherited]" } else { "" },
                    c.byte_start,
                    c.byte_end
                );
            }
        }
        out.truncate(out.trim_end().len());
        out
    }
}
