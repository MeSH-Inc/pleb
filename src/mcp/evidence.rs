use serde::Serialize;
use serde_json::{json, Value};

use super::explore::fitting_item_count;
use super::fetch::{set_omission, set_optional};
use super::plan::{EvidenceActionKind, EvidenceToolArguments, ToolCallError};
use super::session::CommitBoundary;
use super::{
    clamp_meta_field, json_line_len, tool_error, tool_ok, tool_pages, tool_success, WireBudget,
    MAX_MCP_BATCH_RESPONSE_BYTES, MAX_MCP_SINGLE_STRUCTURED_BYTES,
};
use crate::arguments::evidence::CollectionByteLimit;
use crate::arguments::{ArgumentError, ByteCount};
use crate::context::RuntimeContext;
use crate::evidence::diff::{diff_evidence_with_access, DiffTarget};
use crate::evidence::ops::{self, CaptureOutput, DeleteOutput, ReadOutput};
use crate::evidence::search::search_evidence_collection_with_access;
use crate::evidence::{EvidenceError, McpAccess};

pub(super) fn invalid_evidence_arguments(error: ArgumentError) -> ToolCallError {
    let message = match error {
        ArgumentError::Invalid { path, message } if path.is_empty() => {
            format!("invalid arguments for pleb_evidence: {message}")
        }
        ArgumentError::Invalid { path, message } => format!("invalid '{path}': {message}"),
        ArgumentError::Unknown { name } => format!("unknown argument '{name}' for pleb_evidence"),
        _ => {
            unreachable!("typed evidence argument parsing emits only invalid or unknown arguments")
        }
    };
    ToolCallError::Evidence(clamp_meta_field(&message, 8192))
}

pub(super) async fn call_evidence(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    args: EvidenceToolArguments,
    commit_boundary: CommitBoundary,
) -> Result<Value, EvidenceError> {
    let op = match args.action {
        EvidenceActionKind::Capture => crate::stats::EvidenceOpKind::Capture,
        EvidenceActionKind::Read => crate::stats::EvidenceOpKind::Read,
        EvidenceActionKind::Search => crate::stats::EvidenceOpKind::Search,
        EvidenceActionKind::Diff => crate::stats::EvidenceOpKind::Diff,
        EvidenceActionKind::Outline => crate::stats::EvidenceOpKind::Outline,
        EvidenceActionKind::List => crate::stats::EvidenceOpKind::List,
        EvidenceActionKind::Delete => crate::stats::EvidenceOpKind::Delete,
    };
    let result = call_evidence_inner(ctx, budget, args, commit_boundary).await;
    crate::context::record_stats_async(
        ctx,
        crate::stats::StatsEvent::Evidence {
            surface: crate::surface::CallerSurface::Mcp,
            op,
            ok: result.is_ok(),
        },
    )
    .await;
    result
}

async fn call_evidence_inner(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    args: EvidenceToolArguments,
    commit_boundary: CommitBoundary,
) -> Result<Value, EvidenceError> {
    use EvidenceActionKind::*;
    let state_dir = &ctx.config.state_dir;
    let max_bytes = args.max_bytes.map(ByteCount::as_usize);
    let read_access = McpAccess::ReadOnly;
    let mut metadata = match args.action {
        Capture => {
            let collection = args.collection.expect("validated collection");
            let url = args.url.expect("validated URL");
            let _origin_guard = ctx.politeness.acquire_for_url(url.as_str()).await;
            let budget_id = budget.id.clone();
            let structured = budget.structured;
            let preflight = std::sync::Arc::new(move |record: &crate::evidence::SnapshotRecord| {
                let owned_budget = WireBudget {
                    id: &budget_id,
                    structured,
                };
                let receipt = CaptureOutput::receipt(record);
                let mut metadata = evidence_metadata(Capture, &receipt);
                set_omission(&mut metadata, "omitted_units", receipt.unit_count);
                preflight_evidence_receipt(owned_budget, &metadata)?;
                // `preflight` executes synchronously inside `EvidenceStore::commit_with_initial_manifest`
                // on the blocking commit thread, immediately before disk writes.
                // Atomically refuse commit if `notifications/cancelled` already won.
                if !commit_boundary.try_mark_committed() {
                    return Err(EvidenceError::Storage(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "evidence capture canceled before commit",
                    )));
                }
                Ok(())
            });
            let receipt = ops::capture_mcp_snapshot(
                ctx,
                &collection,
                url.as_str(),
                args.expected_sha256,
                args.max_collection_bytes.map(CollectionByteLimit::get),
                preflight,
            )
            .await?;
            evidence_metadata(Capture, &receipt)
        }
        Read => {
            let state_dir = state_dir.to_path_buf();
            let citation = args.citation.expect("validated citation");
            let offset = args.offset.as_usize();
            let verify_blob = args.verify_blob;
            let output = ctx
                .spawn_blocking_tracked(move || {
                    ops::read_evidence_citation_with_access(
                        &state_dir,
                        &citation,
                        offset,
                        max_bytes,
                        verify_blob,
                        read_access,
                    )
                })
                .await
                .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            return fit_evidence_read(budget, output);
        }
        Search => {
            let state_dir = state_dir.to_path_buf();
            let collection = args.collection.expect("validated collection");
            let query = args.query.expect("validated query");
            let limit = args.limit.as_usize();
            let output = ctx
                .spawn_blocking_tracked(move || {
                    search_evidence_collection_with_access(
                        &state_dir,
                        &collection,
                        query.as_str(),
                        limit,
                        max_bytes,
                        read_access,
                    )
                })
                .await
                .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            evidence_metadata(Search, &output)
        }
        Diff => {
            let target = match args.left {
                Some(left) => DiffTarget::Pair {
                    left,
                    right: args.right.expect("validated right reference"),
                },
                None => DiffTarget::LatestForUrl {
                    collection: args.collection.expect("validated collection"),
                    url: args.url.expect("validated URL").to_string(),
                },
            };
            let output = diff_evidence_with_access(
                state_dir,
                ctx.config.pdf_worker_executable.as_deref(),
                target,
                args.reextract,
                max_bytes,
                read_access,
            )
            .await?;
            evidence_metadata(Diff, &output)
        }
        Outline => {
            let state_dir = state_dir.to_path_buf();
            let output = ctx
                .spawn_blocking_tracked(move || {
                    ops::outline_with_access(
                        &state_dir,
                        args.collection.expect("validated collection"),
                        args.snapshot_id.expect("validated snapshot"),
                        args.offset.as_usize(),
                        args.limit.as_usize(),
                        read_access,
                    )
                })
                .await
                .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            evidence_metadata(Outline, &output)
        }
        List => {
            let state_dir = state_dir.to_path_buf();
            let collection = args.collection;
            let output = ctx
                .spawn_blocking_tracked(move || {
                    ops::list_evidence_with_access(&state_dir, collection.as_ref(), read_access)
                })
                .await
                .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            evidence_metadata(List, &output)
        }
        Delete => {
            let receipt = DeleteOutput {
                collection: args.collection.expect("validated collection"),
                deleted_snapshot_id: args.snapshot_id,
                deleted_all: false,
                remaining_snapshots: usize::MAX,
                total_bytes: u64::MAX,
            };
            preflight_evidence_receipt(budget, &evidence_metadata(Delete, &receipt))?;
            // Transition atomically before handing the delete commit to `spawn_blocking`
            // so cancellation can no longer drop the future or suppress its actual outcome.
            if !commit_boundary.try_mark_committed() {
                return Err(EvidenceError::Storage(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "evidence delete canceled before commit",
                )));
            }
            let state_dir = state_dir.to_path_buf();
            let collection = receipt.collection;
            let snapshot_id = receipt.deleted_snapshot_id.expect("validated snapshot ID");
            let output = ctx
                .spawn_blocking_tracked(move || {
                    ops::delete_mcp_snapshot(&state_dir, &collection, snapshot_id)
                })
                .await
                .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))??;
            return Ok(evidence_success(
                budget,
                &evidence_metadata(Delete, &output),
            ));
        }
    };

    let (fields, omitted): (&[&str], _) = match args.action {
        Capture | Outline => (&["units"], "omitted_units"),
        Search => (&["matches"], "omitted_matches"),
        List if metadata.get("collections").is_some() => (&["collections"], "omitted_collections"),
        List => (&["snapshots"], "omitted_snapshots"),
        Diff if metadata.get("line_diff").is_some() => {
            return fit_evidence_line_diff(budget, &mut metadata)
        }
        Diff => (
            &[
                "changed_units",
                "added_units",
                "removed_units",
                "ambiguous_units",
            ],
            "omitted_units",
        ),
        Read | Delete => unreachable!("action already fitted"),
    };
    fit_evidence_prefix(budget, metadata, fields, omitted)
}

pub(super) fn evidence_metadata(action: EvidenceActionKind, output: &impl Serialize) -> Value {
    let mut metadata = serde_json::to_value(output).expect("serializable evidence output");
    metadata["action"] = json!(action);
    metadata
}

pub(super) fn evidence_success(budget: WireBudget<'_>, metadata: &Value) -> Value {
    evidence_summary(budget, metadata, &[])
}

pub(super) fn evidence_summary(
    budget: WireBudget<'_>,
    metadata: &Value,
    original: &[(&str, usize)],
) -> Value {
    const LIMIT: usize = 8192;
    const NOTICE: usize = 96;
    if !budget.structured {
        return tool_ok(metadata.to_string());
    }
    use std::fmt::Write as _;
    let rows = |key: &str| {
        metadata[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    fn field<'a>(row: &'a Value, key: &str) -> &'a str {
        row[key].as_str().unwrap_or_default()
    }
    let count = |key: &str| {
        original
            .iter()
            .find(|(name, _)| *name == key)
            .map_or_else(|| rows(key).len(), |(_, n)| *n)
    };
    let mut text = String::new();
    let mut row_ends = Vec::new();
    let mut total = 0;
    let mut kind = "units";
    let mut truncated = false;
    match field(metadata, "action") {
        "search" => {
            kind = "matches";
            total = count("matches")
                .max(metadata["total_matches"].as_u64().unwrap_or_default() as usize);
            writeln!(text, "{total} matches").unwrap();
            for (i, hit) in rows("matches").iter().take(20).enumerate() {
                let citation = hit["citation"]
                    .as_str()
                    .unwrap_or_else(|| field(hit, "snippet_citation"));
                let snippet = hit["snippet_citation"]
                    .as_str()
                    .filter(|s| *s != citation)
                    .map(|s| format!(" (snippet {s})"))
                    .unwrap_or_default();
                writeln!(
                    text,
                    "[{}] {citation}{snippet} ({:.160}) — {:.512}",
                    i + 1,
                    field(hit, "heading"),
                    field(hit, "snippet")
                )
                .unwrap();
                row_ends.push(text.len());
            }
        }
        "outline" => {
            total = count("units");
            writeln!(
                text,
                "{}/{} ({} units, offset {})",
                field(metadata, "collection"),
                field(metadata, "snapshot_id"),
                metadata["unit_count"],
                metadata["offset"]
            )
            .unwrap();
            for unit in rows("units").iter().take(40) {
                writeln!(
                    text,
                    "{} {:.200}",
                    field(unit, "citation"),
                    field(unit, "heading")
                )
                .unwrap();
                row_ends.push(text.len());
            }
        }
        "capture" => {
            writeln!(
                text,
                "Citation: {} ({} units, sha256={:.12}...)",
                field(metadata, "citation"),
                metadata["unit_count"],
                field(metadata, "acquired_sha256")
            )
            .unwrap();
            total =
                count("units").max(metadata["unit_count"].as_u64().unwrap_or_default() as usize);
            if rows("units").iter().any(|u| u["locator"] == "doc") {
                row_ends.push(text.len());
            }
            for unit in rows("units")
                .iter()
                .filter(|u| u["locator"] != "doc")
                .take(12)
            {
                writeln!(
                    text,
                    "#{} {:.200}",
                    field(unit, "locator"),
                    field(unit, "heading")
                )
                .unwrap();
                row_ends.push(text.len());
            }
        }
        "list" => {
            let snapshots = metadata.get("snapshots").is_some();
            let key = if snapshots {
                "snapshots"
            } else {
                "collections"
            };
            kind = key;
            total = count(key);
            writeln!(text, "{total} {key}").unwrap();
            for item in rows(key).iter().take(40) {
                if snapshots {
                    writeln!(
                        text,
                        "{} | {} bytes",
                        field(item, "citation"),
                        item["bytes_on_disk"]
                    )
                    .unwrap();
                } else {
                    writeln!(
                        text,
                        "{} | {} snapshots | {} bytes",
                        field(item, "collection"),
                        item["snapshot_count"],
                        item["total_bytes"]
                    )
                    .unwrap();
                }
                row_ends.push(text.len());
            }
        }
        "diff" => {
            writeln!(
                text,
                "{} → {}",
                field(metadata, "left_citation"),
                field(metadata, "right_citation")
            )
            .unwrap();
            if metadata["line_diff_skipped"] == "edit_work"
                || rows("changed_units")
                    .iter()
                    .any(|u| u["line_diff_skipped"] == "edit_work")
            {
                writeln!(
                    text,
                    "Comparison work limit reached. Diff two smaller citation ranges."
                )
                .unwrap();
            }
            if let Some(diff) = metadata["line_diff"].as_str() {
                truncated = metadata["line_diff_truncated"] == true || diff.len() > LIMIT;
                writeln!(
                    text,
                    "Passage changed: {}\n{diff:.8192}",
                    metadata["passage_changed"]
                )
                .unwrap();
            } else {
                for (label, key) in [
                    ("Changed", "changed_units"),
                    ("Added", "added_units"),
                    ("Removed", "removed_units"),
                    ("Ambiguous", "ambiguous_units"),
                ] {
                    total += count(key);
                    writeln!(text, "{label}: {}", count(key)).unwrap();
                }
                for unit in rows("changed_units").iter().take(12).map(|u| &u["right"]) {
                    writeln!(
                        text,
                        "{} {:.200}",
                        field(unit, "citation"),
                        field(unit, "heading")
                    )
                    .unwrap();
                    row_ends.push(text.len());
                }
            }
        }
        "delete" => write!(
            text,
            "Deleted {}/{} ({} snapshots remaining, {} bytes)",
            field(metadata, "collection"),
            field(metadata, "deleted_snapshot_id"),
            metadata["remaining_snapshots"],
            metadata["total_bytes"]
        )
        .unwrap(),
        _ => unreachable!("reads use a separate renderer"),
    }
    if text.len() > LIMIT || row_ends.len() < total || truncated {
        let cap = LIMIT - NOTICE;
        let shown = row_ends.partition_point(|&end| end <= cap);
        if shown < total {
            let end = if shown > 0 {
                row_ends[shown - 1]
            } else {
                text.len().min(cap)
            };
            text.truncate(text.floor_char_boundary(end));
            writeln!(text, "... (showing {shown} of {total} {kind})").unwrap();
        } else {
            text.truncate(text.floor_char_boundary(cap));
            text.push_str("\n... (truncated)\n");
        }
    }
    tool_success(text, Some(metadata.clone()))
}

pub(super) fn fits_evidence(budget: WireBudget<'_>, result: &Value) -> bool {
    budget.response_len(result) < MAX_MCP_BATCH_RESPONSE_BYTES
        && result.get("structuredContent").is_none_or(|metadata| {
            metadata["action"] != "capture"
                || json_line_len(metadata) - 1 <= MAX_MCP_SINGLE_STRUCTURED_BYTES
        })
}

fn evidence_wire_error() -> EvidenceError {
    EvidenceError::BudgetExceeded("mandatory evidence response exceeds the MCP wire budget".into())
}

fn preflight_evidence_receipt(
    budget: WireBudget<'_>,
    metadata: &Value,
) -> Result<(), EvidenceError> {
    fits_evidence(budget, &evidence_success(budget, metadata))
        .then_some(())
        .ok_or_else(evidence_wire_error)
}

pub(super) fn fit_evidence_prefix(
    budget: WireBudget<'_>,
    mut metadata: Value,
    fields: &[&str],
    omitted: &str,
) -> Result<Value, EvidenceError> {
    let mut lists: Vec<Vec<Value>> = fields
        .iter()
        .map(|&field| match std::mem::take(&mut metadata[field]) {
            Value::Array(items) => items,
            _ => unreachable!("evidence collection field contains an array"),
        })
        .collect();
    let original: Vec<_> = fields
        .iter()
        .copied()
        .zip(lists.iter().map(Vec::len))
        .collect();
    let render = |value: &Value| evidence_summary(budget, value, &original);
    let total = lists.iter().map(Vec::len).sum::<usize>();
    if metadata["action"] == "search" && metadata["match_outcome"] == "matched" {
        let Some(first) = lists[0].first_mut() else {
            return Err(evidence_wire_error());
        };
        let mut candidate = metadata.clone();
        set_omission(&mut candidate, omitted, total - 1);
        candidate["matches"] = json!([first]);
        if !fits_evidence(budget, &render(&candidate)) {
            first["snippet"] = json!("");
            first["snippet_citation"] = Value::Null;
            first["heading"] = json!("");
            first["heading_path"] = json!([]);
            candidate["matches"] = json!([first]);
            if !fits_evidence(budget, &render(&candidate)) {
                return Err(evidence_wire_error());
            }
        }
    }
    // Bound the initial candidate by the raw array item sizes. JSON escaping in
    // legacy text and the surrounding envelope can only reduce the final prefix.
    let byte_limit = if budget.structured && metadata["action"] == "capture" {
        MAX_MCP_SINGLE_STRUCTURED_BYTES
    } else {
        MAX_MCP_BATCH_RESPONSE_BYTES
    };
    let mut item_bytes = 0;
    let maximum = lists
        .iter()
        .flatten()
        .take_while(|item| {
            item_bytes += json_line_len(item) - 1;
            item_bytes < byte_limit
        })
        .count();
    let minimum =
        usize::from(metadata["action"] == "search" && metadata["match_outcome"] == "matched");
    let diff_truncated = metadata["truncated"] == true;
    let mut candidate = |prefix: usize| {
        let count = prefix + minimum;
        if metadata["action"] == "diff" {
            metadata["truncated"] = json!(diff_truncated || count < total);
        }
        let mut remaining = count;
        for (&field, items) in fields.iter().zip(&lists) {
            let retained = remaining.min(items.len());
            metadata[field] = json!(items[..retained]);
            remaining -= retained;
        }
        set_omission(&mut metadata, omitted, total - count);
        render(&metadata)
    };
    fit_evidence(budget, maximum.saturating_sub(minimum), &mut candidate)
}

pub(super) fn fit_evidence_line_diff(
    budget: WireBudget<'_>,
    metadata: &mut Value,
) -> Result<Value, EvidenceError> {
    let line_diff = match std::mem::take(&mut metadata["line_diff"]) {
        Value::String(text) => text,
        _ => unreachable!("passage diff contains line diff text"),
    };
    let truncated = metadata["line_diff_truncated"] == true;
    let overall = metadata["truncated"] == true;
    fit_evidence(budget, line_diff.len(), |count| {
        let end = crate::extract::floor_char_boundary(&line_diff, count);
        metadata["line_diff"] = json!(&line_diff[..end]);
        metadata["line_diff_truncated"] = json!(truncated || end < line_diff.len());
        metadata["truncated"] = json!(overall || truncated || end < line_diff.len());
        set_omission(metadata, "omitted_line_diff_bytes", line_diff.len() - end);
        evidence_success(budget, metadata)
    })
}

pub(super) fn fit_evidence_read(
    budget: WireBudget<'_>,
    mut read: ReadOutput,
) -> Result<Value, EvidenceError> {
    let body = std::mem::take(&mut read.content);
    let mut metadata = evidence_metadata(EvidenceActionKind::Read, &read);
    metadata
        .as_object_mut()
        .expect("read metadata object")
        .remove("content");
    if budget.structured && json_line_len(&metadata) - 1 > MAX_MCP_SINGLE_STRUCTURED_BYTES - 128 {
        // Provenance is available in the stored record. Keep mandatory citation,
        // verification, pagination and digest fields within the read wire cap.
        for field in [
            "title",
            "warning",
            "content_type",
            "requested_url",
            "final_url",
            "representation_url",
        ] {
            let value = &mut metadata["provenance"][field];
            if value.as_str().is_some_and(|text| text.len() > 1_024) {
                *value = Value::Null;
            }
        }
        if json_line_len(&metadata) - 1 > MAX_MCP_SINGLE_STRUCTURED_BYTES - 128 {
            metadata["heading"] = json!("");
            metadata["heading_path"] = json!([]);
            metadata["alignment_key"] = json!("");
        }
        if json_line_len(&metadata) - 1 > MAX_MCP_SINGLE_STRUCTURED_BYTES - 128 {
            return Err(evidence_wire_error());
        }
    }
    let integrity = serde_json::to_string(&read.integrity).expect("serializable integrity report");
    fit_evidence(budget, body.len(), |count| {
        let end = crate::extract::floor_char_boundary(&body, count);
        let truncated = read.truncated || end < body.len();
        let next_offset = (truncated && end != 0).then_some(read.offset + end);
        metadata["returned_bytes"] = json!(end);
        metadata["truncated"] = json!(truncated);
        set_optional(&mut metadata, "next_offset", next_offset);
        if budget.structured {
            return tool_pages(&metadata, vec![body[..end].to_owned()]);
        }
        let continuation = match next_offset {
            Some(next) => format!("\nNext offset: {next}"),
            None if truncated => "\nIncrease max_bytes to read the next character.".into(),
            None => String::new(),
        };
        tool_ok(format!(
            "Citation: {}\nIntegrity: {integrity}\nReturned bytes: {end}\nTruncated: {truncated}{continuation}\n\n{}",
            read.citation, &body[..end],
        ))
    })
}

#[cfg(test)]
pub(crate) fn fit_structured_evidence_read_for_test(
    read: ReadOutput,
) -> Result<Value, EvidenceError> {
    fit_evidence_read(
        WireBudget {
            id: &json!(1),
            structured: true,
        },
        read,
    )
}

fn fit_evidence(
    budget: WireBudget<'_>,
    maximum: usize,
    mut candidate: impl FnMut(usize) -> Value,
) -> Result<Value, EvidenceError> {
    // No response can carry more unescaped content bytes than its entire wire limit.
    fit_response_prefix(
        maximum.min(MAX_MCP_BATCH_RESPONSE_BYTES),
        &mut candidate,
        |result| fits_evidence(budget, result),
    )
    .ok_or_else(evidence_wire_error)
}

pub(super) fn fit_response_prefix(
    maximum: usize,
    candidate: impl FnMut(usize) -> Value,
    fits: impl Fn(&Value) -> bool,
) -> Option<Value> {
    fit_response_prefix_with_bounds(maximum, None, None, candidate, fits)
}

pub(super) fn fit_response_prefix_with_bounds(
    maximum: usize,
    known_full_fits: Option<bool>,
    known_empty: Option<Value>,
    mut candidate: impl FnMut(usize) -> Value,
    fits: impl Fn(&Value) -> bool,
) -> Option<Value> {
    if known_full_fits != Some(false) {
        let full = candidate(maximum);
        if fits(&full) {
            return Some(full);
        }
    }
    let empty = match known_empty {
        Some(empty) => empty,
        None => {
            let empty = candidate(0);
            if !fits(&empty) {
                return None;
            }
            empty
        }
    };
    let count = fitting_item_count(maximum, |count| fits(&candidate(count)));
    Some(if count == 0 { empty } else { candidate(count) })
}

pub(super) fn evidence_tool_error(budget: WireBudget<'_>, error: &EvidenceError) -> Value {
    let mut payload = json!({
        "kind": error.kind(),
        "exit_code": error.exit_code(),
    });
    if let EvidenceError::Fetch(error) = error {
        set_optional(&mut payload, "block_reason", error.block_reason());
        set_optional(&mut payload, "hint", crate::fetch::fetch_error_hint(error));
    }
    let message = error.to_string();
    // The canonical envelope and request ID are bounded. Only the diagnostic varies.
    let mut candidate = |count| {
        let end = crate::extract::floor_char_boundary(&message, count);
        payload["error"] = json!(if end == message.len() {
            message.clone()
        } else {
            format!("{}…", &message[..end])
        });
        tool_error(budget.structured, payload.clone())
    };
    fit_evidence(budget, message.len(), &mut candidate).expect("bounded evidence error envelope")
}
