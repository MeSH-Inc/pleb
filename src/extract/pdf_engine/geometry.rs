//! Facts established by positioned text before Markdown loses its geometry.
//! Offsets here follow the formatter's own output, including escapes and fences.
use super::layout::TextLine;
use crate::extract::structure::{MAX_CELLS, MAX_COLUMNS, MAX_WORD_JOINS};

#[derive(Clone, Copy)]
pub(in crate::extract) enum Mark {
    Row { columns: usize, first: bool },
    Hyphen,
    OmittedRow { first: bool },
}

#[derive(Default)]
pub(in crate::extract) struct PageMarks {
    pub(in crate::extract) entries: Vec<(usize, Mark)>,
    pub(in crate::extract) partial: bool,
    anchors: Vec<f32>,
    last_y: f32,
    cell_count: usize,
    rows_closed: bool,
    joins: usize,
}

impl PageMarks {
    /// One translation after appending a region (or prepending an open fence).
    /// Each mark is translated at most twice.
    pub(super) fn translate(&mut self, from: usize, by: usize) {
        for (at, _) in &mut self.entries[from..] {
            *at += by;
        }
    }

    pub(super) fn line(&mut self, line: &TextLine, outside: bool, offset: usize) {
        if self.rows_closed {
            return;
        }
        let columns = line.column_starts.len();
        // Two adjacent runs can be independent prose columns. Require at least
        // three geometric columns and the retained alignment tabs, which the
        // layout engine emits only after three equal-width rows agree.
        if !outside || columns < 3 || !line.text.contains('\t') {
            // Width or alignment evidence is missing. The projected words
            // remain intact, so this is only an incomplete relationship index.
            self.partial |= outside && columns > 1;
            self.anchors.clear();
            return;
        }
        let dy = self.last_y - line.y;
        let first = self.anchors.len() != columns
            || dy <= 0.0
            || dy > line.font_size * 3.5
            || self
                .anchors
                .iter()
                .zip(&line.column_starts)
                .any(|(a, b)| (a - b).abs() > 3.0);
        if columns > MAX_COLUMNS
            || columns > MAX_CELLS - self.cell_count
            || !line.font_size.is_finite()
            || line.text.split('\t').count() != columns
            || line.text.split('\t').any(|cell| cell.trim().is_empty())
            || line.text.contains(['\r', '\n'])
        {
            // A single sentinel preserves an earlier complete grid and drops
            // an unfinished one, even if the rest of this page is enormous.
            self.entries.push((offset, Mark::OmittedRow { first }));
            self.rows_closed = true;
            self.partial = true;
            return;
        }
        if first {
            self.anchors.clone_from(&line.column_starts);
        }
        self.last_y = line.bottom_y;
        self.cell_count += columns;
        self.entries.push((offset, Mark::Row { columns, first }));
    }

    pub(super) fn hyphen(&mut self, offset: usize) {
        if self.joins >= MAX_WORD_JOINS {
            self.partial = true;
        } else {
            self.joins += 1;
            self.entries.push((offset, Mark::Hyphen));
        }
    }
}
