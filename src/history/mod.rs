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
pub use redact::{normalize_domain_pattern, sanitize_url};
pub use storage::{
    capture_history_ticket, clear_history, compute_storage_footprint as storage_footprint,
    delete_by_domain, delete_by_ids, has_stored_history, history_config_path, history_dir,
    now_epoch_ms, prune_history, prune_history_before, resolve_history_config,
    resolve_history_config_with_env, update_history_config, ClearOutcome, DeleteOutcome,
    HistoryConfigUpdate, HistoryTicket, PruneOutcome, HISTORY_DIR_NAME,
};

/// Invalid caller input. Filesystem and persisted-data failures remain operational errors.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InvalidHistoryInput(String);

fn invalid_input(message: impl ToString) -> anyhow::Error {
    InvalidHistoryInput(message.to_string()).into()
}

/// Authorization-gated, disabled-by-default recorder handle.
///
/// Constructed only when history is explicitly enabled AND the invocation is
/// neither authenticated (`--storage-state` / `--cookie-header`) nor opted out
/// (`--no-history`). Hot-path appends open, lock, read config/meta/key, build,
/// and append in a single locked operation.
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
    expected_generation: Option<u64>,
}

impl HistoryRecorder {
    /// Returns a zero-cost disabled recorder that never touches the filesystem.
    pub const fn disabled() -> Self {
        Self { inner: None }
    }

    /// Constructs a recorder handle directly from a pre-acquisition [`HistoryTicket`]
    /// without re-reading `config.json` or `meta.json` before entering the single locked write.
    pub fn from_ticket(
        state_dir: &Path,
        surface: CallerSurface,
        client: Option<String>,
        ticket: HistoryTicket,
    ) -> Self {
        if !ticket.is_enabled() {
            return Self::disabled();
        }
        Self {
            inner: Some(ActiveHistoryRecorder {
                state_dir: state_dir.to_path_buf(),
                surface,
                client,
                tag: ticket.active_tag,
                mode: ticket.mode,
                expected_generation: ticket.expected_generation,
            }),
        }
    }

    /// Initializes an active recorder handle ONLY when authorized (`!is_authenticated && !no_history`)
    /// and effective mode is enabled (`metadata` or `rich`). Performs only a read-only config probe;
    /// actual directory/lock/meta/key work happens once inside the single locked append.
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
        let ticket = storage::capture_history_ticket(state_dir);
        Self::from_ticket(state_dir, surface, client, ticket)
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Best-effort bounded append of a fetch observation; returns the minted receipt ID if recorded.
    pub fn record_fetch(&self, obs: &FetchObservation) -> Option<String> {
        self.record(|ctx| redact::build_fetch_record(ctx, obs))
    }

    /// Best-effort bounded append of a search observation; returns the minted receipt ID if recorded.
    pub fn record_search(&self, obs: &SearchObservation) -> Option<String> {
        self.record(|ctx| redact::build_search_record(ctx, obs))
    }

    /// Best-effort bounded append of a crawl observation.
    pub fn record_crawl(&self, obs: &CrawlObservation) -> Option<String> {
        self.record(|ctx| redact::build_crawl_record(ctx, obs))
    }

    /// Best-effort bounded append of a map observation.
    pub fn record_map(&self, obs: &MapObservation) -> Option<String> {
        self.record(|ctx| redact::build_map_record(ctx, obs))
    }

    /// Best-effort bounded append of a direct `pleb evidence capture` pointer receipt.
    pub fn record_evidence_capture(&self, obs: &EvidenceCaptureObservation) -> Option<String> {
        self.record(|ctx| redact::build_evidence_record(ctx, obs))
    }

    fn record<F>(&self, build: F) -> Option<String>
    where
        F: FnOnce(&redact::RecordBuildContext<'_>) -> Option<HistoryRecord>,
    {
        let active = self.inner.as_ref()?;
        match storage::record_with_lock(
            &active.state_dir,
            active.expected_generation,
            |config, hmac_key, ts_ms| {
                let ctx = redact::RecordBuildContext {
                    ts_ms,
                    surface: active.surface,
                    client: active.client.as_deref(),
                    tag: active.tag.as_deref(),
                    mode: active.mode,
                    config,
                    hmac_key,
                };
                build(&ctx)
            },
        ) {
            storage::RecordAttempt::Recorded(id) => Some(id),
            storage::RecordAttempt::Skipped
            | storage::RecordAttempt::Dropped
            | storage::RecordAttempt::StaleGeneration => None,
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
