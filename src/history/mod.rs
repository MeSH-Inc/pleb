//! Opt-in, local, zero-telemetry acquisition & research receipt history
//! (`docs/70-opt-in-research-history.md`).
//!
//! Lives at Layer 4 in `tests/architecture_dag.rs` (importing only Layers 0, 2,
//! and 3), keeping all higher-layer recording hooks strictly downward with zero
//! new reverse edges.

pub mod format;
pub mod model;
pub mod query;
pub mod redact;
pub mod storage;

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::surface::CallerSurface;

pub use format::{
    format_clear_outcome, format_delete_outcome, format_history_config,
    format_history_export_markdown, format_history_list, format_history_search,
    format_history_show, format_history_timeline, format_prune_outcome,
};
pub use model::{
    decode_ts_ms_base36, encode_ts_ms_base36, mint_group_id, mint_history_id,
    parse_history_id_ts_ms, sanitize_history_tag, AcquisitionCustody, AcquisitionSource,
    CrawlObservation, CrawlPageReceipt, CrawlReceipt, CustodyLevel, DeliveryStatus,
    EffectiveHistoryConfig, EvidenceCaptureObservation, EvidenceLinkReceipt, EvidenceReceipt,
    FetchObservation, FetchReceipt, FindQuerySummary, HistoryConfig, HistoryConfigSource,
    HistoryHealth, HistoryMeta, HistoryMode, HistoryOp, HistoryPayload, HistoryPromoteOutput,
    HistoryRecord, HistoryStorageFootprint, MapObservation, MapReceipt, SearchAttemptRecord,
    SearchFiltersReceipt, SearchObservation, SearchReceipt, SearchResultReceipt, SegmentMeta,
    SurgicalReceipt, TimelineEntry, TransitionKind, DEFAULT_LIST_LIMIT, DEFAULT_MAX_TOTAL_BYTES,
    DEFAULT_RETENTION_DAYS, HISTORY_CONFIG_SCHEMA_VERSION, HISTORY_ENV,
    HISTORY_META_SCHEMA_VERSION, HISTORY_SCHEMA_VERSION, HISTORY_TAG_ENV, LOW_WATER_DENOMINATOR,
    LOW_WATER_NUMERATOR, MAX_HISTORY_TAG_BYTES, MAX_QUERY_LIMIT, MAX_RETENTION_DAYS,
    MAX_TOTAL_BYTES, METADATA_LINE_MAX_BYTES, MIN_MAX_TOTAL_BYTES, MIN_RETENTION_DAYS,
    RICH_LINE_MAX_BYTES, SEGMENT_ROTATE_BYTES,
};
pub use query::{
    list_history, list_history_at, parse_window_cutoff_ms, search_history, search_history_at,
    show_history, show_history_at, timeline_history, timeline_history_at, HistoryListOutput,
    HistoryQueryFilter, HistorySearchOutput, HistoryShowOutput, HistoryTimelineOutput,
};
pub use redact::{extract_headings_from_markdown, normalize_domain_pattern, sanitize_url};
pub use storage::{
    clear_history, compute_storage_footprint as storage_footprint, delete_by_domain, delete_by_ids,
    has_stored_history, history_config_path, history_dir, now_epoch_ms, prune_history_before,
    resolve_history_config, resolve_history_config_with_env, update_history_config, ClearOutcome,
    DeleteOutcome, HistoryConfigUpdate, PruneOutcome, HISTORY_DIR_NAME,
};

/// Internal persistence abstraction so `1.1` segmented JSONL can evolve or gain
/// derived indexes in `1.2+` without breaking callers or CLI contracts.
pub trait HistoryStore: Send + Sync {
    fn append(&self, record: &HistoryRecord, expected_generation: u64) -> Result<bool>;
    fn health(&self) -> Result<HistoryHealth>;
}

/// Default `1.1` size-bounded segmented JSONL implementation of [`HistoryStore`].
#[derive(Debug, Clone)]
pub struct SegmentedHistoryStore {
    state_dir: PathBuf,
    config: HistoryConfig,
}

impl SegmentedHistoryStore {
    pub fn new(state_dir: PathBuf, config: HistoryConfig) -> Self {
        Self { state_dir, config }
    }
}

impl HistoryStore for SegmentedHistoryStore {
    fn append(&self, record: &HistoryRecord, expected_generation: u64) -> Result<bool> {
        storage::append_record_bounded(&self.state_dir, record, expected_generation, &self.config)
    }

    fn health(&self) -> Result<HistoryHealth> {
        Ok(storage::resolve_history_config(&self.state_dir).health)
    }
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
    config: HistoryConfig,
    hmac_key: [u8; 32],
    generation: u64,
}

impl HistoryRecorder {
    /// Returns a zero-cost disabled recorder that never touches the filesystem.
    pub const fn disabled() -> Self {
        Self { inner: None }
    }

    /// Initializes an active recorder ONLY when authorized (`!is_authenticated && !no_history`)
    /// and effective mode is enabled (`metadata` or `rich`). Fails closed to `disabled()` on
    /// any invalid config, env error, or lock contention.
    pub fn open_authorized(
        state_dir: &Path,
        is_authenticated: bool,
        no_history: bool,
        surface: CallerSurface,
        client: Option<String>,
    ) -> Self {
        if is_authenticated || no_history {
            return Self::disabled();
        }
        let resolved = storage::resolve_history_config(state_dir);
        if let Some(warning) = resolved.warning.as_deref() {
            crate::log::warn!("{warning}");
        }
        if !resolved.mode.is_enabled() {
            return Self::disabled();
        }
        let Ok(Some((generation, hmac_key, cfg))) =
            storage::prepare_active_recorder_state(state_dir)
        else {
            storage::bump_dropped_records(state_dir);
            return Self::disabled();
        };
        Self {
            inner: Some(ActiveHistoryRecorder {
                state_dir: state_dir.to_path_buf(),
                surface,
                client,
                tag: resolved.active_tag,
                mode: resolved.mode,
                config: cfg,
                hmac_key,
                generation,
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    pub fn mode(&self) -> HistoryMode {
        self.inner.as_ref().map_or(HistoryMode::Off, |r| r.mode)
    }

    pub fn records_excerpts(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|r| r.config.effective_record_excerpts(r.mode))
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

    /// Best-effort bounded append of a fetch observation; returns the minted receipt ID if recorded.
    pub fn record_fetch(&self, obs: &FetchObservation) -> Option<String> {
        let active = self.inner.as_ref()?;
        let ts_ms = storage::now_epoch_ms();
        let ctx = active.build_ctx(ts_ms);
        let rec = redact::build_fetch_record(&ctx, obs)?;
        let id = rec.id.clone();
        active.commit(&rec).then_some(id)
    }

    /// Best-effort bounded append of a search observation; returns the minted receipt ID if recorded.
    pub fn record_search(&self, obs: &SearchObservation) -> Option<String> {
        let active = self.inner.as_ref()?;
        let ts_ms = storage::now_epoch_ms();
        let ctx = active.build_ctx(ts_ms);
        let rec = redact::build_search_record(&ctx, obs)?;
        let id = rec.id.clone();
        active.commit(&rec).then_some(id)
    }

    /// Best-effort bounded append of a crawl observation.
    pub fn record_crawl(&self, obs: &CrawlObservation) -> Option<String> {
        let active = self.inner.as_ref()?;
        let ts_ms = storage::now_epoch_ms();
        let ctx = active.build_ctx(ts_ms);
        let rec = redact::build_crawl_record(&ctx, obs)?;
        let id = rec.id.clone();
        active.commit(&rec).then_some(id)
    }

    /// Best-effort bounded append of a map observation.
    pub fn record_map(&self, obs: &MapObservation) -> Option<String> {
        let active = self.inner.as_ref()?;
        let ts_ms = storage::now_epoch_ms();
        let ctx = active.build_ctx(ts_ms);
        let rec = redact::build_map_record(&ctx, obs)?;
        let id = rec.id.clone();
        active.commit(&rec).then_some(id)
    }

    /// Best-effort bounded append of a direct `pleb evidence capture` pointer receipt.
    pub fn record_evidence_capture(&self, obs: &EvidenceCaptureObservation) -> Option<String> {
        let active = self.inner.as_ref()?;
        let ts_ms = storage::now_epoch_ms();
        let ctx = active.build_ctx(ts_ms);
        let rec = redact::build_evidence_record(&ctx, obs)?;
        let id = rec.id.clone();
        active.commit(&rec).then_some(id)
    }
}

impl ActiveHistoryRecorder {
    fn build_ctx(&self, ts_ms: u64) -> redact::RecordBuildContext<'_> {
        redact::RecordBuildContext {
            ts_ms,
            surface: self.surface,
            client: self.client.as_deref(),
            tag: self.tag.as_deref(),
            mode: self.mode,
            config: &self.config,
            hmac_key: &self.hmac_key,
        }
    }

    fn commit(&self, record: &HistoryRecord) -> bool {
        let store = SegmentedHistoryStore::new(self.state_dir.clone(), self.config.clone());
        match store.append(record, self.generation) {
            Ok(true) => true,
            Ok(false) => {
                // Either concurrent `clear` advanced generation or bounded lock timed out.
                if let Ok(health) = store.health() {
                    if health.generation == self.generation {
                        storage::bump_dropped_records(&self.state_dir);
                    }
                }
                false
            }
            Err(err) => {
                crate::log::debug!("history write skipped: {err}");
                storage::bump_dropped_records(&self.state_dir);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_recorder_never_reads_or_creates_history_dir() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-hist-auth", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::fs_private::ensure_private_dir(&dir).unwrap();
        let rec = HistoryRecorder::open_authorized(&dir, true, false, CallerSurface::Cli, None);
        assert!(!rec.is_enabled());
        assert!(!history_dir(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_to_end_recorder_list_search_show_timeline_and_export() {
        let dir = PathBuf::from(format!("/tmp/pleb-t-{}-hist-e2e", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::fs_private::ensure_private_dir(&dir).unwrap();
        update_history_config(
            &dir,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Rich),
                ..Default::default()
            },
        )
        .unwrap();

        let rec = HistoryRecorder::open_authorized(
            &dir,
            false,
            false,
            CallerSurface::Mcp,
            Some("claude-code".into()),
        );
        assert!(rec.is_enabled());

        let search_id = rec
            .record_search(&SearchObservation {
                query: "tokio cancellation safety".into(),
                requested_provider: "auto".into(),
                provider: Some("exa".into()),
                providers_used: vec!["exa".into()],
                ok: true,
                estimated_credits: 1,
                total_results: 1,
                results: vec![SearchResultReceipt {
                    rank: 1,
                    url: "https://docs.rs/tokio/latest/tokio/?v=1.40".into(),
                    query_redacted: false,
                    title: "tokio - Rust".into(),
                    published_date: None,
                    snippet: Some("Select macro cancellation safety guide.".into()),
                    extra_snippet_count: 0,
                    alternate_urls: vec![],
                }],
                ..Default::default()
            })
            .unwrap();

        let fetch_1 = rec
            .record_fetch(&FetchObservation {
                request_url: "https://docs.rs/tokio/latest/tokio/?v=1.40".into(),
                final_url: Some("https://docs.rs/tokio/latest/tokio/?v=1.40".into()),
                ok: true,
                status_code: Some(200),
                strategy: Some("cronet".into()),
                title: Some("tokio - Rust".into()),
                acquired_sha256: Some("a".repeat(64)),
                projected_text_sha256: Some("p1".into()),
                extractor_version: Some("pleb-extract-e7".into()),
                headings: vec!["Overview".into(), "Cancellation Safety".into()],
                parent_id: Some(search_id.clone()),
                ..Default::default()
            })
            .unwrap();

        let _fetch_2 = rec
            .record_fetch(&FetchObservation {
                request_url: "https://docs.rs/tokio/latest/tokio/?v=1.40".into(),
                final_url: Some("https://docs.rs/tokio/latest/tokio/?v=1.40".into()),
                ok: true,
                status_code: Some(200),
                strategy: Some("cronet".into()),
                title: Some("tokio - Rust".into()),
                acquired_sha256: Some("b".repeat(64)),
                projected_text_sha256: Some("p2".into()),
                extractor_version: Some("pleb-extract-e7".into()),
                ..Default::default()
            })
            .unwrap();

        let listed = list_history(&dir, &HistoryQueryFilter::default()).unwrap();
        assert_eq!(listed.records.len(), 3);

        let searched = search_history(
            &dir,
            r#""cancellation safety" tokio"#,
            &HistoryQueryFilter::default(),
        )
        .unwrap();
        assert_eq!(searched.records.len(), 2); // search hit + fetch_1 heading!

        let shown = show_history(&dir, &search_id).unwrap().unwrap();
        assert_eq!(shown.related.len(), 1);
        assert_eq!(shown.related[0].id, fetch_1);

        let tl = timeline_history(&dir, "https://docs.rs/tokio/latest/tokio/?v=1.40", 10).unwrap();
        assert!(tl.url_hmac_matched);
        assert_eq!(tl.entries.len(), 2);
        assert_eq!(tl.entries[0].transition, TransitionKind::Initial);
        assert_eq!(
            tl.entries[1].transition,
            TransitionKind::ProjectedTextChanged
        );

        let md = format_history_export_markdown(&listed.records);
        assert!(md.contains("# pleb Acquisition History Export"));
        assert!(md.contains("untrusted"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
