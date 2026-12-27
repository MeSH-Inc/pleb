//! CLI dispatch for `pleb history` (`docs/70-opt-in-research-history.md`).
//!
//! Offline subcommands run synchronously without Tokio; only `promote` needs async capture.

use std::process::ExitCode;

use pleb::cli::{HistoryAction, HistoryExportFormat};
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::evidence::{self, McpAccess};
use pleb::history::{
    self, CustodyLevel, HistoryConfigUpdate, HistoryPayload, HistoryPromoteOutput,
    HistoryQueryFilter, DEFAULT_LIST_LIMIT,
};
use pleb::surface::{CliRuntimeErrorKind, Sha256Digest};
use serde::Serialize;

use crate::cli_output::{emit_output, print_json, CliError};
use crate::evidence_command::SyncDispatch;

pub(crate) fn uses_jsonl(action: &Option<HistoryAction>) -> bool {
    matches!(
        action,
        Some(
            HistoryAction::List { jsonl: true, .. }
                | HistoryAction::Search { jsonl: true, .. }
                | HistoryAction::Export {
                    format: HistoryExportFormat::Jsonl,
                    ..
                }
        )
    )
}

fn history_error(err: anyhow::Error) -> CliError {
    if err.is::<history::InvalidHistoryInput>() {
        CliError::invalid_input(err.to_string())
    } else {
        CliError::runtime(CliRuntimeErrorKind::RuntimeError, err)
    }
}

fn parse_optional_since_ms(since: Option<&str>, now_ms: u64) -> Result<Option<u64>, CliError> {
    since
        .map(|raw| {
            history::parse_window_cutoff_ms(raw, now_ms)
                .map_err(|err| CliError::invalid_input(err.to_string()))
        })
        .transpose()
}

fn build_filter(
    since: Option<&str>,
    op: Option<pleb::history::HistoryOp>,
    domain: Option<String>,
    tag: Option<String>,
    limit: usize,
    json: bool,
    jsonl: bool,
) -> Result<(u64, HistoryQueryFilter), CliError> {
    if json && jsonl {
        return Err(CliError::invalid_input(
            "the argument '--json' cannot be used with '--jsonl'",
        ));
    }
    let now_ms = history::now_epoch_ms();
    let since_ms = parse_optional_since_ms(since, now_ms)?;
    Ok((
        now_ms,
        HistoryQueryFilter {
            since_ms,
            op,
            domain,
            surface: None,
            client: None,
            tag,
            failed_only: false,
            limit,
        },
    ))
}

fn emit_query<T: Serialize>(
    json: bool,
    jsonl: bool,
    records: &[history::HistoryRecord],
    value: &T,
    format_text: fn(&T) -> String,
) -> Result<ExitCode, CliError> {
    if jsonl {
        emit_jsonl(records)
    } else {
        emit_output(json, false, value, |v| print!("{}", format_text(v)))
    }
}

pub fn try_run_sync(
    action: Option<HistoryAction>,
    config: &RuntimeConfig,
    quiet: bool,
    json: bool,
) -> SyncDispatch<HistoryAction> {
    let action = action.unwrap_or(HistoryAction::List {
        since: None,
        op: None,
        domain: None,
        surface: None,
        client: None,
        tag: None,
        failed: false,
        limit: DEFAULT_LIST_LIMIT,
        jsonl: false,
    });
    if matches!(action, HistoryAction::Promote { .. }) {
        return SyncDispatch::Async(Box::new(action));
    }
    SyncDispatch::Done(run_sync_inner(action, &config.state_dir, quiet, json))
}

fn run_sync_inner(
    action: HistoryAction,
    state_dir: &std::path::Path,
    quiet: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    match action {
        HistoryAction::List {
            since,
            op,
            domain,
            surface,
            client,
            tag,
            failed,
            limit,
            jsonl,
        } => {
            let (now_ms, mut filter) =
                build_filter(since.as_deref(), op, domain, tag, limit, json, jsonl)?;
            (filter.surface, filter.client, filter.failed_only) = (surface, client, failed);
            let out =
                history::list_history_at(state_dir, &filter, now_ms).map_err(history_error)?;
            emit_query(
                json,
                jsonl,
                &out.records,
                &out,
                history::format_history_list,
            )
        }
        HistoryAction::Search {
            query,
            since,
            op,
            domain,
            surface,
            client,
            tag,
            failed,
            limit,
            jsonl,
        } => {
            let (now_ms, mut filter) =
                build_filter(since.as_deref(), op, domain, tag, limit, json, jsonl)?;
            (filter.surface, filter.client, filter.failed_only) = (surface, client, failed);
            let out = history::search_history_at(state_dir, &query, &filter, now_ms)
                .map_err(history_error)?;
            emit_query(
                json,
                jsonl,
                &out.records,
                &out,
                history::format_history_search,
            )
        }
        HistoryAction::Show { id } => {
            let out = history::show_history(state_dir, &id)
                .map_err(history_error)?
                .ok_or_else(|| {
                    CliError::runtime(
                        CliRuntimeErrorKind::NotFound,
                        format!("history entry not found: {id}"),
                    )
                })?;
            emit_output(json, false, &out, |v| {
                print!("{}", history::format_history_show(v))
            })
        }
        HistoryAction::Timeline { url, limit } => {
            let out = history::timeline_history(state_dir, &url, limit).map_err(history_error)?;
            emit_output(json, false, &out, |v| {
                print!("{}", history::format_history_timeline(v))
            })
        }
        HistoryAction::Export {
            since,
            op,
            domain,
            tag,
            limit,
            format,
        } => {
            let (now_ms, filter) =
                build_filter(since.as_deref(), op, domain, tag, limit, false, false)?;
            let out =
                history::list_history_at(state_dir, &filter, now_ms).map_err(history_error)?;
            if json {
                print_json(&out).map(|()| ExitCode::SUCCESS)
            } else if matches!(format, HistoryExportFormat::Jsonl) {
                emit_jsonl(&out.records)
            } else {
                print!("{}", history::format_history_export_markdown(&out.records));
                Ok(ExitCode::SUCCESS)
            }
        }
        HistoryAction::Delete { ids, domain } => {
            let del = match domain {
                Some(host) => history::delete_by_domain(state_dir, &host),
                None => history::delete_by_ids(state_dir, &ids),
            }
            .map_err(history_error)?;
            emit_output(json, quiet, &del, |v| {
                print!("{}", history::format_delete_outcome(v))
            })
        }
        HistoryAction::Prune { before } => {
            let now_ms = history::now_epoch_ms();
            let cutoff_ms = parse_optional_since_ms(before.as_deref(), now_ms)?;
            let outcome =
                history::prune_history(state_dir, cutoff_ms, now_ms).map_err(history_error)?;
            emit_output(json, quiet, &outcome, |v| {
                print!("{}", history::format_prune_outcome(v))
            })
        }
        HistoryAction::Clear { all } => {
            let outcome = history::clear_history(state_dir, all)
                .map_err(|err| CliError::runtime(CliRuntimeErrorKind::RuntimeError, err))?;
            emit_output(json, quiet, &outcome, |v| {
                print!("{}", history::format_clear_outcome(v))
            })
        }
        HistoryAction::Config {
            mode,
            record_queries,
            record_excerpts,
            include_local,
            retention_days,
            max_mb,
            exclude_domains,
            clear_excluded_domains,
        } => {
            let mutates = mode.is_some()
                || record_queries.is_some()
                || record_excerpts.is_some()
                || include_local.is_some()
                || retention_days.is_some()
                || max_mb.is_some()
                || !exclude_domains.is_empty()
                || clear_excluded_domains;
            let cfg = if mutates {
                let max_total_bytes = max_mb
                    .map(|mb| {
                        mb.checked_mul(1024 * 1024)
                            .ok_or_else(|| CliError::invalid_input("max_mb overflowed"))
                    })
                    .transpose()?;
                history::update_history_config(
                    state_dir,
                    HistoryConfigUpdate {
                        mode,
                        record_queries,
                        record_excerpts: record_excerpts.map(Some),
                        include_local,
                        retention_days,
                        max_total_bytes,
                        add_exclude_domains: exclude_domains,
                        clear_exclude_domains: clear_excluded_domains,
                    },
                )
            } else {
                Ok(history::resolve_history_config(state_dir))
            }
            .map_err(history_error)?;
            emit_output(json, quiet, &cfg, |v| {
                print!("{}", history::format_history_config(v))
            })
        }
        HistoryAction::Promote { .. } => unreachable!("promote dispatches async"),
    }
}

pub async fn run_async(
    action: HistoryAction,
    config: RuntimeConfig,
    quiet: bool,
    json: bool,
) -> Result<ExitCode, CliError> {
    let HistoryAction::Promote {
        id,
        collection,
        require_exact,
        ..
    } = action
    else {
        unreachable!("only promote runs asynchronously");
    };
    let rec = history::show_history(&config.state_dir, &id)
        .map_err(history_error)?
        .ok_or_else(|| {
            CliError::runtime(
                CliRuntimeErrorKind::NotFound,
                format!("history entry not found: {id}"),
            )
        })?
        .record;
    if rec.custody == CustodyLevel::OriginOnly {
        return Err(CliError::invalid_input(
            "cannot promote a degraded origin-only receipt; run `pleb evidence capture` with the full URL explicitly",
        ));
    }
    let (target_url, redacted, url_truncated, recorded_sha, recorded_hmac) = match &rec.payload {
        HistoryPayload::Fetch(f) => {
            let (u, r) = f
                .final_url
                .as_deref()
                .map_or((f.request_url.as_str(), f.request_query_redacted), |u| {
                    (u, f.final_query_redacted)
                });
            (
                u,
                r,
                f.url_truncated,
                f.acquired_sha256.clone(),
                f.url_hmac.as_deref(),
            )
        }
        HistoryPayload::Evidence(e) => {
            let (u, r) = e
                .final_url
                .as_deref()
                .map_or((e.request_url.as_str(), e.request_query_redacted), |u| {
                    (u, e.final_query_redacted)
                });
            (
                u,
                r,
                e.url_truncated,
                e.acquired_sha256.clone(),
                e.url_hmac.as_deref(),
            )
        }
        HistoryPayload::Search(_) | HistoryPayload::Crawl(_) | HistoryPayload::Map(_) => {
            return Err(CliError::invalid_input(
                "promote requires a fetch or evidence receipt; inspect URLs with `pleb history show <ID>` and capture explicitly with `pleb evidence capture`",
            ));
        }
    };
    if url_truncated || target_url.len() > history::redact::MAX_URL_BYTES {
        return Err(CliError::invalid_input(
            "cannot promote a receipt whose URL was truncated; run `pleb evidence capture` with the full URL explicitly",
        ));
    }
    if redacted {
        return Err(CliError::invalid_input(
            "cannot promote a receipt whose URL had sensitive query parameters redacted",
        ));
    }
    history::redact::verify_promotion_target(&config.state_dir, target_url, recorded_hmac)
        .map_err(history_error)?;
    let target_url = target_url.to_string();
    let expected_sha256 = if require_exact {
        let hex = recorded_sha.as_deref().ok_or_else(|| {
            CliError::invalid_input(
                "--require-exact cannot verify this receipt because no recorded acquired_sha256 digest is present",
            )
        })?;
        Some(
            hex.parse::<Sha256Digest>().map_err(|err| {
                CliError::invalid_input(format!("invalid recorded digest: {err}"))
            })?,
        )
    } else {
        None
    };

    let ctx = RuntimeContext::new(config)
        .map_err(|e| CliError::runtime(CliRuntimeErrorKind::ContextError, e))?;
    let captured = evidence::ops::capture_public_snapshot_with_unit_limit(
        &ctx,
        &collection,
        &target_url,
        expected_sha256,
        None,
        McpAccess::None,
        0,
    )
    .await
    .map_err(CliError::from)?;
    let captured_sha = captured.provenance.acquired_sha256.clone();
    let digest_matched = recorded_sha
        .as_deref()
        .map(|orig| orig.eq_ignore_ascii_case(&captured_sha));
    let status = match digest_matched {
        Some(true) => "exact_match",
        Some(false) => "drifted",
        None => "captured_unverified_baseline",
    };
    let out = HistoryPromoteOutput {
        history_id: rec.id,
        target_url,
        collection: captured.collection.to_string(),
        snapshot_id: captured.snapshot_id.to_string(),
        citation: captured.citation,
        recorded_acquired_sha256: recorded_sha,
        captured_acquired_sha256: captured_sha,
        digest_matched,
        status: status.to_string(),
    };
    emit_output(json, quiet, &out, |out| {
        println!(
            "Promoted {} -> {} (status: {})",
            out.history_id, out.citation, out.status
        );
        if out.digest_matched == Some(false) {
            eprintln!(
                "Note: live page bytes drifted from recorded digest ({:.12}... -> {:.12}...).",
                out.recorded_acquired_sha256.as_deref().unwrap_or("-"),
                out.captured_acquired_sha256
            );
        }
    })
}

fn emit_jsonl(records: &[history::HistoryRecord]) -> Result<ExitCode, CliError> {
    for rec in records {
        print_json(rec)?;
    }
    Ok(ExitCode::SUCCESS)
}
