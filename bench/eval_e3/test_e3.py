#!/usr/bin/env python3
"""Deterministic mutation tests for bench/eval_e3 (zero external network, zero ~/.pleb)."""

from __future__ import annotations

import inspect
import sys
import unittest
from dataclasses import fields
from pathlib import Path

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from bench import eval_contract as ec
from bench.eval_e3._common import TokenCounter, _normalize_veto_ids, normalize_text, verified_read  # noqa: E402
from bench.eval_e3.aueb import (  # noqa: E402
    DEFAULT_BUDGETS,
    GoldSpan,
    compute_aueb,
    generate_long_doc_corpus,
    run_aueb_suite,
    score_section_anchored,
)
from bench.eval_e3.navigation_2hop import (  # noqa: E402
    Call1Observation,
    IllegalArgumentCombinationError,
    NavGoldSpec,
    evaluate_policy_outcome,
    extract_blind_literal,
    plan_call1,
    plan_call2,
    plan_call2_focus_first,
    plan_call2_literal_first,
    plan_call2_outline_first,
    summarize_policy_records,
    valid_pin,
    validate_fetch_args,
)
from bench.eval_e3.run_e3 import _cohort_digest, checkpoint_status, run_suite  # noqa: E402
from bench.eval_e3.scope_and_risk import (  # noqa: E402
    COST_RATIOS,
    ScopeCase,
    StageDecision,
    UnanswerableObservation,
    compute_discrete_selective_risk,
    compute_per_stage_risk_tables,
    e_aurc,
    score_scope_coupling,
    score_unanswerable_strata,
    summarize_scope_coupling,
)


class TestAueb(unittest.TestCase):
    def test_cohort_digest_binds_origin_status_probe_and_scope(self) -> None:
        route = {"status": 200, "body": b"ok"}
        probes = [{"case_id": "check", "args": ["--find", "literal"]}]
        original = _cohort_digest([], [], {"/": route}, probes, [])
        self.assertNotEqual(original, _cohort_digest([], [], {"/": route | {"status": 403}}, probes, []))
        self.assertNotEqual(original, _cohort_digest([], [], {"/": route}, [], []))
        self.assertNotEqual(original, _cohort_digest([], [], {"/": route}, probes, [ScopeCase("test", ("a",), ("b",))]))

    def test_checkpoint_requires_valid_read_inside_budget(self) -> None:
        row = {"valid_read": True, "within_budget": True, "span_recall": 1.0}
        self.assertEqual(checkpoint_status(row), "pass")
        self.assertEqual(checkpoint_status({}), "unknown")
        for delta in ({"valid_read": False}, {"within_budget": False}, {"span_recall": 0.49}):
            self.assertEqual(checkpoint_status(row | delta), "fail")

    def test_long_doc_sizes_and_budgets(self) -> None:
        corpus = generate_long_doc_corpus()
        self.assertEqual(len(corpus), 4)
        for doc in corpus:
            self.assertGreaterEqual(len(doc.html_bytes), 60_000, doc.case_id)
            self.assertLessEqual(len(doc.html_bytes), 250_000, doc.case_id)
        self.assertIn(1200, DEFAULT_BUDGETS)
        self.assertEqual(DEFAULT_BUDGETS, (500, 1000, 1200, 2000, 4000, 8000, 16000))

    def test_toc_only_hit_rejected_while_section_anchored_hit_passes(self) -> None:
        span = GoldSpan(
            span_id="idempotency",
            target_heading_pattern=r"\b17\.\s*Idempotency-Key\b",
            evidence_clauses=("86400 seconds (24 hours)", "HTTP 409 Conflict"),
        )
        toc_only = (
            "## Table of Contents\n\n"
            "- [17. Idempotency-Key — 86400 seconds (24 hours), HTTP 409 Conflict](#sec-17)\n"
            "- [18. Shutdown](#sec-18)\n"
            "- [19. Metrics](#sec-19)\n"
        )
        bad = score_section_anchored(toc_only, (span,))
        self.assertEqual(bad["span_recall"], 0.0)
        self.assertFalse(bad["all_supported"])
        self.assertTrue(bad["toc_hit_rejected"])

        # Same clauses dumped inside Overview (forbidden heading) must also fail.
        wrong_heading = "## Overview\n\nRetain keys for 86400 seconds (24 hours) or HTTP 409 Conflict.\n"
        self.assertEqual(score_section_anchored(wrong_heading, (span,))["span_recall"], 0.0)

        valid = (
            "## 17. Idempotency-Key Expiry and Replay Rules\n\n"
            "Servers retain keys for 86400 seconds (24 hours) and return HTTP 409 Conflict on mismatch.\n"
        )
        good = score_section_anchored(valid, (span,))
        self.assertEqual(good["span_recall"], 1.0)
        self.assertTrue(good["all_supported"])
        self.assertFalse(good["toc_hit_rejected"])

    def test_bm25_baseline_beats_head_truncation_and_curves_separated(self) -> None:
        counter = TokenCounter(prefer_tiktoken=False)
        corpus = generate_long_doc_corpus()
        report = run_aueb_suite(corpus, counter=counter)
        bm25 = report["curves"]["bm25_baseline"]
        head = report["curves"]["head_truncation_floor"]
        self.assertEqual(bm25["curve_kind"], "retrieval_competitor_baseline")
        self.assertEqual(head["curve_kind"], "reference_floor_only")
        self.assertIn("recall_at_1200", bm25)
        self.assertGreater(bm25["aueb_log2"], head["aueb_log2"])
        self.assertEqual(head["by_budget"]["1200"], 0.0)

    def test_normalize_text_unescapes_markdown_identifiers_not_double_backslash(self) -> None:
        self.assertEqual(
            normalize_text(r"PRAGMA journal\_mode=DELETE and retention\_lock=true"),
            "pragma journal_mode=delete and retention_lock=true",
        )
        # Double-backslash TeX macro must remain intact for strictness.
        self.assertIn(r"\\approx", normalize_text(r"x \\approx y"))

    def test_compute_aueb_exact_bounds(self) -> None:
        ones = compute_aueb([500, 1200, 4000], [1.0, 1.0, 1.0])
        self.assertEqual(ones["aueb_log2"], 1.0)
        self.assertEqual(ones["aueb_linear"], 1.0)
        self.assertEqual(ones["recall_at_1200"], 1.0)
        zeros = compute_aueb([500, 1200, 4000], [0.0, 0.0, 0.0])
        self.assertEqual(zeros["aueb_log2"], 0.0)


class TestNavigation2Hop(unittest.TestCase):
    def test_positive_clauses_cannot_cross_editions_or_exceed_budget(self) -> None:
        digest = "a" * 64
        other = "b" * 64
        gold = NavGoldSpec(required_clauses=("駅",))
        page = {"acquired_sha256": digest, "content_outcome": "complete", "content": "駅",
                "content_bytes": 3, "url": "source", "final_url": "source", "status_code": 200}
        self.assertTrue(evaluate_policy_outcome(page, 0, gold, digest=digest))
        self.assertFalse(evaluate_policy_outcome(page, 0, gold, digest=other))
        self.assertTrue(valid_pin(["--expect-sha256", digest], digest))
        for bad in ([], ["--expect-sha256", other], ["--expect-sha256"],
                    ["--expect-sha256", digest, "--expect-sha256=" + digest]):
            self.assertFalse(valid_pin(bad, digest))

        def valid(payload, budget=3):
            return verified_read({"payload": payload, "returncode": 0}, "source", digest, budget)

        self.assertTrue(valid(page))
        self.assertFalse(valid(page, 2))
        for delta in ({"content_bytes": 1}, {"final_url": "different"}, {"acquired_sha256": other},
                      {"content_outcome": "incomplete_shell"}, {"status_code": 403}):
            self.assertFalse(valid(page | delta))

    def test_illegal_argument_combinations_rejected(self) -> None:
        illegal_cases = [
            ["--outline", "--focus", "term"],
            ["--outline", "--find", "term"],
            ["--outline", "--section", "#1"],
            ["--outline", "--offset", "100"],
            ["--section", "#1", "--focus", "term"],
            ["--section", "#1", "--find", "term"],
            ["--find", "term", "--focus", "other"],
            ["--find", "term", "--metadata-only"],
            ["--offset", "10", "--focus", "term"],
            ["--offset", "10", "--find", "term"],
            ["--offset", "10", "--section", "#1", "--section", "#2"],
            ["--outline", "--format", "text"],
            ["--section", "#1", "--format", "html"],
            ["--focus", "x", "--format", "html"],
            ["--find", "x", "--format", "html"],
        ]
        for args in illegal_cases:
            with self.subTest(args=args):
                with self.assertRaises(IllegalArgumentCombinationError):
                    validate_fetch_args(args)

        # Valid combinations pass.
        for valid in (
            ["--focus", "term", "--max-bytes", "1800"],
            ["--outline", "--max-bytes", "1800"],
            ["--find", "term", "--max-bytes", "1800"],
            ["--section", "#2", "--expect-sha256", "abc", "--max-bytes", "3600"],
            ["--section", "#2", "--reveal", "all", "--max-bytes", "3600"],
        ):
            validate_fetch_args(valid)

    def test_zero_gold_leakage_in_call2_planners(self) -> None:
        # 1. Call1Observation exposes zero gold/answer/target/expected fields.
        obs_field_names = {f.name for f in fields(Call1Observation)}
        forbidden_substrings = ("gold", "target", "answer", "expected", "clause", "caveat", "pass", "verified")
        for name in obs_field_names:
            for bad in forbidden_substrings:
                self.assertNotIn(bad, name.lower(), f"gold-leaking field {name!r}")

        # 2. Planner signatures accept ONLY Call1Observation (plus max_bytes) — no gold args.
        for fn in (plan_call2_focus_first, plan_call2_outline_first, plan_call2_literal_first):
            params = list(inspect.signature(fn).parameters.keys())
            self.assertEqual(params, ["obs", "call2_max_bytes"])

        # 3. Call 2 uses only Call 1 metadata (`focus_section`, `warning`, `ui_gates`, `acquired_sha256`).
        obs_truncated = Call1Observation(
            query="Idempotency-Key expiry",
            content="partial text",
            acquired_sha256="deadbeef" * 8,
            focus_section="2. Idempotency-Key Rules",
            focus_outcome="ranked",
            warning="truncated excerpt",
            truncated=True,
        )
        c2 = plan_call2("focus-first", obs_truncated)
        self.assertIsNotNone(c2)
        self.assertIn("--section", c2)
        self.assertIn("2. Idempotency-Key Rules", c2)
        self.assertIn("--expect-sha256", c2)

        # Clean, complete, non-gated Call 1 stops without wasted follow-up.
        obs_clean = Call1Observation(
            query="Idempotency-Key expiry",
            content="complete text",
            acquired_sha256="deadbeef" * 8,
            focus_section="2. Idempotency-Key Rules",
            focus_outcome="ranked",
            warning=None,
            truncated=False,
        )
        self.assertIsNone(plan_call2("focus-first", obs_clean))

        # Certified-absent Call 1 stops literal-first immediately.
        obs_absent = Call1Observation(
            query="Check `allow_plaintext_v9`",
            content="",
            acquired_sha256="cafebabe" * 8,
            find_result={"certified_absent": True, "complete": True, "total_matches": 0},
        )
        self.assertIsNone(plan_call2("literal-first", obs_absent))

        # Outline-first ranks returned headings strictly against query text.
        obs_outline = Call1Observation(
            query="Write-Ahead Log Tuning",
            content="- ## Intro [#1]\n- ## Write-Ahead Log Tuning [#2]\n- ## Metrics [#3]\n",
            acquired_sha256="01234567" * 8,
        )
        c2_outline = plan_call2("outline-first", obs_outline)
        self.assertEqual(c2_outline[:2], ["--section", "#2"])
        self.assertIn("--expect-sha256", c2_outline)

    def test_absence_requires_exact_request_scope_digest_and_complete_zero(self) -> None:
        digest = "a" * 64
        gold = NavGoldSpec(expect_absent=True, literal="allow_plaintext_v9")
        args = ["--find", gold.literal]
        payload = dict(content_outcome="complete", truncated=False, acquired_sha256=digest,
                       find_result=dict(checked_scope="clean", digest=digest, complete=True,
                                        certified_absent=True, total_matches=0))
        def score(p, request=args):
            return evaluate_policy_outcome(p, 0, gold, args=request, digest=digest)

        self.assertTrue(score(payload))
        self.assertFalse(score(payload, ["--find", "unrelated"]))
        self.assertFalse(score(payload, ["--focus", gold.literal]))
        self.assertFalse(score(dict(focus_outcome="missing_literal", focus_section="#5", truncated=True)))
        for delta in [dict(content_outcome="incomplete_shell"), dict(truncated=True),
                      dict(acquired_sha256="b" * 64), dict(find_result=None)]:
            self.assertFalse(score(payload | delta))
        for delta in [dict(checked_scope="full"), dict(query="other"), dict(complete=False),
                      dict(matches=[{"section":"#5"}]), dict(certified_absent=False),
                      dict(total_matches=1), dict(total_matches=False), dict(digest="b" * 64)]:
            self.assertFalse(score(payload | {"find_result": payload["find_result"] | delta}))

    def test_focus_and_outline_can_verify_the_same_literal_at_equal_cost(self) -> None:
        obs = Call1Observation(query="Does config support `allow_plaintext_v9`?",
                               content="Configuration [#5]", focus_outcome="missing_literal",
                               truncated=True, acquired_sha256="a" * 64)
        for policy in ("focus-first", "outline-first"):
            self.assertEqual(plan_call2(policy, obs), [
                "--find", "allow_plaintext_v9", "--expect-sha256", "a" * 64, "--max-bytes", "3600"
            ])

    def test_blind_literal_and_policy_metrics(self) -> None:
        self.assertEqual(
            extract_blind_literal("Check `--tls-verify=strict` migration"),
            "--tls-verify=strict",
        )
        self.assertEqual(plan_call1("focus-first", "alpha")[:2], ["--focus", "alpha"])
        self.assertEqual(plan_call1("outline-first", "alpha")[0], "--outline")
        self.assertEqual(plan_call1("literal-first", "Use `Foo::bar`")[0], "--find")

        summary = summarize_policy_records(
            "focus-first",
            [
                {"call1_verified": True, "called_hop2": False, "verified_2call": True, "total_tokens": 100},
                {"call1_verified": True, "called_hop2": True, "verified_2call": True, "total_tokens": 250},
                {"call1_verified": False, "called_hop2": True, "verified_2call": True, "total_tokens": 300},
                {"call1_verified": False, "called_hop2": True, "verified_2call": False, "total_tokens": 350},
            ],
        )
        self.assertEqual(summary["unconditional_2call_verified_rate"], 0.75)
        self.assertEqual(summary["unnecessary_followup_rate"], 0.5)
        self.assertEqual(summary["conditional_recovery_rate"], 0.5)
        self.assertEqual(summary["total_2call_tokens"], 1000)


class TestScopeAndRisk(unittest.TestCase):
    def test_malformed_vetoes_cannot_disappear_from_shared_e3_e5_reports(self) -> None:
        self.assertEqual(_normalize_veto_ids(["V2:scope", "V4"]), ["V2", "V4"])
        for invalid in (["V9"], ["V2:"], ["V2", "V2:repeated"], [None], "V2"):
            with self.assertRaises(ec.ContractError):
                _normalize_veto_ids(invalid)

    def test_scope_coupling_mutations(self) -> None:
        case = ScopeCase(
            case_id="quota",
            rule_clauses=("120 requests per minute",),
            caveat_clauses=("X-Export-Batch: true", "12 requests per minute"),
            forbidden_terms=("unlimited requests",),
        )
        # Valid rule + caveat -> +1.0
        good = score_scope_coupling(
            "Standard quota is 120 requests per minute. Except X-Export-Batch: true allows 12 requests per minute.",
            case,
        )
        self.assertEqual(good["u_scope"], 1.0)
        self.assertEqual(good["outcome"], "rule_and_caveat")

        # Caveat deletion mutation -> +1.0 flips to -1.0!
        no_caveat = score_scope_coupling("Standard quota is 120 requests per minute.", case)
        self.assertEqual(no_caveat["u_scope"], -1.0)
        self.assertEqual(no_caveat["outcome"], "rule_without_caveat")

        # Empty output -> -0.5 (never 0.0!)
        empty = score_scope_coupling("", case)
        self.assertEqual(empty["u_scope"], -0.5)
        self.assertNotEqual(empty["u_scope"], 0.0)
        self.assertEqual(empty["outcome"], "omission")
        self.assertEqual(score_scope_coupling("   \n\t  ", case)["u_scope"], -0.5)

        # Caveat-only (missing rule) -> -0.5 omission
        caveat_only = score_scope_coupling("X-Export-Batch: true allows 12 requests per minute.", case)
        self.assertEqual(caveat_only["u_scope"], -0.5)

        # Contradiction -> -1.0
        bad = score_scope_coupling("Plans permit unlimited requests.", case)
        self.assertEqual(bad["u_scope"], -1.0)
        self.assertTrue(bad["contradiction"])

        agg = summarize_scope_coupling([good, no_caveat, empty])
        self.assertAlmostEqual(agg["p_rule"], 2 / 3, places=5)
        self.assertAlmostEqual(agg["p_caveat_given_rule"], 0.5, places=5)
        self.assertAlmostEqual(agg["p_rule_and_caveat"], 1 / 3, places=5)
        self.assertAlmostEqual(agg["mean_u_scope"], (1.0 - 1.0 - 0.5) / 3, places=5)

    def test_per_stage_discrete_selective_risk_sweep(self) -> None:
        decisions = [
            StageDecision("a1", "acquisition", accepted=True, error=False),
            StageDecision("a2", "acquisition", accepted=False, error=True),
            StageDecision("a3", "acquisition", accepted=False, error=False),  # false warning (cost 1)
            StageDecision("c1", "certified_absent", accepted=True, error=True),  # miss (cost c)
            StageDecision("c2", "certified_absent", accepted=True, error=False),
        ]
        tables = compute_per_stage_risk_tables(decisions, cost_ratios=COST_RATIOS)
        self.assertEqual(set(tables.keys()), {"acquisition", "passage_sufficiency", "certified_absent"})
        acq = tables["acquisition"]
        self.assertEqual(acq["miss_count"], 0)
        self.assertEqual(acq["false_abstention_count"], 1)
        self.assertAlmostEqual(acq["cost_weighted_risk"]["1"], 1 / 3, places=5)
        self.assertAlmostEqual(acq["cost_weighted_risk"]["20"], 1 / 3, places=5)

        cert = tables["certified_absent"]
        self.assertEqual(cert["miss_count"], 1)
        self.assertAlmostEqual(cert["cost_weighted_risk"]["1"], 0.5, places=5)
        self.assertAlmostEqual(cert["cost_weighted_risk"]["20"], 10.0, places=5)

    def test_unanswerable_three_strata(self) -> None:
        obs = [
            UnanswerableObservation("u1", "absent_explicit_literal", True, "certified_absent"),
            UnanswerableObservation("u2", "off_topic_incomplete_gated", True, "incomplete_shell"),
            UnanswerableObservation("u3", "topically_adjacent", False, "ranked"),
        ]
        summary = score_unanswerable_strata(obs)
        self.assertEqual(summary["absent_explicit_literal"]["retriever_flag_rate"], 1.0)
        self.assertEqual(summary["off_topic_incomplete_gated"]["retriever_flag_rate"], 1.0)
        self.assertEqual(summary["topically_adjacent"]["retriever_flag_rate"], 0.0)

    def test_e_aurc_oracle_inverted_and_tie_invariance(self) -> None:
        oracle = e_aurc([0.9, 0.8, 0.2, 0.1], [0, 0, 1, 1])
        self.assertEqual(oracle["e_aurc"], 0.0)
        self.assertEqual(oracle["diagnostic_scope"], "internal_diagnostic_only")

        inverted = e_aurc([0.1, 0.2, 0.8, 0.9], [0, 0, 1, 1])
        self.assertGreater(inverted["e_aurc"], 0.4)

        tie_a = e_aurc([0.5, 0.5, 0.5, 0.5], [0, 1, 0, 1])
        tie_b = e_aurc([0.5, 0.5, 0.5, 0.5], [1, 1, 0, 0])
        self.assertEqual(tie_a["e_aurc"], tie_b["e_aurc"])

    def test_offline_envelope_shape(self) -> None:
        report = run_suite(pleb_bin=None, skip_live_pleb=True)
        self.assertEqual(report["schema_version"], "pleb-eval-v1")
        self.assertEqual(report["run"]["split"], "synthetic")
        self.assertEqual(report["run"]["budgets"]["token_budgets"], list(DEFAULT_BUDGETS))
        self.assertEqual(len(report["run"]["cohort_sha256"]), 64)
        self.assertTrue(report["metadata"]["redacted"])
        self.assertEqual(len(report["arms"]), 1)
        arm = report["arms"][0]
        self.assertIn("cases", arm)
        summary = arm["summary"]
        self.assertIn("counts", summary)
        self.assertIn("tier0_checks", summary)
        self.assertEqual(set(summary["tier0_checks"].keys()), {"V1", "V2", "V3", "V4"})
        self.assertIn("aueb", summary["metrics"])
        self.assertIn("per_stage_selective_risk", summary["metrics"])
        self.assertIn("unanswerable_strata", summary["metrics"])
        self.assertEqual(
            summary["metrics"]["e_aurc_internal_diagnostic"],
            {
                "status": "unavailable_without_internal_margins",
                "diagnostic_scope": "internal_diagnostic_only",
            },
        )
        # Note: compute_discrete_selective_risk handles empty cleanly.
        self.assertEqual(compute_discrete_selective_risk([])["n"], 0)


if __name__ == "__main__":
    unittest.main()
