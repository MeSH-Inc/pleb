//! Lower-layer (Layer 5) write-side usage accounting, failure redaction, and ledger storage.
//!
//! Separated from Layer-10 `crate::stats` (query/reporting and disk-footprint scanning) so
//! `fetch`, `crawl`, and `search` record usage events and redacted failures strictly downward.

pub mod model;
pub mod storage;

use std::path::Path;

use crate::calendar::now_unix_secs;
use crate::surface::CallerSurface;

pub use model::{
    ExaVariant, FailureEntry, FailureLogMode, FailureOp, FetchOutcomeKind, ProviderCallOutcome,
    SearchModeKind, StatsEvent, SurgicalFlags,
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
pub async fn record_stats_async(ctx: &dyn crate::runtime::Acquisition, event: StatsEvent) {
    let Some(ctx) = ctx.anonymous() else {
        return;
    };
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
    ctx: &dyn crate::runtime::Acquisition,
    build: impl FnOnce(CallerSurface) -> PendingFailure,
) {
    let Some(ctx) = ctx.anonymous() else {
        return;
    };
    let pending = build(ctx.config.caller_surface);
    let state_dir = ctx.config.state_dir.clone();
    let _ = ctx
        .spawn_blocking_tracked(move || pending.record(&state_dir))
        .await;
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

/// Returns normalized `scheme://host[:port]` for `http`/`https` URLs, or `"redacted-origin"`.
pub(crate) fn sanitize_capture_origin(raw: &str) -> String {
    let Ok(parsed) = url::Url::parse(raw) else {
        return "redacted-origin".to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return "redacted-origin".to_string();
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        "redacted-origin".to_string()
    } else {
        origin
    }
}

/// Returns `scheme://host[:port]/path` for `http`/`https` URLs (stripping query, fragment, userinfo).
pub fn diagnostic_path(raw: &str) -> String {
    let origin = sanitize_capture_origin(raw);
    match url::Url::parse(raw) {
        Ok(url) if origin != "redacted-origin" && raw != origin => {
            format!("{origin}{}", url.path())
        }
        _ => origin,
    }
}

/// Redacts a URL according to `mode`:
/// - `FailureLogMode::Off`: `None`
/// - `FailureLogMode::Host`: `scheme://host[:port]` (strips path, query, fragment, userinfo)
/// - `FailureLogMode::On`: `scheme://host[:port]/path` (strips query, fragment, userinfo)
pub(crate) fn sanitize_failure_target(raw: &str, mode: FailureLogMode) -> Option<String> {
    let sanitized = match mode {
        FailureLogMode::Off => return None,
        FailureLogMode::Host => sanitize_capture_origin(raw),
        FailureLogMode::On => diagnostic_path(raw),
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
    pub(crate) status: Option<u16>,
    pub(crate) strategy: Option<String>,
    pub(crate) escalated: bool,
    timing_ms: u64,
    pub(crate) raw_target: Option<String>,
    pub(crate) raw_detail: Option<String>,
    pub(crate) detail_is_presanitized: bool,
}

impl PendingFailure {
    pub(crate) fn new(
        surface: CallerSurface,
        op: FailureOp,
        kind: impl Into<String>,
        timing_ms: u64,
    ) -> Self {
        Self {
            ts: now_unix_secs(),
            surface,
            op,
            kind: kind.into(),
            status: None,
            strategy: None,
            escalated: false,
            timing_ms,
            raw_target: None,
            raw_detail: None,
            detail_is_presanitized: false,
        }
    }

    pub(crate) fn from_extract_failure(
        surface: CallerSurface,
        kind: &str,
        url: Option<&str>,
        detail: &str,
        timing_ms: u64,
    ) -> Self {
        let mut pending = Self::new(surface, FailureOp::Extract, kind, timing_ms);
        pending.raw_target = url.map(str::to_string);
        pending.raw_detail = Some(detail.to_string());
        pending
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
