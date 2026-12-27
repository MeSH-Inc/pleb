use serde::Serialize;
use serde_json::{json, Value};
use std::fmt::Write as _;

use super::explore::fitting_item_count;
use super::fetch::{set_omission, set_optional};
use super::plan::{EvidenceActionKind, EvidenceToolArguments, ToolCallError};
use super::session::CommitBoundary;
use super::{
    clamp_meta_field, counted_json_len, json_line_len, serialized_envelope_len_ref,
    serialized_pages_envelope_len, serialized_tool_ok_envelope_len, tool_error, tool_ok,
    tool_pages, tool_success, StructuredResultRef, TextBlockRef, WireBudget,
    MAX_MCP_BATCH_RESPONSE_BYTES, MAX_MCP_SINGLE_STRUCTURED_BYTES,
};
use crate::arguments::evidence::CollectionByteLimit;
use crate::arguments::{ArgumentError, ByteCount};
use crate::context::RuntimeContext;
use crate::evidence::diff::{diff_evidence_with_access, DiffTarget};
use crate::evidence::ops::{self, CaptureOutput, DeleteOutput, ReadOutput};
use crate::evidence::search::search_evidence_collection_with_access;
use crate::evidence::{EvidenceError, McpAccess};

const SUMMARY_LIMIT: usize = 8192;
const SUMMARY_NOTICE: usize = 96;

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

async fn run_blocking<T: Send + 'static>(
    ctx: &RuntimeContext,
    job: impl FnOnce() -> Result<T, EvidenceError> + Send + 'static,
) -> Result<T, EvidenceError> {
    ctx.spawn_blocking_tracked(move || {
        crate::work::checkpoint()?;
        job()
    })
    .await
    .map_err(|err| EvidenceError::Storage(std::io::Error::other(err)))?
}

pub(super) async fn call_evidence(
    ctx: &RuntimeContext,
    budget: WireBudget<'_>,
    args: EvidenceToolArguments,
    commit_boundary: CommitBoundary,
) -> Result<Value, EvidenceError> {
    use crate::stats::EvidenceOpKind;
    let op = match args.action {
        EvidenceActionKind::Capture => EvidenceOpKind::Capture,
        EvidenceActionKind::Read => EvidenceOpKind::Read,
        EvidenceActionKind::Search => EvidenceOpKind::Search,
        EvidenceActionKind::Diff => EvidenceOpKind::Diff,
        EvidenceActionKind::Outline => EvidenceOpKind::Outline,
        EvidenceActionKind::List => EvidenceOpKind::List,
        EvidenceActionKind::Delete => EvidenceOpKind::Delete,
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
            let (budget_id, structured) = (budget.id.clone(), budget.structured);
            let preflight = std::sync::Arc::new(move |record: &crate::evidence::SnapshotRecord| {
                let owned_budget = WireBudget {
                    id: &budget_id,
                    structured,
                };
                let receipt = CaptureOutput::receipt(record);
                let mut metadata = evidence_metadata(Capture, &receipt);
                set_omission(&mut metadata, "omitted_units", receipt.unit_count);
                preflight_evidence_receipt(owned_budget, &metadata)?;
                // Executed synchronously before disk writes so cancel races cannot commit.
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
            let (offset, verify_blob) = (args.offset.as_usize(), args.verify_blob);
            let read_cap = mcp_read_materialize_limit(max_bytes);
            let output = run_blocking(ctx, move || {
                ops::read_evidence_citation_with_access(
                    &state_dir,
                    &citation,
                    ops::CitationOptions {
                        offset,
                        max_bytes: Some(read_cap),
                        verify_blob,
                        structure: args.structure,
                    },
                    read_access,
                )
            })
            .await?;
            return fit_evidence_read(budget, output);
        }
        Search => {
            let state_dir = state_dir.to_path_buf();
            let collection = args.collection.expect("validated collection");
            let query = args.query.expect("validated query");
            let limit = args.limit.as_usize();
            let output = run_blocking(ctx, move || {
                search_evidence_collection_with_access(
                    &state_dir,
                    &collection,
                    query.as_str(),
                    limit,
                    max_bytes,
                    read_access,
                )
            })
            .await?;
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
            let output = run_blocking(ctx, move || {
                ops::outline_with_access(
                    &state_dir,
                    args.collection.expect("validated collection"),
                    args.snapshot_id.expect("validated snapshot"),
                    args.offset.as_usize(),
                    args.limit.as_usize(),
                    read_access,
                )
            })
            .await?;
            evidence_metadata(Outline, &output)
        }
        List => {
            let state_dir = state_dir.to_path_buf();
            let collection = args.collection;
            let output = run_blocking(ctx, move || {
                ops::list_evidence_with_access(&state_dir, collection.as_ref(), read_access)
            })
            .await?;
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
            if !commit_boundary.try_mark_committed() {
                return Err(EvidenceError::Storage(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "evidence delete canceled before commit",
                )));
            }
            let state_dir = state_dir.to_path_buf();
            let collection = receipt.collection;
            let snapshot_id = receipt.deleted_snapshot_id.expect("validated snapshot ID");
            let output = run_blocking(ctx, move || {
                ops::delete_mcp_snapshot(&state_dir, &collection, snapshot_id)
            })
            .await?;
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

fn json_str<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

fn append_diff_header(text: &mut String, metadata: &Value) {
    let _ = writeln!(
        text,
        "{} → {}",
        json_str(metadata, "left_citation"),
        json_str(metadata, "right_citation")
    );
    if metadata["line_diff_skipped"] == "edit_work"
        || metadata["changed_units"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|u| u["line_diff_skipped"] == "edit_work"))
    {
        let _ = writeln!(
            text,
            "Comparison work limit reached. Diff two smaller citation ranges."
        );
    }
}

fn format_line_diff_summary_text(
    metadata: &Value,
    diff: &str,
    line_diff_truncated: bool,
    text: &mut String,
) {
    text.clear();
    append_diff_header(text, metadata);
    let _ = writeln!(
        text,
        "Passage changed: {}\n{diff:.8192}",
        metadata["passage_changed"]
    );
    if text.len() > SUMMARY_LIMIT || line_diff_truncated || diff.len() > SUMMARY_LIMIT {
        text.truncate(text.floor_char_boundary(SUMMARY_LIMIT - SUMMARY_NOTICE));
        text.push_str("\n... (truncated)\n");
    }
}

pub(super) fn evidence_summary(
    budget: WireBudget<'_>,
    metadata: &Value,
    original: &[(&str, usize)],
) -> Value {
    if !budget.structured {
        return tool_ok(metadata.to_string());
    }
    let rows = |key: &str| {
        metadata[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let count = |key: &str| {
        original
            .iter()
            .find(|(name, _)| *name == key)
            .map_or_else(|| rows(key).len(), |(_, n)| *n)
    };
    let mut text = String::new();
    let mut row_ends = Vec::new();
    let (mut total, mut kind, mut truncated) = (0, "units", false);
    match json_str(metadata, "action") {
        "search" => {
            kind = "matches";
            total = count("matches")
                .max(metadata["total_matches"].as_u64().unwrap_or_default() as usize);
            let _ = writeln!(text, "{total} matches");
            for (i, hit) in rows("matches").iter().take(20).enumerate() {
                let citation = hit["citation"]
                    .as_str()
                    .unwrap_or_else(|| json_str(hit, "snippet_citation"));
                let snippet = hit["snippet_citation"]
                    .as_str()
                    .filter(|s| *s != citation)
                    .map(|s| format!(" (snippet {s})"))
                    .unwrap_or_default();
                let structure = hit
                    .get("structure")
                    .map(|row| {
                        format!(
                            " ({} structure={})",
                            json_str(row, "citation"),
                            json_str(row, "selector")
                        )
                    })
                    .unwrap_or_default();
                let _ = writeln!(
                    text,
                    "[{}] {citation}{snippet}{structure} ({:.160}) — {:.512}",
                    i + 1,
                    json_str(hit, "heading"),
                    json_str(hit, "snippet")
                );
                row_ends.push(text.len());
            }
        }
        "outline" => {
            total = count("units");
            let _ = writeln!(
                text,
                "{}/{} ({} units, offset {})",
                json_str(metadata, "collection"),
                json_str(metadata, "snapshot_id"),
                metadata["unit_count"],
                metadata["offset"]
            );
            for unit in rows("units").iter().take(40) {
                let _ = writeln!(
                    text,
                    "{} {:.200}",
                    json_str(unit, "citation"),
                    json_str(unit, "heading")
                );
                row_ends.push(text.len());
            }
        }
        "capture" => {
            let _ = writeln!(
                text,
                "Citation: {} ({} units, sha256={:.12}...)",
                json_str(metadata, "citation"),
                metadata["unit_count"],
                json_str(metadata, "acquired_sha256")
            );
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
                let _ = writeln!(
                    text,
                    "#{} {:.200}",
                    json_str(unit, "locator"),
                    json_str(unit, "heading")
                );
                row_ends.push(text.len());
            }
        }
        "list" => {
            let snapshots = metadata.get("snapshots").is_some();
            kind = if snapshots {
                "snapshots"
            } else {
                "collections"
            };
            total = count(kind);
            let _ = writeln!(text, "{total} {kind}");
            for item in rows(kind).iter().take(40) {
                if snapshots {
                    let _ = writeln!(
                        text,
                        "{} | {} bytes",
                        json_str(item, "citation"),
                        item["bytes_on_disk"]
                    );
                } else {
                    let _ = writeln!(
                        text,
                        "{} | {} snapshots | {} bytes",
                        json_str(item, "collection"),
                        item["snapshot_count"],
                        item["total_bytes"]
                    );
                }
                row_ends.push(text.len());
            }
        }
        "diff" => {
            if let Some(diff) = metadata["line_diff"].as_str() {
                format_line_diff_summary_text(
                    metadata,
                    diff,
                    metadata["line_diff_truncated"] == true,
                    &mut text,
                );
                return tool_success(text, Some(metadata.clone()));
            }
            append_diff_header(&mut text, metadata);
            for (label, key) in [
                ("Changed", "changed_units"),
                ("Added", "added_units"),
                ("Removed", "removed_units"),
                ("Ambiguous", "ambiguous_units"),
            ] {
                total += count(key);
                let _ = writeln!(text, "{label}: {}", count(key));
            }
            for unit in rows("changed_units").iter().take(12).map(|u| &u["right"]) {
                let _ = writeln!(
                    text,
                    "{} {:.200}",
                    json_str(unit, "citation"),
                    json_str(unit, "heading")
                );
                row_ends.push(text.len());
            }
        }
        "delete" => {
            let _ = write!(
                text,
                "Deleted {}/{} ({} snapshots remaining, {} bytes)",
                json_str(metadata, "collection"),
                json_str(metadata, "deleted_snapshot_id"),
                metadata["remaining_snapshots"],
                metadata["total_bytes"]
            );
        }
        _ => unreachable!("reads use a separate renderer"),
    }
    truncated |= text.len() > SUMMARY_LIMIT || row_ends.len() < total;
    if truncated {
        let cap = SUMMARY_LIMIT - SUMMARY_NOTICE;
        let shown = row_ends.partition_point(|&end| end <= cap);
        if shown < total {
            let end = if shown > 0 {
                row_ends[shown - 1]
            } else {
                text.len().min(cap)
            };
            text.truncate(text.floor_char_boundary(end));
            let _ = writeln!(text, "... (showing {shown} of {total} {kind})");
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
        let first = lists[0].first_mut().ok_or_else(evidence_wire_error)?;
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

pub(super) fn mcp_read_materialize_limit(max_bytes: Option<usize>) -> usize {
    max_bytes.map_or(MAX_MCP_BATCH_RESPONSE_BYTES, |limit| {
        limit.min(MAX_MCP_BATCH_RESPONSE_BYTES)
    })
}

fn serialize_map_excluding<S: serde::Serializer>(
    serializer: S,
    map: &serde_json::Map<String, Value>,
    skip: &[&str],
) -> Result<S::SerializeMap, S::Error> {
    use serde::ser::SerializeMap;
    let mut out = serializer.serialize_map(None)?;
    for (key, value) in map {
        if !skip.contains(&key.as_str()) {
            out.serialize_entry(key, value)?;
        }
    }
    Ok(out)
}

struct MapWithLineDiffRef<'a> {
    map: &'a serde_json::Map<String, Value>,
    line_diff: &'a str,
    line_diff_truncated: bool,
    truncated: bool,
    omitted_line_diff_bytes: usize,
}

impl Serialize for MapWithLineDiffRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut out = serialize_map_excluding(
            serializer,
            self.map,
            &[
                "line_diff",
                "line_diff_truncated",
                "truncated",
                "omitted_line_diff_bytes",
            ],
        )?;
        out.serialize_entry("line_diff", self.line_diff)?;
        out.serialize_entry("line_diff_truncated", &self.line_diff_truncated)?;
        out.serialize_entry("truncated", &self.truncated)?;
        if self.omitted_line_diff_bytes > 0 {
            out.serialize_entry("omitted_line_diff_bytes", &self.omitted_line_diff_bytes)?;
        }
        out.end()
    }
}

struct MapWithReadMetaRef<'a> {
    map: &'a serde_json::Map<String, Value>,
    returned_bytes: usize,
    truncated: bool,
    next_offset: Option<usize>,
}

impl Serialize for MapWithReadMetaRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut out = serialize_map_excluding(
            serializer,
            self.map,
            &["returned_bytes", "truncated", "next_offset"],
        )?;
        out.serialize_entry("returned_bytes", &self.returned_bytes)?;
        out.serialize_entry("truncated", &self.truncated)?;
        if let Some(next_offset) = self.next_offset {
            out.serialize_entry("next_offset", &next_offset)?;
        }
        out.end()
    }
}

fn fit_measured_prefix(maximum: usize, mut fits_len: impl FnMut(usize) -> bool) -> Option<usize> {
    let maximum = maximum.min(MAX_MCP_BATCH_RESPONSE_BYTES);
    if fits_len(maximum) {
        return Some(maximum);
    }
    fits_len(0).then(|| fitting_item_count(maximum, fits_len))
}

pub(super) fn fit_evidence_line_diff(
    budget: WireBudget<'_>,
    metadata: &mut Value,
) -> Result<Value, EvidenceError> {
    let line_diff = match std::mem::take(&mut metadata["line_diff"]) {
        Value::String(text) => text,
        _ => unreachable!("passage diff contains line diff text"),
    };
    let (truncated, overall) = (
        metadata["line_diff_truncated"] == true,
        metadata["truncated"] == true,
    );
    let mut text_buf = String::new();
    let base_legacy_len =
        (!budget.structured).then(|| serialized_tool_ok_envelope_len(budget.id, ""));
    let best = fit_measured_prefix(line_diff.len(), |count| {
        let end = crate::extract::floor_char_boundary(&line_diff, count);
        let diff_slice = &line_diff[..end];
        let is_diff_truncated = truncated || end < line_diff.len();
        let metadata_ref = MapWithLineDiffRef {
            map: metadata.as_object().expect("diff metadata object"),
            line_diff: diff_slice,
            line_diff_truncated: is_diff_truncated,
            truncated: overall || is_diff_truncated,
            omitted_line_diff_bytes: line_diff.len() - end,
        };
        let wire_len = if budget.structured {
            format_line_diff_summary_text(metadata, diff_slice, is_diff_truncated, &mut text_buf);
            serialized_envelope_len_ref(
                budget.id,
                &StructuredResultRef {
                    content: [TextBlockRef {
                        kind: "text",
                        text: &text_buf,
                    }],
                    is_error: false,
                    structured_content: &metadata_ref,
                },
            )
        } else {
            base_legacy_len
                .expect("legacy base len")
                .saturating_add(counted_json_len(&metadata_ref, true))
        };
        wire_len < MAX_MCP_BATCH_RESPONSE_BYTES
    })
    .ok_or_else(evidence_wire_error)?;
    let end = crate::extract::floor_char_boundary(&line_diff, best);
    let is_diff_truncated = truncated || end < line_diff.len();
    metadata["line_diff"] = json!(&line_diff[..end]);
    metadata["line_diff_truncated"] = json!(is_diff_truncated);
    metadata["truncated"] = json!(overall || is_diff_truncated);
    set_omission(metadata, "omitted_line_diff_bytes", line_diff.len() - end);
    let result = evidence_success(budget, metadata);
    debug_assert!(fits_evidence(budget, &result));
    Ok(result)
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
    let meta_cap = MAX_MCP_SINGLE_STRUCTURED_BYTES - 128;
    if budget.structured && json_line_len(&metadata) - 1 > meta_cap {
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
        if json_line_len(&metadata) - 1 > meta_cap {
            metadata["heading"] = json!("");
            metadata["heading_path"] = json!([]);
            metadata["alignment_key"] = json!("");
        }
        if json_line_len(&metadata) - 1 > meta_cap {
            return Err(evidence_wire_error());
        }
    }
    let integrity = serde_json::to_string(&read.integrity).expect("serializable integrity report");
    if let Some(view) = &read.structure {
        // A relationship is atomic. Its body is a rendering, never a byte
        // prefix of the cited passage, so no continuation may be inferred.
        let result = if budget.structured {
            metadata
                .as_object_mut()
                .expect("read metadata object")
                .remove("next_offset");
            tool_pages(&metadata, vec![body])
        } else {
            tool_ok(format!(
                "{}\nIntegrity: {integrity}\n\n{body}",
                view.archive_cue()
            ))
        };
        return fits_evidence(budget, &result)
            .then_some(result)
            .ok_or_else(evidence_wire_error);
    }
    let legacy_header = |end: usize, truncated: bool, next_offset: Option<usize>| {
        let cont = match next_offset {
            Some(next) => format!("\nNext offset: {next}"),
            None if truncated => "\nIncrease max_bytes to read the next character.".into(),
            None => String::new(),
        };
        format!(
            "Citation: {}\nIntegrity: {integrity}\nReturned bytes: {end}\nTruncated: {truncated}{cont}\n\n",
            read.citation
        )
    };
    let mut meta_buf = Vec::new();
    let best = fit_measured_prefix(body.len(), |count| {
        let end = crate::extract::floor_char_boundary(&body, count);
        let truncated = read.truncated || end < body.len();
        let next_offset = (truncated && end != 0).then_some(read.offset + end);
        let wire_len = if budget.structured {
            meta_buf.clear();
            serde_json::to_writer(
                &mut meta_buf,
                &MapWithReadMetaRef {
                    map: metadata.as_object().expect("read metadata object"),
                    returned_bytes: end,
                    truncated,
                    next_offset,
                },
            )
            .expect("serializable read metadata");
            let meta_str = std::str::from_utf8(&meta_buf).expect("JSON metadata is UTF-8");
            serialized_pages_envelope_len(budget.id, meta_str, &[&body[..end]])
        } else {
            let empty_len = serialized_tool_ok_envelope_len(
                budget.id,
                &legacy_header(end, truncated, next_offset),
            );
            empty_len.saturating_add(counted_json_len(&body[..end], false).saturating_sub(2))
        };
        wire_len < MAX_MCP_BATCH_RESPONSE_BYTES
    })
    .ok_or_else(evidence_wire_error)?;
    let end = crate::extract::floor_char_boundary(&body, best);
    let truncated = read.truncated || end < body.len();
    let next_offset = (truncated && end != 0).then_some(read.offset + end);
    metadata["returned_bytes"] = json!(end);
    metadata["truncated"] = json!(truncated);
    set_optional(&mut metadata, "next_offset", next_offset);
    let result = if budget.structured {
        let page = if end == body.len() {
            body
        } else {
            body[..end].to_owned()
        };
        tool_pages(&metadata, vec![page])
    } else {
        let mut text = legacy_header(end, truncated, next_offset);
        text.push_str(&body[..end]);
        tool_ok(text)
    };
    debug_assert!(fits_evidence(budget, &result));
    Ok(result)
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
    let mut payload = json!({ "kind": error.kind(), "exit_code": error.exit_code() });
    if let EvidenceError::Fetch(error) = error {
        set_optional(&mut payload, "block_reason", error.block_reason());
        set_optional(&mut payload, "hint", crate::fetch::fetch_error_hint(error));
    }
    let message = error.to_string();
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
