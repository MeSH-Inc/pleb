use std::io::IsTerminal;
use std::process::ExitCode;

use pleb::arguments::Bounded;
use pleb::cli::EvidenceAction;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::evidence::diff::{diff_evidence, DiffDetails, DiffOutput};
use pleb::evidence::ops::{
    capture_public_snapshot_with_unit_limit, delete_evidence,
    import_local_snapshot_with_unit_limit, init_collection, list_evidence, read_evidence_citation,
    verify_evidence, CaptureOutput, CollectionSummary, ListOutput, CAPTURE_PREVIEW_UNIT_LIMIT,
};
use pleb::evidence::search::{search_evidence_collection, MatchOutcome};
use pleb::evidence::{EvidenceError, McpAccess};
use pleb::surface::CliRuntimeErrorKind;
use serde::Serialize;

use crate::cli_output::{eprintln_terminal_line, format_terminal_stdout, println_terminal};
use crate::{print_json, CliError};

fn plain_title(title: Option<&str>) -> String {
    let title = title
        .unwrap_or_default()
        .replace(char::is_control, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        "(untitled)".into()
    } else {
        title
    }
}

impl From<EvidenceError> for CliError {
    fn from(error: EvidenceError) -> Self {
        if let EvidenceError::Fetch(error) = error {
            let robots = matches!(error, pleb::fetch::FetchError::RobotsDisallowed { .. });
            let mut cli = Self::from_fetch(error);
            if robots {
                let hint = "Evidence capture strictly enforces robots.txt. Choose a permitted URL or use pleb evidence import for authorized local material.";
                cli.hint = Some(hint);
                cli.message.push_str("; hint: ");
                cli.message.push_str(hint);
            }
            return cli;
        }
        Self {
            hint: match error {
                EvidenceError::InvalidCitation(_) => Some("Use cite:<collection>/<snapshot_id>#<locator>[@start..end] (e.g. #doc or #sec:0). Run pleb evidence list <collection> then pleb evidence outline <collection>/<snapshot_id> to copy a valid handle."),
                EvidenceError::NotFound(_) => Some("Run pleb evidence list <collection> then pleb evidence outline <collection>/<snapshot_id> to find valid locators."),
                EvidenceError::UnsupportedSchemaVersion { .. } => Some("Upgrade pleb to read evidence written by a newer schema version."),
                _ => None,
            },
            kind: error.kind(),
            exit_code: error.exit_code() as u8,
            message: match &error {
                EvidenceError::NotFound(value) => match value.parse::<pleb::evidence::CitationHandle>() {
                    Ok(handle) => format!("{error}. Run pleb evidence outline {}/{} to find valid locators.", handle.collection, handle.snapshot_id),
                    Err(_) => error.to_string(),
                },
                _ => error.to_string(),
            },
            block_reason: None,
        }
    }
}

/// Outcome of attempting to execute a CLI command synchronously without a Tokio runtime.
pub enum SyncDispatch<T> {
    Done(Result<ExitCode, CliError>),
    Async(Box<T>),
}

fn evidence_op_kind(action: &EvidenceAction) -> pleb::stats::EvidenceOpKind {
    use pleb::stats::EvidenceOpKind::*;
    match action {
        EvidenceAction::Init(_) => Init,
        EvidenceAction::Capture(_) => Capture,
        EvidenceAction::Import(_) => Import,
        EvidenceAction::Outline(_) => Outline,
        EvidenceAction::Read(_) => Read,
        EvidenceAction::Search(_) => Search,
        EvidenceAction::Diff(_) => Diff,
        EvidenceAction::List(_) => List,
        EvidenceAction::Verify(_) => Verify,
        EvidenceAction::Delete(_) => Delete,
    }
}

/// Dispatches purely synchronous evidence commands without starting a Tokio runtime.
pub fn try_run_sync(
    action: EvidenceAction,
    config: &RuntimeConfig,
    json: bool,
) -> SyncDispatch<EvidenceAction> {
    let state_dir = &config.state_dir;
    let op = evidence_op_kind(&action);
    let res = match action {
        EvidenceAction::Init(args) => (|| {
            let result = init_collection(
                state_dir,
                &args.collection,
                args.max_bytes.get(),
                args.max_snapshots.as_usize(),
                args.mcp_access,
            )?;
            emit(json, &result, |result| print_collection(&result.summary))?;
            Ok(ExitCode::SUCCESS)
        })(),
        EvidenceAction::Read(args) => (|| {
            let result = read_evidence_citation(
                state_dir,
                &args.citation.parse()?,
                args.offset.as_usize(),
                args.max_bytes.map(Bounded::as_usize),
                args.verify_blob,
            )?;
            emit(json, &result, |result| {
                if result.integrity.blob_verified == Some(true) {
                    eprintln_terminal_line(&format!(
                        "Integrity: verified (blob sha256={:.12}..., unit_verified={})",
                        result.provenance.acquired_sha256, result.integrity.unit_verified
                    ));
                }
                println_terminal(&format!("`{}`\n", result.citation));
                if result.truncated {
                    if let Some(offset) = result.next_offset {
                        println!("> Passage truncated. Continue with `--offset {offset}`.\n");
                    } else {
                        println!("> Passage truncated. Increase `--max-bytes` to fit the next character.\n");
                    }
                }
                let rendered =
                    format_terminal_stdout(&result.content, std::io::stdout().is_terminal());
                print!("{rendered}");
                if !rendered.ends_with('\n') {
                    println!();
                }
            })?;
            Ok(ExitCode::SUCCESS)
        })(),
        EvidenceAction::Search(args) => (|| {
            let result = search_evidence_collection(
                state_dir,
                &args.collection,
                args.query.as_str(),
                args.limit.as_usize(),
                args.max_bytes.map(Bounded::as_usize),
            )?;
            emit(json, &result, |result| {
                if result.match_outcome == MatchOutcome::NoMatch {
                    println!("No matching passages in `{}`.", result.collection);
                }
                for hit in &result.matches {
                    let citation = &hit.citation;
                    let snippet = hit
                        .snippet_citation
                        .as_ref()
                        .map(|s| format!(" (snippet `{s}`)"))
                        .unwrap_or_default();
                    println_terminal(&format!(
                        "- `{citation}`{snippet} ({:.6}) [{} | {}]\n\n  {}\n",
                        hit.score,
                        hit.url.as_deref().unwrap_or("local import"),
                        if hit.heading.is_empty() {
                            &hit.locator
                        } else {
                            &hit.heading
                        },
                        hit.snippet.replace('\n', "\n  ")
                    ));
                }
            })?;
            Ok(ExitCode::SUCCESS)
        })(),
        EvidenceAction::Outline(args) => (|| {
            let result = pleb::evidence::ops::outline_snapshot(
                state_dir,
                args.snapshot,
                args.offset,
                args.limit.as_usize(),
            )?;
            emit(json, &result, |r| {
                print_units(
                    &r.units,
                    r.offset,
                    r.unit_count,
                    &r.collection,
                    &r.snapshot_id,
                )
            })?;
            Ok(ExitCode::SUCCESS)
        })(),
        EvidenceAction::List(args) => (|| {
            let result = list_evidence(state_dir, args.collection.as_ref())?;
            emit(json, &result, |result| match result {
                ListOutput::Collections { collections } => {
                    if collections.is_empty() {
                        println!("No evidence collections.");
                    }
                    for collection in collections {
                        print_collection(collection);
                    }
                }
                ListOutput::Snapshots { summary, snapshots } => {
                    print_collection(summary);
                    let stdout_is_tty = std::io::stdout().is_terminal();
                    for snapshot in snapshots {
                        let origin = match snapshot.origin_kind {
                            pleb::evidence::OriginKind::LocalImport => "local import",
                            pleb::evidence::OriginKind::PublicHttp => "public HTTP",
                        };
                        let raw_title = snapshot
                            .title
                            .as_deref()
                            .map(|t| format_terminal_stdout(t, stdout_is_tty));
                        let title = plain_title(raw_title.as_deref());
                        let units = if snapshot.unit_count == 1 {
                            "unit"
                        } else {
                            "units"
                        };
                        let url = snapshot
                            .final_url
                            .as_deref()
                            .map(|url| format!(" {}", format_terminal_stdout(url, stdout_is_tty)))
                            .unwrap_or_default();
                        println!(
                            "- `{}` · {title} · {} {units} · {origin}{url}",
                            format_terminal_stdout(&snapshot.citation, stdout_is_tty),
                            snapshot.unit_count
                        );
                    }
                }
            })?;
            Ok(ExitCode::SUCCESS)
        })(),
        EvidenceAction::Verify(args) => (|| {
            let result = verify_evidence(state_dir, args.collection.as_ref())?;
            emit(json, &result, |result| {
                if result.collections.is_empty() {
                    println!("No evidence collections to verify.");
                    return;
                }
                for report in &result.collections {
                    let status = if report.ok { "OK" } else { "FAILED" };
                    println!(
                        "{status} `{}` · {} snapshots · {} blobs · {} bytes{}",
                        report.collection,
                        report.snapshots_checked,
                        report.blobs_verified,
                        report.total_bytes,
                        if report.orphan_files.is_empty() {
                            String::new()
                        } else {
                            format!(" · {} orphan file(s)", report.orphan_files.len())
                        }
                    );
                    for issue in &report.issues {
                        let target = issue.snapshot_id.as_deref().unwrap_or("manifest");
                        println_terminal(&format!(
                            "  - [{target}] {}: {}",
                            issue.kind, issue.detail
                        ));
                    }
                }
            })?;
            Ok(if result.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(8)
            })
        })(),
        EvidenceAction::Delete(args) => (|| {
            let (collection, target) = args.into_target()?;
            let result = delete_evidence(state_dir, &collection, target)?;
            emit(json, &result, |result| match &result.deleted_snapshot_id {
                Some(id) => println!(
                    "Deleted `{}/{id}`. {} snapshots remain.",
                    result.collection, result.remaining_snapshots
                ),
                None => println!("Deleted collection `{}`.", result.collection),
            })?;
            Ok(ExitCode::SUCCESS)
        })(),
        async_action @ (EvidenceAction::Capture(_)
        | EvidenceAction::Import(_)
        | EvidenceAction::Diff(_)) => return SyncDispatch::Async(Box::new(async_action)),
    };
    if state_dir.exists() && res.is_ok() {
        pleb::stats::record_event(
            state_dir,
            pleb::stats::StatsEvent::Evidence {
                surface: pleb::context::CallerSurface::Cli,
                op,
                ok: true,
            },
        );
    }
    SyncDispatch::Done(res)
}

pub async fn run(
    action: EvidenceAction,
    config: RuntimeConfig,
    json: bool,
) -> Result<ExitCode, CliError> {
    let action = match try_run_sync(action, &config, json) {
        SyncDispatch::Done(res) => return res,
        SyncDispatch::Async(async_action) => *async_action,
    };
    let state_dir = config.state_dir.clone();
    let op = evidence_op_kind(&action);
    let result = run_async_evidence(action, config, json).await;
    if state_dir.exists()
        && (result.is_ok()
            || matches!(
                op,
                pleb::stats::EvidenceOpKind::Capture | pleb::stats::EvidenceOpKind::Import
            ))
    {
        pleb::stats::record_event(
            &state_dir,
            pleb::stats::StatsEvent::Evidence {
                surface: pleb::context::CallerSurface::Cli,
                op,
                ok: result.is_ok(),
            },
        );
    }
    result
}

async fn run_async_evidence(
    action: EvidenceAction,
    config: RuntimeConfig,
    json: bool,
) -> Result<ExitCode, CliError> {
    let state_dir = &config.state_dir;
    let pdf_worker = config.pdf_worker_executable.as_deref();
    match action {
        EvidenceAction::Capture(args) => {
            if config.proxy.is_active()
                || std::env::var("PLEB_PROXY").is_ok_and(|proxy| !proxy.trim().is_empty())
            {
                return Err(CliError::invalid_input(
                    "public requests cannot run when an explicit proxy is configured",
                ));
            }
            // Public capture uses isolated anonymous HTTP and never contends for
            // the daemon's Cronet data directory, so allow it even when a daemon
            // owns `state_dir`.
            let context = RuntimeContext::new(RuntimeConfig {
                use_daemon: true,
                ..config
            })
            .map_err(|error| CliError::runtime(CliRuntimeErrorKind::RuntimeError, error))?;
            let result = capture_public_snapshot_with_unit_limit(
                &context,
                &args.collection,
                args.url.as_str(),
                args.expected_sha256,
                args.max_collection_bytes.map(Bounded::get),
                McpAccess::None,
                CAPTURE_PREVIEW_UNIT_LIMIT,
            )
            .await?;
            print_capture(json, result)?;
        }
        EvidenceAction::Import(args) => {
            let (collection, options) = args.into_import();
            let result = import_local_snapshot_with_unit_limit(
                state_dir,
                pdf_worker,
                &collection,
                options,
                CAPTURE_PREVIEW_UNIT_LIMIT,
            )
            .await?;
            print_capture(json, result)?;
        }
        EvidenceAction::Diff(args) => {
            let (reextract, max_bytes) = (args.reextract, args.max_bytes.map(Bounded::as_usize));
            let target = args.into_target()?;
            let mixed = target.has_mixed_references();
            let result = diff_evidence(
                state_dir,
                pdf_worker,
                target,
                reextract,
                max_bytes,
            )
            .await
            .map_err(|error| {
                let invalid = matches!(error, EvidenceError::InvalidInput(_));
                let mut cli = CliError::from(error);
                if mixed && invalid {
                    cli.hint = Some(
                        "Use two collection/snapshot_id references for alignment or two cite: handles for passage comparison.",
                    );
                }
                cli
            })?;
            emit(json, &result, print_diff)?;
        }
        EvidenceAction::Init(_)
        | EvidenceAction::Read(_)
        | EvidenceAction::Search(_)
        | EvidenceAction::Outline(_)
        | EvidenceAction::List(_)
        | EvidenceAction::Verify(_)
        | EvidenceAction::Delete(_) => unreachable!("sync evidence actions handled above"),
    }
    Ok(ExitCode::SUCCESS)
}

fn emit<T: Serialize>(json: bool, result: &T, markdown: impl FnOnce(&T)) -> Result<(), CliError> {
    if json {
        print_json(result)
    } else {
        markdown(result);
        Ok(())
    }
}

fn print_collection(summary: &CollectionSummary) {
    println!(
        "- `{}` · {}/{} snapshots · {}/{} bytes · MCP {}",
        summary.collection,
        summary.snapshot_count,
        summary.max_snapshots,
        summary.total_bytes,
        summary.max_total_bytes,
        clap::ValueEnum::to_possible_value(&summary.mcp_access)
            .unwrap()
            .get_name(),
    );
}

fn print_capture(json: bool, result: CaptureOutput) -> Result<(), CliError> {
    if json {
        return print_json(&result.into_preview());
    }
    println!("`{}`\n", result.citation);
    print_units(
        &result.units[..result.units.len().min(CAPTURE_PREVIEW_UNIT_LIMIT)],
        0,
        result.unit_count,
        &result.collection,
        &result.snapshot_id,
    );
    Ok(())
}

fn print_units(
    units: &[pleb::evidence::ops::PassageUnitSummary],
    offset: usize,
    total: usize,
    collection: &pleb::evidence::CollectionName,
    id: &pleb::evidence::SnapshotId,
) {
    for unit in units {
        let heading = if unit.heading_path.is_empty() {
            unit.heading.clone()
        } else {
            unit.heading_path.join(" › ")
        };
        println_terminal(format!("- `{}` {}", unit.citation, heading).trim_end());
    }
    let next = offset + units.len();
    if next < total {
        println!(
            "... {} more units (run pleb evidence outline {collection}/{id} --offset {next})",
            total - next
        );
    }
}

fn print_diff(result: &DiffOutput) {
    let label = |heading: &str| match heading.trim() {
        "" => String::new(),
        title => format!(" ({title})"),
    };
    println!(
        "{}",
        match result.details {
            DiffDetails::Snapshot { .. } => "Snapshot alignment",
            DiffDetails::Passage { .. } => "Passage diff",
        }
    );
    println!(
        "`{}` → `{}` ({:?})\n",
        result.left_citation, result.right_citation, result.comparison_mode
    );
    println!("- Source bytes changed: {}", result.source_bytes_changed);
    println!(
        "- Projected text changed: {}",
        result.projected_text_changed
    );
    println!("- Passage changed: {}", result.passage_changed);
    println!(
        "- Extractor version changed: {}",
        result.extractor_version_changed
    );

    match &result.details {
        DiffDetails::Passage {
            line_diff,
            line_diff_truncated,
            line_diff_total_bytes,
            line_diff_skipped,
            ..
        } => {
            print_line_diff(
                line_diff,
                *line_diff_truncated,
                *line_diff_total_bytes,
                *line_diff_skipped,
            );
        }
        DiffDetails::Snapshot {
            changed_units,
            added_units,
            removed_units,
            ambiguous_units,
            unchanged_unit_count,
        } => {
            let truncated = changed_units
                .iter()
                .filter(|u| u.line_diff_truncated)
                .count();
            let advice = result
                .recommended_max_bytes
                .map(|n| format!(" — pass --max-bytes {n}"))
                .unwrap_or_default();
            println!("Changed {} / Added {} / Removed {} / Unchanged {unchanged_unit_count} / Truncated {truncated}{advice}", changed_units.len(), added_units.len(), removed_units.len());
            if changed_units.iter().any(|u| {
                matches!(
                    u.line_diff_skipped,
                    Some(
                        pleb::evidence::diff::DiffLimit::Lines
                            | pleb::evidence::diff::DiffLimit::EditWork
                    )
                )
            }) {
                println!("Comparison limit reached. Compare smaller citation ranges.");
            }
            for unit in changed_units {
                println_terminal(&format!(
                    "\nChanged `{}`{} → `{}`{}",
                    unit.left.citation,
                    label(&unit.left.heading),
                    unit.right.citation,
                    label(&unit.right.heading)
                ));
                print_diff_body(&unit.line_diff);
            }
            for unit in added_units {
                println_terminal(&format!(
                    "- Added `{}`{}",
                    unit.citation,
                    label(&unit.heading)
                ));
            }
            for unit in removed_units {
                println_terminal(&format!(
                    "- Removed `{}`{}",
                    unit.citation,
                    label(&unit.heading)
                ));
            }
            for group in ambiguous_units {
                println_terminal(&format!("- Ambiguous alignment `{}`", group.alignment_key));
                for unit in &group.left {
                    println_terminal(&format!("  - Left `{}`", unit.citation));
                }
                for unit in &group.right {
                    println_terminal(&format!("  - Right `{}`", unit.citation));
                }
            }
        }
    }
}

fn print_line_diff(
    diff: &str,
    truncated: bool,
    total: Option<usize>,
    skipped: Option<pleb::evidence::diff::DiffLimit>,
) {
    print_diff_body(diff);
    if truncated {
        let shown = diff.len();
        if let Some(total) = total {
            println!("\n> Line diff truncated at {shown} of {total} bytes — pass --max-bytes {total} for more.");
        } else {
            use pleb::evidence::diff::DiffLimit;
            let reason = match skipped {
                Some(DiffLimit::Lines) => "comparison line limit",
                Some(DiffLimit::EditWork) => {
                    println!("\n> Comparison work limit (edit_work) reached. Run pleb evidence diff on two smaller citation ranges.");
                    return;
                }
                Some(DiffLimit::OutputBytes) => "shared output byte limit",
                None => "comparison limit",
            };
            println!("\n> Line diff unavailable due to the {reason}.");
        }
    }
}

fn print_diff_body(diff: &str) {
    if !diff.is_empty() {
        let rendered = format_terminal_stdout(diff, std::io::stdout().is_terminal());
        println!();
        for line in rendered.lines() {
            println!("    {line}");
        }
    }
}
