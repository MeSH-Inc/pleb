use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ops::{existing_store, PassageUnitSummary};
use super::{
    index_projection, ByteSlice, CitationHandle, CitationLocator, CollectionName, EvidenceError,
    LockedCollection, PassageUnit, SnapshotId, SnapshotRecord, UnitKind,
};
use crate::extract::floor_char_boundary;
use crate::fetch::{self, ContentOutcome};

const DEFAULT_DIFF_BYTES: usize = 16 * 1024;
const MAX_DIFF_LINES: usize = 65_536;
const MAX_DIFF_WORK: usize = 4_000_000;

#[derive(Clone, Copy, Debug, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiffLimit {
    Lines,
    EditWork,
    OutputBytes,
}

struct LineDiff {
    text: String,
    total: Option<usize>,
    limit: Option<DiffLimit>,
}
impl LineDiff {
    fn skipped(limit: DiffLimit) -> Self {
        Self {
            text: String::new(),
            total: None,
            limit: Some(limit),
        }
    }
    fn truncated(&self) -> bool {
        self.total != Some(self.text.len())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffReference {
    Citation(CitationHandle),
    Snapshot {
        collection: CollectionName,
        snapshot_id: SnapshotId,
    },
}

impl FromStr for DiffReference {
    type Err = EvidenceError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.starts_with("cite:") {
            return value.parse().map(Self::Citation);
        }
        let (collection, snapshot_id) = value.split_once('/').ok_or_else(|| {
            EvidenceError::InvalidInput(
                "diff operand must be a citation or collection/snapshot_id".into(),
            )
        })?;
        Ok(Self::Snapshot {
            collection: collection
                .parse()
                .map_err(|_| EvidenceError::InvalidInput("invalid collection name".into()))?,
            snapshot_id: snapshot_id
                .parse()
                .map_err(|_| EvidenceError::InvalidInput("invalid snapshot ID".into()))?,
        })
    }
}

impl fmt::Display for DiffReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Citation(handle) => handle.fmt(formatter),
            Self::Snapshot {
                collection,
                snapshot_id,
            } => write!(formatter, "{collection}/{snapshot_id}"),
        }
    }
}

impl Serialize for DiffReference {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for DiffReference {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for DiffReference {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "DiffReference".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let bare = format!("^{}$", super::citation::snapshot_reference_pattern());
        json_schema!({"anyOf": [CitationHandle::json_schema(generator), {"type": "string", "pattern": bare}]})
    }
}

impl DiffReference {
    fn into_handle(self) -> CitationHandle {
        match self {
            Self::Citation(handle) => handle,
            Self::Snapshot {
                collection,
                snapshot_id,
            } => CitationHandle {
                collection,
                snapshot_id,
                locator: CitationLocator::Doc,
                slice: None,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub enum DiffTarget {
    Pair {
        left: DiffReference,
        right: DiffReference,
    },
    LatestForUrl {
        collection: CollectionName,
        url: String,
    },
}

impl DiffTarget {
    pub fn has_mixed_references(&self) -> bool {
        match self {
            Self::Pair { left, right } => {
                matches!(left, DiffReference::Citation(_))
                    != matches!(right, DiffReference::Citation(_))
            }
            Self::LatestForUrl { .. } => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonMode {
    Stored,
    Reextracted,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DiffOutput {
    pub truncated: bool,
    /// Full window for computed changes, or null when more bytes cannot help.
    pub recommended_max_bytes: Option<usize>,
    pub comparison_mode: ComparisonMode,
    pub left_citation: String,
    pub right_citation: String,
    pub source_bytes_changed: bool,
    pub projected_text_changed: bool,
    pub passage_changed: bool,
    pub extractor_version_changed: bool,
    #[serde(flatten)]
    pub details: DiffDetails,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum DiffDetails {
    Passage {
        left_slice_sha256: String,
        right_slice_sha256: String,
        line_diff: String,
        line_diff_truncated: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        line_diff_skipped: Option<DiffLimit>,
        /// Unknown when the comparison was skipped.
        line_diff_total_bytes: Option<usize>,
        line_diff_window_bytes: usize,
    },
    Snapshot {
        changed_units: Vec<ChangedUnit>,
        added_units: Vec<PassageUnitSummary>,
        removed_units: Vec<PassageUnitSummary>,
        ambiguous_units: Vec<AmbiguousUnits>,
        unchanged_unit_count: usize,
    },
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ChangedUnit {
    pub alignment_key: String,
    pub left: PassageUnitSummary,
    pub right: PassageUnitSummary,
    pub line_diff: String,
    pub line_diff_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_diff_skipped: Option<DiffLimit>,
    /// Unknown when the comparison was skipped.
    pub line_diff_total_bytes: Option<usize>,
    pub line_diff_window_bytes: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AmbiguousUnits {
    pub alignment_key: String,
    pub left: Vec<PassageUnitSummary>,
    pub right: Vec<PassageUnitSummary>,
}

pub async fn diff_evidence(
    state_dir: &Path,
    pdf_worker_executable: Option<&Path>,
    target: DiffTarget,
    reextract: bool,
    max_bytes: Option<usize>,
) -> Result<DiffOutput, EvidenceError> {
    diff_evidence_with_access(
        state_dir,
        pdf_worker_executable,
        target,
        reextract,
        max_bytes,
        super::McpAccess::None,
    )
    .await
}

pub(crate) async fn diff_evidence_with_access(
    state_dir: &Path,
    pdf_worker_executable: Option<&Path>,
    target: DiffTarget,
    reextract: bool,
    max_bytes: Option<usize>,
    required_access: super::McpAccess,
) -> Result<DiffOutput, EvidenceError> {
    let state_dir_owned = state_dir.to_path_buf();
    let StagedDiff {
        left_handle,
        right_handle,
        literal,
        left,
        right,
    } = crate::work::spawn_blocking(move || {
        crate::work::checkpoint()?;
        stage_diff(&state_dir_owned, target, reextract, required_access)
    })
    .await
    .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
    let left = left.project(pdf_worker_executable).await?;
    let right = right.project(pdf_worker_executable).await?;

    crate::work::spawn_blocking(move || {
        crate::work::checkpoint()?;
        let budget = max_bytes.unwrap_or(DEFAULT_DIFF_BYTES);
        let projected_text_changed = left.comparison().0 != right.comparison().0;
        let (left_citation, right_citation, passage_changed, details) = if literal {
            let (left_slice, left_citation) = resolve_slice(&left, &left_handle)?;
            let (right_slice, right_citation) = resolve_slice(&right, &right_handle)?;
            let left_slice_sha256 = fetch::sha256_hex(left_slice.as_bytes());
            let right_slice_sha256 = fetch::sha256_hex(right_slice.as_bytes());
            let rendered =
                render_line_diff(left_slice, right_slice, budget, &mut { MAX_DIFF_WORK });
            (
                left_citation,
                right_citation,
                left_slice_sha256 != right_slice_sha256,
                DiffDetails::Passage {
                    left_slice_sha256,
                    right_slice_sha256,
                    line_diff_truncated: rendered.truncated(),
                    line_diff_skipped: rendered.limit,
                    line_diff_total_bytes: rendered.total,
                    line_diff_window_bytes: rendered.total.unwrap_or_default(),
                    line_diff: rendered.text,
                },
            )
        } else {
            (
                left.comparison_citation(
                    &left_handle,
                    &left.stored_projection,
                    left.comparison().0,
                    "doc",
                ),
                right.comparison_citation(
                    &right_handle,
                    &right.stored_projection,
                    right.comparison().0,
                    "doc",
                ),
                projected_text_changed,
                align_snapshots(&left, &right, budget),
            )
        };
        let (truncated, recommended_max_bytes) = match &details {
            DiffDetails::Passage {
                line_diff_truncated,
                line_diff_total_bytes,
                ..
            } => (
                *line_diff_truncated,
                line_diff_total_bytes.filter(|&total| total > budget),
            ),
            DiffDetails::Snapshot { changed_units, .. } => {
                let total = changed_units
                    .iter()
                    .map(|u| u.line_diff_window_bytes)
                    .sum::<usize>();
                (
                    changed_units.iter().any(|u| u.line_diff_truncated),
                    (total > budget).then_some(total),
                )
            }
        };
        Ok(DiffOutput {
            truncated,
            recommended_max_bytes,
            comparison_mode: if reextract {
                ComparisonMode::Reextracted
            } else {
                ComparisonMode::Stored
            },
            left_citation,
            right_citation,
            source_bytes_changed: left.record.acquired_sha256 != right.record.acquired_sha256,
            projected_text_changed,
            passage_changed,
            extractor_version_changed: left.record.extractor_version
                != right.record.extractor_version,
            details,
        })
    })
    .await
    .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))?
}

pub(super) struct StagedDiff {
    left_handle: CitationHandle,
    right_handle: CitationHandle,
    literal: bool,
    left: StagedSnapshot,
    right: StagedSnapshot,
}

pub(super) fn stage_diff(
    state_dir: &Path,
    target: DiffTarget,
    reextract: bool,
    required_access: super::McpAccess,
) -> Result<StagedDiff, EvidenceError> {
    if target.has_mixed_references() {
        return Err(EvidenceError::InvalidInput(
            "diff operands must both be citations or both be snapshot references. \
             Use two cite:<collection>/<id>#<locator> handles or two <collection>/<id> references."
                .into(),
        ));
    }
    let (left_handle, right_handle, literal, left, right) = match target {
        DiffTarget::Pair { left, right } => {
            let literal = matches!(left, DiffReference::Citation(_));
            let left = left.into_handle();
            let right = right.into_handle();
            let store = existing_store(state_dir, &left.collection, required_access)?;
            let (first, second) = store.lock_two_collections_with_access(
                &left.collection,
                &right.collection,
                required_access,
            )?;
            let later = second.as_ref().unwrap_or(&first);
            let (left_collection, right_collection) = if left.collection <= right.collection {
                (&first, later)
            } else {
                (later, &first)
            };
            let left_read = stage_snapshot(left_collection, &left.snapshot_id, reextract)?;
            let right_read = stage_snapshot(right_collection, &right.snapshot_id, reextract)?;
            drop(second);
            drop(first);
            (left, right, literal, left_read, right_read)
        }
        DiffTarget::LatestForUrl { collection, url } => {
            let canonical_url = fetch::parse_http_url(&url)
                .map_err(|error| EvidenceError::InvalidInput(error.to_string()))?;
            let store = existing_store(state_dir, &collection, required_access)?;
            let locked = store.lock_collection_with_access(&collection, required_access)?;
            let [left_id, right_id] = latest_for_url(&locked, canonical_url.as_str())?;
            let left_read = stage_snapshot(&locked, &left_id, reextract)?;
            let right_read = stage_snapshot(&locked, &right_id, reextract)?;
            drop(locked);
            let handle = |snapshot_id| {
                DiffReference::Snapshot {
                    collection: collection.clone(),
                    snapshot_id,
                }
                .into_handle()
            };
            (
                handle(left_id),
                handle(right_id),
                false,
                left_read,
                right_read,
            )
        }
    };

    Ok(StagedDiff {
        left_handle,
        right_handle,
        literal,
        left,
        right,
    })
}

fn latest_for_url(locked: &LockedCollection, url: &str) -> Result<[SnapshotId; 2], EvidenceError> {
    let mut entries: Vec<_> = locked.manifest().snapshots.iter().collect();
    entries.sort_unstable_by_key(|(id, entry)| (entry.captured_at_unix, entry.capture_seq, *id));
    let mut matches = Vec::with_capacity(2);
    for (id, entry) in entries.into_iter().rev() {
        crate::work::checkpoint()?;
        let id = SnapshotId::parse(id)?;
        if entry.final_url.as_deref() == Some(url)
            || locked.read_record(&id, entry)?.requested_url.as_deref() == Some(url)
        {
            matches.push(id);
            if matches.len() == 2 {
                let [right, left] = matches.try_into().expect("two snapshots");
                return Ok([left, right]);
            }
        }
    }
    Err(EvidenceError::NotFound(format!(
        "fewer than two snapshots for {url}"
    )))
}

struct DiffSnapshot {
    record: SnapshotRecord,
    stored_projection: String,
    reextracted: Option<ReextractedPartition>,
}

struct ReextractedPartition {
    projection: String,
    units: Vec<PassageUnit>,
    archived_units_by_digest: HashMap<String, Vec<usize>>,
    unchanged_projection: bool,
}

struct StagedSnapshot {
    record: SnapshotRecord,
    stored_projection: String,
    blob: Option<Vec<u8>>,
}

fn stage_snapshot(
    collection: &LockedCollection,
    id: &SnapshotId,
    reextract: bool,
) -> Result<StagedSnapshot, EvidenceError> {
    let read = collection.read_snapshot_and_projection(id, false)?;
    let blob = reextract
        .then(|| collection.read_snapshot_blob(&read.record))
        .transpose()?;
    Ok(StagedSnapshot {
        record: read.record,
        stored_projection: read.projection,
        blob,
    })
}

impl StagedSnapshot {
    async fn project(
        self,
        pdf_worker_executable: Option<&Path>,
    ) -> Result<DiffSnapshot, EvidenceError> {
        let reextracted = if let Some(blob) = self.blob {
            let projected = fetch::project_representation_offline(
                pdf_worker_executable,
                &blob,
                &self.record.recipe,
                self.record.content_type.as_deref(),
                &self.record.extract_options.to_extract_options(),
            )
            .await?;
            if projected.content_outcome != ContentOutcome::Complete {
                return Err(EvidenceError::IncompleteDocument(
                    projected.content_outcome.as_str().into(),
                ));
            }
            let projection = projected.document.content;
            let units = index_projection(&projection, &projected.units_hint)?;
            let mut archived_units_by_digest = HashMap::<_, Vec<_>>::new();
            for (index, unit) in self.record.units.iter().enumerate() {
                crate::work::checkpoint()?;
                archived_units_by_digest
                    .entry(unit.unit_sha256.clone())
                    .or_default()
                    .push(index);
            }
            Some(ReextractedPartition {
                unchanged_projection: projection == self.stored_projection,
                projection,
                units,
                archived_units_by_digest,
            })
        } else {
            None
        };
        Ok(DiffSnapshot {
            record: self.record,
            stored_projection: self.stored_projection,
            reextracted,
        })
    }
}

impl DiffSnapshot {
    fn comparison(&self) -> (&str, &[PassageUnit]) {
        match &self.reextracted {
            Some(partition) => (&partition.projection, &partition.units),
            None => (&self.stored_projection, &self.record.units),
        }
    }

    fn comparison_citation(
        &self,
        handle: &CitationHandle,
        stored: &str,
        compared: &str,
        compared_locator: &str,
    ) -> String {
        if stored == compared {
            handle.to_string()
        } else {
            self.reextracted_label(compared_locator)
        }
    }

    fn reextracted_label(&self, locator: &str) -> String {
        format!(
            "{}/{}#{locator} (re-extracted only)",
            self.record.collection, self.record.snapshot_id
        )
    }

    fn summarize(&self, unit: &PassageUnit) -> PassageUnitSummary {
        let mut summary = PassageUnitSummary::new(
            &self.record.collection,
            &self.record.snapshot_id,
            unit.clone(),
        );
        let Some(partition) = &self.reextracted else {
            return summary;
        };
        let range = unit.byte_start..unit.byte_end;
        let text = &partition.projection[range.clone()];
        let archived = partition
            .archived_units_by_digest
            .get(&unit.unit_sha256)
            .into_iter()
            .flatten()
            .map(|&index| &self.record.units[index])
            .filter(|stored| {
                alignment_group(stored) == alignment_group(unit)
                    && self.stored_projection[stored.byte_start..stored.byte_end] == *text
                    && (stored.locator != "doc" || text.len() == self.stored_projection.len())
            });
        if let Some(stored) = unique_match(archived) {
            summary.citation = format!(
                "cite:{}/{}#{}",
                self.record.collection, self.record.snapshot_id, stored.locator
            );
        } else if partition.unchanged_projection
            && (!range.is_empty() || self.stored_projection.is_empty())
        {
            // A changed partition can expose a new span of identical archived bytes.
            summary.citation = CitationHandle {
                collection: self.record.collection.clone(),
                snapshot_id: self.record.snapshot_id.clone(),
                locator: CitationLocator::Doc,
                slice: (!range.is_empty()).then_some(ByteSlice {
                    start: range.start,
                    end: range.end,
                }),
            }
            .to_string();
        } else {
            summary.citation = self.reextracted_label(&unit.locator);
        }
        summary
    }
}

fn resolve_slice<'a>(
    read: &'a DiffSnapshot,
    handle: &CitationHandle,
) -> Result<(&'a str, String), EvidenceError> {
    let (range, unit) = handle.resolve_range(&read.stored_projection, &read.record.units)?;
    let stored_slice = &read.stored_projection[range];
    let Some(partition) = &read.reextracted else {
        return Ok((stored_slice, handle.to_string()));
    };
    let identity_error = |reason: &str| {
        EvidenceError::InvalidCitation(format!(
            "cannot preserve citation identity across re-extraction for {handle}: {reason}"
        ))
    };
    let (text, compared_locator) = if handle.locator == CitationLocator::Doc {
        (partition.projection.as_str(), "doc")
    } else {
        let stored = unit.expect("non-document citations resolve to a unit");
        let mapped = map_stored_unit_to_reextracted(
            stored,
            &read.record.units,
            &read.stored_projection,
            partition,
        )
        .ok_or_else(|| identity_error("no unique matching passage unit"))?;
        (
            &partition.projection[mapped.byte_start..mapped.byte_end],
            mapped.locator.as_str(),
        )
    };
    let Some(slice) = handle.slice else {
        return Ok((
            text,
            read.comparison_citation(handle, stored_slice, text, compared_locator),
        ));
    };
    if text.get(slice.start..slice.end) == Some(stored_slice) {
        return Ok((&text[slice.start..slice.end], handle.to_string()));
    }
    if let Some(start) = text.find(stored_slice) {
        if text.rfind(stored_slice) == Some(start) {
            return Ok((&text[start..start + stored_slice.len()], handle.to_string()));
        }
    }
    Err(identity_error(
        "no unique occurrence of the stored byte slice",
    ))
}

fn unique_match<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn map_stored_unit_to_reextracted<'a>(
    stored: &PassageUnit,
    stored_units: &[PassageUnit],
    stored_projection: &str,
    partition: &'a ReextractedPartition,
) -> Option<&'a PassageUnit> {
    let group = alignment_group(stored);
    let candidates = partition
        .units
        .iter()
        .filter(|unit| alignment_group(unit) == group);
    let archived_group = stored_units
        .iter()
        .filter(|unit| alignment_group(unit) == group);
    if archived_group.clone().nth(1).is_none() {
        if let Some(unit) = unique_match(candidates.clone()) {
            if unit.alignment_key == stored.alignment_key {
                return Some(unit);
            }
        }
    }

    let stored_text = &stored_projection[stored.byte_start..stored.byte_end];
    // Heading normalization can change every key in a subtree across epochs.
    // Identical projections establish position even for repeated passages.
    if group.starts_with("h:") {
        if stored_projection == partition.projection {
            if let Some(unit) = unique_match(
                partition
                    .units
                    .iter()
                    .filter(|u| u.byte_start == stored.byte_start && u.byte_end == stored.byte_end),
            ) {
                return Some(unit);
            }
        }
        if candidates.clone().next().is_none() {
            unique_match(
                stored_units
                    .iter()
                    .filter(|u| &stored_projection[u.byte_start..u.byte_end] == stored_text),
            )?;
            return unique_match(
                partition
                    .units
                    .iter()
                    .filter(|u| &partition.projection[u.byte_start..u.byte_end] == stored_text),
            );
        }
    }
    let normalized_matches = |unit: &&PassageUnit| {
        partition.projection[unit.byte_start..unit.byte_end]
            .split_whitespace()
            .eq(stored_text.split_whitespace())
    };
    // Legacy locators without a heading group can only be recovered by unique text.
    if !group.starts_with("h:") && candidates.clone().next().is_none() {
        return unique_match(partition.units.iter().filter(normalized_matches));
    }
    let exact = candidates
        .clone()
        .filter(|unit| partition.projection[unit.byte_start..unit.byte_end] == *stored_text);
    if exact.clone().next().is_some() {
        unique_match(
            archived_group
                .filter(|unit| stored_projection[unit.byte_start..unit.byte_end] == *stored_text),
        )?;
        return unique_match(exact);
    }
    unique_match(archived_group.filter(|unit| {
        stored_projection[unit.byte_start..unit.byte_end]
            .split_whitespace()
            .eq(stored_text.split_whitespace())
    }))?;
    unique_match(candidates.filter(normalized_matches))
}

fn alignment_group(unit: &PassageUnit) -> &str {
    let key = unit.alignment_key.as_str();
    if key.starts_with("h:") {
        key.rsplit_once('#').map_or(key, |(path, _)| path)
    } else {
        key
    }
}

type UnitPair<'a> = (Vec<&'a PassageUnit>, Vec<&'a PassageUnit>);

// Preserve the hierarchy below a single document title. Older snapshots
// include raw Markdown links and escapes in the title and section numbers.
fn secondary_path(unit: &PassageUnit, single_root: bool) -> Option<Vec<String>> {
    if unit.kind != UnitKind::MarkdownSection || unit.heading_path.is_empty() {
        return None;
    }
    let skip = usize::from(single_root && unit.heading_path.len() > 1);
    unit.heading_path[skip..]
        .iter()
        .map(|part| {
            // Never infer identity from a potentially truncated prefix.
            if part.len() > super::index::MAX_HEADING_METADATA_BYTES - char::MAX.len_utf8() {
                return None;
            }
            let title = crate::extract::focus::normalize_heading_label(part);
            let mut label = title.as_str();
            if let Some((prefix, rest)) = label.split_once(' ') {
                let number = prefix.strip_suffix('.').unwrap_or(prefix);
                if prefix.contains('.')
                    && number
                        .split('.')
                        .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                {
                    label = rest.trim_start();
                }
            }
            if single_root && unit.locator == "sec:0" && unit.heading_path.len() == 1 {
                // Only fold numeric components of a unique H1, never child headings.
                let words = label
                    .split(|c: char| !c.is_alphabetic())
                    .filter(|word| !word.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase();
                if (words.len() >= 4 || words == "pg")
                    && !matches!(
                        words.as_str(),
                        "chapter" | "section" | "part" | "version" | "rfc" | "issue"
                    )
                {
                    return Some(words);
                }
            }
            (!label.is_empty()).then(|| label.to_lowercase())
        })
        .collect()
}

// Bare numbers can just as easily be issue IDs. Only trust explicit
// version syntax or a nonempty common body for changed root titles.
#[cfg(test)]
fn related_roots(a: &str, b: &str) -> bool {
    roots_with_context(a, b, "", "", std::iter::empty())
}

fn roots_with_context<'a>(
    a: &str,
    b: &str,
    left_tail: &str,
    right_tail: &str,
    children: impl Iterator<Item = (&'a str, &'a str)>,
) -> bool {
    fn split(s: &str) -> (&str, &str) {
        s.split_once('\n').unwrap_or((s, ""))
    }
    let (ha, ba) = split(a);
    let (hb, bb) = split(b);
    if ha.eq_ignore_ascii_case(hb) {
        return true;
    }
    // Record numbers identify distinct documents even with shared boilerplate.
    let record = |heading: &str| {
        heading.split(|c: char| !c.is_alphabetic()).any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "ticket"
                    | "issue"
                    | "pr"
                    | "case"
                    | "bug"
                    | "order"
                    | "customer"
                    | "record"
                    | "invoice"
                    | "request"
                    | "incident"
                    | "rfc"
                    | "id"
                    | "task"
                    | "claim"
                    | "report"
            )
        })
    };
    if record(ha) || record(hb) {
        return false;
    }
    // Keep all non-version numbers in the identity, including product and
    // record IDs. Separators may abut the version in generated page titles.
    let version_key = |heading: &str| {
        let mut found = false;
        let mut key = Vec::new();
        for token in heading
            .split(|c: char| c.is_whitespace() || "-—–|:/(),".contains(c))
            .filter(|s| !s.is_empty())
        {
            let value = token.strip_prefix(['v', 'V']).unwrap_or(token);
            let parts = value.split('.').count();
            if ((2..=3).contains(&parts) || (parts == 1 && value != token))
                && value
                    .split('.')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                found = true;
                key.push("<version>".to_owned());
            } else {
                key.push(token.to_lowercase());
            }
        }
        found.then_some(key)
    };
    let same_versioned_title = || version_key(ha).is_some_and(|key| Some(key) == version_key(hb));
    // Compare a bounded sample of ordered word pairs. A shared footer or
    // isolated product name is weak evidence for a renumbered document.
    let pairs = |body: &str| {
        let words: Vec<_> = body[..body.floor_char_boundary(8192)]
            .split_whitespace()
            .take(256)
            .map(str::to_lowercase)
            .collect();
        words
            .windows(2)
            .map(|w| (w[0].clone(), w[1].clone()))
            .collect::<HashSet<_>>()
    };
    let similar = |a: &str, b: &str| {
        let (a, b) = (pairs(a), pairs(b));
        let shared = a.intersection(&b).count();
        shared >= 3 && shared * 2 >= a.len().max(b.len())
    };
    // A hyphenated numeric suffix may be a record number. Require shared
    // substantive prose instead of treating a common status as identity.
    let attached = |heading: &str| {
        heading.split_whitespace().any(|word| {
            word.rsplit_once('-').is_some_and(|(prefix, suffix)| {
                prefix.ends_with(char::is_alphanumeric)
                    && suffix.starts_with(|c: char| c.is_ascii_digit())
                    && suffix.contains('.')
            })
        })
    };
    let ambiguous = attached(ha) || attached(hb);
    if ba.trim().is_empty() && bb.trim().is_empty() {
        if !same_versioned_title() {
            return false;
        }
        // A second H1 can be a generic record template. For attached IDs,
        // require the title to repeat the substantive document heading.
        if ambiguous {
            for (title, tail) in [(ha, left_tail), (hb, right_tail)] {
                if let Some(topic) = crate::extract::focus::heading_boundaries(tail)
                    .next()
                    .filter(|h| h.level == 1)
                    .map(|h| h.label)
                {
                    let meaningful = topic
                        .split_whitespace()
                        .filter(|w| w.contains(char::is_alphanumeric))
                        .nth(1)
                        .is_some();
                    let prefix = title
                        .trim_start_matches('#')
                        .trim_start()
                        .strip_prefix(topic.as_ref());
                    if !meaningful
                        || !prefix.is_some_and(|rest| rest.starts_with(char::is_whitespace))
                    {
                        return false;
                    }
                }
            }
        }
        // The unique root's normalized path already matches. Require actual
        // prose below it, not just a repeated sequence of child headings.
        let prose = |tail: &str| {
            tail[..tail.floor_char_boundary(8192)]
                .lines()
                .filter(|line| !line.trim_start().starts_with('#'))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let corroborates = |left: &str, right: &str| {
            let (a, b) = (prose(left), prose(right));
            (!ambiguous && !a.trim().is_empty() && a.trim() == b.trim()) || similar(&a, &b)
        };
        // A stable introductory section can be followed by extensive edits.
        fn first_section(tail: &str) -> &str {
            let sample = &tail[..tail.floor_char_boundary(8192)];
            let end = crate::extract::focus::heading_boundaries(sample)
                .nth(1)
                .map_or(sample.len(), |h| h.start);
            &sample[..end]
        }
        // The introduction may have been rewritten. Look for corroborating
        // prose in two aligned children beyond that initial sample.
        return corroborates(first_section(left_tail), first_section(right_tail))
            || corroborates(left_tail, right_tail)
            || children
                .take(128)
                .filter(|(left, right)| corroborates(left, right))
                .nth(1)
                .is_some();
    }
    if ambiguous {
        return similar(ba, bb);
    }
    same_versioned_title() || (!ba.trim().is_empty() && ba.trim() == bb.trim()) || similar(ba, bb)
}

fn align_snapshots(left: &DiffSnapshot, right: &DiffSnapshot, budget: usize) -> DiffDetails {
    let mut groups = BTreeMap::<&str, UnitPair<'_>>::new();
    let (left_projection, left_units) = left.comparison();
    let (right_projection, right_units) = right.comparison();
    for unit in left_units {
        groups
            .entry(alignment_group(unit))
            .or_default()
            .0
            .push(unit);
    }
    for unit in right_units {
        groups
            .entry(alignment_group(unit))
            .or_default()
            .1
            .push(unit);
    }
    let left_summary = |unit: &PassageUnit| left.summarize(unit);
    let right_summary = |unit: &PassageUnit| right.summarize(unit);
    let mut changed_units = Vec::new();
    let mut added_units = Vec::new();
    let mut removed_units = Vec::new();
    let mut ambiguous_units = Vec::new();
    let mut unchanged_unit_count = 0;

    let single_root = |projection: &str, units: &[PassageUnit]| {
        let Some(root) = unique_match(
            units
                .iter()
                .filter(|u| u.kind == UnitKind::MarkdownSection && u.heading_path.len() == 1),
        ) else {
            return false;
        };
        crate::extract::focus::heading_boundaries(projection)
            .next()
            .is_some_and(|h| h.level == 1 && h.start >= root.byte_start && h.start < root.byte_end)
    };
    let left_root = single_root(left_projection, left_units);
    let right_root = single_root(right_projection, right_units);
    // A synthesized title may precede the actual H1. Only fold the title,
    // keeping the body root and all its descendants on their ordinary paths.
    let title_before_h1 = |projection: &str, units: &[PassageUnit]| {
        let mut roots = units
            .iter()
            .filter(|u| u.kind == UnitKind::MarkdownSection && u.heading_path.len() == 1);
        let (Some(title), Some(body), None) = (roots.next(), roots.next(), roots.next()) else {
            return false;
        };
        title.locator == "sec:0"
            && title.byte_start == 0
            && body.locator == "sec:1"
            && projection[..title.byte_end]
                .lines()
                .skip(1)
                .all(|line| line.trim().is_empty())
            && crate::extract::focus::heading_boundaries(projection)
                .take(2)
                .map(|h| h.level)
                .eq([1, 1])
    };
    let dual = title_before_h1(left_projection, left_units)
        && title_before_h1(right_projection, right_units);
    let mut secondary = BTreeMap::<(bool, Vec<String>), UnitPair<'_>>::new();
    let mut changes = Vec::new();
    for (group, (left_units, right_units)) in groups {
        if left_units.is_empty() || right_units.is_empty() {
            for unit in left_units {
                let root = left_root || (dual && unit.locator == "sec:0");
                if let Some(path) = secondary_path(unit, root) {
                    secondary
                        .entry((root && unit.heading_path.len() == 1, path))
                        .or_default()
                        .0
                        .push(unit);
                } else {
                    removed_units.push(left_summary(unit));
                }
            }
            for unit in right_units {
                let root = right_root || (dual && unit.locator == "sec:0");
                if let Some(path) = secondary_path(unit, root) {
                    secondary
                        .entry((root && unit.heading_path.len() == 1, path))
                        .or_default()
                        .1
                        .push(unit);
                } else {
                    added_units.push(right_summary(unit));
                }
            }
            continue;
        }
        let max_count = left_units.len().max(right_units.len());
        let duplicates = |units: &[&PassageUnit]| {
            let mut keys = HashSet::new();
            units.iter().any(|unit| !keys.insert(&unit.alignment_key))
        };
        if max_count > 1
            && (left_units.len() != right_units.len()
                || duplicates(&left_units)
                || duplicates(&right_units))
        {
            ambiguous_units.push(AmbiguousUnits {
                alignment_key: group.to_owned(),
                left: left_units.into_iter().map(left_summary).collect(),
                right: right_units.into_iter().map(right_summary).collect(),
            });
            continue;
        }
        let mut pairs = BTreeMap::<&str, (Option<&PassageUnit>, Option<&PassageUnit>)>::new();
        for unit in left_units {
            pairs.entry(&unit.alignment_key).or_default().0 = Some(unit);
        }
        for unit in right_units {
            pairs.entry(&unit.alignment_key).or_default().1 = Some(unit);
        }
        for pair in pairs.into_values() {
            match pair {
                (Some(a), Some(b)) => changes.push((a, b)),
                (Some(a), None) => removed_units.push(left_summary(a)),
                (None, Some(b)) => added_units.push(right_summary(b)),
                (None, None) => unreachable!("each key came from a unit"),
            }
        }
    }
    // The boolean sort key puts child paths before the root, so root
    // corroboration can reuse the unambiguous matches already collected.
    for ((root, path), (mut a, mut b)) in secondary {
        a.sort_by_key(|unit| unit.byte_start);
        b.sort_by_key(|unit| unit.byte_start);
        match (a.as_slice(), b.as_slice()) {
            ([l], [r])
                if root
                    && ((dual
                        && !changes
                            .iter()
                            .any(|(a, b)| a.locator == "sec:1" && b.locator == "sec:1"))
                        || !roots_with_context(
                            &left_projection[l.byte_start..l.byte_end],
                            &right_projection[r.byte_start..r.byte_end],
                            &left_projection[l.byte_end..],
                            &right_projection[r.byte_end..],
                            changes
                                .iter()
                                .filter(|(a, b)| {
                                    dual || (a.heading_path.len() > 1 && b.heading_path.len() > 1)
                                })
                                .map(|(a, b)| {
                                    (
                                        &left_projection[a.byte_start..a.byte_end],
                                        &right_projection[b.byte_start..b.byte_end],
                                    )
                                }),
                        )) =>
            {
                removed_units.push(left_summary(l));
                added_units.push(right_summary(r));
            }
            ([left], [right]) => changes.push((*left, *right)),
            ([], _) => added_units.extend(b.into_iter().map(right_summary)),
            (_, []) => removed_units.extend(a.into_iter().map(left_summary)),
            _ => ambiguous_units.push(AmbiguousUnits {
                alignment_key: path.join("/"),
                left: a.into_iter().map(left_summary).collect(),
                right: b.into_iter().map(right_summary).collect(),
            }),
        }
    }
    // Spend the shared line budget in document order, even across passes.
    changes.sort_by_key(|(a, b)| (b.byte_start, a.byte_start));
    added_units.sort_by_key(|unit| unit.byte_start);
    removed_units.sort_by_key(|unit| unit.byte_start);
    ambiguous_units.sort_by_key(|group| (group.right[0].byte_start, group.left[0].byte_start));
    changes.retain(|(a, b)| {
        let same = a.unit_sha256 == b.unit_sha256;
        unchanged_unit_count += usize::from(same);
        !same
    });
    let mut work = MAX_DIFF_WORK;
    // Render once under the snapshot-wide work cap. The two partitions
    // bound the aggregate input, independent of the number of changed units.
    let mut diffs: Vec<_> = changes
        .iter()
        .map(|(a, b)| {
            render_line_diff(
                &left_projection[a.byte_start..a.byte_end],
                &right_projection[b.byte_start..b.byte_end],
                usize::MAX,
                &mut work,
            )
        })
        .collect();
    allocate_windows(&mut diffs, budget);
    for ((a, b), rendered) in changes.into_iter().zip(diffs) {
        let skipped = rendered.limit == Some(DiffLimit::OutputBytes);
        changed_units.push(ChangedUnit {
            alignment_key: b.alignment_key.clone(),
            left: left_summary(a),
            right: right_summary(b),
            line_diff_truncated: rendered.truncated(),
            line_diff_skipped: rendered.limit,
            line_diff_total_bytes: if skipped { None } else { rendered.total },
            line_diff_window_bytes: rendered.total.unwrap_or_default(),
            line_diff: rendered.text,
        });
    }
    DiffDetails::Snapshot {
        changed_units,
        added_units,
        removed_units,
        ambiguous_units,
        unchanged_unit_count,
    }
}

// Satisfy small demands first, then split the remainder evenly. When
// even headers cannot fit, give a document-order prefix usable windows.
fn allocate_windows(diffs: &mut [LineDiff], mut budget: usize) {
    let mut active: Vec<_> = diffs.iter_mut().filter(|d| !d.text.is_empty()).collect();
    if active.iter().map(|d| d.text.len()).sum::<usize>() <= budget {
        return;
    }
    let header = active
        .iter()
        .filter_map(|d| d.text.find('\n'))
        .max()
        .unwrap_or(0)
        + 1;
    let count = active.len().min((budget / header).max(1));
    for diff in &mut active[count..] {
        diff.text = String::new();
        diff.limit = Some(DiffLimit::OutputBytes);
    }
    active.truncate(count);
    active.sort_by_key(|d| d.text.len());
    // Find the common water level before rounding any window to lines.
    let mut pending = active.as_mut_slice();
    while !pending.is_empty() && pending[0].text.len() <= budget / pending.len() {
        budget -= pending[0].text.len();
        pending = &mut pending[1..];
    }
    if pending.is_empty() {
        return;
    }
    let level = budget / pending.len();
    let remainder = budget % pending.len();
    let mut spare = 0;
    let mut ends = Vec::with_capacity(pending.len());
    for (i, diff) in pending.iter_mut().enumerate() {
        let share = level + usize::from(i < remainder);
        // Only pass on bytes that cannot fit another whole line.
        let cap = (share + spare).min(diff.text.len());
        let end = diff.text.as_bytes()[..cap]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |n| n + 1);
        ends.push(end);
        spare = spare + share - end;
    }
    // Later rounding can release enough for earlier lines. Spend that
    // remainder in stable demand order before discarding any text.
    for (diff, end) in pending.iter_mut().zip(ends) {
        let cap = (end + spare).min(diff.text.len());
        let extra = diff.text.as_bytes()[end..cap]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |n| n + 1);
        diff.text.truncate(end + extra);
        spare -= extra;
    }
}

// Myers shortest edit path. Save only the reachable diagonals at each
// distance. Bound adversarial inputs independently of the output byte limit.
fn edits(a: &[usize], b: &[usize], work: &mut usize) -> Option<Vec<char>> {
    if a.is_empty() || b.is_empty() || {
        let ids: HashSet<_> = a.iter().collect();
        b.iter().all(|id| !ids.contains(id))
    } {
        return Some(
            std::iter::repeat_n('-', a.len())
                .chain(std::iter::repeat_n('+', b.len()))
                .collect(),
        );
    }
    let mut trace: Vec<Vec<usize>> = Vec::new();
    // j counts deletions. d-j counts insertions.
    let insertion = |prev: &[usize], j: usize| j == 0 || (j < prev.len() && prev[j - 1] < prev[j]);
    for d in 0..=(a.len() + b.len()).min(1536) {
        crate::work::checkpoint().ok()?;
        let mut row = Vec::with_capacity(d + 1);
        for j in 0..=d {
            *work = work.checked_sub(1)?;
            let mut x = if d == 0 {
                0
            } else {
                let prev = &trace[d - 1];
                if insertion(prev, j) {
                    prev[j]
                } else {
                    prev[j - 1] + 1
                }
            };
            let mut y = x + d - 2 * j;
            while x < a.len() && y < b.len() {
                *work = work.checked_sub(1)?;
                if a[x] != b[y] {
                    break;
                }
                x += 1;
                y += 1;
            }
            row.push(x);
            if x == a.len() && y == b.len() {
                let mut path = Vec::new();
                let mut k = j;
                for prev in trace.iter().rev() {
                    let insert = insertion(prev, k);
                    k -= usize::from(!insert);
                    let px = prev[k];
                    path.extend(std::iter::repeat_n(' ', x - px - usize::from(!insert)));
                    path.push(if insert { '+' } else { '-' });
                    x = px;
                }
                path.extend(std::iter::repeat_n(' ', x));
                path.reverse();
                return Some(path);
            }
        }
        trace.push(row);
    }
    None
}

fn render_line_diff(left: &str, right: &str, mut budget: usize, work: &mut usize) -> LineDiff {
    if budget == 0 {
        return LineDiff::skipped(DiffLimit::OutputBytes);
    }
    if *work == 0 {
        return LineDiff::skipped(DiffLimit::EditWork);
    }
    if left == right {
        return LineDiff {
            text: String::new(),
            total: Some(0),
            limit: None,
        };
    }
    let lines = |text: &str| text.split_inclusive('\n').take(MAX_DIFF_LINES + 1).count();
    if lines(left) > MAX_DIFF_LINES || lines(right) > MAX_DIFF_LINES {
        return LineDiff::skipped(DiffLimit::Lines);
    }
    let a: Vec<_> = left.split_inclusive('\n').collect();
    let b: Vec<_> = right.split_inclusive('\n').collect();
    // Charge for the linear scans as well as diagonals and snake advances.
    *work = work.saturating_sub(a.len() + b.len());
    if *work == 0 {
        return LineDiff::skipped(DiffLimit::EditWork);
    }
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mut ids = HashMap::new();
    let mut identify = |line| {
        let id = ids.len();
        *ids.entry(line).or_insert(id)
    };
    let x: Vec<_> = a[prefix..a.len() - suffix]
        .iter()
        .copied()
        .map(&mut identify)
        .collect();
    let y: Vec<_> = b[prefix..b.len() - suffix]
        .iter()
        .copied()
        .map(identify)
        .collect();
    let Some(mut path) = edits(&x, &y, work) else {
        return LineDiff::skipped(DiffLimit::EditWork);
    };
    let lead = prefix.min(3);
    path.extend(std::iter::repeat_n(' ', suffix.min(3)));
    let mut diff = String::new();
    let mut total = 0;
    let mut emit = |text: &str| {
        total += text.len();
        let cut = floor_char_boundary(text, budget);
        diff.push_str(&text[..cut]);
        budget = if cut == text.len() { budget - cut } else { 0 };
    };
    let mut old = prefix - lead;
    let mut new = old;
    let mut hunks: Vec<std::ops::Range<usize>> = Vec::new();
    let path: Vec<_> = std::iter::repeat_n(' ', lead).chain(path).collect();
    for (i, &op) in path.iter().enumerate() {
        if op == ' ' {
            continue;
        }
        let range = i.saturating_sub(3)..(i + 4).min(path.len());
        if let Some(last) = hunks.last_mut().filter(|last| last.end >= range.start) {
            last.end = range.end;
        } else {
            hunks.push(range);
        }
    }
    let mut through = 0;
    for range in hunks {
        old += range.start - through;
        new += range.start - through;
        through = range.end;
        let ops = &path[range];
        let removed = ops.iter().filter(|&&op| op != '+').count();
        let added = ops.iter().filter(|&&op| op != '-').count();
        emit(&format!(
            "@@ -{},{removed} +{},{added} @@\n",
            old + usize::from(removed > 0),
            new + usize::from(added > 0)
        ));
        for &op in ops {
            let line = if op == '+' { b[new] } else { a[old] };
            old += usize::from(op != '+');
            new += usize::from(op != '-');
            emit(match op {
                '+' => "+",
                '-' => "-",
                _ => " ",
            });
            emit(line);
            if !line.ends_with('\n') {
                emit("\n\\ No newline at end of file\n");
            }
        }
    }
    if diff.len() < total {
        diff.truncate(diff.rfind('\n').map_or(0, |i| i + 1));
    }
    LineDiff {
        text: diff,
        total: Some(total),
        limit: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_numbered_link_paths_align_without_changing_archived_keys() {
        let mut units = index_projection(
            "# RFC 7234\n\n## Rules\n",
            &fetch::ProjectionUnitsHint::Markdown,
        )
        .unwrap();
        let unit = &mut units[1];
        unit.heading_path[1] = r"[2.1.](https://old.example/#s) Cache\_Control".into();
        unit.alignment_key =
            "h:rfc 7234/[2.1.](https:%2f%2fold.example%2f%23s) cache\\_control#0".into();
        let archived = unit.clone();
        assert_eq!(secondary_path(unit, true).unwrap(), ["cache_control"]);
        assert_eq!(
            secondary_path(unit, false).unwrap(),
            ["rfc 7234", "cache_control"]
        );
        assert_eq!(*unit, archived);
    }

    #[test]
    fn diff_counts_normalized_bytes_even_when_budget_splits_unicode() {
        let header = "@@ -1,1 +1,1 @@\n";
        let diff = render_line_diff("a\n", "猫\n", header.len() + 5, &mut { MAX_DIFF_WORK });
        assert_eq!(diff.text, format!("{header}-a\n"));
        assert!(diff.truncated());
        assert_eq!(diff.total, Some(header.len() + "-a\n+猫\n".len()));
    }

    #[test]
    fn shared_diff_work_stops_even_with_many_small_units() {
        let a = format!("{}middle\n{}", "a\n".repeat(400), "c\n".repeat(400));
        let b = format!("{}middle\n{}", "b\n".repeat(400), "d\n".repeat(400));
        let mut work = MAX_DIFF_WORK;
        assert_eq!(
            render_line_diff(&a, &b, 0, &mut work).limit,
            Some(DiffLimit::OutputBytes)
        );
        assert_eq!(work, MAX_DIFF_WORK);
        for _ in 0..4096 {
            assert_eq!(
                render_line_diff(&a, &b, 512, &mut work).limit,
                Some(DiffLimit::EditWork)
            );
        }
        assert_eq!(work, 0);
        assert_eq!(
            render_line_diff("a", "a\n", 200, &mut { MAX_DIFF_WORK }).text,
            "@@ -1,1 +1,1 @@\n-a\n\\ No newline at end of file\n+a\n"
        );
        assert!(!related_roots("# Issue 123\nalpha", "# Issue 987\nbeta"));
        assert!(related_roots(
            "# PostgreSQL 15\nIntro",
            "# PostgreSQL 17\nIntro"
        ));
    }

    #[test]
    fn shifted_lines_do_not_create_deletions() {
        let middle = (0..5000).map(|i| format!("{i}\n")).collect::<String>();
        let diff = render_line_diff(&middle, &format!("insert\n{middle}tail\n"), 1024, &mut {
            MAX_DIFF_WORK
        });
        assert!(!diff.truncated());
        let diff = diff.text;
        assert_eq!(
            diff,
            "@@ -1,3 +1,4 @@\n+insert\n 0\n 1\n 2\n@@ -4998,3 +4999,4 @@\n 4997\n 4998\n 4999\n+tail\n"
        );
        assert_eq!(
            render_line_diff(&"\n".repeat(MAX_DIFF_LINES + 1), "", 100, &mut {
                MAX_DIFF_WORK
            })
            .limit,
            Some(DiffLimit::Lines)
        );
    }

    #[test]
    fn versioned_root_keys_preserve_product_identity() {
        let key = |title: &str| {
            let units = index_projection(
                &format!("# {title}\n\nIntro\n"),
                &fetch::ProjectionUnitsHint::Markdown,
            )
            .unwrap();
            secondary_path(&units[0], true).unwrap()
        };
        assert_eq!(key("Python 3.12"), key("Python 3.13"));
        assert_eq!(key("PostgreSQL 15"), key("PostgreSQL 17"));
        assert_eq!(key("PG 15"), key("PG 17"));
        assert_ne!(key("RFC 7234"), key("RFC 9111"));
        assert_ne!(key("Python 3.12"), key("PostgreSQL 15"));
    }

    #[test]
    fn rounded_windows_reuse_spare_bytes() {
        let mut diffs = [42, 402].map(|width| {
            let text = format!(
                "{}\n{}\n{}",
                "a".repeat(15),
                "b".repeat(7),
                format!("{}\n", "c".repeat(width - 1)).repeat(2)
            );
            LineDiff {
                total: Some(text.len()),
                text,
                limit: None,
            }
        });
        assert_eq!(diffs.each_ref().map(|d| d.text.len()), [108, 828]);
        allocate_windows(&mut diffs, 140);
        assert_eq!(diffs.each_ref().map(|d| d.text.len()), [108, 24]);
    }

    #[test]
    fn recommended_window_fits_every_computed_diff() {
        let run = |budget| {
            let mut work = MAX_DIFF_WORK;
            let mut diffs: Vec<_> = [20000, 2, 3, 5, 50]
                .map(|n| render_line_diff(&"a".repeat(n), &"b".repeat(n), usize::MAX, &mut work))
                .into();
            allocate_windows(&mut diffs, budget);
            diffs
        };
        for budget in [128, 16000] {
            let diffs = run(budget);
            assert!(diffs.iter().any(LineDiff::truncated));
            assert!(diffs
                .iter()
                .all(|d| d.text.is_empty() || d.text.ends_with('\n')));
            let recommended = diffs.iter().map(|d| d.total.unwrap()).sum();
            assert!(run(recommended).iter().all(|d| !d.truncated()));
        }
    }

    #[test]
    fn similar_root_bodies_corroborate_bare_versions() {
        for family in [
            "Support Ticket",
            "Issue",
            "PR",
            "Case",
            "Bug",
            "Order",
            "Pull Request",
        ] {
            let root = |id, suffix| {
                format!(
                    "# {family} {id}\n\nPlease contact the support team for assistance. {suffix}."
                )
            };
            assert!(!related_roots(&root(123, "Alpha"), &root(987, "Beta")));
            assert!(!related_roots(&root(123, "Alpha"), &root(987, "Alpha")));
        }
        assert!(related_roots("# Python 3.12\nAlpha", "# Python 3.13\nBeta"));
        assert!(related_roots(
            "# PostgreSQL 15\nWrite ahead logging protects all data on disk.",
            "# PostgreSQL 17\nWrite ahead logging protects all data on disks."
        ));
        assert!(!related_roots("# Issue 123\nalpha", "# Issue 987\nbeta"));
    }
}
