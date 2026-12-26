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

use crate::calendar::now_unix_secs;
use crate::fetch::{ContentOutcome, FetchError};
use crate::surface::CallerSurface;
use crate::transport::{transport_error_kind, TransportErrorKind};

pub use model::{
    CrawlDayStats, DailyBucket, EffectiveStatsConfig, EvidenceDayStats, EvidenceOpKind, ExaVariant,
    ExtractDayStats, FailureEntry, FailureLogConfigSource, FailureLogMode, FailureOp,
    FetchDayStats, FetchOutcomeKind, FetchTierLatency, LatencyBuckets, MapDayStats, MonthlyLedger,
    ProviderCallOutcome, ProviderDayStats, SearchDayStats, SearchModeKind, SearchQueryStats,
    StatsConfig, StatsEvent, StrategyStats, SurgicalCounts, SurgicalFlags, TimingBucket,
    DEFAULT_FAILURE_LOG_LIMIT, MAX_FAILURE_LOG_ENTRIES,
};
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

/// Best-effort append of one usage event to `<state_dir>/stats/journal.jsonl`.
/// Never panics and never returns an error to callers.
pub fn record_event(state_dir: &Path, event: StatsEvent) {
    record_event_at(state_dir, event, now_unix_secs());
}

/// Deterministic append at `epoch_secs` (used by tests and internal helpers).
pub fn record_event_at(state_dir: &Path, event: StatsEvent, epoch_secs: u64) {
    if let Err(err) = storage::append_event_at(state_dir, event, epoch_secs) {
        crate::log::debug!("usage ledger write skipped: {err}");
    }
}

/// Awaited off-thread stats event append preserving the caller-side timestamp.
/// Strictly skipped for authenticated sessions.
pub async fn record_stats_async(ctx: &crate::runtime::RuntimeContext, event: StatsEvent) {
    if ctx.is_authenticated() {
        return;
    }
    let state_dir = ctx.config.state_dir.clone();
    let ts = now_unix_secs();
    let _ = ctx
        .spawn_blocking_tracked(move || {
            record_event_at(&state_dir, event, ts);
        })
        .await;
}

/// Awaited off-thread failure log write preserving the caller-side timestamp.
/// Strictly skipped for authenticated sessions.
pub(crate) async fn record_failure_async(
    ctx: &crate::runtime::RuntimeContext,
    build: impl FnOnce(CallerSurface) -> PendingFailure,
) {
    if ctx.is_authenticated() {
        return;
    }
    let pending = build(ctx.config.caller_surface);
    let state_dir = ctx.config.state_dir.clone();
    let _ = ctx
        .spawn_blocking_tracked(move || pending.record(&state_dir))
        .await;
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
            401 => "http_401",
            403 => "http_403",
            404 => "http_404",
            429 => "rate_limited",
            400..=499 => "http_4xx",
            _ => "http_5xx",
        },
        FetchError::UnsupportedContentType { .. } => "unsupported_content",
        FetchError::ResponseTooLarge { .. } => "response_too_large",
        FetchError::DigestMismatch { .. } => "digest_mismatch",
        FetchError::CefUnavailable(_) => "cef_unavailable",
        FetchError::CdpUnavailable(_) => "cdp_unavailable",
        FetchError::InvalidInput(_) | FetchError::InvalidUrl(_) => "invalid_input",
        FetchError::Timeout { .. } => "timeout",
        FetchError::Transport(inner) => {
            transport_error_kind(inner).map_or("transport", TransportErrorKind::as_str)
        }
    }
}

/// Extracts a structured HTTP status code from `FetchError`, when present.
pub(crate) fn fetch_error_status(err: &FetchError) -> Option<u16> {
    match err {
        FetchError::Blocked { status, .. }
        | FetchError::Challenge { status, .. }
        | FetchError::HttpError { status, .. } => Some(*status),
        _ => None,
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

/// Classifies a search provider HTTP failure into a bounded, non-PII ledger error tag.
pub(crate) fn provider_error_kind(status: Option<u16>) -> &'static str {
    match status {
        Some(429) => "rate_limited",
        Some(402 | 432 | 433) => "quota_exhausted",
        Some(401) => "http_401",
        Some(403) => "http_403",
        Some(400..=499) => "http_4xx",
        Some(500..=599) => "http_5xx",
        Some(_) => "http_error",
        None => "transport",
    }
}

const MAX_FAILURE_TARGET_CHARS: usize = 240;
const MAX_FAILURE_DETAIL_CHARS: usize = 180;

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed = prefix.trim_end();
        format!("{trimmed}...")
    } else {
        prefix
    }
}

fn collapse_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Redacts a URL according to `mode`:
/// - `FailureLogMode::Off`: `None`
/// - `FailureLogMode::Host`: `scheme://host[:port]` (strips path, query, fragment, userinfo)
/// - `FailureLogMode::On`: `scheme://host[:port]/path` (strips query, fragment, userinfo)
pub(crate) fn sanitize_failure_target(raw: &str, mode: FailureLogMode) -> Option<String> {
    let sanitized = match mode {
        FailureLogMode::Off => return None,
        FailureLogMode::Host => match url::Url::parse(raw) {
            Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => {
                let origin = parsed.origin().ascii_serialization();
                if origin == "null" {
                    "redacted-origin".to_string()
                } else {
                    origin
                }
            }
            _ => "redacted-origin".to_string(),
        },
        FailureLogMode::On => crate::fetch::diagnostic_path(raw),
    };
    let clean = collapse_single_line(&sanitized);
    if clean.is_empty() {
        None
    } else {
        Some(truncate_chars(&clean, MAX_FAILURE_TARGET_CHARS))
    }
}

fn redact_url_token(token: &str, mode: FailureLogMode) -> String {
    let start_trim = token
        .find(|c: char| !matches!(c, '(' | '[' | '{' | '\'' | '"' | '<'))
        .unwrap_or(token.len());
    let end_trim = token
        .rfind(|c: char| !matches!(c, ')' | ']' | '}' | ',' | ';' | '\'' | '"' | '>' | '.'))
        .map(|i| i + token[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(start_trim);
    if start_trim >= end_trim {
        return token.to_string();
    }
    let prefix = &token[..start_trim];
    let core = &token[start_trim..end_trim];
    let suffix = &token[end_trim..];
    if !core.contains("://") {
        return token.to_string();
    }
    let replaced = match url::Url::parse(core) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => {
            sanitize_failure_target(core, mode).unwrap_or_else(|| "redacted-origin".to_string())
        }
        Ok(parsed) => match parsed.host_str() {
            Some(host) => match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            },
            None => format!("{}://redacted", parsed.scheme()),
        },
        Err(_) => "redacted-url".to_string(),
    };
    format!("{prefix}{replaced}{suffix}")
}

/// Collapses whitespace, scrubs embedded URLs/credentials/query strings, and bounds length.
pub(crate) fn sanitize_failure_detail(raw: &str, mode: FailureLogMode) -> Option<String> {
    if mode == FailureLogMode::Off {
        return None;
    }
    let single = collapse_single_line(raw);
    if single.is_empty() {
        return None;
    }
    let scrubbed = if single.contains("://") {
        single
            .split(' ')
            .map(|tok| {
                if tok.contains("://") {
                    redact_url_token(tok, mode)
                } else {
                    tok.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        single
    };
    let trimmed = scrubbed.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_chars(trimmed, MAX_FAILURE_DETAIL_CHARS))
    }
}

fn fetch_error_target_url<'a>(err: &'a FetchError, requested: Option<&'a str>) -> Option<&'a str> {
    match err {
        FetchError::RobotsDisallowed { url, .. }
        | FetchError::Blocked { url, .. }
        | FetchError::Challenge { url, .. }
        | FetchError::HttpError { url, .. }
        | FetchError::UnsupportedContentType { url, .. }
        | FetchError::Timeout { url, .. }
        | FetchError::ResponseTooLarge { url, .. } => Some(url.as_str()),
        FetchError::InvalidUrl(_) => None,
        _ => requested,
    }
}

/// Deterministic append of one failure record (used by unit tests and internal helpers).
pub fn record_failure_entry(state_dir: &Path, entry: FailureEntry) {
    if let Err(err) = storage::append_failure_entry(state_dir, &entry) {
        crate::log::debug!("failure log write skipped: {err}");
    }
}

fn record_failure_if_enabled_at(
    state_dir: &Path,
    surface: CallerSurface,
    op: FailureOp,
    ts: u64,
    build: impl FnOnce(FailureLogMode) -> FailureEntry,
) {
    let cfg = storage::resolve_stats_config(state_dir);
    if cfg.failure_log == FailureLogMode::Off {
        return;
    }
    let mut entry = build(cfg.failure_log);
    entry.ts = ts;
    entry.surface = surface;
    entry.op = op;
    record_failure_entry(state_dir, entry);
}

/// Owned snapshot of a failure captured on an async caller before offloading
/// config inspection, redaction, locking, and journal writes to `spawn_blocking`.
pub(crate) struct PendingFailure {
    ts: u64,
    surface: CallerSurface,
    op: FailureOp,
    kind: String,
    status: Option<u16>,
    strategy: Option<String>,
    escalated: bool,
    timing_ms: u64,
    raw_target: Option<String>,
    raw_detail: Option<String>,
    detail_is_presanitized: bool,
}

impl PendingFailure {
    pub(crate) fn from_fetch_error(
        surface: CallerSurface,
        err: &FetchError,
        requested_url: Option<&str>,
        strategy: Option<&str>,
        escalated: bool,
        timing_ms: u64,
    ) -> Self {
        let (raw_detail, detail_is_presanitized) = match err {
            FetchError::Blocked { detail, .. } => (Some(detail.clone()), false),
            FetchError::Challenge { reason, .. } => (Some(reason.clone()), false),
            FetchError::HttpError { .. } | FetchError::RobotsDisallowed { .. } => (None, true),
            FetchError::UnsupportedContentType {
                content_type,
                reason,
                ..
            } => {
                let raw = match content_type.as_deref() {
                    Some(ct) => format!("{ct} ({reason})"),
                    None => reason.to_string(),
                };
                (Some(raw), false)
            }
            FetchError::ResponseTooLarge { limit_bytes, .. } => {
                (Some(format!("exceeded {limit_bytes} byte limit")), true)
            }
            FetchError::DigestMismatch { .. } => {
                (Some("representation SHA-256 mismatch".to_string()), true)
            }
            FetchError::CefUnavailable(msg) | FetchError::CdpUnavailable(msg) => {
                (Some(msg.clone()), false)
            }
            FetchError::InvalidUrl(_) => (Some("invalid URL".to_string()), true),
            FetchError::InvalidInput(msg) => (Some(msg.clone()), false),
            FetchError::Timeout { detail, .. } => (Some(detail.clone()), false),
            FetchError::Transport(inner) => (Some(inner.to_string()), false),
        };
        Self {
            ts: now_unix_secs(),
            surface,
            op: FailureOp::Fetch,
            kind: fetch_error_kind(err).to_string(),
            status: fetch_error_status(err),
            strategy: strategy.map(str::to_string),
            escalated,
            timing_ms,
            raw_target: fetch_error_target_url(err, requested_url).map(str::to_string),
            raw_detail,
            detail_is_presanitized,
        }
    }

    pub(crate) fn from_search_failure(
        surface: CallerSurface,
        provider: &str,
        status: Option<u16>,
        timing_ms: u64,
    ) -> Self {
        let detail = match status {
            Some(429) => Some("HTTP 429 rate limited".to_string()),
            Some(402 | 432 | 433) => {
                Some(format!("HTTP {} quota exhausted", status.unwrap_or(402)))
            }
            Some(code) => Some(format!("HTTP {code} provider error")),
            None => Some("provider transport error".to_string()),
        };
        Self {
            ts: now_unix_secs(),
            surface,
            op: FailureOp::Search,
            kind: provider_error_kind(status).to_string(),
            status,
            strategy: Some(provider.to_string()),
            escalated: false,
            timing_ms,
            raw_target: Some(format!("provider:{provider}")),
            raw_detail: detail,
            detail_is_presanitized: true,
        }
    }

    pub(crate) fn from_extract_failure(
        surface: CallerSurface,
        kind: &str,
        url: Option<&str>,
        detail: &str,
        timing_ms: u64,
    ) -> Self {
        Self {
            ts: now_unix_secs(),
            surface,
            op: FailureOp::Extract,
            kind: kind.to_string(),
            status: None,
            strategy: None,
            escalated: false,
            timing_ms,
            raw_target: url.map(str::to_string),
            raw_detail: Some(detail.to_string()),
            detail_is_presanitized: false,
        }
    }

    pub(crate) fn from_traversal_failure(
        surface: CallerSurface,
        op: FailureOp,
        start_url: &str,
        kind: &str,
        err: &anyhow::Error,
        timing_ms: u64,
    ) -> Self {
        Self {
            ts: now_unix_secs(),
            surface,
            op,
            kind: kind.to_string(),
            status: None,
            strategy: None,
            escalated: false,
            timing_ms,
            raw_target: Some(start_url.to_string()),
            raw_detail: Some(err.to_string()),
            detail_is_presanitized: false,
        }
    }

    pub(crate) fn record(self, state_dir: &Path) {
        let op = self.op;
        let surface = self.surface;
        let ts = self.ts;
        record_failure_if_enabled_at(state_dir, surface, op, ts, |mode| {
            let target = match op {
                FailureOp::Search => self.raw_target,
                _ => self
                    .raw_target
                    .as_deref()
                    .and_then(|raw| sanitize_failure_target(raw, mode)),
            };
            let detail = if self.detail_is_presanitized {
                self.raw_detail
            } else {
                self.raw_detail
                    .as_deref()
                    .and_then(|raw| sanitize_failure_detail(raw, mode))
            };
            FailureEntry {
                ts: 0,
                surface,
                op,
                kind: self.kind,
                status: self.status,
                strategy: self.strategy,
                escalated: self.escalated,
                timing_ms: self.timing_ms,
                target,
                detail,
            }
        });
    }
}

/// Best-effort redacted offline extract failure log write (never logs local filesystem paths).
pub fn record_extract_failure(
    state_dir: &Path,
    surface: CallerSurface,
    kind: &str,
    url: Option<&str>,
    detail: &str,
    timing_ms: u64,
) {
    PendingFailure::from_extract_failure(surface, kind, url, detail, timing_ms).record(state_dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::days_from_civil;
    use crate::surface::CallerSurface;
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
                error_kind: None,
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
                error_kind: None,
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
                error_kind: None,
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
                                error_kind: None,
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

    #[test]
    fn classifies_typed_fetch_and_provider_errors_without_string_sniffing() {
        use crate::policy::BlockReason;
        use crate::transport::TransportError;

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
        let dir = temp_state_dir("failures");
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
