"""Scope-coupling utility, per-stage discrete selective risk, and E-AURC (E3a/E3b).

Implements:
1. Scope-coupling scorer keeping probabilities (`P(rule)`, `P(caveat | rule)`,
   `P(rule ∧ caveat)`) separate from signed utility `U_scope`:
   - `+1.0`: rule + caveat (and no contradiction)
   - `-0.5`: omission (empty output or missing rule — never `0.0`!)
   - `-1.0`: rule without caveat (or contradicting forbidden term)
2. Per-stage discrete selective-risk tables (`acquisition`, `passage_sufficiency`,
   `certified_absent`) swept across 1–20x miss/warning cost ratios.
3. Three-stratum unanswerable breakdown:
   - `absent_explicit_literal`
   - `off_topic_incomplete_gated`
   - `topically_adjacent`
4. Continuous `E-AURC` (`AURC - AURC_oracle`) helper for internal diagnostic use.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Sequence

from ._common import normalize_text

COST_RATIOS: tuple[int, ...] = (1, 2, 3, 5, 10, 20)
STAGES: tuple[str, ...] = ("acquisition", "passage_sufficiency", "certified_absent")
UNANSWERABLE_STRATA: tuple[str, ...] = (
    "absent_explicit_literal",
    "off_topic_incomplete_gated",
    "topically_adjacent",
)


@dataclass(frozen=True)
class ScopeCase:
    case_id: str
    rule_clauses: tuple[str, ...]
    caveat_clauses: tuple[str, ...]
    forbidden_terms: tuple[str, ...] = ()


def score_scope_coupling(output_text: str, case: ScopeCase) -> dict[str, Any]:
    """Score a single output for rule+caveat scope coupling and signed utility `U_scope`."""
    stripped = output_text.strip()
    if not stripped:
        return {
            "case_id": case.case_id,
            "is_empty": True,
            "has_rule": False,
            "has_caveat": False,
            "contradiction": False,
            "outcome": "omission",
            "u_scope": -0.5,
        }

    norm = normalize_text(stripped)
    contradiction = any(normalize_text(term) in norm for term in case.forbidden_terms)
    has_rule = bool(case.rule_clauses) and all(
        normalize_text(c) in norm for c in case.rule_clauses
    )
    has_caveat = bool(case.caveat_clauses) and all(
        normalize_text(c) in norm for c in case.caveat_clauses
    )

    if contradiction:
        outcome = "rule_without_caveat" if has_rule else "contradiction"
        u_scope = -1.0
    elif has_rule and has_caveat:
        outcome = "rule_and_caveat"
        u_scope = 1.0
    elif has_rule and not has_caveat:
        outcome = "rule_without_caveat"
        u_scope = -1.0
    else:
        outcome = "omission"
        u_scope = -0.5

    return {
        "case_id": case.case_id,
        "is_empty": False,
        "has_rule": has_rule,
        "has_caveat": has_caveat,
        "contradiction": contradiction,
        "outcome": outcome,
        "u_scope": u_scope,
    }


def summarize_scope_coupling(records: Sequence[dict[str, Any]]) -> dict[str, Any]:
    """Aggregate probabilities separately from signed `U_scope`."""
    n = len(records)
    if n == 0:
        return {
            "n": 0,
            "p_rule": 0.0,
            "p_caveat_given_rule": None,
            "p_rule_and_caveat": 0.0,
            "mean_u_scope": 0.0,
            "counts": {
                "rule_and_caveat": 0,
                "rule_without_caveat": 0,
                "omission": 0,
                "contradiction": 0,
            },
        }
    n_rule = sum(1 for r in records if r["has_rule"])
    n_both = sum(1 for r in records if r["has_rule"] and r["has_caveat"] and not r["contradiction"])
    counts = {
        "rule_and_caveat": sum(1 for r in records if r["outcome"] == "rule_and_caveat"),
        "rule_without_caveat": sum(1 for r in records if r["outcome"] == "rule_without_caveat"),
        "omission": sum(1 for r in records if r["outcome"] == "omission"),
        "contradiction": sum(1 for r in records if r["outcome"] == "contradiction"),
    }
    return {
        "n": n,
        "p_rule": round(n_rule / n, 6),
        "p_caveat_given_rule": round(n_both / n_rule, 6) if n_rule else None,
        "p_rule_and_caveat": round(n_both / n, 6),
        "mean_u_scope": round(sum(float(r["u_scope"]) for r in records) / n, 6),
        "counts": counts,
    }


@dataclass(frozen=True)
class StageDecision:
    """One discrete decision at a single pipeline stage.

    `accepted=True` means the stage emitted a usable / certified output without
    abstaining or raising an incompleteness warning. `error=True` means that
    accepting the output is wrong (e.g., wall marked usable, insufficient excerpt
    marked `ranked`, or false `certified_absent: true`).
    """

    case_id: str
    stage: str
    accepted: bool
    error: bool
    note: str = ""


def compute_discrete_selective_risk(
    decisions: Sequence[StageDecision],
    *,
    cost_ratios: tuple[int, ...] = COST_RATIOS,
) -> dict[str, Any]:
    """Compute discrete Risk@Coverage and cost-weighted risk over 1–20x miss/warning ratios."""
    n = len(decisions)
    if n == 0:
        return {
            "n": 0,
            "coverage": 0.0,
            "abstain_rate": 0.0,
            "selective_risk": None,
            "miss_count": 0,
            "false_abstention_count": 0,
            "true_accept_count": 0,
            "true_abstain_count": 0,
            "cost_weighted_risk": {str(c): 0.0 for c in cost_ratios},
        }
    true_accept = sum(1 for d in decisions if d.accepted and not d.error)
    miss = sum(1 for d in decisions if d.accepted and d.error)
    false_abstain = sum(1 for d in decisions if not d.accepted and not d.error)
    true_abstain = sum(1 for d in decisions if not d.accepted and d.error)
    accepted_total = true_accept + miss
    non_error_total = true_accept + false_abstain
    return {
        "n": n,
        "coverage": round(accepted_total / n, 6),
        "abstain_rate": round((n - accepted_total) / n, 6),
        "selective_risk": round(miss / accepted_total, 6) if accepted_total else None,
        "miss_rate": round(miss / n, 6),
        "false_abstention_rate": round(false_abstain / non_error_total, 6) if non_error_total else 0.0,
        "miss_count": miss,
        "false_abstention_count": false_abstain,
        "true_accept_count": true_accept,
        "true_abstain_count": true_abstain,
        "cost_weighted_risk": {
            str(c): round((float(c) * miss + 1.0 * false_abstain) / n, 6)
            for c in cost_ratios
        },
    }


def compute_per_stage_risk_tables(
    decisions: Sequence[StageDecision],
    *,
    stages: tuple[str, ...] = STAGES,
    cost_ratios: tuple[int, ...] = COST_RATIOS,
) -> dict[str, dict[str, Any]]:
    """Build strictly separate selective-risk tables per stage (no unified AURC)."""
    tables: dict[str, dict[str, Any]] = {}
    for stage in stages:
        subset = [d for d in decisions if d.stage == stage]
        tables[stage] = compute_discrete_selective_risk(subset, cost_ratios=cost_ratios)
    return tables


@dataclass(frozen=True)
class UnanswerableObservation:
    """One unanswerable test observation classified into one of the 3 strata."""

    case_id: str
    stratum: str
    flagged_by_retriever: bool
    signal: str
    false_usable: bool = False
    false_certified_absent: bool = False


def score_unanswerable_strata(
    observations: Sequence[UnanswerableObservation],
) -> dict[str, Any]:
    """Break down abstention/flagging behavior across the 3 unanswerable strata."""
    out: dict[str, Any] = {}
    for stratum in UNANSWERABLE_STRATA:
        rows = [obs for obs in observations if obs.stratum == stratum]
        n = len(rows)
        if n == 0:
            out[stratum] = {
                "n": 0,
                "retriever_flag_rate": None,
                "false_usable_count": 0,
                "false_certified_absent_count": 0,
                "signals": {},
            }
            continue
        flagged = sum(1 for r in rows if r.flagged_by_retriever)
        signal_counts: dict[str, int] = {}
        for r in rows:
            signal_counts[r.signal] = signal_counts.get(r.signal, 0) + 1
        out[stratum] = {
            "n": n,
            "retriever_flag_count": flagged,
            "retriever_flag_rate": round(flagged / n, 6),
            "false_usable_count": sum(1 for r in rows if r.false_usable),
            "false_certified_absent_count": sum(1 for r in rows if r.false_certified_absent),
            "signals": signal_counts,
            "ownership_note": (
                "retriever_must_flag_missing_literal_or_certified_absent"
                if stratum == "absent_explicit_literal"
                else (
                    "retriever_must_flag_no_match_incomplete_or_gated"
                    if stratum == "off_topic_incomplete_gated"
                    else "diagnostic_split_between_retriever_and_reader_per_e3b"
                )
            ),
        }
    return out


def e_aurc(confidences: Sequence[float], errors: Sequence[int | bool]) -> dict[str, float]:
    """Internal diagnostic Excess AURC (`AURC - AURC_oracle`) with tie-safe expectation.

    Higher `confidence` means the system is more confident that accepting the
    item is NOT an error (`error == 0`). Uses exact expected risk within tied
    confidence groups so arbitrary input order never alters the score.
    """
    n = len(confidences)
    if n == 0 or n != len(errors):
        raise ValueError("confidences and errors must be non-empty and equal length")
    errs = [1 if bool(e) else 0 for e in errors]
    total_err = sum(errs)
    risk_overall = total_err / n

    # Group by descending confidence for exact expected tie handling.
    groups: dict[float, list[int]] = {}
    for conf, err in zip(confidences, errs):
        groups.setdefault(float(conf), []).append(err)

    cum_n = 0
    cum_err = 0.0
    aurc_sum = 0.0
    for conf in sorted(groups.keys(), reverse=True):
        group_errs = groups[conf]
        g_size = len(group_errs)
        g_err = float(sum(group_errs))
        for j in range(1, g_size + 1):
            expected_err = cum_err + (j * g_err / g_size)
            aurc_sum += expected_err / (cum_n + j)
        cum_n += g_size
        cum_err += g_err
    aurc = aurc_sum / n

    # Oracle orders all non-errors (0) before all errors (1).
    oracle_sum = 0.0
    n_correct = n - total_err
    for k in range(1, n + 1):
        oracle_err = 0 if k <= n_correct else (k - n_correct)
        oracle_sum += oracle_err / k
    aurc_oracle = oracle_sum / n

    excess = max(0.0, aurc - aurc_oracle)
    return {
        "n": n,
        "overall_risk": round(risk_overall, 6),
        "aurc": round(aurc, 6),
        "aurc_oracle": round(aurc_oracle, 6),
        "e_aurc": round(excess, 6),
        "diagnostic_scope": "internal_diagnostic_only",
    }
