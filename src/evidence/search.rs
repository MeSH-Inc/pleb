use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;

use super::ops::existing_store;
use super::{
    ByteSlice, CitationLocator, CollectionManifest, CollectionName, EvidenceError, PassageUnit,
    SnapshotId, SnapshotRead, SnippetCitation,
};
use crate::extract::focus::{bm25_idf, bm25_term_score, for_each_term_span, tokenize_query_terms};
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
    let mut candidates = Vec::new();
    let mut inline_excerpts = Some(Vec::new());
    let mut selector = SnippetWindowSelector::new(terms.len(), snippet_bytes);

    for id in manifest.snapshots.keys() {
        let id = SnapshotId::parse(id)?;
        let read = read_snapshot(&id)?;
        let mut snapshot_idx = None;
        for (unit_index, unit) in read.record.units.into_iter().enumerate() {
            let passage = &read.projection[unit.byte_start..unit.byte_end];
            let capture_window = inline_excerpts.is_some();
            if capture_window {
                selector.reset(snippet_bytes);
            }
            statistics.measure(
                passage,
                &term_indices,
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
            let term_frequencies = statistics
                .matched_terms
                .iter()
                .map(|&index| {
                    document_frequencies[index] += 1;
                    (index, statistics.frequencies[index])
                })
                .collect();

            if candidates.len() == INLINE_SNIPPET_CANDIDATE_CAP {
                inline_excerpts = None;
                selector.reset(snippet_bytes);
            }
            let exact = crate::extract::focus::phrase_span(passage, phrase.as_deref());
            if let Some(excerpts) = &mut inline_excerpts {
                selector.prefer(exact);
                let (snippet, snippet_range) = selector.finish(passage);
                excerpts.push(Some(InlineExcerpt::new(
                    unit,
                    passage.len(),
                    snippet,
                    snippet_range,
                )?));
            }
            candidates.push(MatchedUnitScore {
                snapshot_idx,
                unit_index,
                exact: exact.is_some(),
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
        let score = candidate.score(average_length, &inverse_frequencies);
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
            let snapshot = &matched_snapshots[snapshot_idx];
            let read = read_snapshot(&snapshot.snapshot_id)?;
            for (rank, unit_index, score) in winners {
                let unit = &read.record.units[unit_index];
                let passage = &read.projection[unit.byte_start..unit.byte_end];
                selector.reset(snippet_bytes);
                stream_occurrences(passage, &term_indices, &mut selector);
                selector.prefer(crate::extract::focus::phrase_span(
                    passage,
                    phrase.as_deref(),
                ));
                let (snippet, snippet_range) = selector.finish(passage);
                let excerpt =
                    InlineExcerpt::new(unit.clone(), passage.len(), snippet, snippet_range)?;
                hits[rank] = Some(excerpt.into_hit(&manifest.collection, snapshot, score)?);
            }
        }
        hits.into_iter()
            .map(|hit| hit.expect("one hit per winning rank"))
            .collect()
    };
    Ok(output)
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
    unit_length: usize,
    heading_match: bool,
    term_frequencies: Vec<(usize, usize)>,
}

impl MatchedUnitScore {
    fn score(&self, average_length: f64, inverse_frequencies: &[f64]) -> f64 {
        let mut score: f64 = self
            .term_frequencies
            .iter()
            .map(|&(index, frequency)| {
                bm25_term_score(
                    inverse_frequencies[index],
                    frequency,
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
        }
        (score * 1_000_000.0).round() / 1_000_000.0
    }
}

struct InlineExcerpt {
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
        mut selector: Option<&mut SnippetWindowSelector>,
    ) {
        for index in self.matched_terms.drain(..) {
            self.frequencies[index] = 0;
        }
        self.length = 0;
        for_each_term_span(passage, |start, end, term| {
            self.length += 1;
            if let Some(&index) = term_indices.get(term) {
                if self.frequencies[index] == 0 {
                    self.matched_terms.push(index);
                }
                self.frequencies[index] += 1;
                if let Some(selector) = &mut selector {
                    selector.push(start, end, index);
                }
            }
        });
    }
}

fn stream_occurrences(
    passage: &str,
    term_indices: &BTreeMap<&str, usize>,
    selector: &mut SnippetWindowSelector,
) {
    for_each_term_span(passage, |start, end, term| {
        if let Some(&index) = term_indices.get(term) {
            selector.push(start, end, index);
        }
    });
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
    per_term: Vec<VecDeque<(usize, usize)>>,
    active_terms: Vec<usize>,
    best: (std::cmp::Reverse<usize>, usize, usize),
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
            best: (std::cmp::Reverse(0), usize::MAX, usize::MAX),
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
        self.best = (std::cmp::Reverse(0), usize::MAX, usize::MAX);
        #[cfg(debug_assertions)]
        {
            self.last_start = None;
        }
    }

    fn push(&mut self, start: usize, end: usize, term: usize) {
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
        while deque.back().is_some_and(|&(_, back_end)| back_end >= end) {
            deque.pop_back();
        }
        deque.push_back((start, end));
    }

    fn evaluate_start(&mut self, start: usize) {
        let bound = start.saturating_add(self.maximum);
        let mut distinct = 0usize;
        let mut tight_end = start;
        self.active_terms.retain(|&term| {
            let deque = &mut self.per_term[term];
            while deque
                .front()
                .is_some_and(|&(occ_start, _)| occ_start < start)
            {
                deque.pop_front();
            }
            let Some(&(_, end)) = deque.front() else {
                return false;
            };
            if end <= bound {
                distinct += 1;
                tight_end = tight_end.max(end);
            }
            true
        });
        if distinct > 0 {
            self.best = self
                .best
                .min((std::cmp::Reverse(distinct), tight_end - start, start));
        }
    }

    fn prefer(&mut self, span: Option<(usize, usize)>) {
        if let Some((start, end)) = span.filter(|(a, b)| b - a <= self.maximum) {
            self.best = (std::cmp::Reverse(usize::MAX), end - start, start);
        }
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
        let (raw_start, raw_end) = if self.best.0 .0 == 0 {
            (first_start, end_at(first_start))
        } else {
            let (_, span_length, span_start) = self.best;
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
        let (_, length, first) = self.best;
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
    for &(start, end, term) in &ordered {
        selector.push(start, end, term);
    }
    selector.finish(passage)
}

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
