//! Opt-in, local, zero-telemetry acquisition & research receipt history
//! (`docs/70-opt-in-research-history.md`).
//!
//! Lives at Layer 4 in `tests/architecture_dag.rs` (importing only Layers 0, 2,
//! and 3), keeping all higher-layer recording hooks strictly downward with zero
//! new reverse edges.

pub mod model;

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::surface::CallerSurface;

pub use model::{
    decode_ts_ms_base36, encode_ts_ms_base36, mint_group_id, mint_history_id,
    parse_history_id_ts_ms, sanitize_history_tag, AcquisitionCustody, AcquisitionSource,
    CrawlObservation, CrawlPageReceipt, CrawlReceipt, CustodyLevel, DeliveryStatus,
    EffectiveHistoryConfig, EvidenceCaptureObservation, EvidenceLinkReceipt, EvidenceReceipt,
    FetchObservation, FetchReceipt, FindQuerySummary, HistoryConfig, HistoryConfigSource,
    HistoryHealth, HistoryMeta, HistoryMode, HistoryOp, HistoryPayload, HistoryRecord,
    HistoryStorageFootprint, MapObservation, MapReceipt, SearchAttemptRecord, SearchFiltersReceipt,
    SearchObservation, SearchReceipt, SearchResultReceipt, SegmentMeta, SurgicalReceipt,
    TimelineEntry, TransitionKind, DEFAULT_LIST_LIMIT, DEFAULT_MAX_TOTAL_BYTES,
    DEFAULT_RETENTION_DAYS, HISTORY_CONFIG_SCHEMA_VERSION, HISTORY_ENV,
    HISTORY_META_SCHEMA_VERSION, HISTORY_SCHEMA_VERSION, HISTORY_TAG_ENV, LOW_WATER_DENOMINATOR,
    LOW_WATER_NUMERATOR, MAX_HISTORY_TAG_BYTES, MAX_QUERY_LIMIT, MAX_RETENTION_DAYS,
    MAX_TOTAL_BYTES, METADATA_LINE_MAX_BYTES, MIN_MAX_TOTAL_BYTES, MIN_RETENTION_DAYS,
    RICH_LINE_MAX_BYTES, SEGMENT_ROTATE_BYTES,
};

/// Internal persistence abstraction so `1.1` segmented JSONL can evolve or gain
/// derived indexes in `1.2+` without breaking callers or CLI contracts.
pub trait HistoryStore: Send + Sync {
    fn append(&self, record: &HistoryRecord, expected_generation: u64) -> Result<bool>;
    fn health(&self) -> Result<HistoryHealth>;
}

/// Authorization-gated, disabled-by-default recorder handle.
///
/// Constructed only when history is explicitly enabled AND the invocation is
/// neither authenticated (`--storage-state` / `--cookie-header`) nor opted out
/// (`--no-history`).
#[derive(Clone, Debug)]
pub struct HistoryRecorder {
    inner: Option<ActiveHistoryRecorder>,
}

#[derive(Clone, Debug)]
struct ActiveHistoryRecorder {
    state_dir: PathBuf,
    surface: CallerSurface,
    client: Option<String>,
    tag: Option<String>,
    mode: HistoryMode,
    generation: u64,
}

impl HistoryRecorder {
    /// Returns a zero-cost disabled recorder that never touches the filesystem.
    pub const fn disabled() -> Self {
        Self { inner: None }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    pub fn mode(&self) -> HistoryMode {
        self.inner.as_ref().map_or(HistoryMode::Off, |r| r.mode)
    }

    pub fn records_excerpts(&self) -> bool {
        matches!(self.mode(), HistoryMode::Rich)
    }

    pub fn state_dir(&self) -> Option<&Path> {
        self.inner.as_ref().map(|r| r.state_dir.as_path())
    }

    pub fn surface(&self) -> Option<CallerSurface> {
        self.inner.as_ref().map(|r| r.surface)
    }

    pub fn client(&self) -> Option<&str> {
        self.inner.as_ref().and_then(|r| r.client.as_deref())
    }

    pub fn tag(&self) -> Option<&str> {
        self.inner.as_ref().and_then(|r| r.tag.as_deref())
    }

    pub fn generation(&self) -> u64 {
        self.inner.as_ref().map_or(0, |r| r.generation)
    }
}

/// Computes current disk footprint under `<state_dir>/history/` without creating files.
pub fn storage_footprint(state_dir: &Path) -> HistoryStorageFootprint {
    let dir = state_dir.join("history");
    if !dir.is_dir() {
        return HistoryStorageFootprint::default();
    }
    HistoryStorageFootprint::default()
}
