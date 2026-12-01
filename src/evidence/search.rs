use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;

use super::ops::existing_store;
use super::{CollectionName, EvidenceError, PassageUnit, SnapshotId};
use crate::extract::focus::{for_each_term, tokenize_terms};
use crate::extract::{ceil_char_boundary, floor_char_boundary};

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
    let store = existing_store(state_dir, collection)?;
    let locked = store.lock_collection(collection)?;
    locked.manifest().require_access(required_access)?;
    if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
        return Err(EvidenceError::InvalidInput(
            "search limit is out of range".into(),
        ));
    }
    let terms: BTreeSet<_> = tokenize_terms(query).into_iter().collect();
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
    let snapshots = &locked.manifest().snapshots;

    let mut searched_units = 0;
    let mut total_length = 0;
    let mut document_frequencies = vec![0; terms.len()];
    let mut statistics = UnitStatistics::new(terms.len());
    for id in snapshots.keys() {
        let read = locked.read_snapshot_and_projection(&SnapshotId::parse(id)?, false)?;
        for unit in &read.record.units {
            let passage = &read.projection[unit.byte_start..unit.byte_end];
            statistics.measure(passage, unit, &term_indices);
            searched_units += 1;
            total_length += statistics.length;
            for &index in &statistics.matched_terms {
                document_frequencies[index] += 1;
            }
        }
    }

    let mut total_matches = 0;
    let mut ranked = Vec::<EvidenceSearchHit>::with_capacity(limit);
    if total_length > 0 {
        let average_length = total_length as f64 / searched_units as f64;
        let inverse_frequencies: Vec<_> = document_frequencies
            .into_iter()
            .map(|frequency| {
                let frequency = frequency as f64;
                (1.0 + (searched_units as f64 - frequency + 0.5) / (frequency + 0.5)).ln()
            })
            .collect();
        let snippet_bytes = max_bytes.unwrap_or(SNIPPET_BYTES).min(SNIPPET_BYTES);
        for id in snapshots.keys() {
            let read = locked.read_snapshot_and_projection(&SnapshotId::parse(id)?, false)?;
            let record = read.record;
            for unit in record.units {
                let passage = &read.projection[unit.byte_start..unit.byte_end];
                statistics.measure(passage, &unit, &term_indices);
                if statistics.matched_terms.is_empty() {
                    continue;
                }
                total_matches += 1;
                let heading_match = statistics.heading_match
                    || unit.heading_path.iter().any(|heading| {
                        tokenize_terms(heading)
                            .iter()
                            .any(|term| term_indices.contains_key(term.as_str()))
                    });
                let score = statistics.score(average_length, &inverse_frequencies, heading_match);
                let score = (score * 1_000_000.0).round() / 1_000_000.0;
                // The traversal is already ordered by snapshot ID and unit position.
                let position = ranked.partition_point(|hit| hit.score >= score);
                if position == limit {
                    continue;
                }
                if ranked.len() == limit {
                    ranked.pop();
                }
                ranked.insert(
                    position,
                    EvidenceSearchHit {
                        citation: format!("cite:{collection}/{id}#{}", unit.locator),
                        snapshot_id: record.snapshot_id.clone(),
                        locator: unit.locator,
                        url: record.final_url.clone(),
                        representation_url: record.representation_url.clone(),
                        acquired_sha256: record.acquired_sha256.clone(),
                        heading: unit.heading,
                        heading_path: unit.heading_path,
                        score,
                        snippet: snippet(
                            passage,
                            statistics.first_match.unwrap_or(0),
                            snippet_bytes,
                        ),
                        unit_bytes: passage.len(),
                    },
                );
            }
        }
    }
    Ok(SearchOutput {
        collection: collection.clone(),
        query: query.to_owned(),
        match_outcome: if ranked.is_empty() {
            MatchOutcome::NoMatch
        } else {
            MatchOutcome::Matched
        },
        searched_snapshots: snapshots.len(),
        searched_units,
        total_matches,
        matches: ranked,
    })
}

struct UnitStatistics {
    length: usize,
    frequencies: Vec<usize>,
    matched_terms: Vec<usize>,
    first_match: Option<usize>,
    heading_match: bool,
}

impl UnitStatistics {
    fn new(term_count: usize) -> Self {
        Self {
            length: 0,
            frequencies: vec![0; term_count],
            matched_terms: Vec::new(),
            first_match: None,
            heading_match: false,
        }
    }

    fn measure(&mut self, passage: &str, unit: &PassageUnit, term_indices: &BTreeMap<&str, usize>) {
        for index in self.matched_terms.drain(..) {
            self.frequencies[index] = 0;
        }
        self.length = 0;
        self.first_match = None;
        self.heading_match = false;
        for_each_term(passage, |offset, term| {
            self.length += 1;
            if let Some(&index) = term_indices.get(term.as_str()) {
                self.count(index);
                self.first_match.get_or_insert(offset);
            }
        });
        for_each_term(&unit.heading, |_, term| {
            self.length += 1;
            if let Some(&index) = term_indices.get(term.as_str()) {
                self.count(index);
                self.heading_match = true;
            }
        });
    }

    fn count(&mut self, index: usize) {
        if self.frequencies[index] == 0 {
            self.matched_terms.push(index);
        }
        self.frequencies[index] += 1;
    }

    fn score(&self, average_length: f64, inverse_frequencies: &[f64], heading_match: bool) -> f64 {
        let saturation = 1.5;
        let length_weight = 0.75;
        let normalization = saturation
            * (1.0 - length_weight + length_weight * self.length as f64 / average_length);
        let mut score: f64 = self
            .matched_terms
            .iter()
            .map(|&index| {
                let frequency = self.frequencies[index] as f64;
                inverse_frequencies[index] * frequency * (saturation + 1.0)
                    / (frequency + normalization)
            })
            .sum();
        if heading_match {
            score *= 1.6;
        }
        score
    }
}

fn snippet(passage: &str, first_match: usize, maximum: usize) -> String {
    let start = ceil_char_boundary(passage, first_match.saturating_sub(maximum / 4));
    let end = floor_char_boundary(passage, start.saturating_add(maximum));
    passage[start..end].trim().to_owned()
}
