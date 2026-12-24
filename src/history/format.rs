//! Terminal-safe human renderers and inert-Markdown exporter for `pleb history`.
//!
//! Defense-in-depth: every remote-derived field (titles, snippets, headings,
//! search results, URLs) is re-sanitized via `sanitize_collapsed_text` on render
//! so stored or pre-existing files can never inject ANSI/OSC/bidi control sequences.

use std::fmt::Write as _;

use crate::calendar::format_rfc3339_utc;
use crate::extract::sanitize_collapsed_text;

use super::model::{EffectiveHistoryConfig, HistoryPayload, HistoryRecord};
use super::query::{
    HistoryListOutput, HistorySearchOutput, HistoryShowOutput, HistoryTimelineOutput,
};
use super::storage::{ClearOutcome, DeleteOutcome, PruneOutcome};

fn safe(s: &str, max_bytes: usize) -> String {
    sanitize_collapsed_text(s, max_bytes)
}

/// Escapes Markdown control characters so untrusted remote titles/snippets cannot
/// forge headings, links, or fenced code blocks in exported Markdown.
fn escape_inert_markdown(raw: &str, max_bytes: usize) -> String {
    let clean = safe(raw, max_bytes);
    let mut out = String::with_capacity(clean.len() + 8);
    for ch in clean.chars() {
        match ch {
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn short_digest(digest: Option<&str>) -> &str {
    match digest {
        Some(d) if d.len() >= 12 => &d[..12],
        Some(d) => d,
        None => "-",
    }
}

pub fn format_history_config(cfg: &EffectiveHistoryConfig) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "History mode: {} (source: {}, persisted: {})",
        cfg.mode.as_str(),
        cfg.source.as_str(),
        cfg.persisted_mode.as_str()
    );
    let _ = writeln!(
        out,
        "  record_queries: {} | record_excerpts: {} | include_local: {}",
        cfg.record_queries, cfg.record_excerpts, cfg.include_local
    );
    let _ = writeln!(
        out,
        "  retention: {}d | cap: {} | config: {}",
        cfg.retention_days,
        format_bytes(cfg.max_total_bytes),
        safe(&cfg.config_path, 200)
    );
    if !cfg.exclude_domains.is_empty() {
        let _ = writeln!(out, "  exclude_domains: {}", cfg.exclude_domains.join(", "));
    }
    if let Some(tag) = cfg.active_tag.as_deref() {
        let _ = writeln!(out, "  active_tag: {tag}");
    }
    let h = &cfg.health;
    let _ = writeln!(
        out,
        "  health: {} segments, {}, ~{} entries, generation {}, dropped {}",
        h.segment_count,
        format_bytes(h.total_bytes),
        h.estimated_entries,
        h.generation,
        h.dropped_records
    );
    if let Some(warn) = cfg.warning.as_deref() {
        let _ = writeln!(out, "  warning: {}", safe(warn, 240));
    }
    out
}

fn format_record_summary_line(rec: &HistoryRecord) -> String {
    let ts = format_rfc3339_utc(rec.ts);
    let status = if rec.ok { "ok" } else { "err" };
    let surface = match rec.client.as_deref() {
        Some(client) => format!("{}/{}", rec.surface.as_str(), safe(client, 24)),
        None => rec.surface.as_str().to_string(),
    };
    let tag = rec
        .tag
        .as_deref()
        .map(|t| format!(" [{t}]"))
        .unwrap_or_default();

    let detail = match &rec.payload {
        HistoryPayload::Fetch(f) => {
            let target = f.final_url.as_deref().unwrap_or(&f.request_url);
            let title = f
                .title
                .as_deref()
                .map(|t| format!(" — {}", safe(t, 80)))
                .unwrap_or_default();
            let strat = f.strategy.as_deref().unwrap_or("-");
            let dig = short_digest(f.acquired_sha256.as_deref());
            format!("{strat} sha:{dig} {}{title}", safe(target, 120))
        }
        HistoryPayload::Search(s) => {
            let q = s
                .query
                .as_deref()
                .map(|q| format!("\"{}\"", safe(q, 80)))
                .unwrap_or_else(|| "<query-omitted>".into());
            let prov = s.provider.as_deref().unwrap_or(&s.requested_provider);
            format!(
                "{prov} {q} ({} hits, ~{} cr)",
                s.total_results, s.estimated_credits
            )
        }
        HistoryPayload::Crawl(c) => {
            format!(
                "{} ({}/{} pages)",
                safe(&c.seed_url, 100),
                c.pages_succeeded,
                c.pages_attempted
            )
        }
        HistoryPayload::Map(m) => {
            format!("{} ({} urls)", safe(&m.seed_url, 100), m.urls_found)
        }
        HistoryPayload::Evidence(e) => {
            let cite = e
                .evidence
                .as_ref()
                .map(|ev| ev.citation.as_str())
                .unwrap_or("-");
            format!(
                "{} -> {}",
                safe(e.final_url.as_deref().unwrap_or(&e.request_url), 90),
                safe(cite, 64)
            )
        }
    };

    format!(
        "{}  {}  {:8} {:3} {:14}{}  {}",
        rec.id,
        ts,
        rec.op.as_str(),
        status,
        surface,
        tag,
        detail
    )
}

pub fn format_history_list(out_data: &HistoryListOutput) -> String {
    if out_data.records.is_empty() {
        return "No matching history entries.\n".to_string();
    }
    let mut out = String::new();
    for rec in &out_data.records {
        let _ = writeln!(out, "{}", format_record_summary_line(rec));
    }
    if out_data.truncated_by_limit {
        let _ = writeln!(
            out,
            "(showing {} newest entries; pass --limit to see more)",
            out_data.records.len()
        );
    }
    out
}

pub fn format_history_search(out_data: &HistorySearchOutput) -> String {
    if out_data.records.is_empty() {
        return format!(
            "No history entries matching \"{}\".\n",
            safe(&out_data.query, 80)
        );
    }
    let mut out = String::new();
    for rec in &out_data.records {
        let _ = writeln!(out, "{}", format_record_summary_line(rec));
    }
    if out_data.truncated_by_limit {
        let _ = writeln!(
            out,
            "(showing {} matches; pass --limit to see more)",
            out_data.records.len()
        );
    }
    out
}

pub fn format_history_show(show: &HistoryShowOutput) -> String {
    let rec = &show.record;
    let mut out = String::new();
    let _ = writeln!(out, "ID:       {}", rec.id);
    let _ = writeln!(out, "Time:     {}", format_rfc3339_utc(rec.ts));
    let _ = writeln!(
        out,
        "Op:       {} | ok: {} | delivery: {:?} | custody: {:?} | timing: {}ms",
        rec.op.as_str(),
        rec.ok,
        rec.delivery,
        rec.custody,
        rec.timing_ms
    );
    let _ = writeln!(
        out,
        "Surface:  {}{}{}",
        rec.surface.as_str(),
        rec.client
            .as_deref()
            .map(|c| format!(" (client: {})", safe(c, 48)))
            .unwrap_or_default(),
        rec.tag
            .as_deref()
            .map(|t| format!(" [tag: {t}]"))
            .unwrap_or_default()
    );
    if rec.untrusted_content {
        let _ = writeln!(
            out,
            "Notice:   contains untrusted remote-derived titles/headings/snippets"
        );
    }

    match &rec.payload {
        HistoryPayload::Fetch(f) => {
            let _ = writeln!(out, "Request:  {}", safe(&f.request_url, 240));
            if let Some(final_url) = f.final_url.as_deref() {
                let _ = writeln!(out, "Final:    {}", safe(final_url, 240));
            }
            if let Some(repr) = f.representation_url.as_deref() {
                let _ = writeln!(out, "Mirror:   {}", safe(repr, 240));
            }
            if let Some(title) = f.title.as_deref() {
                let _ = writeln!(out, "Title:    {}", safe(title, 200));
            }
            let _ = writeln!(
                out,
                "Source:   {:?} | strategy: {} | verified_public_egress: {} | status: {}",
                f.acquisition_source,
                f.strategy.as_deref().unwrap_or("-"),
                f.verified_public_egress,
                f.status_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into())
            );
            let _ = writeln!(
                out,
                "Digests:  acquired={} projected_text={}",
                f.acquired_sha256.as_deref().unwrap_or("-"),
                f.projected_text_sha256.as_deref().unwrap_or("-")
            );
            let _ = writeln!(
                out,
                "Bytes:    raw={} output={} truncated={}",
                format_bytes(f.raw_bytes),
                format_bytes(f.output_bytes),
                f.truncated
            );
            if let Some(outcome) = f.content_outcome.as_deref() {
                let _ = writeln!(
                    out,
                    "Outcome:  content={} focus={}",
                    outcome,
                    f.focus_outcome.as_deref().unwrap_or("-")
                );
            }
            if let Some(ev) = f.evidence.as_ref() {
                let _ = writeln!(out, "Evidence: {} ({})", ev.citation, ev.collection);
            }
            if !f.headings.is_empty() {
                let _ = writeln!(out, "Headings ({}):", f.headings.len());
                for h in &f.headings {
                    let _ = writeln!(out, "  - {}", safe(h, 120));
                }
            }
            if let Some(err) = f.error_kind.as_deref() {
                let _ = writeln!(out, "Error:    {err}");
            }
        }
        HistoryPayload::Search(s) => {
            if let Some(q) = s.query.as_deref() {
                let _ = writeln!(out, "Query:    {}", safe(q, 240));
            }
            let _ = writeln!(
                out,
                "Provider: {} (requested: {}, estimated_credits: {})",
                s.provider.as_deref().unwrap_or("-"),
                s.requested_provider,
                s.estimated_credits
            );
            let _ = writeln!(
                out,
                "Results:  {} shown / {} total (omitted: {})",
                s.results.len(),
                s.total_results,
                s.omitted_results
            );
            for r in &s.results {
                let _ = writeln!(
                    out,
                    "  [{}] {} — {}",
                    r.rank,
                    safe(&r.title, 120),
                    safe(&r.url, 160)
                );
                if let Some(snip) = r.snippet.as_deref() {
                    let _ = writeln!(out, "      {}", safe(snip, 240));
                }
            }
            if let Some(err) = s.error_kind.as_deref() {
                let _ = writeln!(out, "Error:    {err}");
            }
        }
        HistoryPayload::Crawl(c) => {
            let _ = writeln!(out, "Seed:     {}", safe(&c.seed_url, 200));
            let _ = writeln!(
                out,
                "Summary:  depth={} attempted={} ok={} failed={} discovered={}",
                c.depth, c.pages_attempted, c.pages_succeeded, c.pages_failed, c.urls_discovered
            );
            for p in &c.pages {
                let _ = writeln!(
                    out,
                    "  - {} [sha:{}]",
                    safe(&p.url, 140),
                    short_digest(p.acquired_sha256.as_deref())
                );
            }
        }
        HistoryPayload::Map(m) => {
            let _ = writeln!(out, "Seed:     {}", safe(&m.seed_url, 200));
            let _ = writeln!(
                out,
                "Summary:  urls_found={} from_sitemap={} attempted={}",
                m.urls_found, m.from_sitemap, m.pages_attempted
            );
            for u in &m.urls {
                let _ = writeln!(out, "  - {}", safe(u, 160));
            }
        }
        HistoryPayload::Evidence(e) => {
            let _ = writeln!(out, "Request:  {}", safe(&e.request_url, 200));
            if let Some(f) = e.final_url.as_deref() {
                let _ = writeln!(out, "Final:    {}", safe(f, 200));
            }
            if let Some(ev) = e.evidence.as_ref() {
                let _ = writeln!(out, "Evidence: {} ({})", ev.citation, ev.collection);
            }
            let _ = writeln!(
                out,
                "Digests:  acquired={} projected={}",
                e.acquired_sha256.as_deref().unwrap_or("-"),
                e.projected_sha256.as_deref().unwrap_or("-")
            );
        }
    }

    if let Some(parent) = show.parent.as_ref() {
        let _ = writeln!(out, "\nParent:\n  {}", format_record_summary_line(parent));
    }
    if !show.related.is_empty() {
        let _ = writeln!(out, "\nLinked records ({}):", show.related.len());
        for rel in &show.related {
            let _ = writeln!(out, "  {}", format_record_summary_line(rel));
        }
    }
    out
}

pub fn format_history_timeline(tl: &HistoryTimelineOutput) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Timeline for {} (keyed_hmac_matched: {})",
        safe(&tl.url, 200),
        tl.url_hmac_matched
    );
    if tl.entries.is_empty() {
        let _ = writeln!(out, "  No recorded observations.");
        return out;
    }
    for e in &tl.entries {
        let _ = writeln!(
            out,
            "  {}  {}  {:22} src:{:<12?} acq:{} proj:{}  {}",
            format_rfc3339_utc(e.ts),
            e.id,
            e.transition.as_str(),
            e.acquisition_source,
            short_digest(e.acquired_sha256.as_deref()),
            short_digest(e.projected_text_sha256.as_deref()),
            e.title.as_deref().map(|t| safe(t, 80)).unwrap_or_default()
        );
    }
    out
}

/// Exports history entries as inert Markdown with explicit untrusted-content framing.
pub fn format_history_export_markdown(records: &[HistoryRecord]) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# pleb Acquisition History Export");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "> Note: Titles, headings, and snippets below originate from untrusted remote pages or search engines and are escaped as inert text."
    );
    let _ = writeln!(out);
    if records.is_empty() {
        let _ = writeln!(out, "_No matching entries._");
        return out;
    }
    for rec in records {
        let ts = format_rfc3339_utc(rec.ts);
        let _ = writeln!(
            out,
            "- `{}` ({}, `{}`, `{}`)",
            rec.id,
            ts,
            rec.op.as_str(),
            if rec.ok { "ok" } else { "error" }
        );
        match &rec.payload {
            HistoryPayload::Fetch(f) => {
                let target = f.final_url.as_deref().unwrap_or(&f.request_url);
                let _ = writeln!(out, "  - URL: `{}`", safe(target, 240));
                if let Some(title) = f.title.as_deref() {
                    let _ = writeln!(
                        out,
                        "  - Title (untrusted): {}",
                        escape_inert_markdown(title, 200)
                    );
                }
                if let Some(sha) = f.acquired_sha256.as_deref() {
                    let _ = writeln!(out, "  - Acquired SHA-256: `{sha}`");
                }
                if let Some(ev) = f.evidence.as_ref() {
                    let _ = writeln!(out, "  - Evidence: `{}`", safe(&ev.citation, 120));
                }
            }
            HistoryPayload::Search(s) => {
                if let Some(q) = s.query.as_deref() {
                    let _ = writeln!(out, "  - Query: `{}`", safe(q, 240));
                }
                let _ = writeln!(
                    out,
                    "  - Provider: `{}` (estimated credits: {})",
                    s.provider.as_deref().unwrap_or(&s.requested_provider),
                    s.estimated_credits
                );
                for r in &s.results {
                    let _ = writeln!(
                        out,
                        "  - Result {}: {} — `{}`",
                        r.rank,
                        escape_inert_markdown(&r.title, 140),
                        safe(&r.url, 200)
                    );
                }
            }
            HistoryPayload::Crawl(c) => {
                let _ = writeln!(
                    out,
                    "  - Seed: `{}` ({}/{} pages)",
                    safe(&c.seed_url, 200),
                    c.pages_succeeded,
                    c.pages_attempted
                );
            }
            HistoryPayload::Map(m) => {
                let _ = writeln!(
                    out,
                    "  - Seed: `{}` ({} urls discovered)",
                    safe(&m.seed_url, 200),
                    m.urls_found
                );
            }
            HistoryPayload::Evidence(e) => {
                let _ = writeln!(
                    out,
                    "  - URL: `{}`",
                    safe(e.final_url.as_deref().unwrap_or(&e.request_url), 200)
                );
                if let Some(ev) = e.evidence.as_ref() {
                    let _ = writeln!(out, "  - Evidence: `{}`", safe(&ev.citation, 120));
                }
            }
        }
    }
    out
}

pub fn format_delete_outcome(del: &DeleteOutcome) -> String {
    let mut out = format!(
        "Deleted {} record(s), updated {} mixed record(s) ({} nested item(s) removed), removed {} empty segment(s).\n",
        del.removed_records, del.updated_records, del.removed_nested_items, del.removed_segments
    );
    if del.preserved_future_records > 0 {
        let _ = writeln!(
            out,
            "Preserved {} record(s) written by a newer schema version.",
            del.preserved_future_records
        );
    }
    for w in &del.warnings {
        let _ = writeln!(out, "Note: {w}");
    }
    out
}

pub fn format_prune_outcome(p: &PruneOutcome) -> String {
    let mut out = format!(
        "Pruned {} record(s) before {} ({} segment(s) removed, {} reclaimed).\n",
        p.removed_records,
        format_rfc3339_utc(p.cutoff_ts),
        p.removed_segments,
        format_bytes(p.bytes_reclaimed)
    );
    if p.preserved_future_records > 0 {
        let _ = writeln!(
            out,
            "Preserved {} record(s) written by a newer schema version.",
            p.preserved_future_records
        );
    }
    out
}

pub fn format_clear_outcome(c: &ClearOutcome) -> String {
    let mut out = format!(
        "Cleared {} history segment(s) ({} reclaimed; generation {}).\n",
        c.cleared_segments,
        format_bytes(c.bytes_reclaimed),
        c.generation
    );
    if c.config_reset {
        let _ = writeln!(out, "Reset persisted history configuration and HMAC key.");
    }
    out
}
