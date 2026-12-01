use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ops::{existing_store, PassageUnitSummary};
use super::{
    index_projection, CitationHandle, CitationLocator, CollectionName, EvidenceError,
    LockedCollection, PassageUnit, SnapshotId, SnapshotRecord,
};
use crate::extract::floor_char_boundary;
use crate::fetch::{self, ContentOutcome};

const DEFAULT_DIFF_BYTES: usize = 16 * 1024;
const MAX_DIFF_LINES: usize = 256;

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
            collection: collection.parse()?,
            snapshot_id: snapshot_id.parse()?,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonMode {
    Stored,
    Reextracted,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DiffOutput {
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
    let StagedDiff {
        left_handle,
        right_handle,
        literal,
        left,
        right,
    } = stage_diff(state_dir, target, reextract, required_access)?;
    let left = left.project(pdf_worker_executable).await?;
    let right = right.project(pdf_worker_executable).await?;

    let mut budget = max_bytes.unwrap_or(DEFAULT_DIFF_BYTES);
    let projected_text_changed = left.projection != right.projection;
    let (passage_changed, details) = if literal {
        let left_slice = resolve_slice(&left, &left_handle)?;
        let right_slice = resolve_slice(&right, &right_handle)?;
        let left_slice_sha256 = fetch::sha256_hex(left_slice.as_bytes());
        let right_slice_sha256 = fetch::sha256_hex(right_slice.as_bytes());
        let (line_diff, line_diff_truncated) =
            render_line_diff(left_slice, right_slice, &mut budget);
        (
            left_slice_sha256 != right_slice_sha256,
            DiffDetails::Passage {
                left_slice_sha256,
                right_slice_sha256,
                line_diff,
                line_diff_truncated,
            },
        )
    } else {
        (
            projected_text_changed,
            align_snapshots(&left, &right, &mut budget),
        )
    };
    Ok(DiffOutput {
        comparison_mode: if reextract {
            ComparisonMode::Reextracted
        } else {
            ComparisonMode::Stored
        },
        left_citation: left_handle.to_string(),
        right_citation: right_handle.to_string(),
        source_bytes_changed: left.record.acquired_sha256 != right.record.acquired_sha256,
        projected_text_changed,
        passage_changed,
        extractor_version_changed: left.record.extractor_version != right.record.extractor_version,
        details,
    })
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
    let (left_handle, right_handle, literal, left, right) = match target {
        DiffTarget::Pair { left, right } => {
            let literal = matches!(left, DiffReference::Citation(_));
            if literal != matches!(right, DiffReference::Citation(_)) {
                return Err(EvidenceError::InvalidInput(
                    "diff operands must both be citations or both be snapshot references".into(),
                ));
            }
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
    entries.sort_unstable_by_key(|(id, entry)| (entry.captured_at_unix, *id));
    let mut matches = Vec::with_capacity(2);
    for (id, entry) in entries.into_iter().rev() {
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
    projection: String,
}

enum StagedSnapshot {
    Stored(DiffSnapshot),
    Reextract {
        record: SnapshotRecord,
        blob: Vec<u8>,
    },
}

fn stage_snapshot(
    collection: &LockedCollection,
    id: &SnapshotId,
    reextract: bool,
) -> Result<StagedSnapshot, EvidenceError> {
    if reextract {
        let entry = collection
            .manifest()
            .snapshots
            .get(id.as_str())
            .ok_or_else(|| EvidenceError::NotFound(id.to_string()))?;
        let record = collection.read_record(id, entry)?;
        let blob = collection.read_snapshot_blob(&record)?;
        Ok(StagedSnapshot::Reextract { record, blob })
    } else {
        let read = collection.read_snapshot_and_projection(id, false)?;
        Ok(StagedSnapshot::Stored(DiffSnapshot {
            record: read.record,
            projection: read.projection,
        }))
    }
}

impl StagedSnapshot {
    async fn project(
        self,
        pdf_worker_executable: Option<&Path>,
    ) -> Result<DiffSnapshot, EvidenceError> {
        let (mut record, blob) = match self {
            Self::Stored(snapshot) => return Ok(snapshot),
            Self::Reextract { record, blob } => (record, blob),
        };
        let projected = fetch::project_representation_offline(
            pdf_worker_executable,
            &blob,
            &record.recipe,
            record.content_type.as_deref(),
            &record.extract_options.to_extract_options(),
        )
        .await?;
        if projected.content_outcome != ContentOutcome::Complete {
            return Err(EvidenceError::IncompleteDocument(
                projected.content_outcome.as_str().into(),
            ));
        }
        let projection = projected.document.content;
        record.units = index_projection(&projection, &projected.units_hint)?;
        Ok(DiffSnapshot { record, projection })
    }
}

fn resolve_slice<'a>(
    read: &'a DiffSnapshot,
    handle: &CitationHandle,
) -> Result<&'a str, EvidenceError> {
    let (range, _) = handle.resolve_range(&read.projection, &read.record.units)?;
    Ok(&read.projection[range])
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

fn align_snapshots(left: &DiffSnapshot, right: &DiffSnapshot, budget: &mut usize) -> DiffDetails {
    let mut groups = BTreeMap::<&str, UnitPair<'_>>::new();
    for unit in &left.record.units {
        groups
            .entry(alignment_group(unit))
            .or_default()
            .0
            .push(unit);
    }
    for unit in &right.record.units {
        groups
            .entry(alignment_group(unit))
            .or_default()
            .1
            .push(unit);
    }
    let left_summary = |unit: &PassageUnit| {
        PassageUnitSummary::new(
            &left.record.collection,
            &left.record.snapshot_id,
            unit.clone(),
        )
    };
    let right_summary = |unit: &PassageUnit| {
        PassageUnitSummary::new(
            &right.record.collection,
            &right.record.snapshot_id,
            unit.clone(),
        )
    };
    let mut changed_units = Vec::new();
    let mut added_units = Vec::new();
    let mut removed_units = Vec::new();
    let mut ambiguous_units = Vec::new();
    let mut unchanged_unit_count = 0;

    for (group, (left_units, right_units)) in groups {
        if left_units.is_empty() || right_units.is_empty() {
            added_units.extend(right_units.into_iter().map(right_summary));
            removed_units.extend(left_units.into_iter().map(left_summary));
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
        for (key, pair) in pairs {
            match pair {
                (Some(a), Some(b)) if a.unit_sha256 == b.unit_sha256 => unchanged_unit_count += 1,
                (Some(a), Some(b)) => {
                    let (line_diff, line_diff_truncated) = render_line_diff(
                        &left.projection[a.byte_start..a.byte_end],
                        &right.projection[b.byte_start..b.byte_end],
                        budget,
                    );
                    changed_units.push(ChangedUnit {
                        alignment_key: key.to_owned(),
                        left: left_summary(a),
                        right: right_summary(b),
                        line_diff,
                        line_diff_truncated,
                    });
                }
                (Some(a), None) => removed_units.push(left_summary(a)),
                (None, Some(b)) => added_units.push(right_summary(b)),
                (None, None) => unreachable!("each key came from a unit"),
            }
        }
    }
    DiffDetails::Snapshot {
        changed_units,
        added_units,
        removed_units,
        ambiguous_units,
        unchanged_unit_count,
    }
}

// Limit the LCS matrix independently of the output budget. Skip identical leading
// lines before taking the first differing window so late changes remain visible.
fn render_line_diff(left: &str, right: &str, budget: &mut usize) -> (String, bool) {
    if left == right {
        return (String::new(), false);
    }
    if *budget == 0 {
        return (String::new(), true);
    }
    let mut left_lines = left.split_inclusive('\n').peekable();
    let mut right_lines = right.split_inclusive('\n').peekable();
    while left_lines.peek().is_some() && left_lines.peek() == right_lines.peek() {
        left_lines.next();
        right_lines.next();
    }
    let left: Vec<_> = left_lines.by_ref().take(MAX_DIFF_LINES).collect();
    let right: Vec<_> = right_lines.by_ref().take(MAX_DIFF_LINES).collect();
    let incomplete = left_lines.next().is_some() || right_lines.next().is_some();
    // Intern lines once so the bounded matrix also bounds the comparison work
    // when inputs contain unusually long lines.
    let mut identifiers = HashMap::new();
    let mut identify = |line| {
        let next = identifiers.len();
        *identifiers.entry(line).or_insert(next)
    };
    let left_ids: Vec<_> = left.iter().copied().map(&mut identify).collect();
    let right_ids: Vec<_> = right.iter().copied().map(identify).collect();
    let width = right.len() + 1;
    let mut lengths = vec![0u16; (left.len() + 1) * width];
    for row in (0..left.len()).rev() {
        for column in (0..right.len()).rev() {
            let position = row * width + column;
            lengths[position] = if left_ids[row] == right_ids[column] {
                1 + lengths[position + width + 1]
            } else {
                lengths[position + 1].max(lengths[position + width])
            };
        }
    }

    let mut diff = String::new();
    let (mut row, mut column) = (0, 0);
    while row < left.len() || column < right.len() {
        let (prefix, line) = match (left.get(row), right.get(column)) {
            (Some(a), Some(b)) if a == b => {
                row += 1;
                column += 1;
                (' ', a)
            }
            (Some(a), _)
                if column == right.len()
                    || lengths[(row + 1) * width + column] >= lengths[row * width + column + 1] =>
            {
                row += 1;
                ('-', a)
            }
            (_, Some(b)) => {
                column += 1;
                ('+', b)
            }
            _ => unreachable!("a line remains"),
        };
        if *budget == 0 {
            return (diff, true);
        }
        diff.push(prefix);
        *budget -= 1;
        let delivered = floor_char_boundary(line, *budget);
        diff.push_str(&line[..delivered]);
        *budget -= delivered;
        if delivered != line.len() {
            return (diff, true);
        }
        if !line.ends_with('\n') {
            if *budget == 0 {
                return (diff, true);
            }
            diff.push('\n');
            *budget -= 1;
        }
    }
    (diff, incomplete)
}
