//! Retrieval signals from original source relationships. Neither candidates
//! nor search variants modify the text that find and citations inspect.
use super::focus::{self, for_each_term_span};
use super::structure::{CellRole, DocumentStructure, StructuredTable};
use super::structure_view::{StructureSelection, StructureSource};
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::ops::Range;

#[derive(Default)]
pub(crate) struct Relationships {
    joins: Vec<JoinedTerm>,
    rows: Vec<RowHit>,
}

#[derive(Clone, Copy)]
pub(crate) struct JoinedTerm {
    pub start: usize,
    pub end: usize,
    pub term: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct RowHit {
    pub start: usize,
    pub end: usize,
    pub selector: StructureSelection,
}

impl Relationships {
    pub fn matching(
        text: &str,
        structure: Option<&DocumentStructure>,
        terms: &BTreeMap<&str, usize>,
    ) -> Self {
        let mut result = Self::default();
        let Some(index) = structure else {
            return result;
        };
        if terms.is_empty() || index.validate(text).is_err() {
            return result;
        }
        for join in &index.word_joins {
            let mut word = text[join.byte_start..join.left_end].to_owned();
            word.push_str(&text[join.right_start..join.byte_end]);
            // Require one whole lexical token, never an arbitrary substring
            // or an extra stem of a word that was already indexed.
            for_each_term_span(&word, |start, end, token| {
                if start == 0 && end == word.len() {
                    if let Some(&term) = terms.get(token) {
                        result.joins.push(JoinedTerm {
                            start: join.byte_start,
                            end: join.byte_end,
                            term,
                        });
                    }
                }
            });
        }
        // Ordinary BM25 remains available for longer queries. Never treat
        // repeated terms or the same cell spanning a row as extra evidence.
        if (2..=64).contains(&terms.len()) {
            let mut visits = 1_048_576usize;
            for (i, table) in index.tables.iter().enumerate() {
                if !table.partial
                    && result
                        .match_table(text, terms, table, i, &mut visits)
                        .is_none()
                {
                    // An incomplete search must not imply a uniquely matching row.
                    result.rows.clear();
                    break;
                }
            }
            result.rows.sort_unstable_by_key(|row| row.start);
        }
        result
    }

    fn match_table(
        &mut self,
        text: &str,
        terms: &BTreeMap<&str, usize>,
        table: &StructuredTable,
        number: usize,
        visits: &mut usize,
    ) -> Option<()> {
        let bits: Vec<_> = table
            .cells
            .iter()
            .map(|cell| {
                let mut bits = 0u64;
                for_each_term_span(&text[cell.byte_start..cell.byte_end], |_, _, token| {
                    if let Some(&position) = terms.get(token) {
                        bits |= 1u64 << position;
                    }
                });
                bits
            })
            .collect();
        let all = u64::MAX >> (64 - terms.len());
        if bits.iter().fold(0, |acc, &b| acc | b) != all {
            return Some(());
        }
        let mut rows = vec![Vec::new(); table.rows];
        for (i, cell) in table.cells.iter().enumerate() {
            for row in &mut rows[cell.row..cell.row + cell.row_span] {
                row.push(i);
            }
        }
        for (row, active) in rows.iter().enumerate() {
            let mut seen = 0;
            let mut direct = 0;
            let mut width = 0;
            let mut data = false;
            let mut range = table.byte_end..table.byte_start;
            for &i in active {
                let cell = &table.cells[i];
                width += cell.column_span;
                seen |= bits[i];
                if cell.row == row {
                    range.start = range.start.min(cell.byte_start);
                    range.end = range.end.max(cell.byte_end);
                    direct |= bits[i];
                    data |= cell.role == CellRole::Data;
                }
                for &h in &cell.header_indices {
                    seen |= bits[h];
                }
            }
            if direct == 0 || !data || width != table.columns || range.start >= range.end {
                continue;
            }
            // Only inspect potential headers for rows with lexical support.
            // This shares the resolver used by explicit table reads.
            if seen != all {
                for &i in active {
                    let cell = &table.cells[i];
                    if cell.header_indices.is_empty() && cell.role == CellRole::Data {
                        *visits = visits.checked_sub(table.cells.len())?;
                        for header in table.headers(i, row, cell, visits).ok()? {
                            seen |= bits[header - 1];
                        }
                    }
                }
            }
            if seen != all {
                continue;
            }
            // Preserve the exact Markdown row, including authored delimiters.
            // Keep a misplaced source range from borrowing a neighboring row.
            let start = text[table.byte_start..range.start]
                .rfind('\n')
                .map_or(table.byte_start, |n| table.byte_start + n + 1);
            let end = text[range.end..table.byte_end]
                .find('\n')
                .map_or(table.byte_end, |n| range.end + n);
            self.rows.push(RowHit {
                start,
                end,
                selector: StructureSelection::Row {
                    table: NonZeroUsize::new(number + 1)?,
                    row: NonZeroUsize::new(row + 1)?,
                },
            });
        }
        Some(())
    }

    pub fn joins_in(&self, range: Range<usize>) -> impl Iterator<Item = JoinedTerm> + '_ {
        let start = self.joins.partition_point(|j| j.start < range.start);
        self.joins[start..]
            .iter()
            .take_while(move |j| j.start < range.end)
            .filter(move |j| j.end <= range.end)
            .copied()
    }

    pub fn row_in(&self, range: Range<usize>) -> Option<RowHit> {
        let index = self.rows.partition_point(|r| r.start < range.start);
        let row = *self.rows.get(index)?;
        if row.end > range.end
            || self
                .rows
                .get(index + 1)
                .is_some_and(|r| r.start < range.end)
        {
            return None;
        }
        Some(row)
    }
}

/// A unique table match can depend on a cell many rows away. Render only
/// complete cells, with their source context and a follow-up selector.
pub(super) fn focus_projection(
    text: &str,
    structure: Option<&DocumentStructure>,
    query: &str,
    budget: usize,
) -> Option<(String, bool)> {
    let index = structure?;
    if query.contains('"') {
        return None;
    }
    let words = focus::scoring_terms(query);
    let mut terms = BTreeMap::new();
    for word in &words {
        let i = terms.len();
        terms.entry(word.as_str()).or_insert(i);
    }
    let matches = Relationships::matching(text, Some(index), &terms);
    if let Some(hit) = matches.row_in(0..text.len()) {
        let source = StructureSource {
            projection: text,
            index: Some(index),
            acquired_sha256: None,
            scope: super::ExtractionScope::Clean,
            extractor_version: "",
            citation: None,
            incomplete: false,
        };
        let StructureSelection::Row { table, row } = hit.selector else {
            return None;
        };
        let data = source
            .row(&index.tables[table.get() - 1], table.get(), row.get())
            .ok()?;
        let mut output = format!("Table row {}", hit.selector);
        if output.len() > budget {
            return None;
        }
        let cue = output.len();
        for cell in &data.cells {
            output.push('\n');
            let mut labels = cell
                .headers
                .iter()
                .filter_map(|i| {
                    data.context
                        .iter()
                        .chain(&data.cells)
                        .find(|h| h.index == *i)
                })
                .map(|h| h.text.as_str())
                .filter(|s| !s.is_empty())
                .peekable();
            if labels.peek().is_some() {
                output.push_str(&labels.collect::<Vec<_>>().join(" / "));
                output.push_str(" = ");
            }
            output.push_str(if cell.text.is_empty() {
                "[empty]"
            } else {
                &cell.text
            });
            if cell.inherited {
                output.push_str(" [inherited]");
            }
            if output.len() > budget {
                output.truncate(cue);
                break;
            }
        }
        return Some((output, true));
    }
    // A physical line wrap is a retrieval hint only. Prefer ordinary literal
    // matches and retain a contiguous window around the original spelling.
    if terms.len() != 1 {
        return None;
    }
    let hit = matches.joins.first()?;
    let length = hit.end - hit.start;
    if length > budget {
        return None;
    }
    let mut literal = false;
    for_each_term_span(text, |_, _, word| literal |= terms.contains_key(word));
    if literal {
        return None;
    }
    let start = text.ceil_char_boundary(hit.start.saturating_sub((budget - length) / 3));
    let end = text.floor_char_boundary(start.saturating_add(budget).min(text.len()));
    let (start, end) = focus::snap_window(text, start, end, hit.start, hit.end, budget);
    Some((
        text[start..end].trim().to_owned(),
        start > 0 || end < text.len(),
    ))
}
