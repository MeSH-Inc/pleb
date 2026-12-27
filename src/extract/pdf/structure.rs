//! The worker sends page numbers, aligned row starts and physical hyphen positions.
//! The parent checks those facts against the complete projection before slicing.
//! No cell text is duplicated and no semantic header roles are inferred.
use crate::extract::pdf_engine::{Mark, PageMarks};
use crate::extract::structure::{
    CellRole, DocumentStructure, StructureOrigin, StructuredCell, StructuredTable, WordJoin,
    MAX_CELLS, MAX_COLUMNS, MAX_ROWS, MAX_TABLES, MAX_WORD_JOINS,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Layout {
    grids: Vec<Grid>,
    hyphens: Vec<usize>,
    pub(super) partial: bool,
    #[serde(skip)]
    cells: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grid {
    page: usize,
    columns: usize,
    starts: Vec<usize>,
}

impl Layout {
    /// Trimming, removing controls and demoting headings may shift later
    /// positions. Remap by line ordinal, never by searching for a repeated
    /// string. A changed line cannot vouch for a relationship.
    pub(super) fn page(
        &mut self,
        page: usize,
        base: usize,
        original: &str,
        rendered: &str,
        marks: PageMarks,
    ) {
        self.partial |= marks.partial;
        if marks.entries.is_empty() {
            return;
        }
        if original.lines().count() != rendered.lines().count() {
            self.partial = true;
            return;
        }
        let mut entries = marks.entries.into_iter().peekable();
        let mut grid = None;
        let (mut src, mut dest) = (0, 0);
        for (before, after) in original.split('\n').zip(rendered.split('\n')) {
            while let Some((at, mark)) = entries.next_if(|(at, _)| *at < src + before.len()) {
                if matches!(mark, Mark::Row { first: true, .. } | Mark::Hyphen) {
                    self.finish_grid(grid.take());
                }
                if before != after || at < src {
                    self.partial = true;
                    grid = None;
                    continue;
                }
                let pos = dest + (at - src);
                match mark {
                    Mark::Row { columns, first } => {
                        if first {
                            grid = Some(Grid {
                                page,
                                columns,
                                starts: Vec::new(),
                            });
                        }
                        if let Some(grid) = &mut grid {
                            grid.starts.push(base + pos);
                        }
                    }
                    Mark::OmittedRow => grid = None,
                    Mark::Hyphen => {
                        if self.hyphens.len() >= MAX_WORD_JOINS
                            || word_join(rendered, pos).is_none()
                        {
                            self.partial = true;
                            continue;
                        }
                        self.hyphens.push(base + pos);
                    }
                }
            }
            src += before.len() + 1;
            dest += after.len() + 1;
        }
        self.partial |= entries.next().is_some();
        self.finish_grid(grid);
    }

    fn finish_grid(&mut self, grid: Option<Grid>) {
        let Some(grid) = grid else { return };
        let count = grid.starts.len() * grid.columns;
        if grid.starts.len() < 3 || self.grids.len() == MAX_TABLES || count > MAX_CELLS - self.cells
        {
            self.partial = true;
            return;
        }
        self.cells += count;
        self.grids.push(grid);
    }

    pub(super) fn resolve(
        self,
        projection: &str,
        pages: &[(usize, usize)],
        tail: Option<usize>,
    ) -> Option<DocumentStructure> {
        if self.grids.len() > MAX_TABLES
            || self.hyphens.len() > MAX_WORD_JOINS
            || pages.len() > super::MAX_PDF_PAGES
            || pages
                .windows(2)
                .any(|pair| pair[0].0 >= pair[1].0 || pair[0].1 >= pair[1].1)
        {
            return None;
        }
        let mut result = DocumentStructure {
            partial: self.partial,
            ..Default::default()
        };
        let mut cells_left = MAX_CELLS;
        let mut previous_end = 0;
        for grid in self.grids {
            let rows = grid.starts.len();
            if !(3..=MAX_ROWS).contains(&rows) || !(3..=MAX_COLUMNS).contains(&grid.columns) {
                return None;
            }
            cells_left = cells_left.checked_sub(rows * grid.columns)?;
            let page_index = pages.binary_search_by_key(&grid.page, |&(n, _)| n).ok()?;
            let page_start = pages[page_index].1;
            let page_end = pages
                .get(page_index + 1)
                .map(|p| p.1)
                .or(tail)
                .unwrap_or(projection.len());
            let page = projection.get(page_start..page_end)?;
            if !page.starts_with(&format!("## Page {}\n", grid.page)) {
                return None;
            }
            let byte_start = grid.starts[0];
            let mut cells = Vec::with_capacity(rows * grid.columns);
            for (row, start) in grid.starts.into_iter().enumerate() {
                if start < previous_end
                    || start <= page_start
                    || projection.as_bytes().get(start - 1) != Some(&b'\n')
                {
                    return None;
                }
                if row > 0 && !projection.get(previous_end..start)?.trim().is_empty() {
                    return None;
                }
                let line = projection.get(start..page_end)?.split('\n').next()?;
                let mut offset = start;
                let mut parts = line.split('\t');
                for column in 0..grid.columns {
                    let part = parts.next()?;
                    if part.trim().is_empty() {
                        return None;
                    }
                    cells.push(StructuredCell {
                        row,
                        column,
                        row_span: 1,
                        column_span: 1,
                        role: CellRole::Data,
                        byte_start: offset + part.len() - part.trim_start().len(),
                        byte_end: offset + part.trim_end().len(),
                        header_indices: Vec::new(),
                    });
                    offset += part.len() + 1;
                }
                if parts.next().is_some() {
                    return None;
                }
                previous_end = start + line.len();
            }
            result.tables.push(StructuredTable {
                origin: StructureOrigin::InferredPdfLayout,
                page: Some(grid.page),
                byte_start,
                byte_end: previous_end,
                rows,
                columns: grid.columns,
                partial: false,
                cells,
            });
        }
        for offset in self.hyphens {
            result.word_joins.push(word_join(projection, offset)?);
        }
        result.validate(projection).ok()?;
        Some(result)
    }
}

fn word_join(text: &str, left_end: usize) -> Option<WordJoin> {
    let before = text.get(..left_end)?;
    let following = text.get(left_end..)?.strip_prefix('-')?;
    let right = following
        .strip_prefix("\n\n")
        .or_else(|| following.strip_prefix('\n'))
        .unwrap_or(following);
    let right_start = text.len() - right.len();
    if !right.starts_with(char::is_lowercase) {
        return None;
    }
    let left = before
        .char_indices()
        .rev()
        .take(256)
        .take_while(|(_, c)| c.is_alphabetic())
        .last()?
        .0;
    let right_bytes: usize = right
        .chars()
        .take(256)
        .take_while(|c| c.is_alphabetic())
        .map(char::len_utf8)
        .sum();
    let byte_end = right_start + right_bytes;
    (byte_end - left <= 256).then_some(WordJoin {
        byte_start: left,
        left_end,
        right_start,
        byte_end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_geometry_cannot_rebind_a_quote_to_another_page_or_character() {
        let text = "## Page 1\n\nÉ\t2\t3\nA\tB\tC\nQ\tR\tS\n\n## Page 2\n\nZ\t8\t9";
        let first = text.find('É').unwrap();
        let second = text.find("A\t").unwrap();
        let third = text.find("Q\t").unwrap();
        let other = text.find("Z\t").unwrap();
        let pages = [(1, 0), (2, text.find("## Page 2").unwrap())];
        let resolve = |page, columns, starts: Vec<usize>| {
            Layout {
                grids: vec![Grid {
                    page,
                    columns,
                    starts,
                }],
                ..Layout::default()
            }
            .resolve(text, &pages, None)
        };
        let legal = vec![first, second, third];
        assert!(resolve(1, 3, legal.clone()).is_some());
        assert!(resolve(2, 3, legal.clone()).is_none());
        assert!(resolve(1, 4, legal.clone()).is_none());
        assert!(resolve(1, usize::MAX, legal).is_none());
        for bad in [
            vec![first + 1, second, third],
            vec![first, first, third],
            vec![first, third, second],
            vec![first, second, other],
            vec![first, second, usize::MAX],
        ] {
            assert!(resolve(1, 3, bad).is_none());
        }
    }

    #[test]
    fn retrieval_rejects_non_words_and_invalid_byte_boundaries() {
        assert!(word_join("algo-\n\nrithm", 4).is_some());
        assert!(word_join("algo-\n\n\nrithm", 4).is_none());
        assert!(word_join("algo:\nrithm", 4).is_none());
        assert!(word_join("é-cole", 1).is_none());
        assert!(word_join("A-123", 1).is_none());
        assert!(word_join(&format!("{}-xy", "a".repeat(254)), 254).is_none());
        assert!(word_join("a-z", usize::MAX).is_none());
    }
}
