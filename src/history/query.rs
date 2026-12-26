//! Offline synchronous query, lexical search, timestamp-indexed `show`, and
//! honest change-observation `timeline` engine for `<state_dir>/history/`.

use std::collections::VecDeque;
use std::path::Path;

use anyhow::{anyhow, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::calendar::{civil_from_days, days_from_civil};
use crate::contains_ascii_ci;
use crate::surface::CallerSurface;

use super::model::{
    parse_history_id_ts_ms, AcquisitionSource, HistoryOp, HistoryPayload, HistoryRecord,
    TimelineEntry, TransitionKind, DEFAULT_LIST_LIMIT, MAX_QUERY_LIMIT,
};
use super::redact::{
    compute_url_hmac, host_matches_domain, normalize_domain_pattern, parse_http_url,
    record_primary_matches_domain, sanitize_url,
};
use super::storage::{
    load_hmac_key_readonly, now_epoch_ms, open_readonly_access, read_segment_records,
};

/// Filter shared across `pleb history list`, `search`, and `export`.
#[derive(Debug, Clone, Default)]
pub struct HistoryQueryFilter {
    pub since_ms: Option<u64>,
    pub op: Option<HistoryOp>,
    pub domain: Option<String>,
    pub surface: Option<CallerSurface>,
    pub client: Option<String>,
    pub tag: Option<String>,
    pub failed_only: bool,
    pub limit: usize,
}

impl HistoryQueryFilter {
    pub fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            DEFAULT_LIST_LIMIT
        } else {
            self.limit.min(MAX_QUERY_LIMIT)
        }
    }
}

/// Output returned by `pleb history list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryListOutput {
    pub records: Vec<HistoryRecord>,
    pub total_scanned_segments: usize,
    pub truncated_by_limit: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub malformed_lines_skipped: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unsupported_version_lines: usize,
}

/// Output returned by `pleb history search`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistorySearchOutput {
    pub query: String,
    pub records: Vec<HistoryRecord>,
    pub total_scanned_segments: usize,
    pub truncated_by_limit: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub malformed_lines_skipped: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unsupported_version_lines: usize,
}

/// Output returned by `pleb history show <ID>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryShowOutput {
    pub record: HistoryRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<HistoryRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<HistoryRecord>,
}

/// Output returned by `pleb history timeline <URL>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryTimelineOutput {
    pub url: String,
    pub url_hmac_matched: bool,
    pub entries: Vec<TimelineEntry>,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Parses window strings for `--since` and `--before`:
/// `today`, `<N>h`, `<N>d`, `month`, `all`, `YYYY-MM`, `YYYY-MM-DD`.
pub fn parse_window_cutoff_ms(raw: &str, now_ms: u64) -> Result<u64> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err(anyhow!("empty time window"));
    }
    if trimmed == "all" {
        return Ok(0);
    }
    let now_secs = now_ms / 1000;
    let now_days = (now_secs / 86_400) as i64;
    if trimmed == "today" {
        return Ok((now_days.max(0) as u64) * 86_400_000);
    }
    if trimmed == "month" {
        let (year, month, _) = civil_from_days(now_days);
        let first_day = days_from_civil(year, month, 1).max(0) as u64;
        return Ok(first_day * 86_400_000);
    }
    if let Some(hours_str) = trimmed.strip_suffix('h') {
        let hours: u64 = hours_str
            .parse()
            .map_err(|_| anyhow!("invalid hour window: {raw}"))?;
        if hours == 0 {
            return Err(anyhow!("hour window must be >= 1: {raw}"));
        }
        return Ok(now_ms.saturating_sub(hours.saturating_mul(3_600_000)));
    }
    if let Some(days_str) = trimmed.strip_suffix('d') {
        let days: u64 = days_str
            .parse()
            .map_err(|_| anyhow!("invalid day window: {raw}"))?;
        if days == 0 {
            return Err(anyhow!("day window must be >= 1: {raw}"));
        }
        return Ok(now_ms.saturating_sub(days.saturating_mul(86_400_000)));
    }
    if let Some((y_str, rest)) = trimmed.split_once('-') {
        if let Some((m_str, d_str)) = rest.split_once('-') {
            if y_str.len() == 4 && m_str.len() == 2 && d_str.len() == 2 {
                let year: i64 = y_str.parse().map_err(|_| anyhow!("invalid year: {raw}"))?;
                let month: u32 = m_str.parse().map_err(|_| anyhow!("invalid month: {raw}"))?;
                let day: u32 = d_str.parse().map_err(|_| anyhow!("invalid day: {raw}"))?;
                if (1..=12).contains(&month) && (1..=31).contains(&day) && year >= 1970 {
                    let days = days_from_civil(year, month, day);
                    if days >= 0 && civil_from_days(days) == (year, month, day) {
                        return Ok((days as u64) * 86_400_000);
                    }
                }
            }
        } else if y_str.len() == 4 && rest.len() == 2 {
            let year: i64 = y_str.parse().map_err(|_| anyhow!("invalid year: {raw}"))?;
            let month: u32 = rest.parse().map_err(|_| anyhow!("invalid month: {raw}"))?;
            if (1..=12).contains(&month) && year >= 1970 {
                let days = days_from_civil(year, month, 1);
                if days >= 0 {
                    return Ok((days as u64) * 86_400_000);
                }
            }
        }
    }
    Err(anyhow!(
        "invalid time window '{raw}' (expected today, <N>h, <N>d, month, all, YYYY-MM, or YYYY-MM-DD)"
    ))
}

fn record_matches_domain_anywhere(record: &HistoryRecord, domain: &str) -> bool {
    if record_primary_matches_domain(record, domain) {
        return true;
    }
    let matches_url = |u: &str| {
        parse_http_url(u)
            .and_then(|p| p.host_str().map(|h| host_matches_domain(h, domain)))
            .unwrap_or(false)
    };
    match &record.payload {
        HistoryPayload::Search(s) => s
            .results
            .iter()
            .any(|r| matches_url(&r.url) || r.alternate_urls.iter().any(|a| matches_url(a))),
        HistoryPayload::Crawl(c) => c.pages.iter().any(|p| matches_url(&p.url)),
        HistoryPayload::Map(m) => m.urls.iter().any(|u| matches_url(u)),
        HistoryPayload::Fetch(_) | HistoryPayload::Evidence(_) => false,
    }
}

fn matches_filter(
    record: &HistoryRecord,
    filter: &HistoryQueryFilter,
    norm_domain: Option<&str>,
    retention_cutoff_ms: u64,
) -> bool {
    if record.ts_ms < retention_cutoff_ms {
        return false;
    }
    if let Some(since_ms) = filter.since_ms {
        if record.ts_ms < since_ms {
            return false;
        }
    }
    if let Some(op) = filter.op {
        if record.op != op {
            return false;
        }
    }
    if let Some(surface) = filter.surface {
        if record.surface != surface {
            return false;
        }
    }
    if let Some(client) = filter.client.as_deref() {
        let Some(rec_client) = record.client.as_deref() else {
            return false;
        };
        if !rec_client.eq_ignore_ascii_case(client) {
            return false;
        }
    }
    if let Some(tag) = filter.tag.as_deref() {
        let Some(rec_tag) = record.tag.as_deref() else {
            return false;
        };
        if !rec_tag.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    if filter.failed_only && record.ok {
        return false;
    }
    if let Some(domain) = norm_domain {
        if !record_matches_domain_anywhere(record, domain) {
            return false;
        }
    }
    true
}

/// Tokenizes a lexical search query into quoted exact phrases and unquoted terms (AND semantics).
pub fn tokenize_search_query(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in query.chars() {
        match ch {
            '"' => {
                if in_quotes {
                    let t = current.trim();
                    if !t.is_empty() {
                        terms.push(t.to_string());
                    }
                    current.clear();
                    in_quotes = false;
                } else {
                    let t = current.trim();
                    if !t.is_empty() {
                        terms.push(t.to_string());
                    }
                    current.clear();
                    in_quotes = true;
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                let t = current.trim();
                if !t.is_empty() {
                    terms.push(t.to_string());
                }
                current.clear();
            }
            c => current.push(c),
        }
    }
    let tail = current.trim();
    if !tail.is_empty() {
        terms.push(tail.to_string());
    }
    terms
}

fn record_matches_term(record: &HistoryRecord, needle: &[u8]) -> bool {
    let hit = |s: &str| contains_ascii_ci(s.as_bytes(), needle);
    if hit(&record.id)
        || record.tag.as_deref().is_some_and(hit)
        || record.client.as_deref().is_some_and(hit)
    {
        return true;
    }
    match &record.payload {
        HistoryPayload::Fetch(f) => {
            hit(&f.request_url)
                || f.final_url.as_deref().is_some_and(hit)
                || f.representation_url.as_deref().is_some_and(hit)
                || f.title.as_deref().is_some_and(hit)
                || f.author.as_deref().is_some_and(hit)
                || f.surgical.focus.as_deref().is_some_and(hit)
                || f.surgical.find.iter().any(|s| hit(s))
                || f.surgical.sections.iter().any(|s| hit(s))
                || f.headings.iter().any(|h| hit(h))
                || f.error_kind.as_deref().is_some_and(hit)
                || f.evidence.as_ref().is_some_and(|e| hit(&e.citation))
        }
        HistoryPayload::Search(s) => {
            s.query.as_deref().is_some_and(hit)
                || s.provider.as_deref().is_some_and(hit)
                || s.filters.site.as_deref().is_some_and(hit)
                || s.error_kind.as_deref().is_some_and(hit)
                || s.results.iter().any(|r| {
                    hit(&r.url)
                        || hit(&r.title)
                        || r.snippet.as_deref().is_some_and(hit)
                        || r.alternate_urls.iter().any(|a| hit(a))
                })
        }
        HistoryPayload::Crawl(c) => {
            hit(&c.seed_url)
                || c.focus.as_deref().is_some_and(hit)
                || c.error_kind.as_deref().is_some_and(hit)
                || c.pages
                    .iter()
                    .any(|p| hit(&p.url) || p.title.as_deref().is_some_and(hit))
        }
        HistoryPayload::Map(m) => {
            hit(&m.seed_url)
                || m.focus.as_deref().is_some_and(hit)
                || m.error_kind.as_deref().is_some_and(hit)
                || m.urls.iter().any(|u| hit(u))
        }
        HistoryPayload::Evidence(e) => {
            hit(&e.request_url)
                || e.final_url.as_deref().is_some_and(hit)
                || e.title.as_deref().is_some_and(hit)
                || e.evidence
                    .as_ref()
                    .is_some_and(|ev| hit(&ev.citation) || hit(&ev.collection))
                || e.error_kind.as_deref().is_some_and(hit)
        }
    }
}

fn record_matches_terms(record: &HistoryRecord, terms: &[String]) -> bool {
    terms
        .iter()
        .all(|t| record_matches_term(record, t.as_bytes()))
}

struct ScanResult {
    records: Vec<HistoryRecord>,
    total_scanned_segments: usize,
    truncated_by_limit: bool,
    malformed_lines_skipped: usize,
    unsupported_version_lines: usize,
}

fn scan_history_at(
    state_dir: &Path,
    filter: &HistoryQueryFilter,
    now_ms: u64,
    predicate: impl Fn(&HistoryRecord) -> bool,
) -> Result<ScanResult> {
    let Some(access) = open_readonly_access(state_dir)? else {
        return Ok(ScanResult {
            records: Vec::new(),
            total_scanned_segments: 0,
            truncated_by_limit: false,
            malformed_lines_skipped: 0,
            unsupported_version_lines: 0,
        });
    };
    let Some(seg_dir) = access.seg_dir.as_ref() else {
        return Ok(ScanResult {
            records: Vec::new(),
            total_scanned_segments: 0,
            truncated_by_limit: false,
            malformed_lines_skipped: 0,
            unsupported_version_lines: 0,
        });
    };
    let norm_domain = match filter.domain.as_deref() {
        Some(raw) => Some(
            normalize_domain_pattern(raw).ok_or_else(|| anyhow!("invalid domain filter: {raw}"))?,
        ),
        None => None,
    };
    let retention_cutoff_ms =
        now_ms.saturating_sub(u64::from(access.config.retention_days) * 86_400_000);
    let min_ts_needed = filter
        .since_ms
        .map_or(retention_cutoff_ms, |s| s.max(retention_cutoff_ms));
    let limit = filter.effective_limit();

    let mut out = ScanResult {
        records: Vec::new(),
        total_scanned_segments: 0,
        truncated_by_limit: false,
        malformed_lines_skipped: 0,
        unsupported_version_lines: 0,
    };
    for seg in access.meta.segments.iter().rev() {
        if seg.max_ts_ms < min_ts_needed {
            continue;
        }
        out.total_scanned_segments += 1;
        let (recs, malformed, future) = read_segment_records(seg_dir, &seg.name)?;
        out.malformed_lines_skipped += malformed;
        out.unsupported_version_lines += future;
        for rec in recs.into_iter().rev() {
            if !matches_filter(&rec, filter, norm_domain.as_deref(), retention_cutoff_ms) {
                continue;
            }
            if !predicate(&rec) {
                continue;
            }
            if out.records.len() >= limit {
                out.truncated_by_limit = true;
                return Ok(out);
            }
            out.records.push(rec);
        }
    }
    Ok(out)
}

/// Lists history records in reverse chronological order (newest first), filtering expired
/// records even when recording is currently `off`.
pub fn list_history(state_dir: &Path, filter: &HistoryQueryFilter) -> Result<HistoryListOutput> {
    list_history_at(state_dir, filter, now_epoch_ms())
}

pub fn list_history_at(
    state_dir: &Path,
    filter: &HistoryQueryFilter,
    now_ms: u64,
) -> Result<HistoryListOutput> {
    let scan = scan_history_at(state_dir, filter, now_ms, |_| true)?;
    Ok(HistoryListOutput {
        records: scan.records,
        total_scanned_segments: scan.total_scanned_segments,
        truncated_by_limit: scan.truncated_by_limit,
        malformed_lines_skipped: scan.malformed_lines_skipped,
        unsupported_version_lines: scan.unsupported_version_lines,
    })
}

/// Offline lexical search across history records (multi-term AND + quoted phrases).
pub fn search_history(
    state_dir: &Path,
    query: &str,
    filter: &HistoryQueryFilter,
) -> Result<HistorySearchOutput> {
    search_history_at(state_dir, query, filter, now_epoch_ms())
}

pub fn search_history_at(
    state_dir: &Path,
    query: &str,
    filter: &HistoryQueryFilter,
    now_ms: u64,
) -> Result<HistorySearchOutput> {
    let terms = tokenize_search_query(query);
    if terms.is_empty() {
        return Err(anyhow!("search query must not be empty"));
    }
    let scan = scan_history_at(state_dir, filter, now_ms, |rec| {
        record_matches_terms(rec, &terms)
    })?;
    Ok(HistorySearchOutput {
        query: query.to_string(),
        records: scan.records,
        total_scanned_segments: scan.total_scanned_segments,
        truncated_by_limit: scan.truncated_by_limit,
        malformed_lines_skipped: scan.malformed_lines_skipped,
        unsupported_version_lines: scan.unsupported_version_lines,
    })
}

/// Loads one record by ID using timestamp-indexed segment jumping, plus its parent (if any)
/// and linked child / batch-sibling records.
pub fn show_history(state_dir: &Path, id: &str) -> Result<Option<HistoryShowOutput>> {
    show_history_at(state_dir, id, now_epoch_ms())
}

pub fn show_history_at(
    state_dir: &Path,
    id: &str,
    now_ms: u64,
) -> Result<Option<HistoryShowOutput>> {
    let target_ts_ms =
        parse_history_id_ts_ms(id).ok_or_else(|| anyhow!("invalid history ID format: {id}"))?;
    let Some(access) = open_readonly_access(state_dir)? else {
        return Ok(None);
    };
    let Some(seg_dir) = access.seg_dir.as_ref() else {
        return Ok(None);
    };
    let retention_cutoff_ms =
        now_ms.saturating_sub(u64::from(access.config.retention_days) * 86_400_000);
    if target_ts_ms < retention_cutoff_ms {
        return Ok(None);
    }

    // Jump straight to overlapping segment(s) by embedded millisecond timestamp,
    // retaining the parsed segment so we don't parse it twice when collecting relations.
    let mut found: Option<(usize, HistoryRecord, Vec<HistoryRecord>)> = None;
    for (idx, seg) in access.meta.segments.iter().enumerate() {
        if target_ts_ms < seg.min_ts_ms || target_ts_ms > seg.max_ts_ms {
            continue;
        }
        let (recs, _, _) = read_segment_records(seg_dir, &seg.name)?;
        if let Some(pos) = recs
            .iter()
            .position(|r| r.id == id && r.ts_ms >= retention_cutoff_ms)
        {
            let mut recs = recs;
            let rec = recs.swap_remove(pos);
            found = Some((idx, rec, recs));
            break;
        }
    }
    let Some((seg_idx, record, target_siblings)) = found else {
        return Ok(None);
    };

    // Inspect target segment (already parsed) and adjacent neighbors for parent/child/sibling links.
    let mut parent = None;
    let mut related = Vec::new();
    let mut collect = |candidate: HistoryRecord| {
        if candidate.id == record.id || candidate.ts_ms < retention_cutoff_ms {
            return;
        }
        if record.parent_id.as_deref() == Some(candidate.id.as_str()) {
            parent = Some(candidate);
        } else if candidate.parent_id.as_deref() == Some(record.id.as_str())
            || (record.group_id.is_some() && candidate.group_id == record.group_id)
        {
            related.push(candidate);
        }
    };
    for candidate in target_siblings {
        collect(candidate);
    }
    let start_idx = seg_idx.saturating_sub(1);
    let end_idx = (seg_idx + 1).min(access.meta.segments.len().saturating_sub(1));
    for idx in start_idx..=end_idx {
        if idx == seg_idx {
            continue;
        }
        let (recs, _, _) = read_segment_records(seg_dir, &access.meta.segments[idx].name)?;
        for candidate in recs {
            collect(candidate);
        }
    }
    // If the parent sits outside adjacent segments, jump directly via its embedded timestamp.
    if parent.is_none() {
        if let Some(parent_id) = record.parent_id.as_deref() {
            if let Some(parent_ts_ms) = parse_history_id_ts_ms(parent_id) {
                if parent_ts_ms >= retention_cutoff_ms {
                    for (idx, seg) in access.meta.segments.iter().enumerate() {
                        if (start_idx..=end_idx).contains(&idx)
                            || parent_ts_ms < seg.min_ts_ms
                            || parent_ts_ms > seg.max_ts_ms
                        {
                            continue;
                        }
                        let (recs, _, _) = read_segment_records(seg_dir, &seg.name)?;
                        if let Some(found_parent) = recs
                            .into_iter()
                            .find(|r| r.id == parent_id && r.ts_ms >= retention_cutoff_ms)
                        {
                            parent = Some(found_parent);
                            break;
                        }
                    }
                }
            }
        }
    }

    Ok(Some(HistoryShowOutput {
        record,
        parent,
        related,
    }))
}

/// Builds an honest chronological observation timeline for one URL using the locally keyed
/// HMAC-SHA256 URL hash (falling back to sanitized URL match only if no HMAC key exists).
pub fn timeline_history(
    state_dir: &Path,
    raw_url: &str,
    limit: usize,
) -> Result<HistoryTimelineOutput> {
    timeline_history_at(state_dir, raw_url, limit, now_epoch_ms())
}

pub fn timeline_history_at(
    state_dir: &Path,
    raw_url: &str,
    limit: usize,
    now_ms: u64,
) -> Result<HistoryTimelineOutput> {
    let sanitized =
        sanitize_url(raw_url).ok_or_else(|| anyhow!("invalid http(s) URL: {raw_url}"))?;
    let key = load_hmac_key_readonly(state_dir);
    let target_hmac = key.as_ref().and_then(|k| compute_url_hmac(k, raw_url));

    let Some(access) = open_readonly_access(state_dir)? else {
        return Ok(HistoryTimelineOutput {
            url: sanitized.display,
            url_hmac_matched: false,
            entries: Vec::new(),
        });
    };
    let Some(seg_dir) = access.seg_dir.as_ref() else {
        return Ok(HistoryTimelineOutput {
            url: sanitized.display,
            url_hmac_matched: false,
            entries: Vec::new(),
        });
    };
    let retention_cutoff_ms =
        now_ms.saturating_sub(u64::from(access.config.retention_days) * 86_400_000);
    let effective_limit = if limit == 0 {
        DEFAULT_LIST_LIMIT
    } else {
        limit.min(MAX_QUERY_LIMIT)
    };

    struct RawObs {
        rec: HistoryRecord,
        acquisition_source: AcquisitionSource,
        strategy: Option<String>,
        representation_url: Option<String>,
        extractor_version: Option<String>,
        status_code: Option<u16>,
        content_outcome: Option<String>,
        acquired_sha256: Option<String>,
        projected_text_sha256: Option<String>,
        title: Option<String>,
        evidence: Option<super::model::EvidenceLinkReceipt>,
        query_redacted: bool,
    }

    let mut window: VecDeque<RawObs> = VecDeque::with_capacity(effective_limit);
    let mut evicted_prev: Option<RawObs> = None;
    let mut url_hmac_matched = false;

    let mut push_obs = |obs: RawObs| {
        if window.len() == effective_limit {
            if let Some(evicted) = window.pop_front() {
                if evicted.rec.ok && evicted.acquired_sha256.is_some() {
                    evicted_prev = Some(evicted);
                }
            }
        }
        window.push_back(obs);
    };

    for seg in &access.meta.segments {
        if seg.max_ts_ms < retention_cutoff_ms {
            continue;
        }
        let (recs, _, _) = read_segment_records(seg_dir, &seg.name)?;
        for rec in recs {
            if rec.ts_ms < retention_cutoff_ms {
                continue;
            }
            match &rec.payload {
                HistoryPayload::Fetch(f) => {
                    let is_hmac_hit = target_hmac.is_some() && f.url_hmac == target_hmac;
                    let is_url_hit = !sanitized.query_redacted
                        && !f.final_query_redacted
                        && !f.request_query_redacted
                        && (f.final_url.as_deref() == Some(sanitized.display.as_str())
                            || f.request_url == sanitized.display);
                    if is_hmac_hit || (target_hmac.is_none() && is_url_hit) {
                        if is_hmac_hit {
                            url_hmac_matched = true;
                        }
                        push_obs(RawObs {
                            acquisition_source: f.acquisition_source,
                            strategy: f.strategy.clone(),
                            representation_url: f.representation_url.clone(),
                            extractor_version: f.extractor_version.clone(),
                            status_code: f.status_code,
                            content_outcome: f.content_outcome.clone(),
                            acquired_sha256: f.acquired_sha256.clone(),
                            projected_text_sha256: f.projected_text_sha256.clone(),
                            title: f.title.clone(),
                            evidence: f.evidence.clone(),
                            query_redacted: f.final_query_redacted || f.request_query_redacted,
                            rec,
                        });
                    }
                }
                HistoryPayload::Evidence(e) => {
                    let is_hmac_hit = target_hmac.is_some() && e.url_hmac == target_hmac;
                    let is_url_hit = !sanitized.query_redacted
                        && !e.final_query_redacted
                        && !e.request_query_redacted
                        && (e.final_url.as_deref() == Some(sanitized.display.as_str())
                            || e.request_url == sanitized.display);
                    if is_hmac_hit || (target_hmac.is_none() && is_url_hit) {
                        if is_hmac_hit {
                            url_hmac_matched = true;
                        }
                        push_obs(RawObs {
                            acquisition_source: AcquisitionSource::Network,
                            strategy: Some("evidence_capture".into()),
                            representation_url: None,
                            extractor_version: None,
                            status_code: None,
                            content_outcome: Some("complete".into()),
                            acquired_sha256: e.acquired_sha256.clone(),
                            projected_text_sha256: e.projected_sha256.clone(),
                            title: e.title.clone(),
                            evidence: e.evidence.clone(),
                            query_redacted: e.final_query_redacted || e.request_query_redacted,
                            rec,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // Keep chronological order for honest transition computation using the latest evicted
    // eligible predecessor and the final `url_hmac_matched` bit.
    let mut entries = Vec::with_capacity(window.len());
    let mut prev: Option<&RawObs> = evicted_prev.as_ref();
    for cur in &window {
        let transition = match prev {
            None => TransitionKind::Initial,
            Some(p) => classify_transition(
                p.acquired_sha256.as_deref(),
                p.projected_text_sha256.as_deref(),
                p.strategy.as_deref(),
                p.representation_url.as_deref(),
                p.extractor_version.as_deref(),
                p.query_redacted && !url_hmac_matched,
                cur.acquisition_source,
                cur.acquired_sha256.as_deref(),
                cur.projected_text_sha256.as_deref(),
                cur.strategy.as_deref(),
                cur.representation_url.as_deref(),
                cur.extractor_version.as_deref(),
                cur.query_redacted && !url_hmac_matched,
            ),
        };
        entries.push(TimelineEntry {
            id: cur.rec.id.clone(),
            ts: cur.rec.ts,
            op: cur.rec.op,
            ok: cur.rec.ok,
            transition,
            acquisition_source: cur.acquisition_source,
            strategy: cur.strategy.clone(),
            status_code: cur.status_code,
            content_outcome: cur.content_outcome.clone(),
            acquired_sha256: cur.acquired_sha256.clone(),
            projected_text_sha256: cur.projected_text_sha256.clone(),
            title: cur.title.clone(),
            evidence: cur.evidence.clone(),
        });
        if cur.rec.ok && cur.acquired_sha256.is_some() {
            prev = Some(cur);
        }
    }

    Ok(HistoryTimelineOutput {
        url: sanitized.display,
        url_hmac_matched,
        entries,
    })
}

#[allow(clippy::too_many_arguments)]
fn classify_transition(
    prev_acq: Option<&str>,
    prev_proj: Option<&str>,
    prev_strategy: Option<&str>,
    prev_repr: Option<&str>,
    prev_extractor: Option<&str>,
    prev_ambiguous: bool,
    cur_source: AcquisitionSource,
    cur_acq: Option<&str>,
    cur_proj: Option<&str>,
    cur_strategy: Option<&str>,
    cur_repr: Option<&str>,
    cur_extractor: Option<&str>,
    cur_ambiguous: bool,
) -> TransitionKind {
    if matches!(
        cur_source,
        AcquisitionSource::PageCache | AcquisitionSource::DaemonBuffer
    ) {
        return TransitionKind::CacheReplay;
    }
    if prev_ambiguous || cur_ambiguous {
        return TransitionKind::NotComparable;
    }
    let (Some(pa), Some(ca)) = (prev_acq, cur_acq) else {
        return TransitionKind::NotComparable;
    };
    if pa == ca {
        if prev_extractor != cur_extractor || prev_proj != cur_proj {
            return TransitionKind::RepresentationChanged;
        }
        return TransitionKind::Unchanged;
    }
    if prev_repr != cur_repr || prev_strategy != cur_strategy {
        return TransitionKind::RepresentationChanged;
    }
    match (prev_proj, cur_proj) {
        (Some(pp), Some(cp)) if pp == cp => TransitionKind::SourceBytesOnly,
        (Some(_), Some(_)) => TransitionKind::ProjectedTextChanged,
        _ => TransitionKind::SourceBytesOnly,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_parser_handles_hours_days_calendar_and_rejects_bad_inputs() {
        let now = 1_798_060_800_000u64; // 2026-12-23T21:20:00Z
        assert_eq!(
            parse_window_cutoff_ms("24h", now).unwrap(),
            now - 86_400_000
        );
        assert_eq!(
            parse_window_cutoff_ms("7d", now).unwrap(),
            now - 7 * 86_400_000
        );
        assert_eq!(parse_window_cutoff_ms("all", now).unwrap(), 0);
        assert!(parse_window_cutoff_ms("2026-12", now).is_ok());
        assert!(parse_window_cutoff_ms("2026-12-01", now).is_ok());
        assert!(parse_window_cutoff_ms("0h", now).is_err());
        assert!(parse_window_cutoff_ms("2026-02-30", now).is_err());
        assert!(parse_window_cutoff_ms("nonsense", now).is_err());
    }

    #[test]
    fn search_tokenizer_handles_quoted_phrases_and_terms() {
        assert_eq!(
            tokenize_search_query(r#""rate limit" retry "v3.2""#),
            vec!["rate limit", "retry", "v3.2"]
        );
    }

    #[test]
    fn transition_classifier_separates_cache_nonce_text_and_representation() {
        assert_eq!(
            classify_transition(
                Some("aaa"),
                Some("p1"),
                Some("cronet"),
                None,
                Some("e7"),
                false,
                AcquisitionSource::PageCache,
                Some("aaa"),
                Some("p1"),
                Some("cronet"),
                None,
                Some("e7"),
                false,
            ),
            TransitionKind::CacheReplay
        );
        assert_eq!(
            classify_transition(
                Some("aaa"),
                Some("p1"),
                Some("cronet"),
                None,
                Some("e7"),
                false,
                AcquisitionSource::Network,
                Some("bbb"),
                Some("p1"),
                Some("cronet"),
                None,
                Some("e7"),
                false,
            ),
            TransitionKind::SourceBytesOnly
        );
        assert_eq!(
            classify_transition(
                Some("aaa"),
                Some("p1"),
                Some("cronet"),
                None,
                Some("e7"),
                false,
                AcquisitionSource::Network,
                Some("bbb"),
                Some("p2"),
                Some("cronet"),
                None,
                Some("e7"),
                false,
            ),
            TransitionKind::ProjectedTextChanged
        );
        assert_eq!(
            classify_transition(
                Some("aaa"),
                Some("p1"),
                Some("cronet"),
                None,
                Some("e7"),
                false,
                AcquisitionSource::Network,
                Some("bbb"),
                Some("p2"),
                Some("cef"),
                None,
                Some("e7"),
                false,
            ),
            TransitionKind::RepresentationChanged
        );
    }

    #[test]
    fn bounded_timeline_matches_full_scan_and_preserves_evicted_eligible_predecessor() {
        use super::super::model::{FetchObservation, HistoryMode};
        use super::super::storage::{
            capture_history_ticket, update_history_config, HistoryConfigUpdate,
        };
        use super::super::HistoryRecorder;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let state = std::path::PathBuf::from(format!(
            "/tmp/pleb-t-{}-hq-timeline-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&state);
        crate::fs_private::ensure_private_dir(&state).unwrap();
        update_history_config(
            &state,
            HistoryConfigUpdate {
                mode: Some(HistoryMode::Metadata),
                ..Default::default()
            },
        )
        .unwrap();

        let url = "https://example.org/doc?token=secret";
        let ticket = capture_history_ticket(&state);
        let rec = HistoryRecorder::from_ticket(&state, CallerSurface::Cli, None, ticket);
        let record = |ok: bool, acq: Option<&str>, proj: Option<&str>| {
            rec.record_fetch(&FetchObservation {
                request_url: url.into(),
                final_url: Some(url.into()),
                ok,
                strategy: Some("http1".into()),
                extractor_version: Some("e8".into()),
                acquired_sha256: acq.map(str::to_owned),
                projected_text_sha256: proj.map(str::to_owned),
                ..Default::default()
            })
            .unwrap();
        };

        // Evicted eligible predecessor, followed by two ineligible evicted entries.
        record(true, Some("aaa"), Some("p1"));
        record(false, Some("bad"), Some("p_bad"));
        record(true, None, None);
        // Window of limit=2: first must classify against "aaa"/"p1" (not Initial).
        record(true, Some("bbb"), Some("p2"));
        record(true, Some("bbb"), Some("p2"));

        let now = now_epoch_ms();
        let full = timeline_history_at(&state, url, 20, now).unwrap();
        let bounded = timeline_history_at(&state, url, 2, now).unwrap();
        assert!(full.url_hmac_matched);
        assert_eq!(bounded.url_hmac_matched, full.url_hmac_matched);
        assert_eq!(bounded.url, full.url);
        assert_eq!(bounded.entries.len(), 2);
        assert_eq!(
            bounded.entries.as_slice(),
            &full.entries[full.entries.len() - 2..]
        );
        assert_eq!(
            bounded.entries[0].transition,
            TransitionKind::ProjectedTextChanged
        );
        assert_eq!(bounded.entries[1].transition, TransitionKind::Unchanged);

        // Fallback URL-match path when no HMAC key is present.
        let plain_url = "https://example.org/plain";
        let ticket2 = capture_history_ticket(&state);
        let rec2 = HistoryRecorder::from_ticket(&state, CallerSurface::Cli, None, ticket2);
        rec2.record_fetch(&FetchObservation {
            request_url: plain_url.into(),
            final_url: Some(plain_url.into()),
            ok: false,
            strategy: Some("http1".into()),
            acquired_sha256: Some("skip".into()),
            projected_text_sha256: Some("skip".into()),
            ..Default::default()
        })
        .unwrap();
        rec2.record_fetch(&FetchObservation {
            request_url: plain_url.into(),
            final_url: Some(plain_url.into()),
            ok: true,
            strategy: Some("http1".into()),
            acquired_sha256: Some("ccc".into()),
            projected_text_sha256: Some("p3".into()),
            ..Default::default()
        })
        .unwrap();
        let _ = std::fs::remove_file(state.join("history/key.bin"));
        let plain_full = timeline_history_at(&state, plain_url, 20, now).unwrap();
        let plain_bounded = timeline_history_at(&state, plain_url, 1, now).unwrap();
        assert!(!plain_bounded.url_hmac_matched);
        assert_eq!(plain_bounded.entries.as_slice(), &plain_full.entries[1..]);
        assert_eq!(plain_bounded.entries[0].transition, TransitionKind::Initial);

        let _ = std::fs::remove_dir_all(&state);
    }
}
