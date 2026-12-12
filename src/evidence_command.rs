use std::process::ExitCode;

use pleb::arguments::Bounded;
use pleb::cli::EvidenceAction;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::evidence::diff::{diff_evidence, DiffDetails, DiffOutput};
use pleb::evidence::ops::{
    capture_public_snapshot, delete_evidence, import_local_snapshot, init_collection,
    list_evidence, read_evidence_citation, CaptureOutput, CollectionSummary, ListOutput,
};
use pleb::evidence::search::{search_evidence_collection, MatchOutcome};
use pleb::evidence::{EvidenceError, McpAccess};
use serde::Serialize;

use crate::{print_json, CliError};

impl From<EvidenceError> for CliError {
    fn from(error: EvidenceError) -> Self {
        if let EvidenceError::Fetch(error) = error {
            return Self::from_fetch(error);
        }
        Self {
            kind: error.kind(),
            exit_code: error.exit_code() as u8,
            message: error.to_string(),
            block_reason: None,
        }
    }
}

/// Outcome of attempting to execute a CLI command synchronously without a Tokio runtime.
pub enum SyncDispatch<T> {
    Done(Result<ExitCode, CliError>),
    Async(Box<T>),
}

/// Dispatches purely synchronous evidence commands without starting a Tokio runtime.
pub fn try_run_sync(
    action: EvidenceAction,
    config: &RuntimeConfig,
    json: bool,
) -> SyncDispatch<EvidenceAction> {
    let state_dir = &config.state_dir;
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
                    eprintln!(
                        "Integrity: verified (blob sha256={:.12}..., unit_verified={})",
                        result.provenance.acquired_sha256, result.integrity.unit_verified
                    );
                }
                println!("`{}`\n", result.citation);
                if result.truncated {
                    if let Some(offset) = result.next_offset {
                        println!("> Passage truncated. Continue with `--offset {offset}`.\n");
                    } else {
                        println!("> Passage truncated. Increase `--max-bytes` to fit the next character.\n");
                    }
                }
                print!("{}", result.content);
                if !result.content.ends_with('\n') {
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
                    println!(
                        "- `{citation}`{snippet} ({:.6}) [{} | {}]\n\n  {}\n",
                        hit.score,
                        hit.url.as_deref().unwrap_or("local import"),
                        if hit.heading.is_empty() {
                            &hit.locator
                        } else {
                            &hit.heading
                        },
                        hit.snippet.replace('\n', "\n  ")
                    );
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
                    for snapshot in snapshots {
                        if let Some(url) = &snapshot.final_url {
                            println!("- `{}` ({url})", snapshot.citation);
                        } else {
                            println!("- `{}`", snapshot.citation);
                        }
                    }
                }
            })?;
            Ok(ExitCode::SUCCESS)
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
    let state_dir = &config.state_dir;
    let pdf_worker = config.pdf_worker_executable.as_deref();
    match action {
        EvidenceAction::Capture(args) => {
            if config.proxy.is_some()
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
            .map_err(|error| CliError::runtime("runtime_error", error))?;
            let result = capture_public_snapshot(
                &context,
                &args.collection,
                args.url.as_str(),
                args.expected_sha256,
                args.max_collection_bytes.map(Bounded::get),
                McpAccess::None,
            )
            .await?;
            print_capture(json, result)?;
        }
        EvidenceAction::Import(args) => {
            let (collection, options) = args.into_import();
            let result = import_local_snapshot(state_dir, pdf_worker, &collection, options).await?;
            print_capture(json, result)?;
        }
        EvidenceAction::Diff(args) => {
            let (reextract, max_bytes) = (args.reextract, args.max_bytes.map(Bounded::as_usize));
            let result = diff_evidence(
                state_dir,
                pdf_worker,
                args.into_target()?,
                reextract,
                max_bytes,
            )
            .await?;
            emit(json, &result, print_diff)?;
        }
        EvidenceAction::Init(_)
        | EvidenceAction::Read(_)
        | EvidenceAction::Search(_)
        | EvidenceAction::Outline(_)
        | EvidenceAction::List(_)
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
        &result.units[..result.units.len().min(50)],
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
        println!(
            "- `{}` {}",
            unit.citation,
            if unit.heading_path.is_empty() {
                unit.heading.clone()
            } else {
                unit.heading_path.join(" › ")
            }
        );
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
                0,
            );
        }
        DiffDetails::Snapshot {
            changed_units,
            added_units,
            removed_units,
            ambiguous_units,
            unchanged_unit_count,
        } => {
            println!("- Unchanged passages: {unchanged_unit_count}");
            let combined: usize = changed_units.iter().map(|u| u.line_diff_window_bytes).sum();
            for unit in changed_units {
                println!(
                    "\nChanged `{}` ({}) → `{}` ({})",
                    unit.left.citation, unit.left.heading, unit.right.citation, unit.right.heading
                );
                print_line_diff(
                    &unit.line_diff,
                    unit.line_diff_truncated,
                    unit.line_diff_total_bytes,
                    unit.line_diff_skipped,
                    combined,
                );
            }
            for unit in added_units {
                println!("- Added `{}` ({})", unit.citation, unit.heading);
            }
            for unit in removed_units {
                println!("- Removed `{}` ({})", unit.citation, unit.heading);
            }
            for group in ambiguous_units {
                println!("- Ambiguous alignment `{}`", group.alignment_key);
                for unit in &group.left {
                    println!("  - Left `{}`", unit.citation);
                }
                for unit in &group.right {
                    println!("  - Right `{}`", unit.citation);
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
    combined: usize,
) {
    if !diff.is_empty() {
        println!();
        for line in diff.lines() {
            println!("    {line}");
        }
    }
    if truncated {
        let shown = diff.len();
        if let Some(total) = total {
            let recommended = combined.max(total);
            println!("\n> Line diff truncated at {shown} of {total} bytes — pass --max-bytes {recommended} for more.");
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
