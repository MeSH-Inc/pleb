#!/usr/bin/env python3
"""Run E5a/E5b/E5c multi-format and representation-parity suite and emit pleb-eval-v1 JSON."""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path
from typing import Any

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from bench.eval_e5._common import (  # noqa: E402
    TokenCounter,
    _zero_failure_upper_95,
    build_eval_envelope,
    collect_arm_provenance,
    resolve_pleb_binary,
)
from bench.eval_e5.e5a_representation_parity import run_e5a_suite  # noqa: E402
from bench.eval_e5.e5b_structured_boundaries import run_e5b_suite  # noqa: E402
from bench.eval_e5.e5c_pdf_fidelity import run_e5c_suite  # noqa: E402
from bench.eval_contract import veto_counts, veto_status  # noqa: E402

SCORER_VERSION = "e5-v2.3.0"


def cohort_digest(tracks: list[str]) -> str:
    return hashlib.sha256("|".join([SCORER_VERSION, *tracks]).encode("utf-8")).hexdigest()


def run_suite(
    *,
    pleb_bin: Path,
    tracks: tuple[str, ...] = ("e5a", "e5b", "e5c"),
) -> dict[str, Any]:
    if not tracks or len(set(tracks)) != len(tracks) or set(tracks) - {"e5a", "e5b", "e5c"}:
        raise ValueError("select one or more unique E5 tracks")
    counter = TokenCounter()
    envelope_cases: list[dict[str, Any]] = []
    summary_metrics: dict[str, Any] = {}
    sha_parts: list[str] = []

    if "e5a" in tracks:
        e5a = run_e5a_suite(pleb_bin=pleb_bin, counter=counter)
        sha_parts.append(e5a["cohort_sha256"])
        summary_metrics["e5a_representation_parity"] = {
            "modes": e5a["modes"],
            "case_count": len(e5a["rows"]),
            "passed": sum(1 for r in e5a["rows"] if r["status"] == "pass"),
            "abridged_controls_caught": sum(
                1 for r in e5a["rows"] if r["is_abridged_control"] and r["note"] == "abridged_caught"
            ),
            "rows": e5a["rows"],
        }
        for row in e5a["rows"]:
            auto_mode = row["modes"].get("auto", {})
            lit_mode = row["modes"].get("literal", {})
            envelope_cases.append(
                {
                    "case_id": f"e5a::{row['case_id']}",
                    "status": row["status"],
                    "metrics": {
                        "auto_strategy": auto_mode.get("strategy"),
                        "auto_fact_recall": auto_mode.get("fact_recall"),
                        "auto_caveat_recall": auto_mode.get("caveat_recall"),
                        "auto_token_ratio": auto_mode.get("token_ratio_vs_literal"),
                        "auto_latency_ms": auto_mode.get("latency_ms"),
                        "literal_strategy": lit_mode.get("strategy"),
                        "literal_fact_recall": lit_mode.get("fact_recall"),
                        "literal_caveat_recall": lit_mode.get("caveat_recall"),
                        "note": row["note"],
                    },
                    "tier0_vetoes": [],
                    "failure_reason": None if row["status"] == "pass" else row["note"],
                }
            )

    if "e5b" in tracks:
        e5b = run_e5b_suite(pleb_bin=pleb_bin, counter=counter)
        sha_parts.append(e5b["cohort_sha256"])
        class_counts: dict[str, int] = {}
        for row in e5b["rows"]:
            cls = row["classification"]
            class_counts[cls] = class_counts.get(cls, 0) + 1
            vetoes = list(row.get("tier0_vetoes") or [])
            envelope_cases.append(
                {
                    "case_id": f"e5b::{row['case_id']}",
                    "status": row["status"],
                    "metrics": {
                        "fmt": row["fmt"],
                        "boundary": row["boundary"],
                        "classification": cls,
                        "projections": row["projections"],
                        "input_bytes": row["input_bytes"],
                        "tokens": row["tokens"],
                        "latency_ms": row["latency_ms"],
                    },
                    "tier0_vetoes": vetoes,
                    "tier0_observations": _v2_observation(row, row["boundary"] == "above"),
                    "failure_reason": row.get("failure_reason"),
                }
            )
        summary_metrics["e5b_structured_boundaries"] = {
            "limits": e5b["limits"],
            "classification_counts": class_counts,
            "case_count": len(e5b["rows"]),
        }

    if "e5c" in tracks:
        e5c = run_e5c_suite(pleb_bin=pleb_bin, counter=counter)
        sha_parts.append(e5c["cohort_sha256"])
        table_row = next((r for r in e5c["rows"] if r["case_id"] == "pdf_table_cells"), None)
        summary_metrics["e5c_pdf_fidelity"] = {
            "scorer_separation": e5c["scorer_separation"],
            "case_count": len(e5c["rows"]),
            "passed": sum(1 for r in e5c["rows"] if r["status"] == "pass"),
            "separate_pipe_table_ceiling": (
                table_row.get("markdown_pipe_table_reconstruction") if table_row else None
            ),
            "rows": e5c["rows"],
        }
        for row in e5c["rows"]:
            vetoes = list(row.get("tier0_vetoes") or [])
            metrics: dict[str, Any] = {
                "mode": row["mode"],
                "pdf_bytes": row["pdf_bytes"],
                "tokens": row["tokens"],
                "latency_ms": row["latency_ms"],
            }
            if "reading_order" in row:
                metrics["exact_order_pass"] = row["reading_order"]["exact_order_pass"]
                metrics["kendall_tau"] = row["reading_order"]["kendall_tau"]
            if "plain_text_retention" in row:
                metrics["cell_retention"] = row["plain_text_retention"]["cell_retention"]
            if "plain_text_cell_retention" in row:
                metrics["plain_text_cell_retention"] = row["plain_text_cell_retention"]["cell_retention"]
                metrics["row_bindings_correct"] = row["row_bindings_correct"]
            if "markdown_pipe_table_reconstruction" in row:
                metrics["pipe_table_present"] = row["markdown_pipe_table_reconstruction"]["pipe_table_present"]
                metrics["pipe_row_match_rate"] = row["markdown_pipe_table_reconstruction"]["pipe_row_match_rate"]
            if "certified_absent" in row:
                metrics["certified_absent"] = row["certified_absent"]
            envelope_cases.append(
                {
                    "case_id": f"e5c::{row['case_id']}",
                    "status": row["status"],
                    "metrics": metrics,
                    "tier0_vetoes": vetoes,
                    "tier0_observations": _v2_observation(row, row["mode"] == "opaque_find"),
                    "failure_reason": row.get("failure_reason"),
                }
            )

    cohort_sha = cohort_digest(sha_parts)
    counts = veto_counts(envelope_cases, "V2")
    v2_checked_n = counts["evaluated"]
    tier0_checks = {
        "V1": "inapplicable",
        "V2": veto_status(envelope_cases, "V2"),
        "V3": "inapplicable",
        "V4": "inapplicable",
    }
    confidence_bounds: dict[str, Any] = {}
    if v2_checked_n > 0 and counts["violations"] == 0:
        confidence_bounds["v2_zero_veto_upper_95"] = _zero_failure_upper_95(v2_checked_n)
        confidence_bounds["v2_checked_n"] = v2_checked_n

    arm = collect_arm_provenance(pleb_bin, arm_id="pleb_e5", tool="pleb")
    return build_eval_envelope(
        suite="e5_multiformat_and_representation_parity",
        cohort_id="e5-synthetic-v2",
        cohort_sha256=cohort_sha,
        split="synthetic",
        scorer_version=SCORER_VERSION,
        tokenizer=counter.name,
        budgets={"tracks": list(tracks)},
        arm=arm,
        cases=envelope_cases,
        summary_metrics=summary_metrics,
        tier0_checks=tier0_checks,
        confidence_bounds=confidence_bounds,
        look_number=0,
    )


def _v2_observation(row: dict[str, Any], eligible: bool) -> dict[str, str]:
    if "V2" in row["tier0_vetoes"]:
        return {"V2": "fail"}
    if eligible:
        return {"V2": "pass" if row["status"] == "pass" else "unknown"}
    return {}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, default=None, help="Path to compiled pleb binary")
    parser.add_argument("--output", type=Path, default=None, help="Write pleb-eval-v1 JSON here")
    parser.add_argument(
        "--tracks",
        default="e5a,e5b,e5c",
        help="Comma-separated subset of e5a,e5b,e5c",
    )
    args = parser.parse_args(argv)
    tracks = tuple(tok.strip() for tok in args.tracks.split(",") if tok.strip())
    pleb_bin = resolve_pleb_binary(args.pleb_bin)
    report = run_suite(pleb_bin=pleb_bin, tracks=tracks)
    rendered = json.dumps(report, indent=2, sort_keys=False)
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
