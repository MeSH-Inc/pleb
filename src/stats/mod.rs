//! Local, zero-telemetry usage ledger and `pleb stats` reporting engine (`docs/54`).
//!
//! Write-side accounting, journal/rollup persistence, and failure redaction live in lower-layer
//! `crate::usage` (Layer 5) so `fetch`, `crawl`, and `search` depend strictly downward.
//! This Layer-10 module owns reporting (`report`), disk-footprint scanning (`storage`), and
//! re-exports the `pleb::stats::*` surface.

pub use crate::usage::model;
pub mod report;
pub mod storage;

pub use crate::usage::model::{
    CrawlDayStats, DailyBucket, EffectiveStatsConfig, EvidenceDayStats, EvidenceOpKind, ExaVariant,
    ExtractDayStats, FailureEntry, FailureLogConfigSource, FailureLogMode, FailureOp,
    FetchDayStats, FetchOutcomeKind, FetchTierLatency, LatencyBuckets, MapDayStats, MonthlyLedger,
    ProviderCallOutcome, ProviderDayStats, SearchDayStats, SearchModeKind, SearchQueryStats,
    StatsConfig, StatsEvent, StrategyStats, SurgicalCounts, SurgicalFlags, TimingBucket,
    DEFAULT_FAILURE_LOG_LIMIT, MAX_FAILURE_LOG_ENTRIES,
};
pub use crate::usage::{
    record_event, record_event_at, record_extract_failure, record_failure_entry, record_stats_async,
};
pub(crate) use crate::usage::{record_failure_async, PendingFailure};
#[cfg(test)]
use crate::usage::{sanitize_failure_detail, sanitize_failure_target};
pub use report::{
    format_bytes, format_stats_config, format_stats_report, query_stats, query_stats_at,
    CrawlAndMapReport, DailySummaryRow, ExtractReport, FailureLogReport, FetchReport,
    ProviderReport, SearchReport, StatsQuery, StatsReport, StatsSection, StatsWindow,
    WindowSummary,
};
pub use storage::{
    clear_failure_log, reset_stats, resolve_stats_config, set_failure_log_mode, validate_month_arg,
    ResetOutcome, StorageFootprint, FAILURE_LOG_ENV,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::days_from_civil;
    use crate::evidence::tests::StateDirectory;
    use crate::fetch::{fetch_error_kind, FetchError};
    use crate::search::provider_error_kind;
    use crate::surface::CallerSurface;
    use crate::transport::{TransportError, TransportErrorKind};

    fn epoch(year: i64, month: u32, day: u32, hour: u64) -> u64 {
        days_from_civil(year, month, day) as u64 * 86_400 + hour * 3_600
    }

    #[test]
    fn journal_appends_compacts_across_months_and_queries_windows() {
        let scratch = StateDirectory::new();
        let dir = scratch.path().to_path_buf();
        // Nov 20, 2026
        record_event_at(
            &dir,
            StatsEvent::SearchProvider {
                provider: "tavily".into(),
                outcome: ProviderCallOutcome::Succeeded,
                error_kind: None,
                credits: 2,
                exa_variant: None,
                reported_cost_micro_usd: None,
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
                error_kind: None,
                credits: 1,
                exa_variant: Some(ExaVariant::Lite),
                reported_cost_micro_usd: None,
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
                error_kind: None,
                credits: 1,
                exa_variant: Some(ExaVariant::Auto),
                reported_cost_micro_usd: None,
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
        let pruned = reset_stats(&dir, Some("2026-12"), false).unwrap();
        assert!(!pruned.cleared_all);
        assert_eq!(pruned.months_removed, vec!["2026-11".to_string()]);
        assert!(!dir.join("stats/2026-11.json").exists());
        assert!(dir.join("stats/2026-12.json").is_file());

        // Full reset removes remaining history.
        let cleared = reset_stats(&dir, None, false).unwrap();
        assert!(cleared.cleared_all);
        assert_eq!(cleared.months_removed, vec!["2026-12".to_string()]);
        assert!(!dir.join("stats/2026-12.json").exists());
    }

    #[test]
    fn skips_malformed_journal_lines_and_handles_missing_state_dir() {
        let root = StateDirectory::new();
        let missing = root.path().join("missing");
        let empty =
            query_stats_at(&missing, &StatsQuery::default(), epoch(2026, 12, 16, 12)).unwrap();
        assert_eq!(empty.window.active_days, 0);
        // Must stay strictly read-only and never create missing state_dir.
        assert!(!missing.exists());

        let scratch = StateDirectory::new();
        let dir = scratch.path().to_path_buf();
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
    }

    #[test]
    fn concurrent_writers_and_compaction_preserve_all_events() {
        let scratch = StateDirectory::new();
        let dir = scratch.path().to_path_buf();
        let ts = epoch(2026, 12, 16, 12);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let d = dir.clone();
                std::thread::spawn(move || {
                    for _ in 0..40 {
                        crate::usage::storage::append_event_at(
                            &d,
                            StatsEvent::SearchProvider {
                                provider: "brave".into(),
                                outcome: ProviderCallOutcome::Succeeded,
                                error_kind: None,
                                credits: 1,
                                exa_variant: None,
                                reported_cost_micro_usd: None,
                                paced_ms: 0,
                                timing_ms: 100,
                            },
                            ts,
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let report = query_stats_at(&dir, &StatsQuery::default(), ts).unwrap();
        assert_eq!(report.search.as_ref().unwrap().total_credits, 320);
    }

    #[test]
    fn storage_footprint_clamps_sparse_files_to_allocated_blocks() {
        let scratch = StateDirectory::new();
        let dir = scratch.path().to_path_buf();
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

    #[test]
    fn classifies_typed_fetch_and_provider_errors_without_string_sniffing() {
        use crate::policy::BlockReason;

        assert_eq!(
            fetch_error_kind(&FetchError::CefUnavailable("missing".into())),
            "cef_unavailable"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::CdpUnavailable("no url".into())),
            "cdp_unavailable"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::HttpError {
                url: "https://example.org/a".into(),
                status: 401
            }),
            "http_401"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::HttpError {
                url: "https://example.org/a".into(),
                status: 403
            }),
            "http_403"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::HttpError {
                url: "https://example.org/a".into(),
                status: 404
            }),
            "http_404"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::HttpError {
                url: "https://example.org/a".into(),
                status: 429
            }),
            "rate_limited"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::HttpError {
                url: "https://example.org/a".into(),
                status: 418
            }),
            "http_4xx"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::HttpError {
                url: "https://example.org/a".into(),
                status: 502
            }),
            "http_5xx"
        );
        assert_eq!(
            fetch_error_kind(&FetchError::Blocked {
                url: "https://example.org".into(),
                status: 403,
                reason: BlockReason::EdgeWafBlock,
                detail: "blocked".into(),
            }),
            "edge_waf_block"
        );
        for (kind, expected) in [
            (TransportErrorKind::Timeout, "timeout"),
            (TransportErrorKind::LoadError, "load_error"),
            (TransportErrorKind::InvalidSelector, "invalid_selector"),
            (TransportErrorKind::ResponseTooLarge, "response_too_large"),
            (TransportErrorKind::Canceled, "canceled"),
            (TransportErrorKind::ProtocolMismatch, "protocol_mismatch"),
            (TransportErrorKind::RedirectBlocked, "redirect_blocked"),
            (
                TransportErrorKind::PublicCaptureDisallowed,
                "public_capture_disallowed",
            ),
            (TransportErrorKind::ChallengeBlocked, "challenge"),
            (TransportErrorKind::Network, "network"),
        ] {
            let err = FetchError::Transport(anyhow::Error::new(TransportError::new(kind, "msg")));
            assert_eq!(fetch_error_kind(&err), expected);
        }
        assert_eq!(
            fetch_error_kind(&FetchError::Transport(anyhow::anyhow!("opaque"))),
            "transport"
        );

        assert_eq!(provider_error_kind(Some(429)), "rate_limited");
        assert_eq!(provider_error_kind(Some(402)), "quota_exhausted");
        assert_eq!(provider_error_kind(Some(401)), "http_401");
        assert_eq!(provider_error_kind(Some(403)), "http_403");
        assert_eq!(provider_error_kind(Some(422)), "http_4xx");
        assert_eq!(provider_error_kind(Some(503)), "http_5xx");
        assert_eq!(provider_error_kind(None), "transport");
    }

    #[test]
    fn failure_redaction_strips_secrets_queries_fragments_and_paths_in_host_mode() {
        let secret_url = "https://alice:hunter2@example.org:8443/private/doc?api_key=xyz#section";
        assert_eq!(
            sanitize_failure_target(secret_url, FailureLogMode::On).as_deref(),
            Some("https://example.org:8443/private/doc")
        );
        assert_eq!(
            sanitize_failure_target(secret_url, FailureLogMode::Host).as_deref(),
            Some("https://example.org:8443")
        );
        assert_eq!(
            sanitize_failure_target(secret_url, FailureLogMode::Off),
            None
        );
        assert_eq!(
            sanitize_failure_target("not a url?secret=1", FailureLogMode::On).as_deref(),
            Some("redacted-origin")
        );

        let detail = "redirected to https://bob:pw@cdn.example.net/v1/item?token=secret123#frag\nand ws://user:pass@127.0.0.1:9222/devtools/page/abc?k=v failed";
        let scrubbed_on = sanitize_failure_detail(detail, FailureLogMode::On).unwrap();
        assert!(!scrubbed_on.contains("hunter2"));
        assert!(!scrubbed_on.contains("bob:pw"));
        assert!(!scrubbed_on.contains("secret123"));
        assert!(!scrubbed_on.contains("#frag"));
        assert!(!scrubbed_on.contains("user:pass"));
        assert!(!scrubbed_on.contains("/devtools/page/abc"));
        assert!(!scrubbed_on.contains('\n'));
        assert!(scrubbed_on.contains("https://cdn.example.net/v1/item"));
        assert!(scrubbed_on.contains("ws://127.0.0.1:9222"));

        let scrubbed_host = sanitize_failure_detail(detail, FailureLogMode::Host).unwrap();
        assert!(!scrubbed_host.contains("/v1/item"));
        assert!(scrubbed_host.contains("https://cdn.example.net"));
    }

    #[test]
    fn failure_ring_buffer_caps_prunes_resets_and_honors_config_persistence() {
        let scratch = StateDirectory::new();
        let dir = scratch.path().to_path_buf();
        let nov = epoch(2026, 11, 20, 10);
        let dec = epoch(2026, 12, 16, 10);

        // Seed 230 failures across Nov and Dec; ring buffer must cap at MAX_FAILURE_LOG_ENTRIES.
        for i in 0..230u64 {
            let ts = if i < 10 { nov + i } else { dec + i };
            record_failure_entry(
                &dir,
                FailureEntry {
                    ts,
                    surface: CallerSurface::Cli,
                    op: FailureOp::Fetch,
                    kind: "http_404".into(),
                    status: Some(404),
                    strategy: Some("cronet".into()),
                    escalated: false,
                    timing_ms: 42,
                    target: Some(format!("https://example.org/p/{i}")),
                    detail: Some(format!("entry-{i}")),
                },
            );
        }

        // Also seed one aggregate event and persisted config (`host` mode).
        record_event_at(
            &dir,
            StatsEvent::Fetch {
                surface: CallerSurface::Cli,
                ok: false,
                raw: false,
                staged: false,
                strategy: Some("cef".into()),
                cached: false,
                escalated: true,
                outcome: None,
                error_kind: Some("timeout".into()),
                raw_bytes: 0,
                output_bytes: 0,
                timing_ms: 5_000,
                surgical: SurgicalFlags::default(),
            },
            dec,
        );
        record_event_at(
            &dir,
            StatsEvent::Fetch {
                surface: CallerSurface::Cli,
                ok: true,
                raw: false,
                staged: false,
                strategy: Some("cef".into()),
                cached: false,
                escalated: true,
                outcome: Some(FetchOutcomeKind::Complete),
                error_kind: None,
                raw_bytes: 20_000,
                output_bytes: 4_000,
                timing_ms: 1_500,
                surgical: SurgicalFlags::default(),
            },
            dec + 10,
        );
        let cfg = set_failure_log_mode(&dir, FailureLogMode::Host).unwrap();
        assert_eq!(cfg.persisted_failure_log, FailureLogMode::Host);

        let report = query_stats_at(
            &dir,
            &StatsQuery {
                window: StatsWindow::All,
                include_failures: true,
                failure_limit: Some(10),
                ..StatsQuery::default()
            },
            dec + 3_600,
        )
        .unwrap();

        // Escalation rescue rate must account for failed escalations (1 ok / 2 escalated = 50%).
        let fetch = report.fetch.as_ref().unwrap();
        assert_eq!(fetch.stats.escalated, 2);
        assert_eq!(fetch.stats.escalated_succeeded, 1);
        assert_eq!(fetch.escalation_rescue_rate_pct, Some(50.0));
        assert_eq!(fetch.stats.strategies["cef"].count, 2);
        assert_eq!(fetch.stats.strategies["cef"].failed, 1);

        // Ring buffer trimmed to <= 200 and newest-first order preserved.
        let fl = report.failures.as_ref().unwrap();
        assert_eq!(fl.stored, MAX_FAILURE_LOG_ENTRIES);
        assert_eq!(fl.entries.len(), 10);
        assert_eq!(
            fl.entries[0].target.as_deref(),
            Some("https://example.org/p/229")
        );
        assert_eq!(
            fl.entries[9].target.as_deref(),
            Some("https://example.org/p/220")
        );

        // `reset --failures` clears only failures.jsonl while keeping rollups & config.json.
        let cleared_only = reset_stats(&dir, None, true).unwrap();
        assert!(cleared_only.failures_cleared);
        assert!(!cleared_only.cleared_all);
        assert!(dir.join("stats/config.json").is_file());
        assert_eq!(
            resolve_stats_config(&dir).persisted_failure_log,
            FailureLogMode::Host
        );
        let after_only = query_stats_at(
            &dir,
            &StatsQuery {
                window: StatsWindow::All,
                include_failures: true,
                ..StatsQuery::default()
            },
            dec + 3_600,
        )
        .unwrap();
        assert_eq!(after_only.fetch.as_ref().unwrap().stats.total, 2);
        assert_eq!(after_only.failures.as_ref().unwrap().stored, 0);

        // Re-seed one Nov + one Dec failure and verify `--before 2026-12` prunes Nov failure only.
        record_failure_entry(
            &dir,
            FailureEntry {
                ts: nov,
                surface: CallerSurface::Cli,
                op: FailureOp::Fetch,
                kind: "http_404".into(),
                status: Some(404),
                strategy: None,
                escalated: false,
                timing_ms: 10,
                target: Some("https://example.org/old".into()),
                detail: None,
            },
        );
        record_failure_entry(
            &dir,
            FailureEntry {
                ts: dec,
                surface: CallerSurface::Cli,
                op: FailureOp::Fetch,
                kind: "http_403".into(),
                status: Some(403),
                strategy: None,
                escalated: false,
                timing_ms: 10,
                target: Some("https://example.org/new".into()),
                detail: None,
            },
        );
        let pruned = reset_stats(&dir, Some("2026-12"), false).unwrap();
        assert_eq!(pruned.failures_pruned, 1);
        let after_prune = query_stats_at(
            &dir,
            &StatsQuery {
                window: StatsWindow::All,
                include_failures: true,
                ..StatsQuery::default()
            },
            dec + 3_600,
        )
        .unwrap();
        let kept = &after_prune.failures.as_ref().unwrap().entries;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].target.as_deref(), Some("https://example.org/new"));

        // Full reset preserves config.json while clearing rollups and failures.jsonl.
        let full = reset_stats(&dir, None, false).unwrap();
        assert!(full.cleared_all);
        assert!(full.failures_cleared);
        assert!(dir.join("stats/config.json").is_file());
    }

    #[test]
    fn daily_and_aggregate_credit_totals_saturate_identically() {
        let scratch = StateDirectory::new();
        let dir = scratch.path().to_path_buf();
        let now = epoch(2026, 12, 16, 12);
        for (provider, credits) in [("a", u64::MAX), ("b", 1)] {
            record_event_at(
                &dir,
                StatsEvent::SearchProvider {
                    provider: provider.into(),
                    outcome: ProviderCallOutcome::Succeeded,
                    credits,
                    error_kind: None,
                    exa_variant: None,
                    reported_cost_micro_usd: None,
                    paced_ms: 0,
                    timing_ms: 1,
                },
                now,
            );
        }
        let stats = query_stats_at(
            &dir,
            &StatsQuery {
                daily: true,
                ..Default::default()
            },
            now,
        )
        .unwrap();
        assert_eq!(stats.daily.unwrap()[0].search_credits, u64::MAX);
        assert_eq!(stats.search.unwrap().total_credits, u64::MAX);
    }

    #[test]
    fn exa_reported_cost_dollars_surfaces_in_json_human_and_mixed_windows() {
        let scratch = StateDirectory::new();
        let dir = scratch.path().to_path_buf();
        let now = epoch(2027, 1, 2, 12);
        // Single small reported request (< $0.01) displays 4 decimals in human output.
        record_event_at(
            &dir,
            StatsEvent::SearchProvider {
                provider: "exa".into(),
                outcome: ProviderCallOutcome::Succeeded,
                error_kind: None,
                credits: 1,
                exa_variant: Some(ExaVariant::Lite),
                reported_cost_micro_usd: Some(5_000),
                paced_ms: 0,
                timing_ms: 210,
            },
            now,
        );
        let report = query_stats_at(&dir, &StatsQuery::default(), now).unwrap();
        let exa = &report.search.as_ref().unwrap().providers["exa"];
        assert_eq!(exa.reported_usd, Some(0.005));
        assert_eq!(exa.estimated_usd, Some(0.01));
        assert_eq!(exa.usage.reported_cost_micro_usd, 5_000);
        assert_eq!(exa.usage.reported_cost_requests, 1);
        let human = format_stats_report(&report);
        assert!(human.contains("($0.0050 reported)"), "{human}");

        // Add a legacy unreported request: mixed window falls back to (~$...) while keeping reported_usd.
        record_event_at(
            &dir,
            StatsEvent::SearchProvider {
                provider: "exa".into(),
                outcome: ProviderCallOutcome::Succeeded,
                error_kind: None,
                credits: 1,
                exa_variant: Some(ExaVariant::Lite),
                reported_cost_micro_usd: None,
                paced_ms: 0,
                timing_ms: 220,
            },
            now + 60,
        );
        let mixed = query_stats_at(&dir, &StatsQuery::default(), now + 60).unwrap();
        let exa = &mixed.search.as_ref().unwrap().providers["exa"];
        assert_eq!(exa.reported_usd, Some(0.005));
        // $0.005 reported + $0.004 legacy lite = $0.009 -> round2 = $0.01
        assert_eq!(exa.estimated_usd, Some(0.01));
        let human_mixed = format_stats_report(&mixed);
        assert!(human_mixed.contains("(~$0.01)"), "{human_mixed}");
    }
}
