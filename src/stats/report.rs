//! Query parsing, report aggregation, derived metrics, and human/JSON rendering for `pleb stats`.

use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

use crate::calendar::{civil_from_days, days_from_civil, now_unix_secs};
use crate::search::{self, BudgetStatus};

use super::model::{
    CrawlDayStats, DailyBucket, EffectiveStatsConfig, EvidenceDayStats, ExtractDayStats,
    FailureEntry, FailureLogConfigSource, FailureLogMode, FetchDayStats, MapDayStats,
    ProviderDayStats, SearchQueryStats, DEFAULT_FAILURE_LOG_LIMIT,
};
use super::storage::{
    compute_storage_footprint, format_utc_date, format_utc_month, last_day_of_month, load_days,
    load_failures, parse_date_key, parse_month_key, resolve_stats_config, utc_day_number,
    StorageFootprint, FAILURE_LOG_ENV,
};

/// Section selector for `pleb stats --section`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatsSection {
    #[default]
    All,
    Search,
    Fetch,
    Crawl,
    Evidence,
    Storage,
    Failures,
}

/// Time window requested by `pleb stats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatsWindow {
    Days(u32),
    CurrentMonth,
    All,
    Month(i64, u32),
    SinceDate(i64),
}

impl Default for StatsWindow {
    fn default() -> Self {
        Self::Days(30)
    }
}

impl StatsWindow {
    /// Parses `--since` (`today`, `7d`, `30d`, `90d`, `<N>d`, `month`, `all`, `YYYY-MM`, `YYYY-MM-DD`).
    pub fn parse_since(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "today" | "1d" => return Ok(Self::Days(1)),
            "month" | "mtd" => return Ok(Self::CurrentMonth),
            "all" => return Ok(Self::All),
            _ => {}
        }
        if let Some(days_str) = lower.strip_suffix('d') {
            if let Ok(days) = days_str.parse::<u32>() {
                if (1..=3_650).contains(&days) {
                    return Ok(Self::Days(days));
                }
                bail!("invalid --since '{raw}': day window must be between 1d and 3650d");
            }
        }
        if let Some(day_num) = parse_date_key(trimmed) {
            return Ok(Self::SinceDate(day_num));
        }
        if let Some((y, m)) = parse_month_key(trimmed) {
            return Ok(Self::SinceDate(days_from_civil(y, m, 1)));
        }
        bail!(
            "invalid --since '{raw}'; expected today, <N>d (e.g. 7d, 30d, 90d), month, all, YYYY-MM, or YYYY-MM-DD"
        );
    }

    /// Parses `--month YYYY-MM`.
    pub fn parse_month(raw: &str) -> Result<Self> {
        let Some((y, m)) = parse_month_key(raw) else {
            bail!("invalid --month '{raw}'; expected YYYY-MM (e.g. 2026-12)");
        };
        Ok(Self::Month(y, m))
    }

    fn resolve(&self, today_day: i64) -> (String, Option<i64>, i64) {
        match *self {
            Self::Days(1) => ("today".to_string(), Some(today_day), today_day),
            Self::Days(n) => (
                format!("{n}d"),
                Some(today_day - i64::from(n - 1)),
                today_day,
            ),
            Self::CurrentMonth => {
                let (y, m, _) = civil_from_days(today_day);
                (
                    format_utc_month(y, m),
                    Some(days_from_civil(y, m, 1)),
                    today_day,
                )
            }
            Self::All => ("all".to_string(), None, today_day),
            Self::Month(y, m) => (
                format_utc_month(y, m),
                Some(days_from_civil(y, m, 1)),
                last_day_of_month(y, m),
            ),
            Self::SinceDate(start) => (
                format!("since {}", format_utc_date(start)),
                Some(start),
                today_day,
            ),
        }
    }
}

/// Query parameters for [`query_stats`].
#[derive(Debug, Clone, Default)]
pub struct StatsQuery {
    pub window: StatsWindow,
    pub daily: bool,
    pub section: StatsSection,
    pub provider: Option<String>,
    pub include_failures: bool,
    pub failure_limit: Option<usize>,
}

/// Window metadata included in every report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowSummary {
    pub label: String,
    pub start_date: String,
    pub end_date: String,
    pub calendar_days: u64,
    pub active_days: u64,
    pub burn_span_days: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_since: Option<String>,
}

/// Per-provider row combining ledger consumption with live budget & burn rate.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderReport {
    pub configured: bool,
    #[serde(flatten)]
    pub usage: ProviderDayStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_timing_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_per_day: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_days_remaining: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetStatus>,
    /// Current UTC month reservations from `search-state.json` (may predate ledger activation).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_month_requests: Option<u32>,
}

/// Aggregated search report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchReport {
    pub queries: SearchQueryStats,
    pub total_provider_requests: u64,
    pub total_credits: u64,
    pub providers: BTreeMap<String, ProviderReport>,
}

/// Aggregated fetch report with derived efficiency ratios.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FetchReport {
    #[serde(flatten)]
    pub stats: FetchDayStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success_rate_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hit_rate_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalation_rescue_rate_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression_ratio: Option<f64>,
    pub estimated_tokens_saved: u64,
}

/// Aggregated offline extract report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExtractReport {
    #[serde(flatten)]
    pub stats: ExtractDayStats,
    pub estimated_tokens_saved: u64,
}

/// Combined crawl + map section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrawlAndMapReport {
    pub crawl: CrawlDayStats,
    pub map: MapDayStats,
}

/// Compact per-day row emitted when `--daily` is passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DailySummaryRow {
    pub date: String,
    pub search_queries: u64,
    pub search_credits: u64,
    pub fetches: u64,
    pub fetch_cache_hits: u64,
    pub fetch_escalated: u64,
    pub fetch_failed: u64,
    pub tokens_saved: u64,
    pub crawls: u64,
    pub maps: u64,
    pub extracts: u64,
    pub evidence_ops: u64,
}

/// Bounded recent-failure diagnostic section included when `--failures` or `--section failures` is requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailureLogReport {
    pub mode: FailureLogMode,
    pub source: FailureLogConfigSource,
    pub max_entries: usize,
    pub stored: usize,
    pub total_in_window: usize,
    pub limit: usize,
    pub entries: Vec<FailureEntry>,
}

/// Full structured output of `pleb stats --json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatsReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_warning: Option<String>,
    pub state_dir: String,
    pub window: WindowSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<SearchReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch: Option<FetchReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract: Option<ExtractReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crawl: Option<CrawlAndMapReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceDayStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageFootprint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failures: Option<FailureLogReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily: Option<Vec<DailySummaryRow>>,
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn tokens_saved(raw_bytes: u64, output_bytes: u64) -> u64 {
    raw_bytes.saturating_sub(output_bytes) / 4
}

/// Queries `<state_dir>/stats/` at the current wall-clock time.
pub fn query_stats(state_dir: &Path, query: &StatsQuery) -> Result<StatsReport> {
    query_stats_at(state_dir, query, now_unix_secs())
}

/// Deterministic variant of [`query_stats`] accepting an explicit UTC timestamp (for tests).
pub fn query_stats_at(state_dir: &Path, query: &StatsQuery, now_secs: u64) -> Result<StatsReport> {
    let today_day = utc_day_number(now_secs);
    let (label, resolved_start, end_day) = query.window.resolve(today_day);
    let loaded = load_days(state_dir, resolved_start, end_day)?;

    let effective_start_day = match resolved_start {
        Some(start) => start,
        None => loaded
            .days
            .keys()
            .next()
            .and_then(|k| parse_date_key(k))
            .unwrap_or(today_day),
    };
    let effective_end_day = end_day.max(effective_start_day);
    let calendar_days = (effective_end_day - effective_start_day + 1).max(1) as u64;
    let active_days = loaded.days.len() as u64;

    // Burn-rate denominator: clamp to the portion of the window after ledger_since so a
    // brand-new ledger doesn't dilute 1 day of spend across 29 pre-ledger empty days.
    let burn_start = loaded
        .ledger_since
        .as_deref()
        .and_then(parse_date_key)
        .map(|first| first.max(effective_start_day))
        .unwrap_or(effective_start_day);
    let burn_end = effective_end_day.min(today_day);
    let burn_span_days = if burn_end >= burn_start {
        (burn_end - burn_start + 1) as u64
    } else {
        calendar_days
    };

    let mut merged = DailyBucket::default();
    let mut daily_rows = Vec::new();
    for (date, bucket) in &loaded.days {
        merged.merge(bucket);
        if query.daily {
            let search_credits: u64 = bucket
                .search
                .providers
                .iter()
                .filter(|(name, _)| {
                    query
                        .provider
                        .as_deref()
                        .is_none_or(|filter| filter == name.as_str())
                })
                .map(|(_, st)| st.credits)
                .fold(0, u64::saturating_add);
            daily_rows.push(DailySummaryRow {
                date: date.clone(),
                search_queries: bucket.search.queries.total,
                search_credits,
                fetches: bucket.fetch.total,
                fetch_cache_hits: bucket.fetch.cache_hits,
                fetch_escalated: bucket.fetch.escalated,
                fetch_failed: bucket.fetch.failed,
                tokens_saved: tokens_saved(bucket.fetch.raw_bytes, bucket.fetch.output_bytes)
                    .saturating_add(tokens_saved(
                        bucket.extract.raw_bytes,
                        bucket.extract.output_bytes,
                    )),
                crawls: bucket.crawl.runs,
                maps: bucket.map.runs,
                extracts: bucket.extract.total,
                evidence_ops: bucket.evidence.total,
            });
        }
    }

    let window = WindowSummary {
        label,
        start_date: format_utc_date(effective_start_day),
        end_date: format_utc_date(effective_end_day),
        calendar_days,
        active_days,
        burn_span_days,
        ledger_since: loaded.ledger_since,
    };

    let include_search = matches!(query.section, StatsSection::All | StatsSection::Search);
    let include_fetch = matches!(query.section, StatsSection::All | StatsSection::Fetch);
    let include_crawl = matches!(query.section, StatsSection::All | StatsSection::Crawl);
    let include_evidence = matches!(query.section, StatsSection::All | StatsSection::Evidence);
    let include_storage = matches!(query.section, StatsSection::All | StatsSection::Storage);
    let include_failures =
        query.include_failures || matches!(query.section, StatsSection::Failures);

    let search = if include_search {
        Some(build_search_report(
            state_dir,
            &merged,
            burn_span_days,
            query.provider.as_deref(),
        ))
    } else {
        None
    };

    let fetch = if include_fetch {
        Some(build_fetch_report(&merged.fetch))
    } else {
        None
    };

    let extract = if include_fetch {
        Some(ExtractReport {
            estimated_tokens_saved: tokens_saved(
                merged.extract.raw_bytes,
                merged.extract.output_bytes,
            ),
            stats: merged.extract.clone(),
        })
    } else {
        None
    };

    let crawl = if include_crawl {
        Some(CrawlAndMapReport {
            crawl: merged.crawl.clone(),
            map: merged.map.clone(),
        })
    } else {
        None
    };

    let evidence = if include_evidence {
        Some(merged.evidence.clone())
    } else {
        None
    };

    let storage = if include_storage {
        Some(compute_storage_footprint(state_dir))
    } else {
        None
    };

    let failures = if include_failures {
        let cfg = resolve_stats_config(state_dir);
        let limit = query.failure_limit.unwrap_or(DEFAULT_FAILURE_LOG_LIMIT);
        let loaded_failures = load_failures(state_dir, resolved_start, end_day, limit)?;
        Some(FailureLogReport {
            mode: cfg.failure_log,
            source: cfg.source,
            max_entries: cfg.max_failure_entries,
            stored: loaded_failures.stored,
            total_in_window: loaded_failures.total_in_window,
            limit,
            entries: loaded_failures.entries,
        })
    } else {
        None
    };

    Ok(StatsReport {
        usage_warning: loaded.warning,
        state_dir: state_dir.display().to_string(),
        window,
        search,
        fetch,
        extract,
        crawl,
        evidence,
        storage,
        failures,
        daily: query.daily.then_some(daily_rows),
    })
}

fn build_search_report(
    state_dir: &Path,
    merged: &DailyBucket,
    burn_span_days: u64,
    provider_filter: Option<&str>,
) -> SearchReport {
    let statuses = search::search_provider_statuses(state_dir).unwrap_or_default();
    let mut names: std::collections::BTreeSet<String> =
        merged.search.providers.keys().cloned().collect();
    for (name, st) in &statuses {
        if st.configured || st.month_requests > 0 || st.budget.is_some() {
            names.insert(name.clone());
        }
    }
    if let Some(filter) = provider_filter {
        names.retain(|n| n == filter);
        if names.is_empty() {
            names.insert(filter.to_string());
        }
    }

    let mut providers = BTreeMap::new();
    let mut total_provider_requests = 0u64;
    let mut total_credits = 0u64;

    for name in names {
        let usage = merged
            .search
            .providers
            .get(&name)
            .cloned()
            .unwrap_or_default();
        total_provider_requests = total_provider_requests.saturating_add(usage.requests);
        total_credits = total_credits.saturating_add(usage.credits);

        let status = statuses.get(&name);
        let configured = status.is_some_and(|s| s.configured) || name == "duckduckgo";
        let budget = status.and_then(|s| s.budget.clone());
        let current_month_requests = status.map(|s| s.month_requests).filter(|&count| count > 0);
        let avg_timing_ms = usage.avg_ms();

        let credits_per_day = (usage.credits > 0 && burn_span_days > 0)
            .then(|| round1(usage.credits as f64 / burn_span_days as f64));
        let estimated_days_remaining =
            match (budget.as_ref().and_then(|b| b.remaining), credits_per_day) {
                (Some(rem), Some(rate)) if rate > 0.0 => Some(round1(rem as f64 / rate)),
                _ => None,
            };
        let reported_usd = (usage.reported_cost_requests > 0)
            .then(|| round4(usage.reported_cost_micro_usd as f64 / 1_000_000.0));
        let estimated_usd = if name == "exa" {
            let total_exa_reqs = usage
                .exa_lite_requests
                .saturating_add(usage.exa_auto_requests);
            if usage.reported_cost_requests > 0 {
                let reported = usage.reported_cost_micro_usd as f64 / 1_000_000.0;
                let unreported = total_exa_reqs.saturating_sub(usage.reported_cost_requests);
                let fallback = if unreported > 0 && total_exa_reqs > 0 {
                    let avg_rate = (usage.exa_lite_requests as f64 * 0.004
                        + usage.exa_auto_requests as f64 * 0.007)
                        / total_exa_reqs as f64;
                    unreported as f64 * avg_rate
                } else {
                    0.0
                };
                Some(round2(reported + fallback))
            } else if total_exa_reqs > 0 {
                let cents =
                    usage.exa_lite_requests as f64 * 0.4 + usage.exa_auto_requests as f64 * 0.7;
                Some(round2(cents / 100.0))
            } else {
                None
            }
        } else if name == "parallel" && usage.credits > 0 {
            Some(round2(usage.credits as f64 * 0.001))
        } else {
            None
        };

        providers.insert(
            name,
            ProviderReport {
                configured,
                usage,
                avg_timing_ms,
                credits_per_day,
                estimated_days_remaining,
                estimated_usd,
                reported_usd,
                budget,
                current_month_requests,
            },
        );
    }

    SearchReport {
        queries: merged.search.queries.clone(),
        total_provider_requests,
        total_credits,
        providers,
    }
}

fn build_fetch_report(stats: &FetchDayStats) -> FetchReport {
    let success_rate_pct =
        (stats.total > 0).then(|| round1(stats.succeeded as f64 * 100.0 / stats.total as f64));
    let cache_hit_rate_pct = (stats.succeeded > 0)
        .then(|| round1(stats.cache_hits as f64 * 100.0 / stats.succeeded as f64));
    let escalation_rescue_rate_pct = (stats.escalated > 0)
        .then(|| round1(stats.escalated_succeeded as f64 * 100.0 / stats.escalated as f64));
    let compression_ratio = (stats.raw_bytes > 0 && stats.output_bytes > 0)
        .then(|| round1(stats.raw_bytes as f64 / stats.output_bytes as f64));
    let estimated_tokens_saved = tokens_saved(stats.raw_bytes, stats.output_bytes);
    FetchReport {
        stats: stats.clone(),
        success_rate_pct,
        cache_hit_rate_pct,
        escalation_rescue_rate_pct,
        compression_ratio,
        estimated_tokens_saved,
    }
}

pub use crate::fs_private::format_bytes;

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_pct(value: Option<f64>) -> String {
    value.map_or_else(String::new, |v| format!(" ({v:.1}%)"))
}

fn fmt_sorted_pairs<'a>(
    items: impl Iterator<Item = (&'a str, u64, u64)>,
    include_failed: bool,
) -> String {
    let mut pairs: Vec<(&str, u64, u64)> = items.collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    pairs
        .into_iter()
        .map(|(k, count, failed)| {
            if include_failed && failed > 0 {
                format!("{k}={count} ({failed} err)")
            } else {
                format!("{k}={count}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn fmt_sorted_counts(map: &BTreeMap<String, u64>) -> String {
    fmt_sorted_pairs(map.iter().map(|(k, &v)| (k.as_str(), v, 0)), false)
}

fn write_search_section(out: &mut String, search: &SearchReport) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "\nSearch");
    let q = &search.queries;
    if q.total == 0 && search.total_provider_requests == 0 {
        let _ = writeln!(out, "  No ledgered search activity in this window.");
    } else {
        let mut summary = format!(
            "  Queries: {} ({} ok, {} failed | cli {}, mcp {} | auto {}, federated {}, explicit {})",
            format_count(q.total), format_count(q.succeeded), format_count(q.failed),
            format_count(q.cli), format_count(q.mcp), format_count(q.auto),
            format_count(q.federated), format_count(q.explicit),
        );
        for (val, label) in [
            (q.collapsed_duplicates, "deduped"),
            (q.fallback_queries, "fallback(s)"),
            (q.cached, "cached"),
        ] {
            if val > 0 {
                let _ = write!(summary, " | {} {label}", format_count(val));
            }
        }
        let _ = writeln!(
            out,
            "{summary}\n  Provider calls: {} | weighted credits: {}",
            format_count(search.total_provider_requests),
            format_count(search.total_credits)
        );
    }
    if search.providers.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "  {:<11} {:>7} {:>7} {:>8} {:>11} {:>16} {:>9}",
        "provider", "reqs", "ok/err", "credits", "burn/day", "budget left", "avg ms"
    );
    for (name, p) in &search.providers {
        let errs = p
            .usage
            .failed
            .saturating_add(p.usage.rate_limited)
            .saturating_add(p.usage.quota_exhausted);
        let burn = match (p.credits_per_day, p.estimated_days_remaining) {
            (Some(rate), Some(days)) => format!("{rate:.1} (~{days:.0}d)"),
            (Some(rate), None) => format!("{rate:.1}"),
            _ => "—".to_string(),
        };
        let budget_col = match p.budget.as_ref() {
            Some(b) => match (b.remaining, b.limit) {
                (Some(rem), Some(lim)) => format!("{rem}/{lim}"),
                (Some(rem), None) => format!("{rem}"),
                _ => format!("{:?}", b.standing).to_ascii_lowercase(),
            },
            None if name == "duckduckgo" || name == "searxng" => "unmetered".to_string(),
            None => "unknown".to_string(),
        };
        let avg = p
            .avg_timing_ms
            .map_or_else(|| "—".to_string(), |ms| format!("{ms}ms"));
        let _ = writeln!(
            out,
            "  {:<11} {:>7} {:>7} {:>8} {:>11} {:>16} {:>9}",
            name,
            format_count(p.usage.requests),
            format!("{}/{}", p.usage.succeeded, errs),
            format_count(p.usage.credits),
            burn,
            budget_col,
            avg
        );
        let mut extras = Vec::new();
        if p.usage.exa_lite_requests > 0 || p.usage.exa_auto_requests > 0 {
            let total_exa = p
                .usage
                .exa_lite_requests
                .saturating_add(p.usage.exa_auto_requests);
            let usd = if let Some(reported) = p
                .reported_usd
                .filter(|_| p.usage.reported_cost_requests >= total_exa)
            {
                if reported > 0.0 && reported < 0.01 {
                    format!(" (${reported:.4} reported)")
                } else {
                    format!(" (${reported:.2} reported)")
                }
            } else {
                p.estimated_usd
                    .map_or_else(String::new, |v| format!(" (~${v:.2})"))
            };
            extras.push(format!(
                "exa split: {} lite, {} auto{usd}",
                p.usage.exa_lite_requests, p.usage.exa_auto_requests
            ));
        }
        for (val, label, unit) in [
            (p.usage.rate_limited, "429", ""),
            (p.usage.quota_exhausted, "quota", ""),
            (p.usage.abandoned, "abandoned", ""),
            (p.usage.fallback_from, "fallback_from", ""),
            (p.usage.paced_ms, "paced", "ms"),
        ] {
            if val > 0 {
                extras.push(format!("{label}: {val}{unit}"));
            }
        }
        let non_quota = fmt_sorted_pairs(
            p.usage
                .errors
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "rate_limited" | "quota_exhausted"))
                .map(|(k, &v)| (k.as_str(), v, 0)),
            false,
        );
        if !non_quota.is_empty() {
            extras.push(format!("errors: {non_quota}"));
        }
        if let Some(month_reqs) = p.current_month_requests.filter(|_| p.usage.requests == 0) {
            extras.push(format!(
                "current UTC month reqs in search-state.json: {month_reqs} (pre-ledger)"
            ));
        }
        if !extras.is_empty() {
            let _ = writeln!(out, "              {}", extras.join(" | "));
        }
    }
}

fn write_fetch_section(out: &mut String, fetch: &FetchReport, extract: Option<&ExtractReport>) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "\nFetch & Extract");
    let f = &fetch.stats;
    if f.total == 0 {
        let _ = writeln!(out, "  No fetch activity in this window.");
    } else {
        let esc_note = if f.escalated > 0 {
            let rescue = fetch
                .escalation_rescue_rate_pct
                .map_or_else(String::new, |v| format!(", {v:.1}% rescued"));
            format!(
                " | escalated: {} ({} ok{rescue})",
                f.escalated, f.escalated_succeeded
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "  Fetches: {} ({} ok{}, {} failed | cli {}, mcp {} | raw {}, staged {})\n  Cache hits: {}{} ({} avoided){esc_note}",
            format_count(f.total), format_count(f.succeeded), fmt_pct(fetch.success_rate_pct),
            format_count(f.failed), format_count(f.cli), format_count(f.mcp),
            format_count(f.raw), format_count(f.staged), format_count(f.cache_hits),
            fmt_pct(fetch.cache_hit_rate_pct), format_bytes(f.cache_hit_bytes)
        );
        if f.raw_bytes > 0 || f.output_bytes > 0 {
            let ratio = fetch
                .compression_ratio
                .map_or_else(String::new, |r| format!(" ({r:.1}x)"));
            let _ = writeln!(
                out,
                "  Compression: {} raw -> {} out{ratio} | ~{} tokens saved",
                format_bytes(f.raw_bytes),
                format_bytes(f.output_bytes),
                format_count(fetch.estimated_tokens_saved)
            );
        }
        if f.surgical.total > 0 {
            let s = &f.surgical;
            let _ = writeln!(
                out,
                "  Surgical reads: {} (focus {}, sections {}, find {}, outline {}, offset {})",
                format_count(s.total),
                s.focus,
                s.sections,
                s.find,
                s.outline,
                s.offset
            );
        }
        let tiers: Vec<String> = [
            ("cache", &f.latency_by_tier.cache),
            ("network", &f.latency_by_tier.network),
            ("browser", &f.latency_by_tier.browser),
        ]
        .into_iter()
        .filter_map(|(label, b)| {
            b.avg_ms()
                .map(|avg| format!("{label}: {avg}ms (n={})", b.count))
        })
        .collect();
        if !tiers.is_empty() {
            let _ = writeln!(out, "  Avg latency: {}", tiers.join(" | "));
        }
        if !f.strategies.is_empty() {
            let line = fmt_sorted_pairs(
                f.strategies
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.count, v.failed)),
                true,
            );
            let _ = writeln!(out, "  Strategies: {line}");
        }
        if !f.outcomes.is_empty() {
            let o = &f.outcomes;
            let _ = writeln!(
                out,
                "  Completeness: complete={}, incomplete_shell={}, image_only={}",
                o.complete, o.incomplete_shell, o.image_only_document
            );
        }
        if !f.errors.is_empty() {
            let _ = writeln!(out, "  Errors/blocks: {}", fmt_sorted_counts(&f.errors));
        }
    }
    if let Some(ext) = extract.filter(|e| e.stats.total > 0) {
        let e = &ext.stats;
        let _ = writeln!(
            out,
            "  Offline extracts: {} ({} ok, {} failed | pdf {} | {} -> {}, ~{} tokens saved)",
            format_count(e.total),
            format_count(e.succeeded),
            format_count(e.failed),
            format_count(e.pdf),
            format_bytes(e.raw_bytes),
            format_bytes(e.output_bytes),
            format_count(ext.estimated_tokens_saved)
        );
        if !e.errors.is_empty() {
            let _ = writeln!(out, "  Extract errors: {}", fmt_sorted_counts(&e.errors));
        }
    }
}

fn write_storage_section(
    out: &mut String,
    state_dir: &str,
    s: &StorageFootprint,
    failures_shown: bool,
) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "\nStorage ({state_dir})");
    let failure_note = if s.failure_log_entries > 0 {
        format!(", {} recent failure(s)", s.failure_log_entries)
    } else {
        String::new()
    };
    let docs_index_cache_note = if s.docs_index_cache_entries > 0 || s.docs_index_cache_bytes > 0 {
        format!(
            " | docs-index-cache {} ({} entries)",
            format_bytes(s.docs_index_cache_bytes),
            s.docs_index_cache_entries
        )
    } else {
        String::new()
    };
    let search_cache_note = if s.search_cache_entries > 0 || s.search_cache_bytes > 0 {
        format!(
            " | search-cache {} ({} entries)",
            format_bytes(s.search_cache_bytes),
            s.search_cache_entries
        )
    } else {
        String::new()
    };
    let history_note = if s.history_bytes > 0 || s.history_files > 0 {
        format!(
            " | history {} ({} segment(s))",
            format_bytes(s.history_bytes),
            s.history_files
        )
    } else {
        String::new()
    };
    let _ = writeln!(
        out,
        "  Total: {} | page-cache {} ({} entries){docs_index_cache_note}{search_cache_note} | evidence {} | artifacts {} | cef-cache {} | data {} | stats {} ({} month file(s){failure_note}){history_note}",
        format_bytes(s.total_bytes), format_bytes(s.page_cache_bytes), s.page_cache_entries,
        format_bytes(s.evidence_bytes), format_bytes(s.artifacts_bytes),
        format_bytes(s.cef_cache_bytes), format_bytes(s.data_bytes),
        format_bytes(s.stats_bytes), s.stats_months
    );
    if s.failure_log_entries > 0 && !failures_shown {
        let _ = writeln!(
            out,
            "  Inspect recent failures with `pleb stats --failures` (configure via `pleb stats config --failure-log off|host|on`)."
        );
    }
}

fn write_failures_section(out: &mut String, fl: &FailureLogReport) {
    use std::fmt::Write as _;
    let _ = writeln!(
        out,
        "\nRecent Failures (mode: {} [{}], {} in window, {}/{} stored)",
        fl.mode.as_str(),
        fl.source.as_str(),
        fl.total_in_window,
        fl.stored,
        fl.max_entries
    );
    if fl.entries.is_empty() {
        let msg = if fl.mode == FailureLogMode::Off {
            format!(
                "  Failure logging is disabled (enable via `pleb stats config --failure-log on` or unset {FAILURE_LOG_ENV})."
            )
        } else {
            "  No recorded failures in this window.".to_string()
        };
        let _ = writeln!(out, "{msg}");
        return;
    }
    for entry in &fl.entries {
        let mut meta = Vec::new();
        if let Some(code) = entry.status {
            meta.push(format!("HTTP {code}"));
        }
        if let Some(ref strat) = entry.strategy {
            meta.push(strat.clone());
        }
        if entry.escalated {
            meta.push("escalated".to_string());
        }
        if entry.timing_ms > 0 {
            meta.push(format!("{}ms", entry.timing_ms));
        }
        let meta_str = if meta.is_empty() {
            String::new()
        } else {
            format!(" [{}]", meta.join(", "))
        };
        let target_str = entry
            .target
            .as_deref()
            .map_or_else(String::new, |t| format!(" {t}"));
        let _ = writeln!(
            out,
            "  {}  {:<7} {:<22}{meta_str}{target_str}",
            format_utc_timestamp(entry.ts),
            entry.op.as_str(),
            entry.kind
        );
        if let Some(ref detail) = entry.detail {
            let _ = writeln!(out, "    {detail}");
        }
    }
    if fl.total_in_window > fl.entries.len() {
        let _ = writeln!(
            out,
            "  ... showing {} of {} failures in window (pass --limit <N> up to {}).",
            fl.entries.len(),
            fl.total_in_window,
            fl.max_entries
        );
    }
}

fn write_daily_section(out: &mut String, daily: &[DailySummaryRow]) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "\nDaily breakdown");
    if daily.is_empty() {
        let _ = writeln!(out, "  (no active days in window)");
        return;
    }
    let _ = writeln!(
        out,
        "  {:<10} {:>8} {:>8} {:>8} {:>6} {:>6} {:>10} {:>6}",
        "date", "searches", "credits", "fetches", "cache", "esc", "tok saved", "other"
    );
    for row in daily {
        let other = row
            .crawls
            .saturating_add(row.maps)
            .saturating_add(row.extracts)
            .saturating_add(row.evidence_ops);
        let _ = writeln!(
            out,
            "  {:<10} {:>8} {:>8} {:>8} {:>6} {:>6} {:>10} {:>6}",
            row.date,
            row.search_queries,
            row.search_credits,
            row.fetches,
            row.fetch_cache_hits,
            row.fetch_escalated,
            format_count(row.tokens_saved),
            other
        );
    }
}

/// Formats a [`StatsReport`] as a compact, scannable plain-text report.
pub fn format_stats_report(report: &StatsReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let since_note = report.window.ledger_since.as_deref().map_or_else(
        || " | ledger empty".to_string(),
        |s| format!(" | ledger since {s}"),
    );
    let _ = writeln!(
        out,
        "pleb stats ({}: {} to {}, {} active day(s){since_note})",
        report.window.label,
        report.window.start_date,
        report.window.end_date,
        report.window.active_days
    );
    if let Some(warning) = &report.usage_warning {
        let _ = writeln!(out, "Warning: {warning}");
    }
    if let Some(ref search) = report.search {
        write_search_section(&mut out, search);
    }
    if let Some(ref fetch) = report.fetch {
        write_fetch_section(&mut out, fetch, report.extract.as_ref());
    }
    if let Some(ref cm) = report.crawl {
        if cm.crawl.runs > 0 || cm.map.runs > 0 {
            let _ = writeln!(out, "\nCrawl & Map");
            if cm.crawl.runs > 0 {
                let c = &cm.crawl;
                let _ = writeln!(
                    out,
                    "  Crawls: {} ({} ok, {} failed | {} pages crawled, {} failed, {} urls discovered, {})",
                    format_count(c.runs), format_count(c.succeeded), format_count(c.failed),
                    format_count(c.pages_crawled), format_count(c.pages_failed),
                    format_count(c.urls_discovered), format_bytes(c.output_bytes)
                );
            }
            if cm.map.runs > 0 {
                let m = &cm.map;
                let _ = writeln!(
                    out,
                    "  Maps: {} ({} ok, {} failed | {} urls found, {} from sitemap)",
                    format_count(m.runs),
                    format_count(m.succeeded),
                    format_count(m.failed),
                    format_count(m.urls_found),
                    format_count(m.from_sitemap)
                );
            }
        }
    }
    if let Some(ev) = report.evidence.as_ref().filter(|e| e.total > 0) {
        let _ = writeln!(
            out,
            "\nEvidence\n  Ops: {} ({} failed | cli {}, mcp {} | capture {}, import {}, read {}, search {}, diff {}, verify {}, recover {})",
            format_count(ev.total), format_count(ev.failed), format_count(ev.cli),
            format_count(ev.mcp), ev.captures, ev.imports, ev.reads, ev.searches, ev.diffs, ev.verifies, ev.recoveries
        );
    }
    if let Some(ref storage) = report.storage {
        write_storage_section(
            &mut out,
            &report.state_dir,
            storage,
            report.failures.is_some(),
        );
    }
    if let Some(ref fl) = report.failures {
        write_failures_section(&mut out, fl);
    }
    if let Some(ref daily) = report.daily {
        write_daily_section(&mut out, daily);
    }
    out
}

fn format_utc_timestamp(epoch_secs: u64) -> String {
    crate::calendar::format_rfc3339_utc(epoch_secs).replacen('T', " ", 1)
}

/// Formats [`EffectiveStatsConfig`] as concise plain text for `pleb stats config`.
pub fn format_stats_config(cfg: &EffectiveStatsConfig) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "failure_log: {} (source: {})",
        cfg.failure_log.as_str(),
        cfg.source.as_str()
    );
    if cfg.source == FailureLogConfigSource::Env && cfg.persisted_failure_log != cfg.failure_log {
        let _ = writeln!(
            out,
            "persisted_failure_log: {} (overridden by {FAILURE_LOG_ENV})",
            cfg.persisted_failure_log.as_str()
        );
    }
    let _ = writeln!(out, "max_failure_entries: {}", cfg.max_failure_entries);
    let _ = writeln!(out, "config_path: {}", cfg.config_path);
    out
}
