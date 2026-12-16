//! Local, zero-telemetry usage ledger and `pleb stats` engine (`docs/54`).
//!
//! Hot-path writes append one compact JSONL line under a shared file lock (`LOCK_SH`) to
//! `<state_dir>/stats/journal.jsonl` and never fail the calling operation. Compaction folds the
//! journal into monthly daily-rollup files `<state_dir>/stats/YYYY-MM.json`, keeping reads
//! `O(days in window)` and sub-millisecond with zero external database dependencies.

pub mod model;
pub mod report;
pub mod storage;

use std::path::Path;

use crate::context::RuntimeContext;
use crate::fetch::{ContentOutcome, FetchError};
use crate::transport::{transport_error_kind, TransportErrorKind};

pub use model::{
    CrawlDayStats, DailyBucket, EvidenceDayStats, EvidenceOpKind, ExaVariant, ExtractDayStats,
    FetchDayStats, FetchOutcomeKind, FetchTierLatency, LatencyBuckets, MapDayStats, MonthlyLedger,
    ProviderCallOutcome, ProviderDayStats, SearchDayStats, SearchModeKind, SearchQueryStats,
    StatsEvent, StrategyStats, SurgicalCounts, SurgicalFlags, TimingBucket,
};
pub use report::{
    format_bytes, format_stats_report, query_stats, query_stats_at, CrawlAndMapReport,
    DailySummaryRow, ExtractReport, FetchReport, ProviderReport, SearchReport, StatsQuery,
    StatsReport, StatsSection, StatsWindow, WindowSummary,
};
pub use storage::{reset_stats, validate_month_arg, ResetOutcome, StorageFootprint};

/// Best-effort append of one usage event to `<state_dir>/stats/journal.jsonl`.
/// Never panics and never returns an error to callers.
pub fn record_event(state_dir: &Path, event: StatsEvent) {
    record_event_at(state_dir, event, storage::now_epoch_secs());
}

/// Best-effort append using a `RuntimeContext`; skips recording for authenticated sessions
/// so `--storage-state` / `--cookie-header` runs never touch `<state_dir>`.
pub fn record_for_context(ctx: &RuntimeContext, event: StatsEvent) {
    if ctx.is_authenticated() {
        return;
    }
    record_event(&ctx.config.state_dir, event);
}

/// Deterministic append at `epoch_secs` (used by tests and internal helpers).
pub fn record_event_at(state_dir: &Path, event: StatsEvent, epoch_secs: u64) {
    if let Err(err) = storage::append_event_at(state_dir, event, epoch_secs) {
        crate::log::debug!("usage ledger write skipped: {err}");
    }
}

/// Maps `ContentOutcome` to its ledger enum.
pub(crate) fn content_outcome_kind(outcome: ContentOutcome) -> FetchOutcomeKind {
    match outcome {
        ContentOutcome::Complete => FetchOutcomeKind::Complete,
        ContentOutcome::IncompleteShell => FetchOutcomeKind::IncompleteShell,
        ContentOutcome::ImageOnlyDocument => FetchOutcomeKind::ImageOnlyDocument,
    }
}

/// Classifies a `FetchError` into a bounded, non-PII ledger error tag using typed variants only.
pub(crate) fn fetch_error_kind(err: &FetchError) -> &'static str {
    match err {
        FetchError::Blocked { reason, .. } => reason.as_str(),
        FetchError::Challenge { block_reason, .. } => block_reason.as_str(),
        FetchError::RobotsDisallowed { .. } => "robots_disallowed",
        FetchError::HttpError { status, .. } => match *status {
            429 => "rate_limited",
            400..=499 => "http_4xx",
            _ => "http_5xx",
        },
        FetchError::UnsupportedContentType { .. } => "unsupported_content",
        FetchError::ResponseTooLarge { .. } => "response_too_large",
        FetchError::DigestMismatch { .. } => "digest_mismatch",
        FetchError::CefUnavailable(_) | FetchError::CdpUnavailable(_) => "renderer_unavailable",
        FetchError::InvalidInput(_) | FetchError::InvalidUrl(_) => "invalid_input",
        FetchError::Timeout { .. } => "timeout",
        FetchError::Transport(inner) => match transport_error_kind(inner) {
            Some(TransportErrorKind::Timeout) => "timeout",
            Some(TransportErrorKind::ResponseTooLarge) => "response_too_large",
            _ => "transport",
        },
    }
}

/// Classifies an HTTP status failure from a search provider into a ledger outcome.
pub(crate) fn provider_failure_outcome(status: Option<u16>) -> ProviderCallOutcome {
    match status {
        Some(429) => ProviderCallOutcome::RateLimited,
        Some(402 | 432 | 433) => ProviderCallOutcome::QuotaExhausted,
        _ => ProviderCallOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::CallerSurface;
    use crate::search::state::days_from_civil;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_state_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!(
            "/tmp/pleb-t-{}-stats-{tag}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        dir
    }

    fn epoch(year: i64, month: u32, day: u32, hour: u64) -> u64 {
        days_from_civil(year, month, day) as u64 * 86_400 + hour * 3_600
    }

    #[test]
    fn journal_appends_compacts_across_months_and_queries_windows() {
        let dir = temp_state_dir("months");
        // Nov 20, 2026
        record_event_at(
            &dir,
            StatsEvent::SearchProvider {
                provider: "tavily".into(),
                outcome: ProviderCallOutcome::Succeeded,
                credits: 2,
                exa_variant: None,
                paced_ms: 0,
                timing_ms: 420,
            },
            epoch(2026, 11, 20, 12),
        );
        // Dec 15, 2026
        record_event_at(
            &dir,
            StatsEvent::SearchProvider {
                provider: "exa".into(),
                outcome: ProviderCallOutcome::Succeeded,
                credits: 1,
                exa_variant: Some(ExaVariant::Lite),
                paced_ms: 0,
                timing_ms: 310,
            },
            epoch(2026, 12, 15, 10),
        );
        record_event_at(
            &dir,
            StatsEvent::SearchProvider {
                provider: "exa".into(),
                outcome: ProviderCallOutcome::Succeeded,
                credits: 1,
                exa_variant: Some(ExaVariant::Auto),
                paced_ms: 0,
                timing_ms: 1_250,
            },
            epoch(2026, 12, 16, 8),
        );
        record_event_at(
            &dir,
            StatsEvent::Fetch {
                surface: CallerSurface::Mcp,
                ok: true,
                raw: false,
                staged: false,
                strategy: Some("cronet".into()),
                cached: true,
                escalated: false,
                outcome: Some(FetchOutcomeKind::Complete),
                error_kind: None,
                raw_bytes: 100_000,
                output_bytes: 20_000,
                timing_ms: 15,
                surgical: SurgicalFlags {
                    focus: true,
                    ..SurgicalFlags::default()
                },
            },
            epoch(2026, 12, 16, 9),
        );

        let now = epoch(2026, 12, 16, 18);
        // 30d window spans Nov 17..Dec 16 -> includes both Nov 20 and Dec 15-16.
        let r30 = query_stats_at(
            &dir,
            &StatsQuery {
                window: StatsWindow::Days(30),
                daily: true,
                ..StatsQuery::default()
            },
            now,
        )
        .unwrap();
        assert_eq!(r30.window.start_date, "2026-11-17");
        assert_eq!(r30.window.end_date, "2026-12-16");
        assert_eq!(r30.window.active_days, 3);
        assert_eq!(r30.window.ledger_since.as_deref(), Some("2026-11-20"));
        assert_eq!(r30.window.burn_span_days, 27); // Nov 20..Dec 16 inclusive

        let search = r30.search.as_ref().unwrap();
        assert_eq!(search.total_credits, 4);
        let exa = &search.providers["exa"];
        assert_eq!(exa.usage.exa_lite_requests, 1);
        assert_eq!(exa.usage.exa_auto_requests, 1);
        // 1 lite ($0.004) + 1 auto ($0.007) = $0.011 -> round2 = $0.01
        assert_eq!(exa.estimated_usd, Some(0.01));

        let fetch = r30.fetch.as_ref().unwrap();
        assert_eq!(fetch.stats.total, 1);
        assert_eq!(fetch.stats.mcp, 1);
        assert_eq!(fetch.stats.cache_hits, 1);
        assert_eq!(fetch.estimated_tokens_saved, 20_000);
        assert_eq!(fetch.compression_ratio, Some(5.0));
        assert_eq!(fetch.stats.surgical.focus, 1);

        // Journal should be compacted into 2026-11.json and 2026-12.json and removed.
        assert!(!dir.join("stats/journal.jsonl").exists());
        assert!(dir.join("stats/2026-11.json").is_file());
        assert!(dir.join("stats/2026-12.json").is_file());

        // Exact month query isolates November only.
        let nov = query_stats_at(
            &dir,
            &StatsQuery {
                window: StatsWindow::parse_month("2026-11").unwrap(),
                ..StatsQuery::default()
            },
            now,
        )
        .unwrap();
        assert_eq!(nov.search.as_ref().unwrap().total_credits, 2);
        assert_eq!(nov.fetch.as_ref().unwrap().stats.total, 0);

        // Prune before 2026-12 removes 2026-11.json while preserving 2026-12.json.
        let pruned = reset_stats(&dir, Some("2026-12")).unwrap();
        assert!(!pruned.cleared_all);
        assert_eq!(pruned.months_removed, vec!["2026-11".to_string()]);
        assert!(!dir.join("stats/2026-11.json").exists());
        assert!(dir.join("stats/2026-12.json").is_file());

        // Full reset removes remaining history.
        let cleared = reset_stats(&dir, None).unwrap();
        assert!(cleared.cleared_all);
        assert_eq!(cleared.months_removed, vec!["2026-12".to_string()]);
        assert!(!dir.join("stats/2026-12.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_malformed_journal_lines_and_handles_missing_state_dir() {
        let missing = PathBuf::from(format!(
            "/tmp/pleb-t-{}-stats-missing-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let empty =
            query_stats_at(&missing, &StatsQuery::default(), epoch(2026, 12, 16, 12)).unwrap();
        assert_eq!(empty.window.active_days, 0);
        // Must stay strictly read-only and never create missing state_dir.
        assert!(!missing.exists());

        let dir = temp_state_dir("malformed");
        record_event_at(
            &dir,
            StatsEvent::Evidence {
                surface: CallerSurface::Cli,
                op: EvidenceOpKind::Capture,
                ok: true,
            },
            epoch(2026, 12, 16, 10),
        );
        // Append a torn/corrupted line simulating sudden power loss.
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("stats/journal.jsonl"))
            .unwrap();
        writeln!(f, "{{\"ts\": 123, \"e\": BROKEN").unwrap();
        drop(f);

        let report = query_stats_at(&dir, &StatsQuery::default(), epoch(2026, 12, 16, 12)).unwrap();
        assert_eq!(report.evidence.as_ref().unwrap().captures, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writers_and_compaction_preserve_all_events() {
        let dir = temp_state_dir("concurrent");
        let ts = epoch(2026, 12, 16, 12);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let d = dir.clone();
                std::thread::spawn(move || {
                    for _ in 0..40 {
                        record_event_at(
                            &d,
                            StatsEvent::SearchProvider {
                                provider: "brave".into(),
                                outcome: ProviderCallOutcome::Succeeded,
                                credits: 1,
                                exa_variant: None,
                                paced_ms: 0,
                                timing_ms: 100,
                            },
                            ts,
                        );
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let report = query_stats_at(&dir, &StatsQuery::default(), ts).unwrap();
        assert_eq!(report.search.as_ref().unwrap().total_credits, 320);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn storage_footprint_clamps_sparse_files_to_allocated_blocks() {
        let dir = temp_state_dir("sparse");
        let cef_dir = dir.join("cef-cache");
        std::fs::create_dir_all(&cef_dir).unwrap();
        let sparse = cef_dir.join("sparse.bin");
        let f = std::fs::File::create(&sparse).unwrap();
        // 1 GiB logical hole with zero written blocks.
        f.set_len(1024 * 1024 * 1024).unwrap();
        drop(f);

        let footprint = storage::compute_storage_footprint(&dir);
        assert!(
            footprint.cef_cache_bytes < 1024 * 1024,
            "sparse 1 GiB hole should report allocated blocks, got {} bytes",
            footprint.cef_cache_bytes
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_since_and_month_windows() {
        assert_eq!(
            StatsWindow::parse_since("today").unwrap(),
            StatsWindow::Days(1)
        );
        assert_eq!(
            StatsWindow::parse_since("7d").unwrap(),
            StatsWindow::Days(7)
        );
        assert_eq!(
            StatsWindow::parse_since("30D").unwrap(),
            StatsWindow::Days(30)
        );
        assert_eq!(
            StatsWindow::parse_since("month").unwrap(),
            StatsWindow::CurrentMonth
        );
        assert_eq!(StatsWindow::parse_since("all").unwrap(), StatsWindow::All);
        assert!(StatsWindow::parse_since("2026-12").is_ok());
        assert!(StatsWindow::parse_since("2026-12-01").is_ok());
        assert!(StatsWindow::parse_since("0d").is_err());
        assert!(StatsWindow::parse_since("2026-02-30").is_err());
        assert!(StatsWindow::parse_month("2026-13").is_err());
        assert_eq!(
            StatsWindow::parse_month("2026-12").unwrap(),
            StatsWindow::Month(2026, 12)
        );
    }
}
