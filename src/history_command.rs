//! CLI dispatch for `pleb history` (`docs/70-opt-in-research-history.md`).
//!
//! Offline subcommands (`list`, `search`, `show`, `timeline`, `export`, `delete`,
//! `prune`, `clear`, `config`) execute synchronously without starting a Tokio runtime.
//! Only `promote` requires the async network runtime for strict `public_only` evidence capture.

use std::process::ExitCode;

use pleb::arguments::Sha256Digest;
use pleb::cli::{HistoryAction, HistoryExportFormat};
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::evidence::{self, McpAccess};
use pleb::history::{
    self, CustodyLevel, HistoryConfigUpdate, HistoryPayload, HistoryPromoteOutput,
    HistoryQueryFilter, DEFAULT_LIST_LIMIT,
};

use crate::evidence_command::SyncDispatch;
use crate::{print_json, CliError};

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

    let state_dir = &config.state_dir;
    let res = match action {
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
            if json && jsonl {
                Err(CliError::invalid_input(
                    "the argument '--json' cannot be used with '--jsonl'",
                ))
            } else {
                let now_ms = history::now_epoch_ms();
                let since_ms = match since.as_deref() {
                    Some(raw) => match history::parse_window_cutoff_ms(raw, now_ms) {
                        Ok(ms) => Some(ms),
                        Err(err) => {
                            return SyncDispatch::Done(Err(CliError::invalid_input(
                                err.to_string(),
                            )))
                        }
                    },
                    None => None,
                };
                let filter = HistoryQueryFilter {
                    since_ms,
                    op,
                    domain,
                    surface,
                    client,
                    tag,
                    failed_only: failed,
                    limit,
                };
                match history::list_history_at(state_dir, &filter, now_ms) {
                    Ok(out) => {
                        if json {
                            print_json(&out).map(|()| ExitCode::SUCCESS)
                        } else if jsonl {
                            emit_jsonl(&out.records)
                        } else {
                            print!("{}", history::format_history_list(&out));
                            Ok(ExitCode::SUCCESS)
                        }
                    }
                    Err(err) => Err(CliError::invalid_input(err.to_string())),
                }
            }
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
            if json && jsonl {
                Err(CliError::invalid_input(
                    "the argument '--json' cannot be used with '--jsonl'",
                ))
            } else {
                let now_ms = history::now_epoch_ms();
                let since_ms = match since.as_deref() {
                    Some(raw) => match history::parse_window_cutoff_ms(raw, now_ms) {
                        Ok(ms) => Some(ms),
                        Err(err) => {
                            return SyncDispatch::Done(Err(CliError::invalid_input(
                                err.to_string(),
                            )))
                        }
                    },
                    None => None,
                };
                let filter = HistoryQueryFilter {
                    since_ms,
                    op,
                    domain,
                    surface,
                    client,
                    tag,
                    failed_only: failed,
                    limit,
                };
                match history::search_history_at(state_dir, &query, &filter, now_ms) {
                    Ok(out) => {
                        if json {
                            print_json(&out).map(|()| ExitCode::SUCCESS)
                        } else if jsonl {
                            emit_jsonl(&out.records)
                        } else {
                            print!("{}", history::format_history_search(&out));
                            Ok(ExitCode::SUCCESS)
                        }
                    }
                    Err(err) => Err(CliError::invalid_input(err.to_string())),
                }
            }
        }
        HistoryAction::Show { id } => match history::show_history(state_dir, &id) {
            Ok(Some(out)) => {
                if json {
                    print_json(&out).map(|()| ExitCode::SUCCESS)
                } else {
                    print!("{}", history::format_history_show(&out));
                    Ok(ExitCode::SUCCESS)
                }
            }
            Ok(None) => Err(CliError::runtime(
                "not_found",
                format!("history entry not found: {id}"),
            )),
            Err(err) => Err(CliError::invalid_input(err.to_string())),
        },
        HistoryAction::Timeline { url, limit } => {
            match history::timeline_history(state_dir, &url, limit) {
                Ok(out) => {
                    if json {
                        print_json(&out).map(|()| ExitCode::SUCCESS)
                    } else {
                        print!("{}", history::format_history_timeline(&out));
                        Ok(ExitCode::SUCCESS)
                    }
                }
                Err(err) => Err(CliError::invalid_input(err.to_string())),
            }
        }
        HistoryAction::Export {
            since,
            op,
            domain,
            tag,
            limit,
            format,
        } => {
            let now_ms = history::now_epoch_ms();
            let since_ms = match since.as_deref() {
                Some(raw) => match history::parse_window_cutoff_ms(raw, now_ms) {
                    Ok(ms) => Some(ms),
                    Err(err) => {
                        return SyncDispatch::Done(Err(CliError::invalid_input(err.to_string())))
                    }
                },
                None => None,
            };
            let filter = HistoryQueryFilter {
                since_ms,
                op,
                domain,
                surface: None,
                client: None,
                tag,
                failed_only: false,
                limit,
            };
            match history::list_history_at(state_dir, &filter, now_ms) {
                Ok(out) => {
                    if json {
                        print_json(&out).map(|()| ExitCode::SUCCESS)
                    } else {
                        match format {
                            HistoryExportFormat::Md => {
                                print!("{}", history::format_history_export_markdown(&out.records));
                                Ok(ExitCode::SUCCESS)
                            }
                            HistoryExportFormat::Jsonl => emit_jsonl(&out.records),
                        }
                    }
                }
                Err(err) => Err(CliError::invalid_input(err.to_string())),
            }
        }
        HistoryAction::Delete { ids, domain } => {
            let outcome = if let Some(host) = domain {
                history::delete_by_domain(state_dir, &host)
            } else {
                history::delete_by_ids(state_dir, &ids)
            };
            match outcome {
                Ok(del) => {
                    if json {
                        print_json(&del).map(|()| ExitCode::SUCCESS)
                    } else if !quiet {
                        print!("{}", history::format_delete_outcome(&del));
                        Ok(ExitCode::SUCCESS)
                    } else {
                        Ok(ExitCode::SUCCESS)
                    }
                }
                Err(err) => Err(CliError::invalid_input(err.to_string())),
            }
        }
        HistoryAction::Prune { before } => {
            let now_ms = history::now_epoch_ms();
            let cutoff_ms = match before.as_deref() {
                Some(raw) => match history::parse_window_cutoff_ms(raw, now_ms) {
                    Ok(ms) => ms,
                    Err(err) => {
                        return SyncDispatch::Done(Err(CliError::invalid_input(err.to_string())))
                    }
                },
                None => {
                    let eff = history::resolve_history_config(state_dir);
                    now_ms.saturating_sub(u64::from(eff.retention_days) * 86_400_000)
                }
            };
            match history::prune_history_before(state_dir, cutoff_ms) {
                Ok(outcome) => {
                    if json {
                        print_json(&outcome).map(|()| ExitCode::SUCCESS)
                    } else if !quiet {
                        print!("{}", history::format_prune_outcome(&outcome));
                        Ok(ExitCode::SUCCESS)
                    } else {
                        Ok(ExitCode::SUCCESS)
                    }
                }
                Err(err) => Err(CliError::runtime("runtime_error", err)),
            }
        }
        HistoryAction::Clear { all } => match history::clear_history(state_dir, all) {
            Ok(outcome) => {
                if json {
                    print_json(&outcome).map(|()| ExitCode::SUCCESS)
                } else if !quiet {
                    print!("{}", history::format_clear_outcome(&outcome));
                    Ok(ExitCode::SUCCESS)
                } else {
                    Ok(ExitCode::SUCCESS)
                }
            }
            Err(err) => Err(CliError::runtime("runtime_error", err)),
        },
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
            let result = if mutates {
                let max_total_bytes = match max_mb {
                    Some(mb) => match mb.checked_mul(1024 * 1024) {
                        Some(b) => Some(b),
                        None => {
                            return SyncDispatch::Done(Err(CliError::invalid_input(
                                "max_mb overflowed",
                            )))
                        }
                    },
                    None => None,
                };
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
            };
            match result {
                Ok(cfg) => {
                    if json {
                        print_json(&cfg).map(|()| ExitCode::SUCCESS)
                    } else if !quiet {
                        print!("{}", history::format_history_config(&cfg));
                        Ok(ExitCode::SUCCESS)
                    } else {
                        Ok(ExitCode::SUCCESS)
                    }
                }
                Err(err) => Err(CliError::invalid_input(err.to_string())),
            }
        }
        HistoryAction::Promote { .. } => unreachable!("promote dispatches async"),
    };
    SyncDispatch::Done(res)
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

    let shown = history::show_history(&config.state_dir, &id)
        .map_err(|err| CliError::invalid_input(err.to_string()))?
        .ok_or_else(|| CliError::runtime("not_found", format!("history entry not found: {id}")))?;

    let rec = &shown.record;
    if rec.custody == CustodyLevel::OriginOnly {
        return Err(CliError::invalid_input(
            "cannot promote a degraded origin-only receipt; run `pleb evidence capture` with the full URL explicitly",
        ));
    }

    let (target_url, recorded_sha) = match &rec.payload {
        HistoryPayload::Fetch(f) => {
            let (url, redacted) = match f.final_url.as_deref() {
                Some(u) => (u, f.final_query_redacted),
                None => (f.request_url.as_str(), f.request_query_redacted),
            };
            if redacted {
                return Err(CliError::invalid_input(
                    "cannot promote a receipt whose URL had sensitive query parameters redacted",
                ));
            }
            (url.to_string(), f.acquired_sha256.clone())
        }
        HistoryPayload::Evidence(e) => {
            let (url, redacted) = match e.final_url.as_deref() {
                Some(u) => (u, e.final_query_redacted),
                None => (e.request_url.as_str(), e.request_query_redacted),
            };
            if redacted {
                return Err(CliError::invalid_input(
                    "cannot promote a receipt whose URL had sensitive query parameters redacted",
                ));
            }
            (url.to_string(), e.acquired_sha256.clone())
        }
        HistoryPayload::Search(_) | HistoryPayload::Crawl(_) | HistoryPayload::Map(_) => {
            return Err(CliError::invalid_input(
                "promote requires a fetch or evidence receipt; inspect URLs with `pleb history show <ID>` and capture explicitly with `pleb evidence capture`",
            ));
        }
    };

    let expected_sha256 = if require_exact {
        let Some(ref digest_hex) = recorded_sha else {
            return Err(CliError::invalid_input(
                "--require-exact cannot verify this receipt because no recorded acquired_sha256 digest is present",
            ));
        };
        Some(
            digest_hex.parse::<Sha256Digest>().map_err(|err| {
                CliError::invalid_input(format!("invalid recorded digest: {err}"))
            })?,
        )
    } else {
        None
    };

    let ctx = RuntimeContext::new(config).map_err(|e| CliError::runtime("context_error", e))?;
    let captured = evidence::ops::capture_public_snapshot(
        &ctx,
        &collection,
        &target_url,
        expected_sha256,
        None,
        McpAccess::None,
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
        history_id: rec.id.clone(),
        target_url,
        collection: captured.collection.to_string(),
        snapshot_id: captured.snapshot_id.to_string(),
        citation: captured.citation.clone(),
        recorded_acquired_sha256: recorded_sha,
        captured_acquired_sha256: captured_sha,
        digest_matched,
        status: status.to_string(),
    };

    if json {
        print_json(&out)?;
    } else if !quiet {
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
    }
    Ok(ExitCode::SUCCESS)
}

fn emit_jsonl(records: &[history::HistoryRecord]) -> Result<ExitCode, CliError> {
    for rec in records {
        let encoded =
            serde_json::to_string(rec).map_err(|e| CliError::runtime("serialization_error", e))?;
        println!("{encoded}");
    }
    Ok(ExitCode::SUCCESS)
}
