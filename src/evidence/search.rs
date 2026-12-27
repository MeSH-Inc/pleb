use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;

use super::ops::existing_store;
use super::{
    ByteSlice, CitationLocator, CollectionManifest, CollectionName, EvidenceError, PassageUnit,
    SnapshotId, SnapshotRead, SnippetCitation, UnitKind,
};
use crate::extract::focus::{bm25_idf, bm25_term_score, for_each_term_span, tokenize_query_terms};
use crate::extract::relationships::{JoinedTerm, Relationships, RowHit};
use crate::extract::structure_view::StructureSelection;
use crate::extract::{ceil_char_boundary, floor_char_boundary};

const INLINE_SNIPPET_CANDIDATE_CAP: usize = 128;
const SNIPPET_BYTES: usize = 320;
pub const DEFAULT_SEARCH_LIMIT: usize = 8;
pub const MAX_SEARCH_LIMIT: usize = 50;

#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchOutcome {
    Matched,
    NoMatch,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchOutput {
    pub collection: CollectionName,
    pub query: String,
    pub match_outcome: MatchOutcome,
    pub searched_snapshots: usize,
    pub searched_units: usize,
    pub total_matches: usize,
    pub matches: Vec<EvidenceSearchHit>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EvidenceSearchHit {
    pub citation: String,
    pub snapshot_id: SnapshotId,
    pub locator: String,
    pub url: Option<String>,
    pub representation_url: Option<String>,
    pub acquired_sha256: String,
    pub heading: String,
    pub heading_path: Vec<String>,
    pub score: f64,
    pub snippet: String,
    pub snippet_citation: Option<SnippetCitation>,
    pub unit_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structure: Option<RowReference>,
}

/// Resolve inherited values against the original captured document. The
/// contiguous snippet and its byte citation remain independently verifiable.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RowReference {
    pub citation: String,
    pub selector: StructureSelection,
}

pub fn search_evidence_collection(
    state_dir: &Path,
    collection: &CollectionName,
    query: &str,
    limit: usize,
    max_bytes: Option<usize>,
) -> Result<SearchOutput, EvidenceError> {
    search_evidence_collection_with_access(
        state_dir,
        collection,
        query,
        limit,
        max_bytes,
        super::McpAccess::None,
    )
}

#[cfg(test)]
type ScanHook = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;
#[cfg(test)]
pub(crate) static ON_SCAN_LOCKED: std::sync::Mutex<Option<ScanHook>> = std::sync::Mutex::new(None);

pub(crate) fn search_evidence_collection_with_access(
    state_dir: &Path,
    collection: &CollectionName,
    query: &str,
    limit: usize,
    max_bytes: Option<usize>,
    required_access: super::McpAccess,
) -> Result<SearchOutput, EvidenceError> {
    let store = existing_store(state_dir, collection, required_access)?;
    let locked = store.lock_collection_with_access(collection, required_access)?;
    #[cfg(test)]
    {
        let hook = ON_SCAN_LOCKED.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(state_dir);
        }
    }
    crate::work::checkpoint()?;
    search_snapshots(locked.manifest(), query, limit, max_bytes, &mut |id| {
        locked.read_snapshot_and_projection(id, false)
    })
}

pub(crate) fn search_snapshots(
    manifest: &CollectionManifest,
    query: &str,
    limit: usize,
    max_bytes: Option<usize>,
    read_snapshot: &mut impl FnMut(&SnapshotId) -> Result<SnapshotRead, EvidenceError>,
) -> Result<SearchOutput, EvidenceError> {
    if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
        return Err(EvidenceError::InvalidInput(
            "search limit is out of range".into(),
        ));
    }
    let phrase = crate::extract::focus::priority_phrase(query);
    let terms: BTreeSet<_> = tokenize_query_terms(query).into_iter().collect();
    if terms.is_empty() {
        return Err(EvidenceError::InvalidInput(
            "search query must contain at least one searchable term".into(),
        ));
    }
    let term_indices: BTreeMap<_, _> = terms
        .iter()
        .enumerate()
        .map(|(index, term)| (term.as_str(), index))
        .collect();
    let snippet_bytes = max_bytes.unwrap_or(SNIPPET_BYTES).min(SNIPPET_BYTES);
    let mut output = SearchOutput {
        collection: manifest.collection.clone(),
        query: query.to_owned(),
        match_outcome: MatchOutcome::NoMatch,
        searched_snapshots: manifest.snapshots.len(),
        searched_units: 0,
        total_matches: 0,
        matches: Vec::new(),
    };
    let mut total_length = 0;
    let mut document_frequencies = vec![0; terms.len()];
    let mut statistics = UnitStatistics::new(terms.len());
    let mut matched_snapshots = Vec::new();
    let mut term_frequencies_arena: Vec<(u32, u32)> = Vec::new();
    let mut candidates = Vec::new();
    let mut inline_excerpts = Some(Vec::new());
    let mut selector = SnippetWindowSelector::new(terms.len(), snippet_bytes);

    for id in manifest.snapshots.keys() {
        crate::work::checkpoint()?;
        let id = SnapshotId::parse(id)?;
        let read = read_snapshot(&id)?;
        let relations = matches_in_snapshot(&read, &term_indices);
        let mut snapshot_idx = None;
        for (unit_index, unit) in read.record.units.into_iter().enumerate() {
            crate::work::checkpoint()?;
            let passage = &read.projection[unit.byte_start..unit.byte_end];
            let capture_window = inline_excerpts.is_some();
            if capture_window {
                selector.reset(snippet_bytes);
            }
            statistics.measure(
                passage,
                &term_indices,
                relations.joins_in(unit.byte_start..unit.byte_end),
                unit.byte_start,
                capture_window.then_some(&mut selector),
            );
            output.searched_units += 1;
            total_length += statistics.length;
            if statistics.matched_terms.is_empty() {
                continue;
            }

            let snapshot_idx = *snapshot_idx.get_or_insert_with(|| {
                let index = matched_snapshots.len();
                matched_snapshots.push(MatchedSnapshotMeta {
                    snapshot_id: id.clone(),
                    final_url: read.record.final_url.clone(),
                    representation_url: read.record.representation_url.clone(),
                    acquired_sha256: read.record.acquired_sha256.clone(),
                });
                index
            });
            let heading_match = std::iter::once(&unit.heading)
                .chain(&unit.heading_path)
                .any(|heading| {
                    let mut matched = false;
                    for_each_term_span(heading, |_, _, term| {
                        if !matched
                            && term_indices
                                .get(term)
                                .is_some_and(|&index| statistics.frequencies[index] != 0)
                        {
                            matched = true;
                        }
                    });
                    matched
                });
            let tf_start = term_frequencies_arena.len();
            for &index in &statistics.matched_terms {
                document_frequencies[index] += 1;
                let term_idx = u32::try_from(index).expect("query term index fits in u32");
                let freq = u32::try_from(statistics.frequencies[index])
                    .expect("term frequency fits in u32");
                term_frequencies_arena.push((term_idx, freq));
            }
            let term_frequencies = tf_start..term_frequencies_arena.len();

            if candidates.len() == INLINE_SNIPPET_CANDIDATE_CAP {
                inline_excerpts = None;
                selector.reset(snippet_bytes);
            }
            let exact = preferred_phrase_span(passage, phrase.as_deref());
            let is_toc = is_toc_unit(&unit, passage);
            let row = relations.row_in(unit.byte_start..unit.byte_end);
            if let Some(excerpts) = &mut inline_excerpts {
                selector.prefer(exact);
                excerpts.push(Some(selector.excerpt(unit, passage, row)?));
            }
            candidates.push(MatchedUnitScore {
                snapshot_idx,
                unit_index,
                exact: exact.is_some(),
                related: row.is_some(),
                is_toc,
                unit_length: statistics.length,
                heading_match,
                term_frequencies,
            });
        }
    }
    if candidates.is_empty() {
        return Ok(output);
    }

    let average_length = total_length as f64 / output.searched_units as f64;
    let inverse_frequencies: Vec<_> = document_frequencies
        .into_iter()
        .map(|frequency| bm25_idf(output.searched_units, frequency))
        .collect();
    let mut ranked = Vec::with_capacity(limit);
    for (index, candidate) in candidates.iter().enumerate() {
        crate::work::checkpoint()?;
        let score = candidate.score(
            average_length,
            &inverse_frequencies,
            &term_frequencies_arena,
        );
        // Candidate traversal already orders ties by snapshot ID and unit index.
        let position = ranked.partition_point(|&(_, ranked_score)| ranked_score >= score);
        if position == limit {
            continue;
        }
        if ranked.len() == limit {
            ranked.pop();
        }
        ranked.insert(position, (index, score));
    }

    output.match_outcome = MatchOutcome::Matched;
    output.total_matches = candidates.len();
    output.matches = if let Some(mut excerpts) = inline_excerpts {
        ranked
            .into_iter()
            .map(|(index, score)| {
                excerpts[index]
                    .take()
                    .expect("one inline excerpt per candidate")
                    .into_hit(
                        &manifest.collection,
                        &matched_snapshots[candidates[index].snapshot_idx],
                        score,
                    )
            })
            .collect::<Result<_, _>>()?
    } else {
        let mut winning_snapshots = BTreeMap::<_, Vec<_>>::new();
        for (rank, &(index, score)) in ranked.iter().enumerate() {
            let candidate = &candidates[index];
            winning_snapshots
                .entry(candidate.snapshot_idx)
                .or_default()
                .push((rank, candidate.unit_index, score));
        }
        let mut hits: Vec<_> = (0..ranked.len()).map(|_| None).collect();
        for (snapshot_idx, winners) in winning_snapshots {
            crate::work::checkpoint()?;
            let snapshot = &matched_snapshots[snapshot_idx];
            let read = read_snapshot(&snapshot.snapshot_id)?;
            let relations = matches_in_snapshot(&read, &term_indices);
            for (rank, unit_index, score) in winners {
                let unit = &read.record.units[unit_index];
                let passage = &read.projection[unit.byte_start..unit.byte_end];
                selector.reset(snippet_bytes);
                statistics.measure(
                    passage,
                    &term_indices,
                    relations.joins_in(unit.byte_start..unit.byte_end),
                    unit.byte_start,
                    Some(&mut selector),
                );
                selector.prefer(preferred_phrase_span(passage, phrase.as_deref()));
                let row = relations.row_in(unit.byte_start..unit.byte_end);
                let excerpt = selector.excerpt(unit.clone(), passage, row)?;
                hits[rank] = Some(excerpt.into_hit(&manifest.collection, snapshot, score)?);
            }
        }
        hits.into_iter()
            .map(|hit| hit.expect("one hit per winning rank"))
            .collect()
    };
    Ok(output)
}

fn matches_in_snapshot(read: &SnapshotRead, terms: &BTreeMap<&str, usize>) -> Relationships {
    Relationships::matching(
        &read.projection,
        read.record.structure.as_ref().map(|s| &s.index),
        terms,
    )
}

struct MatchedSnapshotMeta {
    snapshot_id: SnapshotId,
    final_url: Option<String>,
    representation_url: Option<String>,
    acquired_sha256: String,
}

struct MatchedUnitScore {
    snapshot_idx: usize,
    unit_index: usize,
    exact: bool,
    related: bool,
    is_toc: bool,
    unit_length: usize,
    heading_match: bool,
    term_frequencies: std::ops::Range<usize>,
}

impl MatchedUnitScore {
    fn score(
        &self,
        average_length: f64,
        inverse_frequencies: &[f64],
        term_frequencies_arena: &[(u32, u32)],
    ) -> f64 {
        let mut score: f64 = term_frequencies_arena[self.term_frequencies.clone()]
            .iter()
            .map(|&(index, frequency)| {
                bm25_term_score(
                    inverse_frequencies[index as usize],
                    frequency as usize,
                    self.unit_length,
                    average_length,
                )
            })
            .sum();
        if self.heading_match {
            score *= 1.6;
        }
        if self.exact {
            score += 1000.;
        } else if self.related {
            // A single logical row containing every term is stronger than
            // coincidental proximity between unrelated rows in one section.
            score *= 2.0;
        }
        if self.is_toc {
            score *= 0.25;
        }
        (score * 1_000_000.0).round() / 1_000_000.0
    }
}

struct InlineExcerpt {
    selector: Option<StructureSelection>,
    locator: CitationLocator,
    heading: String,
    heading_path: Vec<String>,
    unit_bytes: usize,
    snippet: String,
    snippet_range: Option<(usize, usize)>,
}

impl InlineExcerpt {
    fn new(
        unit: PassageUnit,
        unit_bytes: usize,
        snippet: String,
        snippet_range: Option<(usize, usize)>,
    ) -> Result<Self, EvidenceError> {
        Ok(Self {
            selector: None,
            locator: CitationLocator::parse(&unit.locator)?,
            heading: unit.heading,
            heading_path: unit.heading_path,
            unit_bytes,
            snippet,
            snippet_range,
        })
    }

    fn into_hit(
        self,
        collection: &CollectionName,
        snapshot: &MatchedSnapshotMeta,
        score: f64,
    ) -> Result<EvidenceSearchHit, EvidenceError> {
        let snippet_citation = self
            .snippet_range
            .map(|(start, end)| {
                SnippetCitation::new(
                    collection.clone(),
                    snapshot.snapshot_id.clone(),
                    self.locator,
                    ByteSlice { start, end },
                )
            })
            .transpose()?;
        Ok(EvidenceSearchHit {
            structure: self.selector.map(|selector| RowReference {
                citation: format!("cite:{collection}/{}#doc", snapshot.snapshot_id),
                selector,
            }),
            citation: format!(
                "cite:{collection}/{}#{}",
                snapshot.snapshot_id, self.locator
            ),
            snapshot_id: snapshot.snapshot_id.clone(),
            locator: self.locator.to_string(),
            url: snapshot.final_url.clone(),
            representation_url: snapshot.representation_url.clone(),
            acquired_sha256: snapshot.acquired_sha256.clone(),
            heading: self.heading,
            heading_path: self.heading_path,
            score,
            snippet: self.snippet,
            snippet_citation,
            unit_bytes: self.unit_bytes,
        })
    }
}

#[cfg(test)]
type Occurrence = (usize, usize, usize);

struct UnitStatistics {
    length: usize,
    frequencies: Vec<usize>,
    matched_terms: Vec<usize>,
}

impl UnitStatistics {
    fn new(term_count: usize) -> Self {
        Self {
            length: 0,
            frequencies: vec![0; term_count],
            matched_terms: Vec::new(),
        }
    }

    fn measure(
        &mut self,
        passage: &str,
        term_indices: &BTreeMap<&str, usize>,
        joins: impl Iterator<Item = JoinedTerm>,
        offset: usize,
        mut selector: Option<&mut SnippetWindowSelector>,
    ) {
        for index in self.matched_terms.drain(..) {
            self.frequencies[index] = 0;
        }
        self.length = 0;
        let mut toc_cursor = LineTocCursor::default();
        let mut observe = |index: usize, start, end| {
            if self.frequencies[index] == 0 {
                self.matched_terms.push(index);
            }
            self.frequencies[index] += 1;
            if let Some(selector) = &mut selector {
                let on_toc = toc_cursor.is_toc_at(passage, start);
                selector.push(start, end, index, on_toc);
            }
        };
        // Merge the ordered streams without allocating a second passage or
        // modifying BM25's source length. The quoted range covers the gap.
        let mut joins = joins.peekable();
        for_each_term_span(passage, |start, end, term| {
            self.length += 1;
            while let Some(join) = joins.next_if(|j| j.start <= start + offset) {
                observe(join.term, join.start - offset, join.end - offset);
            }
            if let Some(&index) = term_indices.get(term) {
                observe(index, start, end);
            }
        });
        for join in joins {
            observe(join.term, join.start - offset, join.end - offset);
        }
    }
}

#[cfg(test)]
fn stream_occurrences(
    passage: &str,
    term_indices: &BTreeMap<&str, usize>,
    selector: &mut SnippetWindowSelector,
) {
    UnitStatistics::new(term_indices.len()).measure(
        passage,
        term_indices,
        std::iter::empty(),
        0,
        Some(selector),
    );
}

/// Returns `true` when `line` is a dot-leader Table of Contents / index entry
/// such as `4. 429 Too Many Requests ......................... 3` or
/// `Appendix A. Examples . . . . . . . . . . . . . . . . . . A-1`.
/// Requires at least 4 leader dots (solid or spaced) before a trailing page
/// locator token so standard 3-dot ellipses and code ranges never trigger it.
fn is_dot_leader_toc_line(line: &str) -> bool {
    let trimmed = line.trim_end();
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let mut i = bytes.len();
    // 1. Trailing page/appendix locator (1..=8 ASCII alnum/`-`, containing a
    //    digit or short lowercase Roman numeral).
    let locator_end = i;
    while i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'-') {
        i -= 1;
    }
    let locator = &bytes[i..locator_end];
    if locator.is_empty() || locator.len() > 8 {
        return false;
    }
    let valid_locator = locator.iter().any(u8::is_ascii_digit)
        || (locator.len() <= 6
            && locator
                .iter()
                .all(|&b| matches!(b, b'i' | b'v' | b'x' | b'l' | b'c')));
    if !valid_locator {
        return false;
    }

    // 2. Skip optional whitespace between dot leader and page locator.
    while i > 0 && matches!(bytes[i - 1], b' ' | b'\t') {
        i -= 1;
    }

    // 3. Require at least 4 leader dots (solid `....` or spaced `. . . .`).
    if i == 0 || bytes[i - 1] != b'.' {
        return false;
    }
    let mut dots = 0usize;
    let mut j = i;
    while j > 0 {
        if bytes[j - 1] == b'.' {
            dots += 1;
            j -= 1;
        } else if bytes[j - 1] == b' ' {
            // Allow single/multiple spaces inside spaced dot leaders if another dot precedes.
            let mut k = j;
            while k > 0 && bytes[k - 1] == b' ' {
                k -= 1;
            }
            if k > 0 && bytes[k - 1] == b'.' {
                j = k;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    if dots < 4 {
        return false;
    }

    // 4. Require non-empty label text before the dot leader.
    trimmed[..j].bytes().any(|b| !b.is_ascii_whitespace())
}

/// Monotonic O(N) cursor caching dot-leader TOC classification for the line
/// containing non-decreasing byte offsets.
#[derive(Default)]
struct LineTocCursor {
    initialized: bool,
    next_line_start: usize,
    is_toc: bool,
}

impl LineTocCursor {
    fn is_toc_at(&mut self, passage: &str, pos: usize) -> bool {
        if !self.initialized || pos >= self.next_line_start {
            let search_from = if self.initialized {
                self.next_line_start
            } else {
                0
            };
            let line_start = passage[search_from..pos]
                .rfind('\n')
                .map_or(search_from, |rel| search_from + rel + 1);
            let line_end = passage[pos..]
                .find('\n')
                .map_or(passage.len(), |rel| pos + rel);
            self.initialized = true;
            self.next_line_start = if line_end < passage.len() {
                line_end + 1
            } else {
                usize::MAX
            };
            self.is_toc = is_dot_leader_toc_line(&passage[line_start..line_end]);
        }
        self.is_toc
    }
}

/// Find a phrase span in `passage`, preferring a non-TOC occurrence when the
/// first match sits on a dot-leader Table of Contents line.
/// Scans `passage` in a single fold pass instead of rescanning shrinking suffixes.
fn preferred_phrase_span(passage: &str, phrase: Option<&str>) -> Option<(usize, usize, bool)> {
    let phrase = phrase?;
    let mut first_toc: Option<(usize, usize)> = None;
    let mut cursor = LineTocCursor::default();
    if let Some((start, end)) =
        crate::extract::focus::find_phrase_span(passage, phrase, |start, end| {
            if !cursor.is_toc_at(passage, start) {
                return true;
            }
            if first_toc.is_none() {
                first_toc = Some((start, end));
            }
            false
        })
    {
        return Some((start, end, false));
    }
    first_toc.map(|(start, end)| (start, end, true))
}

fn is_toc_unit(unit: &PassageUnit, passage: &str) -> bool {
    if unit.kind == UnitKind::PdfContents {
        return true;
    }
    if unit.kind != UnitKind::MarkdownSection {
        return false;
    }
    if !(unit.heading.eq_ignore_ascii_case("table of contents")
        || unit.heading.eq_ignore_ascii_case("contents"))
    {
        return false;
    }
    let mut body_lines = 0usize;
    let mut toc_lines = 0usize;
    for line in passage.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        body_lines += 1;
        let stripped = trimmed
            .trim_start_matches(['*', '-', '+', ' ', '\t'])
            .trim_start();
        let is_md_toc_link = stripped.starts_with('[') && stripped.contains("](#");
        if is_md_toc_link || is_dot_leader_toc_line(trimmed) {
            toc_lines += 1;
        }
    }
    toc_lines >= 2 && toc_lines * 2 >= body_lines
}

/// Streaming, bounded-memory window selector for ordered matched occurrences.
///
/// `for_each_term_span` emits tokens in non-decreasing start order. Buffering only
/// active starts within `maximum` bytes and maintaining a monotonic per-term end
/// deque selects the globally optimal fully-contained-occurrence span in linear
/// time with `O(maximum)` scratch memory regardless of passage size.
struct SnippetWindowSelector {
    maximum: usize,
    first_start: Option<usize>,
    starts: VecDeque<usize>,
    per_term: Vec<VecDeque<(usize, usize, bool)>>,
    active_terms: Vec<usize>,
    best: (bool, std::cmp::Reverse<usize>, usize, usize),
    #[cfg(debug_assertions)]
    last_start: Option<usize>,
}

impl SnippetWindowSelector {
    fn new(term_count: usize, maximum: usize) -> Self {
        Self {
            maximum,
            first_start: None,
            starts: VecDeque::new(),
            per_term: vec![VecDeque::new(); term_count],
            active_terms: Vec::new(),
            best: (true, std::cmp::Reverse(0), usize::MAX, usize::MAX),
            #[cfg(debug_assertions)]
            last_start: None,
        }
    }

    fn reset(&mut self, maximum: usize) {
        self.maximum = maximum;
        self.first_start = None;
        self.starts.clear();
        for term in self.active_terms.drain(..) {
            self.per_term[term].clear();
        }
        self.best = (true, std::cmp::Reverse(0), usize::MAX, usize::MAX);
        #[cfg(debug_assertions)]
        {
            self.last_start = None;
        }
    }

    fn push(&mut self, start: usize, end: usize, term: usize, on_toc: bool) {
        if self.maximum == 0 {
            return;
        }
        #[cfg(debug_assertions)]
        {
            debug_assert!(
                self.last_start.is_none_or(|prev| start >= prev),
                "SnippetWindowSelector requires non-decreasing start offsets"
            );
            self.last_start = Some(start);
        }
        self.first_start.get_or_insert(start);
        if end - start > self.maximum {
            return;
        }
        while self
            .starts
            .front()
            .is_some_and(|&candidate| candidate.saturating_add(self.maximum) < start)
        {
            let candidate = self.starts.pop_front().unwrap();
            self.evaluate_start(candidate);
        }
        if self.starts.back() != Some(&start) {
            self.starts.push_back(start);
        }
        let deque = &mut self.per_term[term];
        if deque.is_empty() {
            self.active_terms.push(term);
        }
        while deque
            .back()
            .is_some_and(|&(_, back_end, back_toc)| back_end >= end && (back_toc || !on_toc))
        {
            deque.pop_back();
        }
        deque.push_back((start, end, on_toc));
    }

    fn evaluate_start(&mut self, start: usize) {
        let bound = start.saturating_add(self.maximum);
        let mut distinct = 0usize;
        let mut any_body = false;
        let mut tight_end = start;
        self.active_terms.retain(|&term| {
            let deque = &mut self.per_term[term];
            while deque
                .front()
                .is_some_and(|&(occ_start, _, _)| occ_start < start)
            {
                deque.pop_front();
            }
            let Some(&(_, end, on_toc)) = deque.front() else {
                return false;
            };
            if end <= bound {
                distinct += 1;
                any_body |= !on_toc;
                tight_end = tight_end.max(end);
            }
            true
        });
        if distinct > 0 {
            let toc_only = !any_body;
            self.best = self.best.min((
                toc_only,
                std::cmp::Reverse(distinct),
                tight_end - start,
                start,
            ));
        }
    }

    fn prefer(&mut self, span: Option<(usize, usize, bool)>) {
        if let Some((start, end, on_toc)) = span.filter(|(a, b, _)| b - a <= self.maximum) {
            self.best = self
                .best
                .min((on_toc, std::cmp::Reverse(usize::MAX), end - start, start));
        }
    }

    fn excerpt(
        &mut self,
        unit: PassageUnit,
        passage: &str,
        row: Option<RowHit>,
    ) -> Result<InlineExcerpt, EvidenceError> {
        if let Some(hit) = row {
            let start = hit.start - unit.byte_start;
            let end = hit.end - unit.byte_start;
            let (snippet, range) = if end - start <= self.maximum {
                (passage[start..end].to_owned(), Some((start, end)))
            } else {
                // Do not present an incomplete row as a grouped answer.
                (String::new(), None)
            };
            let mut excerpt = InlineExcerpt::new(unit, passage.len(), snippet, range)?;
            excerpt.selector = Some(hit.selector);
            return Ok(excerpt);
        }
        let (snippet, range) = self.finish(passage);
        InlineExcerpt::new(unit, passage.len(), snippet, range)
    }

    fn finish(&mut self, passage: &str) -> (String, Option<(usize, usize)>) {
        while let Some(candidate) = self.starts.pop_front() {
            self.evaluate_start(candidate);
        }
        if self.maximum == 0 {
            return (String::new(), None);
        }
        let Some(first_start) = self.first_start else {
            return (String::new(), None);
        };
        let end_at =
            |start: usize| floor_char_boundary(passage, start.saturating_add(self.maximum));
        let (raw_start, raw_end) = if self.best.1 .0 == 0 {
            (first_start, end_at(first_start))
        } else {
            let (_, _, span_length, span_start) = self.best;
            let span_end = span_start + span_length;
            let slack = self.maximum - span_length;
            let lead = (slack / 4).min(span_start);
            let start = ceil_char_boundary(passage, span_start - lead);
            let end = end_at(start);
            if end < span_end {
                (span_start, end_at(span_start))
            } else {
                (start, end)
            }
        };

        // Keep the winning term and stay within the byte budget.
        let (_, _, length, first) = self.best;
        let (start, end) = if length == usize::MAX {
            (raw_start, raw_end)
        } else {
            crate::extract::focus::snap_window(
                passage,
                raw_start,
                raw_end,
                first,
                first + length,
                self.maximum,
            )
        };
        let raw = &passage[start..end];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return (String::new(), None);
        }
        let leading_ws = raw.len() - raw.trim_start().len();
        let slice_start = start + leading_ws;
        let slice_end = slice_start + trimmed.len();
        (trimmed.to_owned(), Some((slice_start, slice_end)))
    }
}

#[cfg(test)]
pub(crate) fn select_snippet_window(
    passage: &str,
    occurrences: &[Occurrence],
    maximum: usize,
) -> (String, Option<(usize, usize)>) {
    if maximum == 0 || occurrences.is_empty() {
        return (String::new(), None);
    }
    let mut ordered = occurrences.to_vec();
    ordered.sort_unstable();
    let term_count = ordered.iter().map(|occ| occ.2 + 1).max().unwrap_or(0);
    let mut selector = SnippetWindowSelector::new(term_count, maximum);
    let mut toc_cursor = LineTocCursor::default();
    for &(start, end, term) in &ordered {
        let on_toc = toc_cursor.is_toc_at(passage, start);
        selector.push(start, end, term, on_toc);
    }
    selector.finish(passage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_at_eof_replays_as_exact_source_bytes() {
        let link = "[really long informative label with needle](https://example.org/a)";
        let text = format!("{}{link}", "before ".repeat(20));
        let start = text.find("needle").unwrap();
        for budget in [66, 67, 76] {
            let (snippet, range) = select_snippet_window(&text, &[(start, start + 6, 0)], budget);
            let (a, b) = range.unwrap();
            assert_eq!(snippet, &text[a..b]);
            assert!(snippet.contains(link));
        }
    }

    #[test]
    fn dot_leader_toc_line_classifier_distinguishes_toc_from_prose() {
        // Solid and spaced dot leaders with numeric, appendix, and Roman page locators.
        assert!(is_dot_leader_toc_line(
            "   4. 429 Too Many Requests ...........................................3"
        ));
        assert!(is_dot_leader_toc_line(
            "   4. 429 Too Many Requests . . . . . . . . . . . . . . . . . . . . . 3"
        ));
        assert!(is_dot_leader_toc_line(
            "Appendix A. Examples ............................................. A-1"
        ));
        assert!(is_dot_leader_toc_line(
            "Preface .......................................................... iv"
        ));

        // Inverse guards: 3-dot ellipses, ranges, URLs/versions, bare separators, normal prose.
        assert!(!is_dot_leader_toc_line(
            "Wait... 3 seconds before retrying."
        ));
        assert!(!is_dot_leader_toc_line("Wait... 3"));
        assert!(!is_dot_leader_toc_line("// ... lines 1..40 ..."));
        assert!(!is_dot_leader_toc_line("............ 3"));
        assert!(!is_dot_leader_toc_line("Release v1.0.0-rc.7"));
        assert!(!is_dot_leader_toc_line("4.  429 Too Many Requests"));
        assert!(!is_dot_leader_toc_line(
            "The 429 status code indicates rate limiting in section 4."
        ));
    }

    #[test]
    fn snippet_selector_prefers_body_over_dot_leader_toc_and_preserves_toc_only_fallback() {
        let rfc = concat!(
            "Table of Contents\n\n",
            "   3. 428 Precondition Required .......................................2\n",
            "   4. 429 Too Many Requests ...........................................3\n",
            "   5. 431 Request Header Fields Too Large .............................4\n",
            "   6. 511 Network Authentication Required .............................4\n\n",
            "4.  429 Too Many Requests\n\n",
            "   The 429 status code indicates that the user has sent too many\n",
            "   requests in a given amount of time (\"rate limiting\").\n",
        );

        // Single-term query ("429") should skip the dotted TOC line and land on Section 4 body.
        let mut terms = BTreeMap::new();
        terms.insert("429", 0usize);
        let mut selector = SnippetWindowSelector::new(1, 200);
        stream_occurrences(rfc, &terms, &mut selector);
        selector.prefer(preferred_phrase_span(rfc, Some("429")));
        let (snippet, range) = selector.finish(rfc);
        let (a, b) = range.unwrap();
        assert_eq!(snippet, &rfc[a..b]);
        assert!(
            snippet.contains("The 429 status code indicates"),
            "expected body snippet, got: {snippet:?}"
        );
        assert!(!snippet.contains("....3"));

        // Multi-word exact phrase query ("429 Too Many Requests") must also skip the TOC line.
        let mut phrase_terms = BTreeMap::new();
        for (i, t) in ["429", "too", "many", "requests"].into_iter().enumerate() {
            phrase_terms.insert(t, i);
        }
        let mut selector = SnippetWindowSelector::new(4, 200);
        stream_occurrences(rfc, &phrase_terms, &mut selector);
        selector.prefer(preferred_phrase_span(rfc, Some("429 Too Many Requests")));
        let (snippet, range) = selector.finish(rfc);
        let (a, b) = range.unwrap();
        assert_eq!(snippet, &rfc[a..b]);
        assert!(
            snippet.contains("The 429 status code indicates"),
            "expected body snippet for phrase query, got: {snippet:?}"
        );
        assert!(!snippet.contains("....3"));

        // Fallback: a term that appears ONLY in the TOC (511) must still return a valid snippet.
        let mut toc_only = BTreeMap::new();
        toc_only.insert("511", 0usize);
        let mut selector = SnippetWindowSelector::new(1, 200);
        stream_occurrences(rfc, &toc_only, &mut selector);
        selector.prefer(preferred_phrase_span(rfc, Some("511")));
        let (snippet, range) = selector.finish(rfc);
        let (a, b) = range.unwrap();
        assert_eq!(snippet, &rfc[a..b]);
        assert!(snippet.contains("511 Network Authentication Required"));

        // Inverse guard: a normal prose line with a 3-dot ellipsis is NOT demoted.
        let prose = "Wait... 429 triggers backoff immediately.\n\nLater note mentions 429 again.\n";
        let mut selector = SnippetWindowSelector::new(1, 80);
        stream_occurrences(prose, &terms, &mut selector);
        selector.prefer(preferred_phrase_span(prose, Some("429")));
        let (snippet, _) = selector.finish(prose);
        assert!(snippet.contains("Wait... 429"));
    }

    #[test]
    fn toc_unit_classifier_demotes_pdf_contents_and_link_toc_but_not_prose_contents() {
        let pdf_toc = PassageUnit {
            locator: "toc".into(),
            kind: UnitKind::PdfContents,
            heading: "Contents".into(),
            heading_path: vec!["Contents".into()],
            alignment_key: "toc".into(),
            occurrence: 0,
            byte_start: 0,
            byte_end: 0,
            unit_sha256: String::new(),
        };
        assert!(is_toc_unit(
            &pdf_toc,
            "## Contents\n\n- 429 Too Many Requests"
        ));

        let md_toc = PassageUnit {
            locator: "s1".into(),
            kind: UnitKind::MarkdownSection,
            heading: "Table of Contents".into(),
            heading_path: vec!["Table of Contents".into()],
            alignment_key: "h:table of contents#0".into(),
            occurrence: 0,
            byte_start: 0,
            byte_end: 0,
            unit_sha256: String::new(),
        };
        assert!(is_toc_unit(
            &md_toc,
            "## Table of Contents\n\n- [1. Intro](#intro)\n- [2. Rate Limiting](#rate)\n"
        ));

        // Inverse guard: a prose section titled "Contents" describing package contents is NOT a TOC.
        let prose_contents = PassageUnit {
            locator: "s2".into(),
            kind: UnitKind::MarkdownSection,
            heading: "Contents".into(),
            heading_path: vec!["Contents".into()],
            alignment_key: "h:contents#0".into(),
            occurrence: 0,
            byte_start: 0,
            byte_end: 0,
            unit_sha256: String::new(),
        };
        assert!(!is_toc_unit(
            &prose_contents,
            "## Contents\n\nThe archive contains calibration matrices and signed manifests.\n"
        ));
    }
}
