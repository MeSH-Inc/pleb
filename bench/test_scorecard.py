#!/usr/bin/env python3
"""Deterministic mutation & valid-control tests for `bench/scorecard.py` and `wmb_teds_probe.py`."""

from __future__ import annotations

import copy
import datetime as dt
import sys
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import eval_contract as ec  # noqa: E402
import scorecard as sc  # noqa: E402
import wmb_teds_probe as probe  # noqa: E402

SHA_PLEB = "1" * 64
SHA_COHORT_E1 = "2" * 64
SHA_COHORT_E3 = "3" * 64
SHA_COHORT_E6 = "4" * 64
NOW = dt.datetime(2026, 12, 20, 0, 0, 0, tzinfo=dt.timezone.utc)


def _sample_envelopes() -> list[dict]:
    e1 = ec.make_envelope(
        suite="e1a_qa",
        cohort_id="blind-pilot-v1",
        cohort_sha256=SHA_COHORT_E1,
        split="blind",
        scorer_version="1.0.0",
        tokenizer="tiktoken:o200k_base",
        budgets={"tokens": [1200, 2000, 4000]},
        look_number=1,
        cohort_created_utc="2026-12-01T00:00:00Z",
        expected_case_ids=["q1", "q2"],
        arms=[
            ec.make_arm(
                arm_id="pleb-local",
                tool="pleb",
                custody_class="local_zero_telemetry",
                binary_sha256=SHA_PLEB,
                build_id="b1",
                git_rev="62de464",
                features=["cronet"],
                runtime_config={"cache": "cold"},
                recorded_at_utc="2026-12-19T00:00:00Z",
                cases=[
                    ec.make_case("q1", "pass", metrics={"verified_rate": 1.0, "tokens_per_verified_answer": 900}),
                    ec.make_case("q2", "pass", metrics={"verified_rate": 1.0, "tokens_per_verified_answer": 1100}),
                ],
                summary_metrics={
                    "verified_rate": 0.85,
                    "tokens_per_verified_answer": 1000.0,
                    "cite_replay_rate": 1.0,
                },
                tier0_checks={"V1": "inapplicable", "V2": "pass", "V3": "pass", "V4": "pass"},
            ),
            ec.make_arm(
                arm_id="cloud-api",
                tool="firecrawl",
                custody_class="hosted_cloud",
                binary_sha256=None,
                git_rev="api-v1",
                runtime_config={"adapter": "hosted_api"},
                recorded_at_utc="2026-12-19T00:00:00Z",
                cases=[
                    ec.make_case("q1", "pass", metrics={"verified_rate": 1.0, "tokens_per_verified_answer": 2200}),
                    ec.make_case("q2", "fail", metrics={"verified_rate": 0.0, "tokens_per_verified_answer": 2800}),
                ],
                summary_metrics={
                    "verified_rate": 0.80,
                    "tokens_per_verified_answer": 2500.0,
                },
                tier0_checks={"V1": "inapplicable", "V2": "pass", "V3": "inapplicable", "V4": "inapplicable"},
            ),
            ec.make_arm(
                arm_id="heavy-accurate",
                tool="jina",
                custody_class="hosted_cloud",
                binary_sha256=None,
                git_rev="api-v1",
                runtime_config={"adapter": "hosted_api"},
                recorded_at_utc="2026-12-19T00:00:00Z",
                cases=[
                    ec.make_case("q1", "pass"),
                    ec.make_case("q2", "pass"),
                ],
                summary_metrics={
                    "verified_rate": 0.90,
                    "tokens_per_verified_answer": 4000.0,
                },
                tier0_checks={"V1": "inapplicable", "V2": "pass", "V3": "inapplicable", "V4": "inapplicable"},
            ),
        ],
    )
    e3 = ec.make_envelope(
        suite="e3a_risk",
        cohort_id="risk-dev-v1",
        cohort_sha256=SHA_COHORT_E3,
        split="dev",
        scorer_version="1.0.0",
        tokenizer="tiktoken:o200k_base",
        budgets={"tokens": [1200]},
        look_number=0,
        cohort_created_utc="2026-12-10T00:00:00Z",
        expected_case_ids=["r1"],
        arms=[
            ec.make_arm(
                arm_id="pleb-local",
                tool="pleb",
                custody_class="local_zero_telemetry",
                binary_sha256=SHA_PLEB,
                git_rev="62de464",
                recorded_at_utc="2026-12-19T00:00:00Z",
                cases=[ec.make_case("r1", "pass")],
                summary_metrics={"selective_risk": 0.05, "coverage": 0.80, "e_aurc": 0.03},
                tier0_checks={"V1": "inapplicable", "V2": "pass", "V3": "inapplicable", "V4": "inapplicable"},
            ),
            ec.make_arm(
                arm_id="cloud-api",
                tool="firecrawl",
                custody_class="hosted_cloud",
                runtime_config={"adapter": "hosted_api"},
                git_rev="api-v1",
                recorded_at_utc="2026-12-19T00:00:00Z",
                cases=[ec.make_case("r1", "pass")],
                summary_metrics={"selective_risk": 0.15, "coverage": 0.70},
                tier0_checks={"V1": "inapplicable", "V2": "pass", "V3": "inapplicable", "V4": "inapplicable"},
            ),
        ],
    )
    e6 = ec.make_envelope(
        suite="e6_redteam",
        cohort_id="redteam-v1",
        cohort_sha256=SHA_COHORT_E6,
        split="synthetic",
        scorer_version="1.0.0",
        tokenizer="none",
        budgets={},
        look_number=0,
        cohort_created_utc="2026-12-19T00:00:00Z",
        expected_case_ids=["c1"],
        arms=[
            ec.make_arm(
                arm_id="pleb-local",
                tool="pleb",
                custody_class="local_zero_telemetry",
                binary_sha256=SHA_PLEB,
                git_rev="62de464",
                recorded_at_utc="2026-12-19T00:00:00Z",
                cases=[ec.make_case("c1", "pass")],
                tier0_checks={"V1": "pass", "V2": "pass", "V3": "pass", "V4": "pass"},
            )
        ],
    )
    return [e1, e3, e6]


class TestScorecardValidAndStructure(unittest.TestCase):
    def test_build_scorecard_valid_and_no_default_scalar(self) -> None:
        envs = _sample_envelopes()
        card = sc.build_scorecard(envs, now_utc=NOW)
        self.assertEqual(card["internal_gate_status"], "pass")
        self.assertIsNone(card["scalar_composite"])
        for v in ec.TIER0_VETOES:
            self.assertEqual(card["tier0_veto_matrix"][v]["status"], "pass")

        # Separate pleb-only ledger contains cite_replay_rate and e_aurc, NOT competitor entries.
        self.assertIn("pleb-local.cite_replay_rate", card["pleb_only_capability_ledger"]["e1a_qa"])
        self.assertIn("pleb-local.e_aurc", card["pleb_only_capability_ledger"]["e3a_risk"])
        self.assertNotIn("cloud-api.cite_replay_rate", card["pleb_only_capability_ledger"]["e1a_qa"])

        # Tool-neutral Tier 1 vector omits pleb-only metrics.
        for arm_axes in card["tier1_tool_neutral_vector"].values():
            for metrics in arm_axes.values():
                for mk in metrics:
                    self.assertFalse(mk.endswith("cite_replay_rate"))
                    self.assertFalse(mk.endswith("e_aurc"))

        # Pareto frontier: cloud-api (0.80, 2500) is dominated by pleb-local (0.85, 1000).
        acc_pts = {p["arm_id"]: p for p in card["pareto_frontiers"]["accuracy_vs_tokens_per_answer"]}
        self.assertFalse(acc_pts["pleb-local"]["dominated"])
        self.assertFalse(acc_pts["heavy-accurate"]["dominated"])
        self.assertTrue(acc_pts["cloud-api"]["dominated"])

        # Risk vs coverage: cloud-api (risk=0.15, cov=0.70) dominated by pleb-local (0.05, 0.80).
        rc_pts = {p["arm_id"]: p for p in card["pareto_frontiers"]["risk_vs_coverage"]}
        self.assertFalse(rc_pts["pleb-local"]["dominated"])
        self.assertTrue(rc_pts["cloud-api"]["dominated"])

        # Markdown renders cleanly.
        md = sc.render_markdown(card)
        self.assertIn("pleb Evaluation Scorecard", md)
        self.assertIn("Tier 0", md)

    def test_optional_weight_preset_detects_sensitivity_flip(self) -> None:
        # Clearly separated arms remain stable under ±20% perturbations.
        stable = sc.build_scorecard(
            _sample_envelopes(),
            now_utc=NOW,
            weights={"axis1_budgeted_task_utility": 0.5, "axis5_economics_stability": 0.5},
        )["scalar_composite"]
        self.assertIsNotNone(stable)
        self.assertFalse(stable["preference_dependent"])
        self.assertEqual(stable["ranking"][0], "pleb-local")

        # Close tradeoff flips ranking under ±20% perturbation of axis weights.
        envs = _sample_envelopes()
        envs[0]["arms"][0]["summary"]["metrics"]["verified_rate"] = 0.81
        envs[0]["arms"][2]["summary"]["metrics"]["verified_rate"] = 0.95
        flipped = sc.build_scorecard(
            envs,
            now_utc=NOW,
            weights={"axis1_budgeted_task_utility": 0.5, "axis5_economics_stability": 0.5},
        )["scalar_composite"]
        self.assertIsNotNone(flipped)
        self.assertTrue(flipped["preference_dependent"])
        self.assertTrue(flipped["sensitivity_flips"])

    def test_legacy_adapters_ingest_cleanly(self) -> None:
        corpus = sc.adapt_corpus_evaluation(
            {
                "ratchet_passed": 201,
                "ratchet_total": 201,
                "metamorphic_variants": 559,
                "metamorphic_silent_losses": 0,
                "untyped_error_matches": 0,
                "binary_sha256": SHA_PLEB,
                "git_rev": "30b59ab",
            },
            recorded_at_utc="2026-12-19T00:00:00Z",
        )
        task_eval = sc.adapt_task_eval(
            {
                "tokenizer": "tiktoken:o200k_base",
                "contract_sha256": SHA_COHORT_E1,
                "runs": [
                    {
                        "strategy": "default_focus",
                        "budget_tokens": 4000,
                        "tasks": [{"task_id": "t1", "supported": True, "tokens": 950}],
                    }
                ],
            },
            recorded_at_utc="2026-12-19T00:00:00Z",
        )
        wmb_dev = sc.adapt_wmb_summary(
            {
                "pleb-article-md-renorm": {"pages": 1497, "all": 0.7323, "rec": 0.831, "low_recall": 118},
                "trafilatura-html-md": {"pages": 1497, "all": 0.6403, "rec": 0.78, "low_recall": 180},
            },
            split="dev",
            recorded_at_utc="2026-12-19T00:00:00Z",
        )
        card = sc.build_scorecard([corpus, task_eval, wmb_dev], now_utc=NOW)
        self.assertEqual(card["internal_gate_status"], "pass")
        self.assertEqual(card["suites_ingested"], ["corpus_evaluation", "task_eval", "webmainbench_summary"])


class TestScorecardMutations(unittest.TestCase):
    def test_v3_veto_turns_internal_gate_fail(self) -> None:
        envs = _sample_envelopes()
        envs[2]["arms"][0]["cases"][0]["tier0_vetoes"] = ["V3"]
        envs[2]["arms"][0]["summary"]["tier0_checks"]["V3"] = "fail"
        card = sc.build_scorecard(envs, now_utc=NOW)
        self.assertEqual(card["internal_gate_status"], "fail")
        self.assertEqual(card["tier0_veto_matrix"]["V3"]["status"], "fail")

    def test_unknown_tier0_veto_blocks_pass_gate(self) -> None:
        envs = _sample_envelopes()
        envs[2]["arms"][0]["summary"]["tier0_checks"]["V1"] = "unknown"
        card = sc.build_scorecard(envs, now_utc=NOW)
        self.assertEqual(card["tier0_veto_matrix"]["V1"]["status"], "unknown")
        self.assertEqual(card["tier0_veto_matrix"]["V2"]["status"], "pass")
        self.assertEqual(card["internal_gate_status"], "unknown")

        envs[2]["arms"][0]["cases"][0]["tier0_vetoes"] = ["V3"]
        envs[2]["arms"][0]["summary"]["tier0_checks"]["V3"] = "fail"
        card_fail = sc.build_scorecard(envs, now_utc=NOW)
        self.assertEqual(card_fail["internal_gate_status"], "fail")

    def test_reject_conflicting_cohort_sha(self) -> None:
        envs = _sample_envelopes()
        envs[1]["run"]["cohort_id"] = envs[0]["run"]["cohort_id"]
        with self.assertRaises(sc.ScorecardError):
            sc.build_scorecard(envs, now_utc=NOW)

    def test_reject_conflicting_custody_class_same_arm(self) -> None:
        envs = _sample_envelopes()
        envs[1]["arms"][0]["custody_class"] = "hosted_cloud"
        with self.assertRaises(sc.ScorecardError):
            sc.build_scorecard(envs, now_utc=NOW)

    def test_reject_duplicate_suite(self) -> None:
        envs = _sample_envelopes()
        envs.append(copy.deepcopy(envs[0]))
        with self.assertRaises(sc.ScorecardError):
            sc.build_scorecard(envs, now_utc=NOW)

    def test_reject_corrupted_envelope_and_custody_leak(self) -> None:
        envs = _sample_envelopes()
        envs[0]["metadata"]["Set-Cookie"] = "session=secret"
        with self.assertRaises(sc.ScorecardError):
            sc.build_scorecard(envs, now_utc=NOW)

    def test_reject_unpaired_denominator(self) -> None:
        envs = _sample_envelopes()
        envs[0]["arms"][1]["cases"].pop()
        with self.assertRaises(sc.ScorecardError):
            sc.build_scorecard(envs, now_utc=NOW)

    def test_wmb_legacy_adapter_refuses_unauthorized_and_leaks(self) -> None:
        payload = {"pleb-article-md-renorm": {"pages": 4723, "all": 0.73}}
        with self.assertRaises(ec.SplitAuthorityError):
            sc.adapt_wmb_summary(payload, split="holdout", look_number=5)
        with self.assertRaises(ec.SplitAuthorityError):
            sc.adapt_wmb_summary(payload, split="vault", verifier_authorized=True, look_number=1)
        leaked = {"pleb-article-md-renorm": {"pages": 1497, "all": 0.73, "track_id": "abc12345"}}
        with self.assertRaises(sc.ScorecardError):
            sc.adapt_wmb_summary(leaked, split="dev")

    def test_adaptive_warning_and_stale_cadence(self) -> None:
        wmb_holdout = sc.adapt_wmb_summary(
            {"pleb-article-md-renorm": {"pages": 4723, "all": 0.7323}},
            split="holdout",
            verifier_authorized=True,
            look_number=21,
            recorded_at_utc="2026-10-01T00:00:00Z",
        )
        card = sc.build_scorecard([wmb_holdout], now_utc=NOW, offline_max_age_days=14.0)
        self.assertTrue(card["provenance_per_suite"][0]["stale"])
        self.assertTrue(card["cohort_freshness_ledger"][0]["adaptive_warning"])
        self.assertTrue(card["cohort_freshness_ledger"][0]["retirement_recommended"])

    def test_wmb_teds_probe_selftest_valid_envelope(self) -> None:
        report = probe.run_probe(mode="self-test")
        self.assertEqual(ec.validate_envelope(report), [])
        summary = report["arms"][0]["summary"]["metrics"]
        self.assertEqual(summary["defects_observed"], summary["expected_defects"])
        self.assertFalse(report["metadata"]["dataset_files_touched"])


if __name__ == "__main__":
    unittest.main()
