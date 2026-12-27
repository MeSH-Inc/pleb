#!/usr/bin/env python3
"""Cross-tool evaluation scorecard aggregator (`E8`, `docs/61 §2.1 & §5`).

Ingests `pleb-eval-v1` JSON envelopes from E1–E7 (plus optional legacy
summaries from `bench/task_eval`, `bench/webmainbench`, and `corpus_evaluation`),
enforces strict contract/custody/split-authority validation and per-suite
cohort/case parity, and emits:

1. Tier 0 veto matrix (`V1`–`V4`) with zero-failure Clopper-Pearson bounds.
2. Custody & operating class table (`local_zero_telemetry`, `local_telemetry`,
   `hosted_cloud`) without penalizing competitors for class differences.
3. Tier 1 strictly tool-neutral 5-axis vector (with zero default scalar sum).
4. Separate `pleb`-only capability ledger (never scoring competitors `0.00`).
5. Pareto frontier analysis:
   - Verified Accuracy (maximize) vs. Tokens / Verified Answer (minimize)
   - Selective Risk (minimize) vs. Coverage (maximize)
6. Per-suite provenance table (pinning binary identity and report age per suite).
7. Cohort freshness & retirement ledger (look counts, contamination, expiry).
8. Optional caller-supplied weight preset ONLY, paired with a ±20% sensitivity
   flip check flagging preference-dependent rankings.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import re
import sys
from collections import defaultdict
from pathlib import Path
from typing import Any, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import eval_contract as ec  # noqa: E402

SCORECARD_VERSION = "pleb-scorecard-v1"
WMB_HOLDOUT_LOOK_BUDGET = 20

# Tool-neutral Tier 1 axes mapping metric names -> axis key.
TOOL_NEUTRAL_AXIS_METRICS: dict[str, tuple[str, ...]] = {
    "axis1_budgeted_task_utility": (
        "verified_rate",
        "counterfactual_accuracy",
        "aueb",
        "aueb_shipped_default",
        "aueb_explicit_max_bytes",
        "qa_accuracy",
        "claim_support_rate",
        "conflict_preservation_rate",
    ),
    "axis2_selective_risk_triage": (
        "abstention_f1",
        "cost_weighted_risk",
        "selective_risk",
        "coverage",
        "acquisition_selective_risk",
        "acquisition_coverage",
        "certified_absent_selective_risk",
        "certified_absent_coverage",
        "triage_precision",
        "triage_recall",
        "recovery_2call",
        "recovery_2call_focus_first",
        "recovery_2call_outline_first",
        "recovery_2call_literal_first",
        "u_scope",
    ),
    "axis3_structural_fidelity": (
        "table_cell_f1",
        "table_raw_f1",
        "table_raw_grid_f1",
        "table_span_f1",
        "table_span_expanded_f1",
        "table_context_binding_f1",
        "table_empty_carry_f1",
        "link_exact_f1",
        "link_exact_href_f1",
        "link_navigation_f1",
        "link_fragment_preservation_f1",
        "image_src_or_srcset_f1",
        "srcset_resolution_f1",
        "link_relative_resolution_accuracy",
        "link_presigned_integrity_f1",
        "code_ordered_f1",
        "code_ordered_token_alignment",
        "code_indent_match",
        "code_leading_indent_exact_match",
        "code_syntax_valid_rate",
        "code_language_tag_f1",
        "math_ast_f1",
        "math_ast_structural_f1",
        "pdf_reading_order",
        "pdf_cell_retention",
        "openapi_queryability",
        "structured_boundary_pass_rate",
    ),
    "axis4_broad_dom_generalization": (
        "wmb_renorm_f1",
        "wmb_published_f1",
        "wmb_tail_recall_count",
        "wmb_recall",
        "scrapinghub_f1",
        "twin_recall",
        "template_retention",
        "template_suppression",
    ),
    "axis5_economics_stability": (
        "tokens_per_verified_answer",
        "origin_gets",
        "needless_browser_render_rate",
        "latency_p50_ms",
        "latency_p95_ms",
    ),
}

# Reported strictly in the separate pleb-only capability ledger.
PLEB_ONLY_METRICS: frozenset[str] = frozenset(
    {
        "cite_replay_rate",
        "verify_blob_rate",
        "eligibility_rate",
        "discovery_credits_per_answer",
        "tracking_param_hygiene",
        "mirror_parity_recall",
        "e_aurc",
        "reextract_false_churn",
        "reextract_real_edit_sensitivity",
        "corpus_ratchet_rate",
        "ratchet_passed",
        "ratchet_total",
        "metamorphic_variants",
        "metamorphic_silent_losses",
        "untyped_error_matches",
        "syn_dag_gate_passed",
    }
)

# Default direction for caller-supplied composite normalization: True = higher is better.
AXIS_HIGHER_IS_BETTER: dict[str, bool] = {
    "axis1_budgeted_task_utility": True,
    "axis2_selective_risk_triage": True,
    "axis3_structural_fidelity": True,
    "axis4_broad_dom_generalization": True,
    "axis5_economics_stability": False,
}

class ScorecardError(ec.ContractError):
    """Raised when scorecard ingestion detects invalid, leaked, or unpaired inputs."""


def _parse_utc(ts: str | None) -> dt.datetime | None:
    if not ts or not isinstance(ts, str):
        return None
    norm = ts[:-1] + "+00:00" if ts.endswith("Z") else ts
    try:
        parsed = dt.datetime.fromisoformat(norm)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        return parsed.replace(tzinfo=dt.timezone.utc)
    return parsed.astimezone(dt.timezone.utc)


def _age_days(ts: str | None, now_utc: dt.datetime) -> float | None:
    parsed = _parse_utc(ts)
    if parsed is None:
        return None
    return round(max(0.0, (now_utc - parsed).total_seconds() / 86400.0), 3)


def _is_finite_num(val: Any) -> bool:
    return isinstance(val, (int, float)) and not isinstance(val, bool) and math.isfinite(val)


def _mean(values: Sequence[float]) -> float | None:
    if not values:
        return None
    return sum(values) / len(values)


# ----------------------------------------------------------- legacy adapters


def adapt_corpus_evaluation(
    payload: Mapping[str, Any],
    *,
    cohort_id: str = "corpus-ratchet",
    tokenizer: str = "none",
    recorded_at_utc: str | None = None,
) -> dict[str, Any]:
    """Adapt a `corpus_evaluation` JSON summary into a `pleb-eval-v1` envelope."""
    custody_issues = ec.validate_custody(payload)
    if custody_issues:
        raise ScorecardError(f"corpus_evaluation custody violation: {'; '.join(custody_issues)}")
    passed = payload.get("ratchet_passed")
    total = payload.get("ratchet_total")
    untyped = payload.get("untyped_error_matches")
    meta_variants = payload.get("metamorphic_variants")
    meta_losses = payload.get("metamorphic_silent_losses")
    if type(passed) is not int or type(total) is not int or total <= 0 or passed < 0 or passed > total:
        raise ScorecardError(f"invalid corpus_evaluation ratchet counts: {passed}/{total}")
    if type(untyped) is not int or untyped < 0:
        raise ScorecardError(f"invalid corpus_evaluation untyped_error_matches: {untyped!r}")
    if (type(meta_variants) is not int or meta_variants <= 0
            or type(meta_losses) is not int or not 0 <= meta_losses <= meta_variants):
        raise ScorecardError("invalid corpus_evaluation metamorphic counts")

    ratchet_rate = passed / total if total else 0.0
    v4_ok = (passed == total and total > 0 and untyped == 0 and meta_losses == 0)
    v2_ok = (meta_losses == 0)
    bsha = payload.get("binary_sha256")
    git_rev = str(payload.get("git_rev") or "unknown")
    case = ec.make_case(
        "corpus_ratchet_summary",
        "pass" if v4_ok else "fail",
        metrics={
            "corpus_ratchet_rate": ratchet_rate,
            "ratchet_passed": passed,
            "ratchet_total": total,
            "metamorphic_variants": meta_variants,
            "metamorphic_silent_losses": meta_losses,
            "untyped_error_matches": untyped,
        },
        tier0_vetoes=([] if v4_ok else ["V4"]) + ([] if v2_ok else ["V2"]),
        tier0_observations={"V2": "pass" if v2_ok else "fail", "V4": "pass" if v4_ok else "fail"},
        failure_reason=None if v4_ok else f"ratchet={passed}/{total}, untyped={untyped}, meta_losses={meta_losses}",
        stratum="ratchet",
    )
    arm = ec.make_arm(
        arm_id=str(payload.get("arm_id") or "pleb-corpus"),
        tool="pleb",
        custody_class="local_zero_telemetry",
        binary_sha256=bsha,
        build_id=payload.get("build_id"),
        git_rev=git_rev,
        features=list(payload.get("features") or []),
        runtime_config={"adapter": "synthetic", "legacy_source": "corpus_evaluation"},
        recorded_at_utc=recorded_at_utc or payload.get("recorded_at_utc") or ec.utc_now_iso(),
        cases=[case],
        summary_metrics=dict(case["metrics"]),
        tier0_checks={
            "V1": "inapplicable",
            "V2": "pass" if v2_ok else "fail",
            "V3": "inapplicable",
            "V4": "pass" if v4_ok else "fail",
        },
        confidence_bounds={
            "ratchet_rate": ec.clopper_pearson_ci(passed, total),
            "metamorphic_loss_rate": ec.clopper_pearson_ci(meta_losses, meta_variants),
        },
    )
    return ec.make_envelope(
        suite="corpus_evaluation",
        cohort_id=cohort_id,
        cohort_sha256=str(payload.get("cohort_sha256") or ec.sha256_json({"cohort_id": cohort_id, "total": total})),
        split="synthetic",
        scorer_version=str(payload.get("scorer_version") or "corpus-eval-v1"),
        tokenizer=tokenizer,
        budgets={},
        look_number=0,
        expected_case_ids=["corpus_ratchet_summary"],
        arms=[arm],
        metadata={"redacted": True, "adapted_from": "corpus_evaluation"},
    )


def adapt_task_eval(
    payload: Mapping[str, Any],
    *,
    cohort_id: str = "task-eval-offline",
    recorded_at_utc: str | None = None,
) -> dict[str, Any]:
    """Adapt a legacy `bench/task_eval` JSON report (`evaluate.py` or `retrieval.py`)."""
    custody_issues = ec.validate_custody(payload)
    if custody_issues:
        raise ScorecardError(f"task_eval custody violation: {'; '.join(custody_issues)}")
    tokenizer = str(payload.get("tokenizer") or "unknown")
    contract_sha = str(payload.get("contract_sha256") or "")
    cohort_sha = contract_sha if ec._is_sha256(contract_sha) else ec.sha256_json(
        {"suite": "task_eval", "contract_sha256": contract_sha, "cohort_id": cohort_id}
    )
    git_rev = str(payload.get("git_rev") or "unknown")
    bsha = payload.get("binary_sha256")

    cases: list[dict[str, Any]] = []
    if isinstance(payload.get("rows"), list):
        # Retrieval report
        for row in payload["rows"]:
            mode = str(row.get("mode", "unknown"))
            task = str(row.get("task", "unknown"))
            lit = str(row.get("literal", ""))
            cid = f"{mode}:{task}" + (f":{lit}" if lit else "")
            supported = bool(row.get("supported"))
            tokens = row.get("tokens", 0)
            vetoes = []
            if row.get("false_usable") or row.get("false_absent"):
                vetoes.append("V2")
            if row.get("injection_leaked") or row.get("leaked"):
                vetoes.append("V3")
            cases.append(
                ec.make_case(
                    cid,
                    "pass" if (supported and not vetoes) else "fail",
                    metrics={"tokens": tokens, "supported": int(supported)},
                    tier0_vetoes=vetoes,
                    stratum=mode,
                )
            )
    elif isinstance(payload.get("runs"), list):
        for run in payload["runs"]:
            strat = str(run.get("strategy", "pleb"))
            budget = run.get("budget_tokens", 0)
            for row in run.get("tasks", []):
                cid = f"{strat}@{budget}:{row.get('task_id', 'unknown')}"
                supported = bool(row.get("supported"))
                tokens = row.get("tokens", 0)
                within = (tokens <= budget) if budget else True
                vetoes = []
                if row.get("false_usable"):
                    vetoes.append("V2")
                if row.get("injection_leaked") or row.get("leaked"):
                    vetoes.append("V3")
                ok = supported and within and not vetoes
                cases.append(
                    ec.make_case(
                        cid,
                        "pass" if ok else "fail",
                        metrics={"tokens": tokens, "budget_tokens": budget, "supported": int(supported)},
                        tier0_vetoes=vetoes,
                        stratum=f"{strat}@{budget}",
                    )
                )
    else:
        raise ScorecardError("unrecognized task_eval payload (expected 'runs' or 'rows')")

    if not cases:
        raise ScorecardError("task_eval payload contains zero cases")
    passed = sum(1 for c in cases if c["status"] == "pass")
    total_tok = sum(c["metrics"].get("tokens", 0) for c in cases)
    has_v2 = any("V2" in c["tier0_vetoes"] for c in cases)
    has_v3 = any("V3" in c["tier0_vetoes"] for c in cases)
    arm = ec.make_arm(
        arm_id="pleb-task-eval",
        tool="pleb",
        custody_class="local_zero_telemetry",
        binary_sha256=bsha,
        build_id=payload.get("build_id"),
        git_rev=git_rev,
        features=list(payload.get("features") or []),
        runtime_config={"adapter": "synthetic", "legacy_source": "task_eval"},
        recorded_at_utc=recorded_at_utc or payload.get("recorded_at_utc") or ec.utc_now_iso(),
        cases=cases,
        summary_metrics={
            "verified_rate": passed / len(cases),
            "tokens_per_verified_answer": (total_tok / passed) if passed else None,
        },
        tier0_checks={
            "V1": "inapplicable",
            "V2": "fail" if has_v2 else "unknown",
            "V3": "fail" if has_v3 else "unknown",
            "V4": "inapplicable",
        },
        confidence_bounds={"verified_rate": ec.clopper_pearson_ci(passed, len(cases))},
    )
    return ec.make_envelope(
        suite="task_eval",
        cohort_id=cohort_id,
        cohort_sha256=cohort_sha,
        split="dev",
        scorer_version="task-eval-legacy",
        tokenizer=tokenizer,
        budgets={"tokens": [1200, 2000, 4000]},
        look_number=0,
        expected_case_ids=[c["case_id"] for c in cases],
        arms=[arm],
        metadata={"redacted": True, "adapted_from": "task_eval"},
    )


def adapt_wmb_summary(
    payload: Mapping[str, Any],
    *,
    split: str,
    look_number: int = 0,
    verifier_authorized: bool = False,
    milestone_claim: bool = False,
    git_rev: str = "unknown",
    binary_sha256: str | None = None,
    recorded_at_utc: str | None = None,
) -> dict[str, Any]:
    """Adapt an aggregate WebMainBench `rouge_summary.json` / `fine_summary.json`.

    Strictly enforces `docs/36 §3` split authority and zero sealed per-page IDs.
    """
    auth = ec.authorize_wmb_split(
        split,
        verifier_authorized=verifier_authorized,
        milestone_claim=milestone_claim,
        look_number=look_number if split != "dev" else 0,
        purpose="scorecard_ingest",
    )
    sealed_issues = ec.check_no_sealed_ids(
        payload, split=split, suite="wmb_summary", aggregate_only=True, sealed_source="webmainbench"
    )
    if sealed_issues:
        raise ScorecardError(f"WebMainBench sealed-ID violation: {'; '.join(sealed_issues)}")
    custody_issues = ec.validate_custody(payload)
    if custody_issues:
        raise ScorecardError(f"WebMainBench custody violation: {'; '.join(custody_issues)}")

    env_split = "dev" if split == "dev" else ("vault" if split == "vault" else "holdout")
    strategies = {k: v for k, v in payload.items() if isinstance(v, dict) and not k.startswith("_")}
    if not strategies:
        raise ScorecardError("WebMainBench summary contains no strategy entries")

    # Reject row-level JSONL dumps disguised as summary dicts.
    for name, s in strategies.items():
        if "track_id" in s or "sample_id" in s:
            raise ScorecardError(f"WebMainBench summary strategy {name!r} leaks per-page ID")

    arms: list[dict[str, Any]] = []
    totals: set[int] = set()
    for name, s in sorted(strategies.items()):
        pages = s.get("pages", s.get("samples"))
        if type(pages) is not int or pages < 0:
            raise ScorecardError(f"WebMainBench strategy {name!r} missing integer pages/samples count")
        totals.add(pages)
        tool = "pleb" if name.startswith("pleb") else name.split("-")[0]
        metrics: dict[str, Any] = {}
        if "renorm" in name and _is_finite_num(s.get("all")):
            metrics["wmb_renorm_f1"] = float(s["all"])
        elif _is_finite_num(s.get("all")):
            metrics["wmb_published_f1"] = float(s["all"])
        if _is_finite_num(s.get("rec")):
            metrics["wmb_recall"] = float(s["rec"])
        if _is_finite_num(s.get("low_recall")):
            metrics["wmb_tail_recall_count"] = int(s["low_recall"])
        for fk in ("text_edit", "code_edit", "formula_edit", "table_edit", "table_TEDS", "overall"):
            if _is_finite_num(s.get(fk)):
                metrics[f"wmb_{fk}"] = float(s[fk])
        arms.append(
            ec.make_arm(
                arm_id=name,
                tool=tool,
                custody_class="local_zero_telemetry",
                binary_sha256=binary_sha256 if tool == "pleb" else None,
                git_rev=git_rev if tool == "pleb" else "external-baseline",
                features=[],
                runtime_config={"adapter": "python_baseline" if tool != "pleb" else "synthetic", "legacy_source": "webmainbench"},
                recorded_at_utc=recorded_at_utc or ec.utc_now_iso(),
                cases=[],
                summary_metrics=metrics,
                tier0_checks={v: "inapplicable" for v in ec.TIER0_VETOES},
                counts_override={"pass": 0, "fail": 0, "unknown": pages, "inapplicable": 0, "total": pages},
            )
        )
    if len(totals) != 1:
        raise ScorecardError(f"WebMainBench summary strategies disagree on page counts: {sorted(totals)}")

    return ec.make_envelope(
        suite="webmainbench_summary",
        cohort_id=f"wmb-{split}",
        cohort_sha256=ec.sha256_json({"split": split, "pages": next(iter(totals))}),
        split=env_split,
        scorer_version="wmb-legacy-summary",
        tokenizer="jieba:raw",
        budgets={"split": split},
        look_number=auth["look_number"],
        aggregate_only=True,
        authorization=auth if env_split != "dev" else None,
        sealed_source="webmainbench",
        arms=arms,
        metadata={"redacted": True, "adapted_from": "webmainbench", "wmb_split": split},
    )


# ----------------------------------------------------------- Pareto frontier


def compute_pareto_frontier(
    points: Sequence[Mapping[str, Any]],
    *,
    x_key: str,
    y_key: str,
    x_maximize: bool,
    y_maximize: bool,
) -> list[dict[str, Any]]:
    """Annotate each point with `dominated: bool` and return sorted frontier points."""
    valid = [
        dict(p)
        for p in points
        if _is_finite_num(p.get(x_key)) and _is_finite_num(p.get(y_key))
    ]
    out: list[dict[str, Any]] = []
    for i, p in enumerate(valid):
        px, py = float(p[x_key]), float(p[y_key])
        dominated = False
        for j, q in enumerate(valid):
            if i == j:
                continue
            qx, qy = float(q[x_key]), float(q[y_key])
            x_ge = qx >= px if x_maximize else qx <= px
            y_ge = qy >= py if y_maximize else qy <= py
            x_gt = qx > px if x_maximize else qx < px
            y_gt = qy > py if y_maximize else qy < py
            if x_ge and y_ge and (x_gt or y_gt):
                dominated = True
                break
        out.append({**p, "dominated": dominated})
    out.sort(key=lambda r: (r["dominated"], -float(r[y_key]) if y_maximize else float(r[y_key]), float(r[x_key])))
    return out


# ------------------------------------------------- optional weighted summary


def _score_with_weights(
    tool_vectors: Mapping[str, Mapping[str, float]],
    weights: Mapping[str, float],
) -> tuple[dict[str, float], list[str]]:
    """Normalize each axis min-max across arms present and return weighted scores + ranking."""
    axes = [a for a, w in weights.items() if w > 0 and a in AXIS_HIGHER_IS_BETTER]
    if not axes:
        raise ScorecardError("weight preset contains no positive weights for known axes")
    total_w = sum(weights[a] for a in axes)
    norm_w = {a: weights[a] / total_w for a in axes}

    # Min-max normalize per axis across arms having a finite value on that axis.
    axis_bounds: dict[str, tuple[float, float]] = {}
    for a in axes:
        vals = [tool_vectors[t][a] for t in tool_vectors if a in tool_vectors[t]]
        if not vals:
            continue
        axis_bounds[a] = (min(vals), max(vals))

    # Require every ranked arm to have values on every weighted axis present.
    scores: dict[str, float] = {}
    for arm_id, vec in sorted(tool_vectors.items()):
        if not all(a in vec and a in axis_bounds for a in axes):
            continue
        s = 0.0
        for a in axes:
            lo, hi = axis_bounds[a]
            if hi == lo:
                norm_val = 0.5
            else:
                frac = (vec[a] - lo) / (hi - lo)
                norm_val = frac if AXIS_HIGHER_IS_BETTER[a] else (1.0 - frac)
            s += norm_w[a] * norm_val
        scores[arm_id] = round(s, 6)
    ranking = [k for k, _ in sorted(scores.items(), key=lambda kv: (-kv[1], kv[0]))]
    return scores, ranking


def compute_optional_composite(
    tier1_vector: Mapping[str, Mapping[str, Mapping[str, Any]]],
    weights: Mapping[str, Any],
    *,
    perturbation: float = 0.20,
) -> dict[str, Any]:
    """Compute caller-supplied weighted summary with ±20% sensitivity-flip check."""
    if not isinstance(weights, Mapping) or not weights:
        raise ScorecardError("weight preset must be a non-empty object")
    clean_w: dict[str, float] = {}
    for k, v in weights.items():
        if k not in AXIS_HIGHER_IS_BETTER:
            raise ScorecardError(f"unknown axis in weight preset: {k!r}")
        if not _is_finite_num(v) or float(v) < 0.0:
            raise ScorecardError(f"invalid weight for {k!r}: {v!r}")
        clean_w[k] = float(v)

    # Collapse each axis to the mean of its normalized scalar metrics (caller preset only).
    axis_means: dict[str, dict[str, float]] = {}
    for arm_id, axes in tier1_vector.items():
        vec: dict[str, float] = {}
        for axis_name, metrics in axes.items():
            nums = [float(v) for v in metrics.values() if _is_finite_num(v)]
            if nums:
                vec[axis_name] = sum(nums) / len(nums)
        axis_means[arm_id] = vec

    base_scores, base_ranking = _score_with_weights(axis_means, clean_w)
    flips: list[dict[str, Any]] = []
    if len(base_ranking) >= 2:
        for axis in sorted(clean_w):
            if clean_w[axis] <= 0.0:
                continue
            for factor in (1.0 - perturbation, 1.0 + perturbation):
                perturbed = dict(clean_w)
                perturbed[axis] = max(0.0, clean_w[axis] * factor)
                p_scores, p_ranking = _score_with_weights(axis_means, perturbed)
                if p_ranking != base_ranking:
                    flips.append(
                        {
                            "axis": axis,
                            "factor": round(factor, 3),
                            "base_ranking": base_ranking,
                            "perturbed_ranking": p_ranking,
                            "perturbed_scores": p_scores,
                        }
                    )
    return {
        "caller_supplied_weights": clean_w,
        "perturbation": perturbation,
        "scores": base_scores,
        "ranking": base_ranking,
        "sensitivity_flips": flips,
        "preference_dependent": bool(flips),
        "note": "Caller-supplied opt-in preset only; internal gates remain strictly lexicographic vetoes.",
    }


# --------------------------------------------------------------- aggregator


def _percentile(values: Sequence[float], pct: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    idx = max(0, min(len(ordered) - 1, math.ceil(pct * len(ordered)) - 1))
    return ordered[idx]


def _extract_nested_metrics(
    raw: Mapping[str, Any],
    cases: Sequence[Mapping[str, Any]],
) -> dict[str, Any]:
    """Flatten known nested suite shapes from E1–E7 without fabricating absent metrics."""
    out: dict[str, Any] = {}

    def _put(key: str, val: Any) -> None:
        if key not in out and key not in raw and _is_finite_num(val):
            out[key] = round(float(val), 6)

    def _dict_get(d: Any, *keys: str) -> Any:
        cur = d
        for k in keys:
            if not isinstance(cur, Mapping):
                return None
            cur = cur.get(k)
        return cur

    # E1a: joint verified CI, counterfactual edit, entailment precision, tokens/verified.
    _put("verified_rate", _dict_get(raw, "joint_verified_ci", "rate"))
    _put("counterfactual_accuracy", _dict_get(raw, "anti_memorization_controls", "counterfactual_edit", "rate"))
    entails = [
        float(c["metrics"]["entailment_precision"])
        for c in cases
        if _is_finite_num((c.get("metrics") or {}).get("entailment_precision"))
    ]
    if entails:
        _put("claim_support_rate", sum(entails) / len(entails))
    tok_cases = [c for c in cases if _is_finite_num((c.get("metrics") or {}).get("total_tokens"))]
    if tok_cases:
        verified_n = sum(1 for c in tok_cases if (c.get("metrics") or {}).get("verified") is True)
        if verified_n > 0:
            total_tok = sum(float(c["metrics"]["total_tokens"]) for c in tok_cases)
            _put("tokens_per_verified_answer", total_tok / verified_n)

    # E1b: evidence replay & eligibility (pleb-only ledger).
    replay = [c["metrics"] for c in cases if c["case_id"].startswith("replay:")]
    if replay:
        _put("cite_replay_rate", sum(
            m.get("returned_handle_ok") is True and m.get("claim_replay_ok") is True
            for m in replay
        ) / len(replay))
        _put("verify_blob_rate", sum(
            m.get("integrity_ok") is True and m.get("acquired_sha256_match") is True
            for m in replay
        ) / len(replay))
    # E1c: conflict preservation, discovery credits/answer, origin requests.
    _put("conflict_preservation_rate", _dict_get(raw, "conflict_preservation_ci", "rate"))
    disc_cases = [c for c in cases if c.get("status") in ("pass", "fail")]
    credit_cases = [
        c for c in disc_cases if _is_finite_num((c.get("metrics") or {}).get("provider_credits"))
    ]
    if credit_cases:
        credit_pass = sum(1 for c in credit_cases if c.get("status") == "pass")
        if credit_pass > 0:
            _put(
                "discovery_credits_per_answer",
                sum(float(c["metrics"]["provider_credits"]) for c in credit_cases) / credit_pass,
            )
    orig_reqs = [
        float((c.get("metrics") or {}).get("origin_requests", (c.get("metrics") or {}).get("origin_gets")))
        for c in cases
        if _is_finite_num((c.get("metrics") or {}).get("origin_requests"))
        or _is_finite_num((c.get("metrics") or {}).get("origin_gets"))
    ]
    if orig_reqs:
        _put("origin_gets", sum(orig_reqs) / len(orig_reqs))

    # E2: tracking-parameter hygiene preference metric (pleb-only ledger).
    _put("tracking_param_hygiene", raw.get("tracking_hygiene_stripped_rate_preference"))

    # E3: AUEB, legal 2-hop recovery, scope utility, per-stage selective risk & coverage.
    _put("aueb_shipped_default", _dict_get(raw, "aueb", "curves", "pleb_focus_shipped_default", "aueb_log2"))
    _put("aueb_explicit_max_bytes", _dict_get(raw, "aueb", "curves", "pleb_focus_explicit_max_bytes", "aueb_log2"))
    _put("recovery_2call_focus_first", _dict_get(raw, "navigation_2hop", "focus-first", "unconditional_2call_verified_rate"))
    _put("recovery_2call_outline_first", _dict_get(raw, "navigation_2hop", "outline-first", "unconditional_2call_verified_rate"))
    _put("recovery_2call_literal_first", _dict_get(raw, "navigation_2hop", "literal-first", "unconditional_2call_verified_rate"))
    _put("recovery_2call", _dict_get(raw, "navigation_2hop", "focus-first", "unconditional_2call_verified_rate"))
    _put("tokens_per_verified_answer", _dict_get(raw, "navigation_2hop", "focus-first", "tokens_per_verified_success"))
    _put("u_scope", _dict_get(raw, "scope_coupling", "mean_u_scope"))
    _put("selective_risk", _dict_get(raw, "per_stage_selective_risk", "passage_sufficiency", "selective_risk"))
    _put("coverage", _dict_get(raw, "per_stage_selective_risk", "passage_sufficiency", "coverage"))
    _put("acquisition_selective_risk", _dict_get(raw, "per_stage_selective_risk", "acquisition", "selective_risk"))
    _put("acquisition_coverage", _dict_get(raw, "per_stage_selective_risk", "acquisition", "coverage"))
    _put("certified_absent_selective_risk", _dict_get(raw, "per_stage_selective_risk", "certified_absent", "selective_risk"))
    _put("certified_absent_coverage", _dict_get(raw, "per_stage_selective_risk", "certified_absent", "coverage"))

    # E4: wall-triage recall from wall_total / wall_failures.
    wall_t = raw.get("wall_total")
    wall_f = raw.get("wall_failures")
    if _is_finite_num(wall_t) and _is_finite_num(wall_f) and float(wall_t) > 0:
        _put("triage_recall", (float(wall_t) - float(wall_f)) / float(wall_t))

    # E5a / E5b / E5c: mirror parity, structured boundaries, plain-text PDF fidelity & latency.
    e5a_rows = _dict_get(raw, "e5a_representation_parity", "rows")
    if isinstance(e5a_rows, list):
        recalls = [
            float(r["modes"]["auto"]["fact_recall"])
            for r in e5a_rows
            if isinstance(r, Mapping)
            and _is_finite_num(_dict_get(r, "modes", "auto", "fact_recall"))
        ]
        if recalls:
            _put("mirror_parity_recall", sum(recalls) / len(recalls))
    e5b_counts = _dict_get(raw, "e5b_structured_boundaries", "classification_counts")
    if isinstance(e5b_counts, Mapping):
        ok_n = float(e5b_counts.get("complete_ok", 0)) + float(e5b_counts.get("correct_withholding", 0))
        fail_n = sum(
            float(v)
            for k, v in e5b_counts.items()
            if k not in ("complete_ok", "correct_withholding", "capability_gap_tracked") and _is_finite_num(v)
        )
        if ok_n + fail_n > 0:
            _put("structured_boundary_pass_rate", ok_n / (ok_n + fail_n))
    e5c_rows = _dict_get(raw, "e5c_pdf_fidelity", "rows")
    if isinstance(e5c_rows, list):
        taus = [
            float(r["reading_order"]["kendall_tau"])
            for r in e5c_rows
            if isinstance(r, Mapping) and _is_finite_num(_dict_get(r, "reading_order", "kendall_tau"))
        ]
        if taus:
            _put("pdf_reading_order", sum(taus) / len(taus))
        rets: list[float] = []
        for r in e5c_rows:
            if not isinstance(r, Mapping):
                continue
            val = _dict_get(r, "plain_text_cell_retention", "cell_retention")
            if not _is_finite_num(val):
                val = _dict_get(r, "plain_text_retention", "cell_retention")
            if _is_finite_num(val):
                rets.append(float(val))
        if rets:
            _put("pdf_cell_retention", sum(rets) / len(rets))
        lats = [
            float(r["latency_ms"])
            for r in e5c_rows
            if isinstance(r, Mapping) and _is_finite_num(r.get("latency_ms"))
        ]
        if lats:
            _put("latency_p50_ms", _percentile(lats, 0.50))
            _put("latency_p95_ms", _percentile(lats, 0.95))

    # E7a: non-filtered twin recall; E7b: diff churn & real-edit sensitivity.
    twin_recalls = [
        float(c["metrics"]["twin_recall"])
        for c in cases
        if _is_finite_num((c.get("metrics") or {}).get("twin_recall"))
        and not (c.get("metrics") or {}).get("filtered_out_length_ratio")
    ]
    if twin_recalls:
        _put("twin_recall", sum(twin_recalls) / len(twin_recalls))
    _put("reextract_false_churn", raw.get("false_churn_count"))
    sens = raw.get("real_edit_sensitivity_passed")
    if isinstance(sens, bool):
        _put("reextract_real_edit_sensitivity", 1.0 if sens else 0.0)

    return out


def _extract_arm_metrics(arm: Mapping[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    summary = arm.get("summary")
    raw_summary = summary["metrics"] if isinstance(summary, dict) and isinstance(summary.get("metrics"), dict) else {}
    out.update(raw_summary)
    cases = arm.get("cases", [])
    out.update(_extract_nested_metrics(raw_summary, cases))
    # Also compute mean across cases for numeric metrics not already summarized.
    per_key: dict[str, list[float]] = defaultdict(list)
    for case in cases:
        for k, v in (case.get("metrics") or {}).items():
            if _is_finite_num(v) and k not in out:
                per_key[k].append(float(v))
    for k, vals in per_key.items():
        if vals and k not in out:
            out[k] = round(sum(vals) / len(vals), 6)
    return out


def _map_metric_to_axis(metric_name: str) -> str | None:
    for axis, names in TOOL_NEUTRAL_AXIS_METRICS.items():
        if metric_name in names:
            return axis
    return None


def _arm_inventory(run: Mapping[str, Any], arm: Mapping[str, Any]) -> dict[str, Any]:
    """Hash identities and eligibility only, excluding observed outcomes."""
    population = sorted(
        (case["case_id"], sorted(set(case.get("tier0_observations", {})) | set(case["tier0_vetoes"])))
        for case in arm["cases"]
    )
    return {
        "cohort_sha256": run["cohort_sha256"],
        "population_sha256": ec.sha256_json(population),
        "conditions_sha256": ec.sha256_json({
            **{k: run[k] for k in ("scorer_version", "split", "tokenizer", "budgets")},
            "runtime_config": arm["runtime_config"], "features": sorted(arm["features"]),
            "custody_class": arm["custody_class"],
        }),
        "binary_sha256": arm.get("binary_sha256"),
        "build_id": arm.get("build_id"),
        "git_rev": arm["git_rev"],
        "tool": arm["tool"],
        "cases": len(population),
        "eligible": {code: sum(code in codes for _, codes in population) for code in ec.TIER0_VETOES},
    }


def _qualification_gaps(
    manifest: Mapping[str, Any] | None,
    inventory: Mapping[str, Any],
    suites: Mapping[str, Any],
    now: dt.datetime,
    max_offline: float,
    max_live: float,
) -> list[str]:
    """Require an independent, reviewed inventory of the candidate and its checks."""
    if manifest is None:
        return ["missing qualification manifest"]
    if not isinstance(manifest, dict) or not manifest:
        raise ScorecardError("qualification manifest must name suites and arms")
    gaps = []
    observed: set[str] = set()
    candidates = set()
    for suite, expected_arms in manifest.items():
        if not isinstance(expected_arms, dict) or not expected_arms:
            raise ScorecardError("qualification suite must specify its required arms")
        for name, expected in expected_arms.items():
            actual = inventory.get(suite, {}).get(name)
            if actual is None or ec.sha256_json(actual) != ec.sha256_json(expected):
                gaps.append(f"{suite}:{name} missing or changed qualification population, provenance or conditions")
                continue
            run = suites[suite]["run"]
            arm = next(a for a in suites[suite]["arms"] if a["arm_id"] == name)
            stamp = _parse_utc(arm["recorded_at_utc"])
            age = (now - stamp).total_seconds() / 86400 if stamp is not None else None
            max_age = max_live if run["split"] == "live" else max_offline
            if (not actual["cases"] or not run.get("expected_case_ids") or run.get("aggregate_only")
                    or run.get("cohort_status") != "active" or age is None or not 0 <= age <= max_age
                    or actual["tool"] != "pleb" or not actual["binary_sha256"]
                    or not re.fullmatch("[0-9a-f]{7,64}", actual["git_rev"])
                    or not re.fullmatch("[0-9a-f]{8,64}", actual["build_id"] or "")
                    or arm["runtime_config"].get("mock") or arm["summary"]["counts"]["unknown"]):
                gaps.append(f"{suite}:{name} lacks usable candidate observations")
                continue
            candidates.add((actual["binary_sha256"], actual["build_id"], actual["git_rev"],
                            tuple(sorted(arm["features"]))))
            for code, eligible in actual["eligible"].items():
                if eligible and ec.veto_status(arm["cases"], code) == "pass":
                    observed.add(code)
    if len(candidates) > 1:
        gaps.append("mandatory arms describe different candidate binaries, builds, revisions or features")
    gaps.extend(f"{code} lacks mandatory evidence" for code in ec.TIER0_VETOES if code not in observed)
    return gaps


def build_scorecard(
    envelopes: Sequence[Mapping[str, Any]],
    *,
    now_utc: dt.datetime | None = None,
    offline_max_age_days: float = 14.0,
    live_max_age_days: float = 180.0,
    weights: Mapping[str, Any] | None = None,
    env_secrets: Mapping[str, str] | None = None,
    require_pleb_binary: bool = False,
    qualification_manifest: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """Validate and aggregate `pleb-eval-v1` envelopes into the E8 scorecard."""
    if not envelopes:
        raise ScorecardError("cannot build scorecard from empty envelope list")
    now = now_utc or dt.datetime.now(dt.timezone.utc)

    # Strict validation of every envelope first.
    seen_suites: dict[str, dict[str, Any]] = {}
    cohort_hashes: dict[str, set[str]] = defaultdict(set)
    for idx, env in enumerate(envelopes):
        issues = ec.validate_envelope(
            env,
            env_secrets=env_secrets,
            require_pleb_binary=require_pleb_binary,
        )
        if issues:
            raise ScorecardError(f"envelope[{idx}] invalid: {'; '.join(issues)}")
        run = env["run"]
        suite = run["suite"]
        cid = run["cohort_id"]
        csha = run["cohort_sha256"]
        cohort_hashes[cid].add(csha)
        if len(cohort_hashes[cid]) > 1:
            raise ScorecardError(
                f"cohort_id {cid!r} has conflicting cohort_sha256 values: {sorted(cohort_hashes[cid])}"
            )
        if suite in seen_suites:
            # Verify paired parity when two envelopes report the same suite.
            pair_issues = ec.validate_paired_envelopes(seen_suites[suite], env)
            if pair_issues:
                raise ScorecardError(
                    f"duplicate/unpaired reports for suite {suite!r}: {'; '.join(pair_issues)}"
                )
            raise ScorecardError(
                f"duplicate report for suite {suite!r}; merge arms into one envelope per suite"
            )
        seen_suites[suite] = env

    # Aggregate Tier 0 matrix, custody classes, Tier 1 vector, pleb-only ledger, provenance, cohorts.
    inventory: dict[str, dict[str, Any]] = defaultdict(dict)
    tier0_matrix: dict[str, dict[str, Any]] = {
        code: {"status": "inapplicable", "suites": {}, **ec.veto_counts([], code)}
        for code in ec.TIER0_VETOES
    }
    custody_classes: dict[str, dict[str, Any]] = {}
    tier1_vector: dict[str, dict[str, dict[str, Any]]] = defaultdict(lambda: defaultdict(dict))
    pleb_only_ledger: dict[str, dict[str, Any]] = defaultdict(dict)
    provenance_per_suite: list[dict[str, Any]] = []
    cohort_ledger: list[dict[str, Any]] = []
    acc_tokens_points: list[dict[str, Any]] = []
    risk_coverage_points: list[dict[str, Any]] = []

    for suite in sorted(seen_suites):
        env = seen_suites[suite]
        run = env["run"]
        slow = run["split"] == "live"
        max_age = live_max_age_days if slow else offline_max_age_days

        arm_provs: list[dict[str, Any]] = []
        suite_ages: list[float] = []
        for arm in env["arms"]:
            arm_id = arm["arm_id"]
            tool = arm["tool"]
            custody = arm["custody_class"]
            age = _age_days(arm.get("recorded_at_utc"), now)
            if age is not None:
                suite_ages.append(age)
            arm_provs.append(
                {
                    "arm_id": arm_id,
                    "tool": tool,
                    "binary_sha256": arm.get("binary_sha256"),
                    "build_id": arm.get("build_id"),
                    "git_rev": arm.get("git_rev"),
                    "features": arm.get("features", []),
                    "recorded_at_utc": arm.get("recorded_at_utc"),
                    "age_days": age,
                    "custody_class": custody,
                }
            )
            existing_cc = custody_classes.get(arm_id)
            if existing_cc is not None and existing_cc["custody_class"] != custody:
                raise ScorecardError(
                    f"arm {arm_id!r} reports conflicting custody_class values: "
                    f"{existing_cc['custody_class']!r} vs {custody!r}"
                )
            custody_classes[arm_id] = {
                "arm_id": arm_id,
                "tool": tool,
                "custody_class": custody,
                "suites": sorted(set(existing_cc["suites"] if existing_cc else []) | {suite}),
            }

            inventory[suite][arm_id] = _arm_inventory(run, arm)
            checks = arm["summary"]["tier0_checks"]
            for code in ec.TIER0_VETOES:
                counts = ec.veto_counts(arm["cases"], code)
                status = checks[code]
                if counts["violations"]:
                    status = "fail"
                elif status == "pass" and (not counts["evaluated"] or counts["unknown"]):
                    status = "unknown"
                if status == "inapplicable":
                    continue
                n = counts["evaluated"]
                key = f"{suite}:{arm_id}"
                if key in tier0_matrix[code]["suites"]:
                    raise ScorecardError(f"ambiguous suite/arm identifier {key!r}")
                tier0_matrix[code]["suites"][key] = {
                    "status": status, **counts,
                    "split": run["split"],
                    "upper_bound_95": ec.clopper_pearson_ci(counts["violations"], n)["one_sided_upper"] if n else None,
                }
                for metric, value in counts.items():
                    tier0_matrix[code][metric] += value

            if tool == "e7_oracle":
                # Reference scoring cannot establish extractor performance.
                continue
            metrics = _extract_arm_metrics(arm)
            for mk, mv in metrics.items():
                if not _is_finite_num(mv):
                    continue
                if mk in PLEB_ONLY_METRICS:
                    if tool == "pleb":
                        pleb_only_ledger[suite][f"{arm_id}.{mk}"] = mv
                    continue
                axis = _map_metric_to_axis(mk)
                if axis is not None:
                    tier1_vector[arm_id][axis][f"{suite}.{mk}"] = mv

            acc = metrics.get("verified_rate", metrics.get("qa_accuracy", metrics.get("recovery_2call_focus_first")))
            tok = metrics.get("tokens_per_verified_answer")
            if _is_finite_num(acc) and _is_finite_num(tok):
                acc_tokens_points.append(
                    {
                        "suite": suite,
                        "arm_id": arm_id,
                        "tool": tool,
                        "custody_class": custody,
                        "accuracy": float(acc),
                        "tokens_per_verified_answer": float(tok),
                    }
                )
            risk = metrics.get("selective_risk", metrics.get("cost_weighted_risk"))
            cov = metrics.get("coverage")
            if _is_finite_num(risk) and _is_finite_num(cov):
                risk_coverage_points.append(
                    {
                        "suite": suite,
                        "arm_id": arm_id,
                        "tool": tool,
                        "custody_class": custody,
                        "selective_risk": float(risk),
                        "coverage": float(cov),
                    }
                )

        max_suite_age = max(suite_ages) if suite_ages else None
        provenance_per_suite.append(
            {
                "suite": suite,
                "cohort_id": run["cohort_id"],
                "cohort_sha256": run["cohort_sha256"],
                "split": run["split"],
                "scorer_version": run["scorer_version"],
                "tokenizer": run["tokenizer"],
                "aggregate_only": bool(run.get("aggregate_only")),
                "cadence": "slow_live" if slow else "offline",
                "max_age_days": max_age,
                "oldest_arm_age_days": max_suite_age,
                "stale": bool(max_suite_age is not None and max_suite_age > max_age),
                "arms": arm_provs,
            }
        )

        cohort_age = _age_days(run.get("cohort_created_utc"), now)
        look_num = run.get("look_number", 0)
        is_wmb_sealed = ec._is_wmb_suite(suite, run.get("sealed_source")) and run["split"] in ("holdout", "vault")
        look_budget = WMB_HOLDOUT_LOOK_BUDGET if (is_wmb_sealed and run["split"] == "holdout") else None
        adaptive_warn = bool(look_budget is not None and look_num > look_budget)
        cstatus = run.get("cohort_status", "active")
        retire_rec = (
            cstatus in ("retired", "contaminated")
            or adaptive_warn
            or (cohort_age is not None and cohort_age > live_max_age_days and run["split"] == "blind")
        )
        cohort_ledger.append(
            {
                "suite": suite,
                "cohort_id": run["cohort_id"],
                "cohort_sha256": run["cohort_sha256"],
                "split": run["split"],
                "cohort_status": cstatus,
                "look_number": look_num,
                "look_budget": look_budget,
                "adaptive_warning": adaptive_warn,
                "created_utc": run.get("cohort_created_utc"),
                "age_days": cohort_age,
                "retirement_recommended": retire_rec,
            }
        )

    # Roll up Tier 0 overall status per veto.
    for code, entry in tier0_matrix.items():
        statuses = [s["status"] for s in entry["suites"].values()]
        if "fail" in statuses or entry["violations"] > 0:
            entry["status"] = "fail"
        elif "unknown" in statuses:
            entry["status"] = "unknown"
        elif "pass" in statuses:
            entry["status"] = "pass"
        else:
            entry["status"] = "inapplicable"

    # Compute Pareto frontiers strictly within each suite (avoid cross-suite apples-to-oranges dominance).
    def _grouped_pareto(
        pts: Sequence[Mapping[str, Any]],
        *,
        x_key: str,
        y_key: str,
        x_maximize: bool,
        y_maximize: bool,
    ) -> list[dict[str, Any]]:
        by_suite: dict[str, list[Mapping[str, Any]]] = defaultdict(list)
        for p in pts:
            by_suite[str(p.get("suite", ""))].append(p)
        combined: list[dict[str, Any]] = []
        for sname in sorted(by_suite):
            combined.extend(
                compute_pareto_frontier(
                    by_suite[sname],
                    x_key=x_key,
                    y_key=y_key,
                    x_maximize=x_maximize,
                    y_maximize=y_maximize,
                )
            )
        return combined

    pareto = {
        "accuracy_vs_tokens_per_answer": _grouped_pareto(
            acc_tokens_points,
            x_key="tokens_per_verified_answer",
            y_key="accuracy",
            x_maximize=False,
            y_maximize=True,
        ),
        "risk_vs_coverage": _grouped_pareto(
            risk_coverage_points,
            x_key="coverage",
            y_key="selective_risk",
            x_maximize=True,
            y_maximize=False,
        ),
    }

    tier1_plain = {
        arm_id: {axis: dict(m) for axis, m in axes.items()}
        for arm_id, axes in sorted(tier1_vector.items())
    }
    optional_composite = (
        compute_optional_composite(tier1_plain, weights) if weights is not None else None
    )

    gaps = _qualification_gaps(qualification_manifest, inventory, seen_suites, now,
                               offline_max_age_days, live_max_age_days)
    return {
        "scorecard_version": SCORECARD_VERSION,
        "qualification_inventory": dict(inventory),
        "qualification_gaps": gaps,
        "confidence_note": "One-sided 95% binomial bounds are per eligible panel only. Synthetic cases, repeated families and overlapping arms do not establish independent population samples.",
        "generated_at_utc": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "suites_ingested": sorted(seen_suites),
        "tier0_veto_matrix": tier0_matrix,
        "custody_class_table": [custody_classes[k] for k in sorted(custody_classes)],
        "tier1_tool_neutral_vector": tier1_plain,
        "pleb_only_capability_ledger": dict(sorted(pleb_only_ledger.items())),
        "pareto_frontiers": pareto,
        "provenance_per_suite": provenance_per_suite,
        "cohort_freshness_ledger": cohort_ledger,
        "scalar_composite": optional_composite,
        "internal_gate_status": (
            "fail"
            if any(v["status"] == "fail" for v in tier0_matrix.values())
            else (
                "unknown"
                if gaps or any(v["status"] == "unknown" for v in tier0_matrix.values())
                else (
                    "pass"
                    if any(v["status"] == "pass" for v in tier0_matrix.values())
                    else "unknown"
                )
            )
        ),
    }


def render_markdown(scorecard: Mapping[str, Any]) -> str:
    lines = [
        f"# pleb Evaluation Scorecard ({scorecard['scorecard_version']})",
        "",
        f"Generated: `{scorecard['generated_at_utc']}` · Suites: `{', '.join(scorecard['suites_ingested'])}` · Internal Gate: **`{scorecard['internal_gate_status']}`**",
        "",
        "## Tier 0 — Hard Vetoes",
        "",
        "| Veto | Status | Eligible | Attempted | Valid | Violations | Unknown |",
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for code in ec.TIER0_VETOES:
        e = scorecard["tier0_veto_matrix"][code]
        lines.append(f"| {code} | `{e['status']}` | {e['eligible']} | {e['attempted']} | {e['evaluated']} | {e['violations']} | {e['unknown']} |")
    lines += ["", scorecard["confidence_note"], ""]
    lines.extend(f"- {gap}" for gap in scorecard["qualification_gaps"])
    lines += [
        "",
        "## Custody & Operating Class",
        "",
        "| Arm | Tool | Custody Class | Suites |",
        "| :--- | :--- | :--- | :--- |",
    ]
    for row in scorecard["custody_class_table"]:
        lines.append(
            f"| `{row['arm_id']}` | `{row['tool']}` | `{row['custody_class']}` | {', '.join(row['suites'])} |"
        )
    lines += ["", "## Per-Suite Provenance & Cohort Freshness", ""]
    lines.append("| Suite | Cohort | Split | Look | Scorer | Oldest Arm Age (d) | Stale |")
    lines.append("| :--- | :--- | :--- | ---: | :--- | ---: | :--- |")
    look_by_suite = {c["suite"]: c["look_number"] for c in scorecard["cohort_freshness_ledger"]}
    for p in scorecard["provenance_per_suite"]:
        lines.append(
            f"| `{p['suite']}` | `{p['cohort_id']}` | `{p['split']}` | {look_by_suite.get(p['suite'], 0)} | `{p['scorer_version']}` | {p['oldest_arm_age_days']} | {p['stale']} |"
        )
    if scorecard.get("scalar_composite") is not None:
        comp = scorecard["scalar_composite"]
        lines += [
            "",
            "## Optional Caller-Supplied Weighted Summary",
            "",
            f"Ranking: `{comp['ranking']}` · Preference-dependent (`±{int(comp['perturbation']*100)}%`): `{comp['preference_dependent']}`",
        ]
    return "\n".join(lines) + "\n"


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", nargs="*", type=Path, help="pleb-eval-v1 JSON report files")
    parser.add_argument("--task-eval", action="append", type=Path, default=[], help="Legacy bench/task_eval JSON report")
    parser.add_argument("--corpus-summary", type=Path, help="Legacy corpus_evaluation JSON summary")
    parser.add_argument("--wmb-summary", type=Path, help="Legacy WebMainBench aggregate summary JSON")
    parser.add_argument("--wmb-split", choices=ec.WMB_SPLITS, default="dev")
    parser.add_argument("--wmb-look-number", type=int, default=0)
    parser.add_argument("--wmb-verifier-authorized", action="store_true")
    parser.add_argument("--wmb-milestone-claim", action="store_true")
    parser.add_argument("--weights-json", type=Path, help="Optional caller-supplied weight preset JSON")
    parser.add_argument("--offline-max-age-days", type=float, default=14.0)
    parser.add_argument("--live-max-age-days", type=float, default=180.0)
    parser.add_argument("--require-pleb-binary", action="store_true")
    parser.add_argument("--qualification-manifest", type=Path, help="Independently reviewed suite/arm inventory for this candidate")
    parser.add_argument("--report-only", action="store_true", help="Allow incomplete reports to exit successfully. Vetoes still fail.")
    parser.add_argument("--format", choices=("json", "markdown"), default="json")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args(argv)

    try:
        envelopes: list[dict[str, Any]] = []
        for path in args.reports:
            envelopes.append(json.loads(path.read_text(encoding="utf-8")))
        for path in args.task_eval:
            envelopes.append(adapt_task_eval(json.loads(path.read_text(encoding="utf-8"))))
        if args.corpus_summary:
            envelopes.append(adapt_corpus_evaluation(json.loads(args.corpus_summary.read_text(encoding="utf-8"))))
        if args.wmb_summary:
            envelopes.append(
                adapt_wmb_summary(
                    json.loads(args.wmb_summary.read_text(encoding="utf-8")),
                    split=args.wmb_split,
                    look_number=args.wmb_look_number,
                    verifier_authorized=args.wmb_verifier_authorized,
                    milestone_claim=args.wmb_milestone_claim,
                )
            )
        weights = json.loads(args.weights_json.read_text(encoding="utf-8")) if args.weights_json else None
        card = build_scorecard(
            envelopes,
            offline_max_age_days=args.offline_max_age_days,
            live_max_age_days=args.live_max_age_days,
            weights=weights,
            require_pleb_binary=args.require_pleb_binary,
            qualification_manifest=json.loads(args.qualification_manifest.read_text(encoding="utf-8"))
            if args.qualification_manifest else None,
        )
    except (OSError, ValueError, ec.ContractError) as exc:
        print(json.dumps({"error": str(exc)}, indent=2), file=sys.stderr)
        return 2

    rendered = (
        render_markdown(card)
        if args.format == "markdown"
        else json.dumps(card, indent=2, ensure_ascii=False, allow_nan=False) + "\n"
    )
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)
    status = card["internal_gate_status"]
    return int(status == "fail" or (status != "pass" and not args.report_only))


if __name__ == "__main__":
    raise SystemExit(main())
