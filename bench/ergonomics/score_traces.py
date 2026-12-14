#!/usr/bin/env python3
"""Deterministic mechanical telemetry aggregator for SREP swarm runs.

Reads `<run_dir>/traces/*.jsonl` (CLI traces from `pleb_trace.py` plus optional
MCP JSON-RPC traces) and computes objective metrics backing Dimensions D1-D7.
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import statistics
import sys
from collections import Counter, defaultdict
from typing import Any

CONTEXT_BLOWUP_BYTES = 40_960
CHALLENGE_REASONS = {"cloudflare_challenge", "bot_challenge"}
HELP_FLAGS = {"-h", "--help", "-V", "--version"}


def is_help_call(rec: dict[str, Any]) -> bool:
    argv = rec.get("argv") or []
    return (any(tok in HELP_FLAGS for tok in argv) or rec.get("subcommand") == "help"
            or rec.get("tool") == "tools/list" or argv == ["skill", "print"])


def is_raw_or_file_write(rec: dict[str, Any]) -> bool:
    argv = rec.get("argv") or []
    return "--raw" in argv or "-o" in argv or "--output" in argv or "--stage" in argv


def has_flag(argv: list[str], *flags: str) -> bool:
    for tok in argv:
        for flag in flags:
            if tok == flag or tok.startswith(flag + "="):
                return True
    return False


def classify_repeat(prev: dict[str, Any], curr: dict[str, Any]) -> str:
    """Classify a repeated URL call within a 3-turn window as productive vs friction."""
    prev_argv = prev.get("argv") or []
    curr_argv = curr.get("argv") or []
    prev_sub = prev.get("subcommand") or ""
    curr_sub = curr.get("subcommand") or ""
    prev_cues = set(prev.get("cues") or [])
    prev_br = prev.get("block_reason")
    prev_exit = prev.get("exit_code", 0)

    # Retrying an active bot/CAPTCHA challenge violates the escalation contract.
    if prev_br in CHALLENGE_REASONS or prev.get("error_kind") == "challenge":
        return "friction:challenge_retry"

    # Syntax error retry is always friction (already counted as syntax on prev).
    if prev.get("clap_or_arg_error"):
        return "friction:post_syntax_retry"

    # Intentional progressive drilldowns:
    if prev_sub == "fetch" and curr_sub == "fetch":
        if has_flag(prev_argv, "--outline", "--metadata-only") and has_flag(
            curr_argv, "--section", "--focus", "--offset"
        ):
            return "productive:outline_drilldown"
        if has_flag(prev_argv, "--focus") and has_flag(curr_argv, "--outline", "--section"):
            return "productive:focus_drilldown"
        if "Sections" in prev_cues and has_flag(curr_argv, "--section", "--focus", "--outline"):
            return "productive:section_drilldown"
        if ("UI-Gated" in prev_cues or "Warning" in prev_cues) and has_flag(
            curr_argv, "--reveal", "--scroll", "--render", "--wait-for-selector"
        ):
            return "productive:ui_gate_reveal"
        if "Next-Offset" in prev_cues and has_flag(curr_argv, "--offset", "--section"):
            return "productive:pagination"
        if (prev_exit == 8 and has_flag(prev_argv, "--render")
                and ("--format=html" in curr_argv or any(
                    a == "--format" and b == "html" for a, b in zip(curr_argv, curr_argv[1:])))):
            return "productive:source_inspection"
        if (has_flag(prev_argv, "--resources") or "Resources" in prev_cues) and (
            has_flag(curr_argv, "--stage-resources")
            or (has_flag(curr_argv, "--resources") and not has_flag(prev_argv, "--stage-resources"))
        ):
            return "productive:resource_enrichment"
        if has_flag(curr_argv, "--raw") and (has_flag(curr_argv, "-o", "--output") or prev_exit == 5):
            return "productive:capture_or_binary_stage"
        if has_flag(curr_argv, "--stage") and prev_exit == 5:
            return "productive:binary_stage"
        # Different --section or --focus query on the same doc is normal multi-question lookup.
        if has_flag(prev_argv, "--section") and has_flag(curr_argv, "--section") and prev_argv != curr_argv:
            return "productive:section_drilldown"
        if has_flag(prev_argv, "--focus") and has_flag(curr_argv, "--focus") and prev_argv != curr_argv:
            return "productive:focus_drilldown"

    # Fetch -> evidence capture is an intentional pinning step.
    if prev_sub in ("fetch", "crawl", "map") and curr_sub == "evidence":
        if "capture" in curr_argv:
            return "productive:evidence_capture"
        if "import" in curr_argv:
            return "productive:evidence_import"

    # Evidence capture refusal -> fetch -> import workaround is ergonomic friction.
    if prev_sub == "evidence" and "capture" in prev_argv and prev_exit != 0:
        if curr_sub == "fetch":
            return "friction:evidence_capture_fallback"

    # Map/crawl -> fetch is productive discovery-to-read progression.
    if prev_sub in ("map", "crawl") and curr_sub == "fetch":
        return "productive:explore_to_fetch"

    return "friction:repeat_refetch"


def percentile(values: list[int], pct: float) -> float | None:
    if not values:
        return None
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((pct / 100.0) * (len(s) - 1)))))
    return float(s[idx])


def load_traces(run_dir: str) -> dict[str, list[dict[str, Any]]]:
    traces_dir = os.path.join(run_dir, "traces")
    by_worker: dict[str, list[dict[str, Any]]] = {}
    for path in sorted(glob.glob(os.path.join(traces_dir, "*.jsonl"))):
        worker = os.path.splitext(os.path.basename(path))[0]
        rows: list[dict[str, Any]] = []
        with open(path, "r", encoding="utf-8") as fh:
            for line_no, raw in enumerate(fh, 1):
                raw = raw.strip()
                if not raw:
                    continue
                try:
                    obj = json.loads(raw)
                except json.JSONDecodeError as exc:
                    raise ValueError(f"Malformed trace {path}:{line_no}") from exc
                if not isinstance(obj, dict) or not ("argv" in obj or "tool" in obj):
                    raise ValueError(f"Missing invocation in {path}:{line_no}")
                obj["_line"] = line_no
                rows.append(obj)
        by_worker[worker] = rows
    return by_worker


def cache_observation(rec: dict[str, Any]) -> bool | None:
    meta = rec.get("meta") or {}
    if "cached" in meta:
        return meta["cached"]
    if "cached_hits" in meta or any(flag in (rec.get("argv") or []) for flag in ("--json", "--jsonl")):
        return None
    if rec.get("cached_header") is True:
        return True
    if rec.get("cached_header") is False and rec.get("subcommand") == "fetch" and rec.get("exit_code") == 0:
        return False
    return None


def analyze_cli_worker(worker: str, rows: list[dict[str, Any]]) -> dict[str, Any]:
    total_calls = len(rows)
    help_calls = 0
    non_help_calls = 0
    syntax_errors = 0
    friction_calls = 0
    productive_drilldowns = 0
    challenge_retries = 0
    evidence_fallbacks = 0
    blowups: list[dict[str, Any]] = []
    recovery_events: list[dict[str, Any]] = []
    friction_events: list[dict[str, Any]] = []

    exit_counts: Counter[str] = Counter()
    cue_counts: Counter[str] = Counter()
    error_kinds: Counter[str] = Counter()
    block_reasons: Counter[str] = Counter()
    subcommand_counts: Counter[str] = Counter()

    wall_times: list[int] = []
    stdout_total = 0
    stderr_total = 0
    bytes_by_task: defaultdict[str, int] = defaultdict(int)
    calls_by_task: defaultdict[str, int] = defaultdict(int)

    json_cache_hits = 0
    json_cache_obs = 0
    cef_escalations = 0
    daemon_errors = 0

    recent: defaultdict[str, list[dict[str, Any]]] = defaultdict(list)
    challenges: defaultdict[str, set[str]] = defaultdict(set)
    for idx, rec in enumerate(rows):
        sub = rec.get("subcommand") or ""
        subcommand_counts[sub or "<none>"] += 1
        exit_code = int(rec.get("exit_code", 0))
        exit_counts[str(exit_code)] += 1
        wall_ms = int(rec.get("wall_ms", 0))
        wall_times.append(wall_ms)

        out_b = int(rec.get("stdout_bytes", 0))
        err_b = int(rec.get("stderr_bytes", 0))
        stdout_total += out_b
        stderr_total += err_b

        task_id = rec.get("task_id") or "_untagged"
        bytes_by_task[task_id] += out_b + err_b
        calls_by_task[task_id] += 1

        meta = rec.get("meta") or {}
        cues = list(rec.get("cues") or [])
        for key, cue in (("next_offset", "Next-Offset"), ("warning", "Warning"), ("ui_gates_count", "UI-Gated")):
            if meta.get(key) and cue not in cues:
                cues.append(cue)
        rec = {**rec, "cues": cues}
        for cue in cues:
            cue_counts[cue] += 1
        if rec.get("error_kind"):
            ek = str(rec["error_kind"])
            error_kinds[ek] += 1
            if ek == "daemon_error":
                daemon_errors += 1
        if rec.get("block_reason"):
            block_reasons[str(rec["block_reason"])] += 1

        cached = cache_observation(rec)
        if isinstance(cached, bool):
            json_cache_obs += 1
            if cached:
                json_cache_hits += 1
        if isinstance(meta.get("cached_hits"), int):
            json_cache_hits += meta["cached_hits"]
            json_cache_obs += int(meta.get("batch_ok_count", 0))
        if meta.get("escalated") is True:
            cef_escalations += 1
        if isinstance(meta.get("escalated_count"), int):
            cef_escalations += meta["escalated_count"]

        if is_help_call(rec):
            help_calls += 1
            continue
        non_help_calls += 1

        is_friction = False
        friction_tag: str | None = None

        if rec.get("clap_or_arg_error"):
            syntax_errors += 1
            is_friction = True
            friction_tag = "friction:syntax"

        # Context blowup detection (> 40 KiB uncontrolled stdout on non-raw/non-file call).
        if out_b > CONTEXT_BLOWUP_BYTES and not is_raw_or_file_write(rec):
            blowups.append(
                {
                    "line": rec.get("_line"),
                    "task_id": task_id,
                    "subcommand": sub,
                    "stdout_bytes": out_b,
                    "argv": rec.get("argv"),
                }
            )

        # A new task may legitimately revisit the same document.
        curr_urls = set(rec.get("urls") or [])
        if curr_urls & challenges[task_id]:
            is_friction = True
            friction_tag = "friction:challenge_retry"
            challenge_retries += 1
        elif curr_urls and not is_friction:
            lookback = recent[task_id][-3:]
            for prev in reversed(lookback):
                if curr_urls & set(prev.get("urls") or []):
                    cls = classify_repeat(prev, rec)
                    if cls.startswith("productive:"):
                        productive_drilldowns += 1
                    else:
                        is_friction = True
                        friction_tag = cls
                        if cls == "friction:challenge_retry":
                            challenge_retries += 1
                        elif cls == "friction:evidence_capture_fallback":
                            evidence_fallbacks += 1
                    break

        recent[task_id].append(rec)
        if rec.get("block_reason") in CHALLENGE_REASONS or rec.get("error_kind") == "challenge":
            challenges[task_id].update(curr_urls)
        challenges[task_id].update(meta.get("challenge_urls", []))

        if is_friction:
            friction_calls += 1
            friction_events.append(
                {
                    "line": rec.get("_line"),
                    "task_id": task_id,
                    "tag": friction_tag,
                    "exit_code": exit_code,
                    "argv": rec.get("argv"),
                    "stderr_head": (rec.get("stderr_head") or "")[:200],
                }
            )

        # Record recovery pairs for every non-zero exit or actionable warning/UI-Gated cue.
        cues_set = set(rec.get("cues") or [])
        if exit_code != 0 or ("UI-Gated" in cues_set) or ("Warning" in cues_set):
            next_rec = next((r for r in rows[idx + 1:] if (r.get("task_id") or "_untagged") == task_id and not is_help_call(r)), None)
            recovery_events.append(
                {
                    "line": rec.get("_line"),
                    "task_id": task_id,
                    "exit_code": exit_code,
                    "error_kind": rec.get("error_kind"),
                    "block_reason": rec.get("block_reason"),
                    "cues": rec.get("cues") or [],
                    "argv": rec.get("argv"),
                    "stderr_head": (rec.get("stderr_head") or "")[:200],
                    "next_argv": next_rec.get("argv") if next_rec else None,
                    "next_exit_code": next_rec.get("exit_code") if next_rec else None,
                }
            )

    first_try_valid_rate = (
        round(1.0 - (syntax_errors / non_help_calls), 4) if non_help_calls else 1.0
    )
    friction_ratio = round(friction_calls / non_help_calls, 4) if non_help_calls else 0.0
    task_byte_values = [v for k, v in bytes_by_task.items() if k != "_untagged"] or list(
        bytes_by_task.values()
    )
    median_bytes_per_task = int(statistics.median(task_byte_values)) if task_byte_values else 0

    return {
        "worker": worker,
        "surface": "cli",
        "total_calls": total_calls,
        "non_help_calls": non_help_calls,
        "help_calls": help_calls,
        "syntax_errors": syntax_errors,
        "first_try_valid_rate": first_try_valid_rate,
        "friction_calls": friction_calls,
        "friction_ratio": friction_ratio,
        "productive_drilldowns": productive_drilldowns,
        "challenge_retries": challenge_retries,
        "evidence_fallbacks": evidence_fallbacks,
        "stdout_bytes_total": stdout_total,
        "stderr_bytes_total": stderr_total,
        "median_bytes_per_task": median_bytes_per_task,
        "context_blowup_count": len(blowups),
        "context_blowups": blowups,
        "wall_ms_p50": percentile(wall_times, 50),
        "wall_ms_p95": percentile(wall_times, 95),
        "json_cache_hits": json_cache_hits,
        "json_cache_obs": json_cache_obs,
        "cef_escalations": cef_escalations,
        "daemon_errors": daemon_errors,
        "subcommand_counts": dict(subcommand_counts),
        "exit_counts": dict(exit_counts),
        "cue_counts": dict(cue_counts),
        "error_kinds": dict(error_kinds),
        "block_reasons": dict(block_reasons),
        "calls_by_task": dict(calls_by_task),
        "bytes_by_task": dict(bytes_by_task),
        "friction_events": friction_events,
        "recovery_events": recovery_events,
    }


def analyze_mcp_worker(worker: str, rows: list[dict[str, Any]]) -> dict[str, Any]:
    # Score RPCs with the same task boundaries, recovery, repeat and size rules.
    normalized = []
    for rec in rows:
        sub = rec["tool"].removeprefix("pleb_")
        failed = bool(rec.get("is_error") or rec.get("rpc_code"))
        normalized.append({
            **rec, "subcommand": sub,
            "argv": [sub, *rec.get("flags", [])],
            "exit_code": int(failed),
            "stdout_bytes": rec.get("resp_bytes", 0),
            "clap_or_arg_error": failed and (
                rec.get("rpc_code") in (-32601, -32602)
                or rec.get("error_kind") in ("invalid_input", "invalid_params", "invalid_url")
            ),
        })
    summary = analyze_cli_worker(worker, normalized)
    summary.update(surface="mcp", resp_bytes_total=summary["stdout_bytes_total"],
                   tool_counts=dict(Counter(r["tool"] for r in rows)),
                   error_calls=sum(r["exit_code"] for r in normalized))
    return summary


def compute_overlap_urls(by_worker: dict[str, list[dict[str, Any]]]) -> list[dict[str, Any]]:
    url_hits: defaultdict[str, list[dict[str, Any]]] = defaultdict(list)
    for worker, rows in by_worker.items():
        for rec in rows:
            for u in rec.get("urls") or []:
                url_hits[u].append(
                    {
                        "worker": worker,
                        "subcommand": rec.get("subcommand"),
                        "exit_code": rec.get("exit_code"),
                        "wall_ms": rec.get("wall_ms"),
                        "cached": cache_observation(rec),
                    }
                )
    overlaps = []
    for url, hits in sorted(url_hits.items()):
        workers = sorted({h["worker"] for h in hits})
        if len(workers) >= 2:
            overlaps.append({"url": url, "workers": workers, "hits": hits})
    return overlaps


def anchored(value: float, best: float, mid: float, worst: float, weight: int) -> float:
    """Interpolate through all three SREP anchors, including the half-credit point."""
    if best < worst:
        return anchored(-value, -best, -mid, -worst, weight)
    fraction = ((value - worst) / (mid - worst) if value <= mid
                else 1 + (value - mid) / (best - mid))
    return round(weight * min(2, max(0, fraction)) / 2, 2)


def summarize_run(run_dir: str) -> dict[str, Any]:
    return summarize_workers(run_dir, load_traces(run_dir))


def summarize_workers(run_dir: str, by_worker: dict[str, list[dict[str, Any]]]) -> dict[str, Any]:
    worker_summaries: list[dict[str, Any]] = []
    for worker, rows in by_worker.items():
        cli = [r for r in rows if "tool" not in r]
        mcp = [r for r in rows if "tool" in r]
        if cli:
            worker_summaries.append(analyze_cli_worker(worker, cli))
        if mcp:
            worker_summaries.append(analyze_mcp_worker(worker, mcp))

    cli_workers = [w for w in worker_summaries if w["surface"] == "cli"]
    total_non_help = sum(w["non_help_calls"] for w in worker_summaries)
    if not total_non_help:
        raise ValueError("No scorable calls in traces")
    total_syntax = sum(w["syntax_errors"] for w in worker_summaries)
    total_friction = sum(w["friction_calls"] for w in worker_summaries)
    total_blowups = sum(w["context_blowup_count"] for w in worker_summaries)
    total_challenge_retries = sum(w["challenge_retries"] for w in worker_summaries)
    total_daemon_errors = sum(w["daemon_errors"] for w in worker_summaries)
    all_p50 = [w["wall_ms_p50"] for w in worker_summaries]
    all_p95 = [w["wall_ms_p95"] for w in worker_summaries]

    # Mechanical subscores for D1, D2, D3 (ergo-scorer combines with D4-D7 audits).
    d1_rate = (1.0 - total_syntax / total_non_help) if total_non_help else 1.0
    d2_ratio = (total_friction / total_non_help) if total_non_help else 0.0

    mechanical = {
        "cli_workers": len(cli_workers),
        "mcp_workers": sum(1 for w in worker_summaries if w["surface"] == "mcp"),
        "total_non_help_calls": total_non_help,
        "total_cli_non_help_calls": sum(w["non_help_calls"] for w in cli_workers),
        "total_mcp_non_help_calls": sum(w["non_help_calls"] for w in worker_summaries if w["surface"] == "mcp"),
        "total_syntax_errors": total_syntax,
        "first_try_valid_rate": round(d1_rate, 4),
        "d1_mechanical_score_of_15": anchored(d1_rate, .97, .85, .70, 15),
        "total_friction_calls": total_friction,
        "friction_ratio": round(d2_ratio, 4),
        "d2_mechanical_score_of_20": anchored(d2_ratio, .05, .20, .45, 20),
        "total_context_blowups": total_blowups,
        "total_challenge_retries": total_challenge_retries,
        "total_daemon_errors": total_daemon_errors,
        "median_worker_p50_ms": round(statistics.median(all_p50), 1) if all_p50 else None,
        "max_worker_p95_ms": round(max(all_p95), 1) if all_p95 else None,
    }

    return {
        "run_dir": os.path.abspath(run_dir),
        "mechanical_aggregate": mechanical,
        "overlap_urls": compute_overlap_urls(by_worker),
        "workers": worker_summaries,
    }


def render_markdown(summary: dict[str, Any]) -> str:
    m = summary["mechanical_aggregate"]
    lines = [
        "# SREP Mechanical Telemetry Summary",
        "",
        f"- **Run dir**: `{summary['run_dir']}`",
        f"- **Non-help calls**: {m['total_non_help_calls']} ({m['total_cli_non_help_calls']} CLI, {m['total_mcp_non_help_calls']} MCP) across `{m['cli_workers']}` CLI workers (`{m['mcp_workers']}` MCP workers)",
        f"- **D1 First-Try Valid Rate**: `{m['first_try_valid_rate']:.1%}` (`{m['total_syntax_errors']}` syntax/arg errors) -> `{m['d1_mechanical_score_of_15']}/15`",
        f"- **D2 Friction Ratio**: `{m['friction_ratio']:.1%}` (`{m['total_friction_calls']}` friction calls) -> `{m['d2_mechanical_score_of_20']}/20`",
        f"- **D3 Context Blowups (>40 KiB)**: `{m['total_context_blowups']}`",
        f"- **Gate B Challenge Retries**: `{m['total_challenge_retries']}` | **Daemon Errors**: `{m['total_daemon_errors']}`",
        "",
        "## Per-Worker Breakdown",
        "",
        "| Worker | Surface | Calls (non-help) | Help | Syntax Err | Friction | Drilldowns | Blowups | Median B/Task | p50 ms | p95 ms |",
        "| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |",
    ]
    for w in summary["workers"]:
        lines.append(
            f"| `{w['worker']}` | {w['surface']} | {w['non_help_calls']} | {w['help_calls']} | "
            f"{w['syntax_errors']} | {w['friction_calls']} ({w['friction_ratio']:.0%}) | "
            f"{w['productive_drilldowns']} | {w['context_blowup_count']} | "
            f"{w['median_bytes_per_task']:,} | {w['wall_ms_p50']} | {w['wall_ms_p95']} |"
        )

    if summary["overlap_urls"]:
        lines.extend(["", "## Cross-Worker Overlap URLs", ""])
        for ov in summary["overlap_urls"]:
            w_list = ", ".join(f"`{w}`" for w in ov["workers"])
            lines.append(f"- `{ov['url']}` -> {w_list} ({len(ov['hits'])} calls)")

    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description="Score pleb SREP JSONL telemetry traces.")
    parser.add_argument("run_dir", help="Path to /tmp/pe-<run-id> directory")
    parser.add_argument("--json-out", help="Write full JSON summary to this path")
    parser.add_argument("--md-out", help="Write Markdown summary to this path")
    args = parser.parse_args()

    summary = summarize_run(args.run_dir)
    md = render_markdown(summary)

    if args.json_out:
        with open(args.json_out, "w", encoding="utf-8") as fh:
            json.dump(summary, fh, indent=2, ensure_ascii=False)
            fh.write("\n")
    if args.md_out:
        with open(args.md_out, "w", encoding="utf-8") as fh:
            fh.write(md)
    else:
        sys.stdout.write(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
