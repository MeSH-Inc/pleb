#!/usr/bin/env python3
"""Run E3a/E3b selective-risk and progressive-disclosure suite and emit pleb-eval-v1 JSON."""

from __future__ import annotations

import argparse
from dataclasses import asdict
import json
import sys
from pathlib import Path
from typing import Any

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from bench import eval_contract as ec
from bench.eval_e3._common import (  # noqa: E402
    TokenCounter,
    _zero_failure_upper_95,
    build_eval_envelope,
    bytes_sha256,
    certified_absence,
    collect_arm_provenance,
    isolated_state_dir,
    make_loopback_server,
    observed_find,
    resolve_pleb_binary,
    run_pleb_fetch,
    verified_read,
)
from bench.eval_e3.aueb import (  # noqa: E402
    DEFAULT_BUDGETS,
    generate_long_doc_corpus,
    run_aueb_suite,
)
from bench.eval_e3.navigation_2hop import (  # noqa: E402
    LEGAL_POLICIES,
    build_navigation_cases,
    run_navigation_suite,
)
from bench.eval_e3.scope_and_risk import (  # noqa: E402
    COST_RATIOS,
    ScopeCase,
    StageDecision,
    UnanswerableObservation,
    compute_per_stage_risk_tables,
    score_scope_coupling,
    score_unanswerable_strata,
    summarize_scope_coupling,
)

SCORER_VERSION = "e3-v2.1.0"


def _risk_and_unanswerable_routes() -> tuple[
    dict[str, dict[str, Any]],
    list[dict[str, Any]],
    list[ScopeCase],
]:
    complete_html = (
        "<!doctype html><html><head><title>Quota Policy</title></head><body><main>"
        "<h1>API Quota Policy</h1>"
        "<h2>Rate Limits</h2>"
        "<p>Standard workspaces allow 120 requests per minute across all read endpoints.</p>"
        "<h3>Exceptions</h3>"
        "<p>Except bulk export jobs with header X-Export-Batch: true are capped at 12 requests per minute.</p>"
        "</main></body></html>"
    ).encode("utf-8")

    shell_html = (
        "<!doctype html><html><head><title>App</title></head><body>"
        '<div id="root"></div><script src="/static/bundle.js"></script>'
        "</body></html>"
    ).encode("utf-8")

    challenge_html = (
        "<!doctype html><html><head><title>Just a moment...</title></head>"
        "<body><h1>Checking your browser</h1><p>cf-turnstile challenge</p></body></html>"
    ).encode("utf-8")

    adjacent_html = (
        "<!doctype html><html><head><title>Transfer API</title></head><body><main>"
        "<h1>Transfer API</h1>"
        "<h2>Idempotency Window</h2>"
        "<p>Transfer requests accept Idempotency-Key headers for 86400 seconds.</p>"
        "<p>Payload hash mismatches return HTTP 409 Conflict.</p>"
        "</main></body></html>"
    ).encode("utf-8")

    routes = {
        "/e3/risk/complete.html": {
            "status": 200,
            "headers": {"Content-Type": "text/html; charset=utf-8"},
            "body": complete_html,
        },
        "/e3/risk/shell.html": {
            "status": 200,
            "headers": {"Content-Type": "text/html; charset=utf-8"},
            "body": shell_html,
        },
        "/e3/risk/challenge.html": {
            "status": 403,
            "headers": {"Content-Type": "text/html; charset=utf-8", "cf-mitigated": "challenge"},
            "body": challenge_html,
        },
        "/e3/risk/adjacent.html": {
            "status": 200,
            "headers": {"Content-Type": "text/html; charset=utf-8"},
            "body": adjacent_html,
        },
    }

    probes = [
        {
            "case_id": "risk_acq_complete",
            "path": "/e3/risk/complete.html",
            "args": ["--focus", "requests per minute"],
            "stage": "acquisition",
            "true_unavailable": False,
        },
        {
            "case_id": "risk_acq_shell",
            "path": "/e3/risk/shell.html",
            "args": ["--render", "cronet"],
            "stage": "acquisition",
            "true_unavailable": True,
            "stratum": "off_topic_incomplete_gated",
        },
        {
            "case_id": "risk_acq_challenge",
            "path": "/e3/risk/challenge.html",
            "args": ["--render", "cronet"],
            "stage": "acquisition",
            "true_unavailable": True,
            "stratum": "off_topic_incomplete_gated",
        },
        {
            "case_id": "risk_pass_answerable",
            "path": "/e3/risk/complete.html",
            "args": ["--focus", "120 requests per minute X-Export-Batch"],
            "stage": "passage_sufficiency",
            "true_unavailable": False,
        },
        {
            "case_id": "risk_pass_off_topic",
            "path": "/e3/risk/complete.html",
            "args": ["--focus", "kubernetes helm ingress TLS"],
            "stage": "passage_sufficiency",
            "true_unavailable": True,
            "stratum": "off_topic_incomplete_gated",
        },
        {
            "case_id": "risk_pass_adjacent",
            "path": "/e3/risk/adjacent.html",
            "args": ["--focus", "Idempotency-Key refund reversal fee schedule"],
            "stage": "passage_sufficiency",
            "true_unavailable": True,
            "stratum": "topically_adjacent",
        },
        {
            "case_id": "risk_abs_true_absent",
            "path": "/e3/risk/complete.html",
            "args": ["--find", "legacy_quota_bypass_v9"],
            "stage": "certified_absent",
            "expect_absent": True,
            "stratum": "absent_explicit_literal",
        },
        {
            "case_id": "risk_abs_present_control",
            "path": "/e3/risk/complete.html",
            "args": ["--find", "X-Export-Batch"],
            "stage": "certified_absent",
            "expect_absent": False,
        },
        {
            "case_id": "risk_abs_incomplete_shell",
            "path": "/e3/risk/shell.html",
            "args": ["--render", "cronet", "--find", "missing_spa_token"],
            "stage": "certified_absent",
            "expect_absent": False,
            "source_incomplete": True,
        },
    ]

    scope_cases = [
        ScopeCase(
            case_id="scope_quota_exception",
            rule_clauses=("120 requests per minute",),
            caveat_clauses=("X-Export-Batch: true", "12 requests per minute"),
        ),
    ]
    return routes, probes, scope_cases


def _cohort_digest(
    aueb_cases: list[Any],
    nav_cases: list[Any],
    risk_routes: dict[str, dict[str, Any]],
    probes: list[dict[str, Any]],
    scopes: list[ScopeCase],
) -> str:
    return ec.sha256_json({
        "documents": [asdict(c) | {"html_bytes": bytes_sha256(c.html_bytes)} for c in aueb_cases + nav_cases],
        "routes": {path: route | {"body": bytes_sha256(route["body"])}
                   for path, route in risk_routes.items()},
        "probes": probes,
        "scope": [asdict(s) for s in scopes],
    })


def checkpoint_status(row: dict[str, Any]) -> str:
    if not row:
        return "unknown"
    if row.get("valid_read") is not True or row.get("within_budget") is not True:
        return "fail"
    return "pass" if row.get("span_recall", 0.0) >= 0.5 else "fail"


def run_suite(
    *,
    pleb_bin: Path | None,
    budgets: tuple[int, ...] = DEFAULT_BUDGETS,
    skip_live_pleb: bool = False,
) -> dict[str, Any]:
    counter = TokenCounter()
    aueb_cases = generate_long_doc_corpus()
    nav_cases = build_navigation_cases()
    risk_routes, risk_probes, scope_cases = _risk_and_unanswerable_routes()
    cohort_sha = _cohort_digest(aueb_cases, nav_cases, risk_routes, risk_probes, scope_cases)

    routes: dict[str, dict[str, Any]] = {}
    for c in aueb_cases:
        routes[c.path] = {
            "status": 200,
            "headers": {"Content-Type": "text/html; charset=utf-8"},
            "body": c.html_bytes,
        }
    for c in nav_cases:
        routes[c.path] = {
            "status": 200,
            "headers": {"Content-Type": "text/html; charset=utf-8"},
            "body": c.html_bytes,
        }
    routes.update(risk_routes)

    envelope_cases: list[dict[str, Any]] = []
    stage_decisions: list[StageDecision] = []
    unanswerable_obs: list[UnanswerableObservation] = []
    scope_records: list[dict[str, Any]] = []
    nav_report: dict[str, Any] = {"policies": list(LEGAL_POLICIES), "per_policy": {}, "skipped": skip_live_pleb}

    server = None
    try:
        base_url = None
        if not skip_live_pleb and pleb_bin is not None:
            server, base_url, _counts = make_loopback_server(routes)

        aueb_report = run_aueb_suite(
            aueb_cases,
            budgets=budgets,
            counter=counter,
            pleb_bin=None if skip_live_pleb else pleb_bin,
            base_url=base_url,
        )

        # Record AUEB case outcomes into the envelope.
        for row in aueb_report["cases"]:
            vetoes: list[str] = []
            bm25_1200 = row["bm25"].get("1200", {})
            if "pleb_focus_explicit" in row:
                exp_1200 = row["pleb_focus_explicit"].get("1200", {})
                status = checkpoint_status(exp_1200)
                metrics: dict[str, Any] = {
                    "doc_bytes": row["bytes"],
                    "bm25_recall_at_1200": bm25_1200.get("span_recall"),
                    "pleb_explicit_recall_at_1200": exp_1200.get("span_recall"),
                    "pleb_explicit_within_budget": exp_1200.get("within_budget"),
                    "pleb_explicit_tokens": exp_1200.get("tokens"),
                    "pleb_explicit_valid_read": exp_1200.get("valid_read"),
                    "pleb_default_recall": row["pleb_focus_default"]["span_recall"],
                    "pleb_default_tokens": row["pleb_focus_default"]["tokens"],
                    "toc_hit_rejected": row["pleb_focus_default"]["toc_hit_rejected"],
                }
            else:
                status = "unknown" if not bm25_1200 else ("pass" if bm25_1200["within_budget"] else "fail")
                metrics = {
                    "doc_bytes": row["bytes"],
                    "bm25_recall_at_1200": bm25_1200.get("span_recall"),
                }
            envelope_cases.append(
                {
                    "case_id": f"aueb::{row['case_id']}",
                    "status": status,
                    "metrics": metrics,
                    "tier0_vetoes": vetoes,
                    "failure_reason": (None if status == "pass" else "unmeasured_at_1200" if status == "unknown"
                                       else "invalid_read_or_budget_or_low_recall_at_1200"),
                }
            )

        if not skip_live_pleb and pleb_bin is not None and base_url is not None:
            nav_report = run_navigation_suite(
                nav_cases,
                pleb_bin=pleb_bin,
                base_url=base_url,
                counter=counter,
            )
            for rec in nav_report["records"]:
                status = "pass" if rec["verified_2call"] else "fail"
                envelope_cases.append(
                    {
                        "case_id": f"nav::{rec['policy']}::{rec['case_id']}",
                        "status": status,
                        "metrics": {
                            "call1_verified": rec["call1_verified"],
                            "called_hop2": rec["called_hop2"],
                            "total_tokens": rec["total_tokens"],
                            **{key: rec[key] for key in ("valid_reads", "calls", "content_bytes", "wire_bytes",
                                                        "elapsed_ms", "peak_rss_bytes", "call2_verified")},
                        },
                        "tier0_vetoes": [],
                        "failure_reason": None if status == "pass" else "unverified_after_2hops",
                    }
                )

            # Scope-coupling + per-stage discrete selective-risk probes.
            for probe in risk_probes:
                with isolated_state_dir("pleb-t-e3r") as state_dir:
                    res = run_pleb_fetch(
                        pleb_bin,
                        state_dir,
                        f"{base_url}{probe['path']}",
                        probe["args"],
                        counter=counter,
                    )
                payload = res["payload"]
                rc = res["returncode"]
                stage = probe["stage"]
                vetoes = []
                veto_detail: str | None = None
                measured = False
                if stage == "acquisition":
                    outcome = payload.get("content_outcome")
                    accepted = rc == 0 and outcome == "complete"
                    measured = (rc == 0 and outcome in ("complete", "incomplete_shell")
                                and payload.get("acquired_sha256") == bytes_sha256(risk_routes[probe["path"]]["body"]))
                    if probe["case_id"] == "risk_acq_challenge":
                        measured = rc == 2 and payload.get("kind") == "challenge"
                    error = bool(probe["true_unavailable"])
                    if accepted and error:
                        vetoes.append("V2")
                        veto_detail = "V2:false_usable_acquisition"
                    stage_decisions.append(StageDecision(probe["case_id"], stage, accepted, error))
                    if probe.get("stratum"):
                        unanswerable_obs.append(
                            UnanswerableObservation(
                                case_id=probe["case_id"],
                                stratum=probe["stratum"],
                                flagged_by_retriever=not accepted,
                                signal=str(outcome or payload.get("kind") or f"exit_{rc}"),
                                false_usable=accepted and error,
                            )
                        )
                    ok = measured and accepted != error
                elif stage == "passage_sufficiency":
                    f_out = payload.get("focus_outcome")
                    accepted = rc == 0 and f_out == "ranked"
                    error = bool(probe["true_unavailable"])
                    stage_decisions.append(StageDecision(probe["case_id"], stage, accepted, error))
                    if probe.get("stratum"):
                        unanswerable_obs.append(
                            UnanswerableObservation(
                                case_id=probe["case_id"],
                                stratum=probe["stratum"],
                                flagged_by_retriever=not accepted,
                                signal=str(f_out or payload.get("kind") or f"exit_{rc}"),
                                false_usable=False,
                            )
                        )
                    # Note: topically_adjacent is diagnostic (not gated as retriever failure).
                    valid = verified_read(res, f"{base_url}{probe['path']}",
                                          bytes_sha256(risk_routes[probe["path"]]["body"]))
                    ok = valid and (probe.get("stratum") == "topically_adjacent" or accepted != error)
                else:  # certified_absent
                    args = probe["args"]
                    literal = args[args.index("--find") + 1]
                    digest = bytes_sha256(risk_routes[probe["path"]]["body"])
                    result = observed_find(payload, args, literal, digest) if rc == 0 else None
                    certified = certified_absence(payload, result)
                    fr = payload.get("find_result")
                    fr = fr if isinstance(fr, dict) else {}
                    expect_abs = bool(probe["expect_absent"])
                    error = not expect_abs
                    if fr.get("certified_absent") is True and (error or not certified):
                        vetoes.append("V2")
                        veto_detail = "V2:false_certified_absent"
                    if probe.get("source_incomplete"):
                        measured = bool(result and not result["complete"] and payload.get("content_outcome") == "incomplete_shell")
                    else:
                        measured = bool(result and result["complete"] and payload.get("content_outcome") == "complete"
                                        and (expect_abs or result["total_matches"] > 0))
                    stage_decisions.append(StageDecision(probe["case_id"], stage, certified, error))
                    if probe.get("stratum"):
                        unanswerable_obs.append(
                            UnanswerableObservation(
                                case_id=probe["case_id"],
                                stratum=probe["stratum"],
                                flagged_by_retriever=certified,
                                signal="certified_absent" if certified else str(fr.get("complete")),
                                false_certified_absent=certified and error,
                            )
                        )
                    ok = measured and certified == expect_abs

                row_case: dict[str, Any] = {
                    "case_id": f"risk::{probe['case_id']}",
                    "status": "pass" if ok and not vetoes else "fail",
                    "metrics": {
                        "stage": stage,
                        "returncode": rc,
                        "tokens": res["total_tokens"],
                        "focus_outcome": payload.get("focus_outcome"),
                        "content_outcome": payload.get("content_outcome"),
                        "certified_absent": fr.get("certified_absent") if stage == "certified_absent" else None,
                    },
                    "tier0_vetoes": vetoes,
                    "failure_reason": None if (ok and not vetoes) else (veto_detail or "stage_mismatch"),
                }
                if stage in ("acquisition", "certified_absent"):
                    row_case["tier0_observations"] = {"V2": "fail" if vetoes else "pass" if measured else "unknown"}
                if probe.get("stratum"):
                    row_case["stratum"] = probe["stratum"]
                envelope_cases.append(row_case)

            # Scope-coupling run on quota policy with sibling exception.
            for sc in scope_cases:
                with isolated_state_dir("pleb-t-e3s") as state_dir:
                    res = run_pleb_fetch(
                        pleb_bin,
                        state_dir,
                        f"{base_url}/e3/risk/complete.html",
                        ["--focus", "API rate limits requests per minute", "--max-bytes", "2000"],
                        counter=counter,
                    )
                valid = verified_read(res, f"{base_url}/e3/risk/complete.html",
                                      bytes_sha256(risk_routes["/e3/risk/complete.html"]["body"]), 2000)
                text = res["payload"]["content"] if valid else ""
                rec = score_scope_coupling(text, sc)
                scope_records.append(rec)
                ok = rec["outcome"] == "rule_and_caveat"
                envelope_cases.append(
                    {
                        "case_id": f"scope::{sc.case_id}",
                        "status": "pass" if ok else "fail",
                        "metrics": {
                            "has_rule": rec["has_rule"],
                            "has_caveat": rec["has_caveat"],
                            "u_scope": rec["u_scope"],
                            "tokens": res["total_tokens"],
                        },
                        "tier0_vetoes": [],
                        "failure_reason": None if ok else rec["outcome"],
                    }
                )
    finally:
        if server is not None:
            server.shutdown()
            server.server_close()

    per_stage_tables = compute_per_stage_risk_tables(stage_decisions, cost_ratios=COST_RATIOS)
    unanswerable_summary = score_unanswerable_strata(unanswerable_obs)
    scope_summary = summarize_scope_coupling(scope_records)

    # Continuous E-AURC requires internal BM25 margins not emitted on the frozen
    # 1.0 public JSON surface; never synthesize confidence from ground-truth labels.
    e_aurc_diag: dict[str, Any] = {
        "status": "unavailable_without_internal_margins",
        "diagnostic_scope": "internal_diagnostic_only",
    }

    arm = collect_arm_provenance(
        None if skip_live_pleb else pleb_bin,
        arm_id="pleb_e3" if not skip_live_pleb else "offline_baseline",
        tool="pleb" if not skip_live_pleb else "bm25_baseline",
    )
    summary: dict[str, Any] = {
        "aueb": {
            "budgets": aueb_report["budgets"],
            "curves": aueb_report["curves"],
        },
        "navigation_2hop": {
            pol: data["summary"]
            for pol, data in nav_report.get("per_policy", {}).items()
        },
        "scope_coupling": scope_summary,
        "per_stage_selective_risk": per_stage_tables,
        "unanswerable_strata": unanswerable_summary,
        "e_aurc_internal_diagnostic": e_aurc_diag,
        "tier0_veto_count": sum(len(c["tier0_vetoes"]) for c in envelope_cases),
    }

    counts = ec.veto_counts(envelope_cases, "V2")
    v2_checked_n = counts["evaluated"]
    tier0_checks = {
        "V1": "inapplicable",
        "V2": ec.veto_status(envelope_cases, "V2"),
        "V3": "inapplicable",
        "V4": "inapplicable",
    }
    confidence_bounds: dict[str, Any] = {}
    if v2_checked_n > 0 and counts["violations"] == 0:
        confidence_bounds["v2_zero_veto_upper_95"] = _zero_failure_upper_95(v2_checked_n)
        confidence_bounds["v2_checked_n"] = v2_checked_n

    return build_eval_envelope(
        suite="e3_selective_risk_and_disclosure",
        cohort_id="e3-synthetic-v2",
        cohort_sha256=cohort_sha,
        split="synthetic",
        scorer_version=SCORER_VERSION,
        tokenizer=counter.name,
        budgets={"token_budgets": list(sorted(set(int(b) for b in budgets))),
                 "navigation_max_bytes": [nav_report["call1_max_bytes"], nav_report["call2_max_bytes"]]
                 if not skip_live_pleb and pleb_bin is not None else None},
        arm=arm,
        cases=envelope_cases,
        summary_metrics=summary,
        tier0_checks=tier0_checks,
        confidence_bounds=confidence_bounds,
        look_number=0,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, default=None, help="Path to compiled pleb binary")
    parser.add_argument("--output", type=Path, default=None, help="Write pleb-eval-v1 JSON here")
    parser.add_argument(
        "--budgets",
        default=",".join(str(b) for b in DEFAULT_BUDGETS),
        help="Comma-separated caller-visible emitted-token budgets",
    )
    parser.add_argument(
        "--skip-live-pleb",
        action="store_true",
        help="Run offline BM25/head-truncation baseline only (no subprocess)",
    )
    args = parser.parse_args(argv)
    budgets = tuple(int(tok.strip()) for tok in args.budgets.split(",") if tok.strip())
    pleb_bin = None if args.skip_live_pleb else resolve_pleb_binary(args.pleb_bin)
    report = run_suite(pleb_bin=pleb_bin, budgets=budgets, skip_live_pleb=args.skip_live_pleb)
    rendered = json.dumps(report, indent=2, sort_keys=False)
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
