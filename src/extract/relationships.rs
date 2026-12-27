//! Retrieval signals from original source relationships. Neither candidates
//! nor search variants modify the text that find and citations inspect.
use super::focus::{self, for_each_term_span};
use super::structure::{CellRole, DocumentStructure, StructuredTable};
use super::structure_view::{RowQuotes, StructureSelection};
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
        if (2..=64).contains(&terms.len())
            && !index.partial
            && !index.tables.iter().any(|t| t.partial)
        {
            let mut visits = 1_048_576usize;
            for (i, table) in index.tables.iter().enumerate() {
                if result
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
            *visits = visits.checked_sub(active.len())?;
            let mut direct = 0;
            let mut direct_data = 0;
            let mut width = 0;
            let mut range = table.byte_end..table.byte_start;
            for &i in active {
                let cell = &table.cells[i];
                width += cell.column_span;
                if cell.row == row {
                    range.start = range.start.min(cell.byte_start);
                    range.end = range.end.max(cell.byte_end);
                    direct |= bits[i];
                    if cell.role == CellRole::Data {
                        direct_data |= bits[i];
                    }
                }
            }
            if direct == 0 || width != table.columns || range.start >= range.end {
                continue;
            }
            // Terms visible in the data itself support a row-level excerpt.
            // When the query depends on headings, a single cell must support
            // it with its own headers. Unioning Winter with a value belonging
            // to Summer would make a column swap look like a valid answer.
            let mut supported = direct_data == all;
            if !supported {
                for &i in active {
                    let cell = &table.cells[i];
                    if cell.role != CellRole::Data || (direct_data != 0 && bits[i] == 0) {
                        continue;
                    }
                    if cell.header_indices.is_none() {
                        *visits = visits.checked_sub(table.cells.len())?;
                    }
                    let mut covered = bits[i];
                    let direct = table.headers(i, row, cell, visits).ok()?;
                    for header in table.header_path(&direct, visits).ok()? {
                        covered |= bits[header - 1];
                    }
                    if covered == all {
                        supported = true;
                        break;
                    }
                }
            }
            if !supported {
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
        let source = RowQuotes {
            projection: text,
            citation: None,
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
        let references: BTreeMap<_, _> = data
            .context
            .iter()
            .chain(&data.cells)
            .map(|c| (c.index, c.text.as_str()))
            .collect();
        for cell in &data.cells {
            output.push('\n');
            let mut labels = cell
                .label_headers
                .iter()
                .filter_map(|i| references.get(i).copied())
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

#[cfg(test)]
mod tests {

    fn project(source: &str, query: &str) -> String {
        let url = url::Url::parse("https://example.org/").unwrap();
        let options = crate::extract::ExtractOptions {
            focus: Some(query.to_owned()),
            ..Default::default()
        };
        crate::extract::extract_document(source, &url, Some("text/html"), &options)
            .unwrap()
            .content
    }

    #[test]
    fn column_terms_bind_only_the_queried_value_under_that_heading() {
        let html = r#"<main><h1>Weather</h1><table><tr><th scope="col">Station</th><th scope="col">Summer</th><th scope="col">Winter</th></tr><tr><th scope="row">Nantes</th><td>641</td><td>997</td></tr><tr><th scope="row">Madrid</th><td>997</td><td>641</td></tr></table></main>"#;
        for (query, row) in [
            ("Winter 641", "1:3"),
            ("Summer 641", "1:2"),
            ("Nantes Winter", "1:2"),
            ("Nantes Summer 641", "1:2"),
            ("Madrid Winter 641", "1:3"),
        ] {
            let result = project(html, query);
            assert!(
                result.starts_with(&format!("Table row {row}\n")),
                "{query}: {result}"
            );
        }
        for query in ["Nantes Winter 641", "Madrid Summer 641", "Nantes Madrid"] {
            let result = project(html, query);
            assert!(!result.starts_with("Table row "), "{query}: {result}");
        }
    }

    #[test]
    fn focus_follows_only_the_declared_path_for_repeated_labels() {
        let html = r#"<table><tr><th id=us>US</th><th id=eu>Europe</th></tr>
            <tr><th id=first headers=us>Price</th><th id=second headers=eu>Price</th></tr>
            <tr><td headers=second>Lancaster</td><td headers=first>Norfolk</td></tr></table>"#;
        let result = project(html, "Europe Lancaster");
        assert!(result.starts_with("Table row 1:3\n"), "{result}");
        assert!(result.contains("Europe / Price = Lancaster"), "{result}");
        assert!(!project(html, "Europe Norfolk").starts_with("Table row "));
    }

    #[test]
    fn explicit_headers_exclude_unrelated_adjacent_headings() {
        let html = r#"<table><tr><th id="a">West</th><th id="b">East</th></tr>
            <tr><td headers="b">Lancaster</td><td headers="a">Norfolk</td></tr></table>"#;
        assert!(project(html, "East Lancaster").starts_with("Table row 1:2\n"));
        assert!(!project(html, "West Lancaster").starts_with("Table row "));
    }
}
