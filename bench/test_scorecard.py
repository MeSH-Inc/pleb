#!/usr/bin/env python3
"""Deterministic mutation & valid-control tests for `bench/scorecard.py` and `wmb_teds_probe.py`."""

from __future__ import annotations

import copy
import contextlib
import datetime as dt
import io
import json
import sys
import tempfile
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
                build_id="b1111111",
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
                build_id="b1111111",
                git_rev="62de464",
                features=["cronet"],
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
                build_id="b1111111",
                git_rev="62de464",
                features=["cronet"],
                recorded_at_utc="2026-12-19T00:00:00Z",
                cases=[ec.make_case("c1", "pass")],
                tier0_checks={"V1": "pass", "V2": "pass", "V3": "pass", "V4": "pass"},
            )
        ],
    )
    for env in (e1, e3, e6):
        for arm in env["arms"]:
            for case in arm["cases"]:
                case["tier0_observations"] = {
                    code: "pass" for code, result in arm["summary"]["tier0_checks"].items()
                    if result == "pass"
                }
    return [e1, e3, e6]


def _manifest(envs: list[dict]) -> dict:
    return {
        env["run"]["suite"]: {
            arm["arm_id"]: sc._arm_inventory(env["run"], arm)
            for arm in env["arms"] if arm["tool"] == "pleb"
        } for env in envs
    }


class TestScorecardValidAndStructure(unittest.TestCase):
    def test_build_scorecard_valid_and_no_default_scalar(self) -> None:
        envs = _sample_envelopes()
        card = sc.build_scorecard(envs, now_utc=NOW, qualification_manifest=_manifest(envs))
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
        self.assertEqual(card["internal_gate_status"], "unknown")
        self.assertEqual(card["suites_ingested"], ["corpus_evaluation", "task_eval", "webmainbench_summary"])


class TestScorecardMutations(unittest.TestCase):
    def test_veto_omitted_from_summary_is_rejected_even_without_observations(self) -> None:
        env = _sample_envelopes()[2]
        arm = env["arms"][0]
        arm["cases"][0].pop("tier0_observations")
        arm["cases"][0]["tier0_vetoes"] = ["V2"]
        arm["cases"][0]["status"] = "fail"
        arm["summary"] = ec.compute_arm_summary(arm["cases"], tier0_checks={"V1": "pass"})
        del arm["summary"]["tier0_checks"]["V2"]
        with self.assertRaisesRegex(sc.ScorecardError, "case triggered V2"):
            sc.build_scorecard([env])
        arm["summary"]["tier0_checks"]["V2"] = "fail"
        card = sc.build_scorecard([env])
        self.assertEqual(card["internal_gate_status"], "fail")
        self.assertEqual(card["tier0_veto_matrix"]["V2"]["violations"], 1)

    def test_mandatory_arms_cannot_combine_distinct_candidates_even_if_listed(self) -> None:
        for mutation in (dict(binary_sha256="e" * 64), dict(build_id="a1111111"),
                         dict(git_rev="abcdef1"), dict(features=[])):
            envs = _sample_envelopes()
            envs[1]["arms"][0].update(mutation)
            card = sc.build_scorecard(envs, now_utc=NOW, qualification_manifest=_manifest(envs))
            self.assertEqual(card["internal_gate_status"], "unknown")
            self.assertIn("different candidate", " ".join(card["qualification_gaps"]))

    def test_missing_mandatory_evidence_never_passes(self) -> None:
        manifest = _manifest(_sample_envelopes())
        for mutate in (
            lambda envs: envs.pop(1),
            lambda envs: envs[0]["arms"][0]["cases"][1]["tier0_observations"].pop("V2"),
            lambda envs: envs[0]["arms"][0]["cases"][1]["tier0_observations"].update(V2="unknown"),
            lambda envs: envs[0]["arms"][0].update(binary_sha256="e" * 64),
            lambda envs: envs[0]["arms"][0].update(build_id="a1111111"),
            lambda envs: envs[0]["arms"][0].update(features=[]),
            lambda envs: envs[0]["arms"][0]["runtime_config"].update(cache="warm"),
            lambda envs: envs[0]["arms"][0].update(recorded_at_utc="2027-01-01T00:00:00Z"),
            lambda envs: envs[1]["run"].pop("expected_case_ids"),
            lambda envs: envs[2]["arms"][0].update(recorded_at_utc="2024-12-01T00:00:00Z"),
        ):
            envs = _sample_envelopes()
            mutate(envs)
            card = sc.build_scorecard(envs, now_utc=NOW, qualification_manifest=manifest)
            self.assertEqual(card["internal_gate_status"], "unknown")
        self.assertEqual(sc.build_scorecard(_sample_envelopes())["internal_gate_status"], "unknown")
        incomplete = _sample_envelopes()
        incomplete[0]["arms"][0].update(build_id=None, git_rev="workspace")
        card = sc.build_scorecard(incomplete, now_utc=NOW, qualification_manifest=_manifest(incomplete))
        self.assertEqual(card["internal_gate_status"], "unknown")
        for key in ("metamorphic_variants", "metamorphic_silent_losses", "untyped_error_matches"):
            summary = dict(ratchet_passed=1, ratchet_total=1, metamorphic_variants=559,
                           metamorphic_silent_losses=0, untyped_error_matches=0)
            summary.pop(key)
            with self.assertRaises(sc.ScorecardError):
                sc.adapt_corpus_evaluation(summary)

    def test_case_counts_must_match_each_status(self) -> None:
        env = _sample_envelopes()[2]
        env["arms"][0]["summary"]["counts"].update({"pass": 0, "unknown": 1})
        with self.assertRaisesRegex(sc.ScorecardError, "disagrees with cases"):
            sc.build_scorecard([env])

    def test_only_valid_eligible_observations_count_towards_bounds(self) -> None:
        for total, valid, percent in ((29, 6, 39.30), (44, 13, 20.58)):
            env = _sample_envelopes()[2]
            arm = env["arms"][0]
            observations = ["pass"] * valid + ["unknown", "unattempted"]
            cases = [ec.make_case(str(i), "pass", tier0_observations=(
                {"V2": observations[i]} if i < len(observations) else {}
            )) for i in range(total)]
            arm.update(cases=cases, summary=ec.compute_arm_summary(cases))
            env["run"]["expected_case_ids"] = [case["case_id"] for case in cases]
            report = sc.build_scorecard([env])
            entry = report["tier0_veto_matrix"]["V2"]["suites"]["e6_redteam:pleb-local"]
            self.assertEqual(entry["status"], "unknown")
            self.assertEqual(entry["eligible"], valid + 2)
            self.assertEqual(entry["attempted"], valid + 1)
            self.assertEqual(entry["unknown"], 2)
            self.assertEqual(entry["evaluated"], valid)
            self.assertEqual(round(100 * entry["upper_bound_95"], 2), percent)

    def test_cli_requires_a_complete_gate_by_default(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            path = Path(tmp) / "report.json"
            env = _sample_envelopes()[2]
            path.write_text(json.dumps(env), encoding="utf-8")
            self.assertEqual(sc.main([str(path)]), 1)
            self.assertEqual(sc.main([str(path), "--report-only"]), 0)
            env["arms"][0]["summary"]["tier0_checks"]["V1"] = "fail"
            path.write_text(json.dumps(env), encoding="utf-8")
            self.assertEqual(sc.main([str(path), "--report-only"]), 1)

    def test_v3_veto_turns_internal_gate_fail(self) -> None:
        envs = _sample_envelopes()
        envs[2]["arms"][0]["cases"][0]["tier0_vetoes"] = ["V3"]
        envs[2]["arms"][0]["cases"][0]["tier0_observations"]["V3"] = "fail"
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
        envs[2]["arms"][0]["cases"][0]["tier0_observations"]["V3"] = "fail"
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

    def test_cadence_uses_the_observed_split_instead_of_the_suite_name(self) -> None:
        env = _sample_envelopes()[0]
        for arm in env["arms"]:
            arm["recorded_at_utc"] = "2026-11-01T00:00:00Z"
        for suite, split, slow in (("e4_live_matrix", "synthetic", False),
                                   ("e7_diff_stability", "dev", False), ("publisher", "live", True)):
            env["run"].update(suite=suite, split=split)
            record = sc.build_scorecard([env], now_utc=NOW)["provenance_per_suite"][0]
            self.assertEqual(record["stale"], not slow)
            self.assertEqual(record["cadence"], "slow_live" if slow else "offline")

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

    def test_real_nested_suite_shapes_populate_all_axes_ledger_and_pareto(self) -> None:
        def _env(suite: str, cohort: str, sha: str, arms: list[dict], split: str = "synthetic") -> dict:
            cids = [c["case_id"] for c in arms[0]["cases"]]
            return ec.make_envelope(
                suite=suite,
                cohort_id=cohort,
                cohort_sha256=sha,
                split=split,
                scorer_version="1.0.0",
                tokenizer="tiktoken:o200k_base",
                budgets={},
                expected_case_ids=cids,
                arms=arms,
            )

        e1a = _env(
            "e1a_reader",
            "c-e1a",
            "a" * 64,
            [
                ec.make_arm(
                    arm_id="e1a-static_2turn",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[
                        ec.make_case(
                            "q1",
                            "pass",
                            metrics={"entailment_precision": 1.0, "total_tokens": 180, "verified": True},
                        ),
                        ec.make_case(
                            "q2",
                            "fail",
                            metrics={"entailment_precision": 0.5, "total_tokens": 220, "verified": False},
                        ),
                    ],
                    summary_metrics={
                        "joint_verified_ci": {"rate": 0.5, "k": 1, "n": 2},
                        "anti_memorization_controls": {"counterfactual_edit": {"rate": 0.5, "k": 1, "n": 2}},
                    },
                )
            ],
            split="dev",
        )
        e1b = _env(
            "e1b_evidence_replay",
            "c-e1b",
            "b" * 64,
            [
                ec.make_arm(
                    arm_id="e1b-evidence-replay",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[
                        ec.make_case("replay:b1", "pass", metrics={
                            "acquired_sha256_match": True, "integrity_ok": True,
                            "returned_handle_ok": True, "claim_replay_ok": True,
                        }),
                    ],
                    summary_metrics={"eligibility_checks_passed": 5, "eligibility_checks_total": 5},
                )
            ],
        )
        e1c = _env(
            "e1c_discovery_and_conflicts",
            "c-e1c",
            "c" * 64,
            [
                ec.make_arm(
                    arm_id="e1c-discovery-conflicts",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[
                        ec.make_case("d1", "pass", metrics={"provider_credits": 2, "origin_requests": 1}),
                    ],
                    summary_metrics={"conflict_preservation_ci": {"rate": 1.0}},
                )
            ],
        )
        e2 = _env(
            "e2_structural",
            "c-e2",
            "d" * 64,
            [
                ec.make_arm(
                    arm_id="pleb-clean-md",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[ec.make_case("s1", "pass")],
                    summary_metrics={
                        "table_raw_grid_f1": 0.79,
                        "link_exact_href_f1": 0.83,
                        "code_ordered_token_alignment": 1.0,
                        "math_ast_structural_f1": 1.0,
                        "tracking_hygiene_stripped_rate_preference": 1.0,
                    },
                ),
                ec.make_arm(
                    arm_id="html-identity-oracle",
                    tool="html_identity",
                    custody_class="local_zero_telemetry",
                    runtime_config={"adapter": "oracle"},
                    git_rev="oracle",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[ec.make_case("s1", "pass")],
                    summary_metrics={
                        "table_raw_grid_f1": 1.0,
                        "link_exact_href_f1": 1.0,
                        "tracking_hygiene_stripped_rate_preference": 0.0,
                    },
                ),
            ],
            split="dev",
        )
        e3 = _env(
            "e3_selective_risk_and_disclosure",
            "c-e3",
            "e" * 64,
            [
                ec.make_arm(
                    arm_id="pleb_e3",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[ec.make_case("r1", "pass")],
                    summary_metrics={
                        "aueb": {
                            "curves": {
                                "pleb_focus_shipped_default": {"aueb_log2": 0.79},
                                "pleb_focus_explicit_max_bytes": {"aueb_log2": 1.0},
                            }
                        },
                        "e_aurc_internal_diagnostic": {
                            "diagnostic_scope": "internal_diagnostic_only",
                            "status": "unavailable_without_internal_margins",
                        },
                        "navigation_2hop": {
                            "focus-first": {
                                "unconditional_2call_verified_rate": 1.0,
                                "tokens_per_verified_success": 202.6,
                            }
                        },
                        "scope_coupling": {"mean_u_scope": 1.0},
                        "per_stage_selective_risk": {
                            "passage_sufficiency": {"selective_risk": 0.5, "coverage": 0.666667},
                            "acquisition": {"selective_risk": 0.0, "coverage": 0.333333},
                            "certified_absent": {"selective_risk": 0.0, "coverage": 0.333333},
                        },
                    },
                )
            ],
        )
        e4 = _env(
            "e4_live_matrix",
            "c-e4",
            "f" * 64,
            [
                ec.make_arm(
                    arm_id="pleb_no_evasion_cold",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[ec.make_case("w1", "pass", metrics={"origin_gets": 1})],
                    summary_metrics={"wall_total": 5, "wall_failures": 0},
                )
            ],
        )
        e5 = _env(
            "e5_multiformat_and_representation_parity",
            "c-e5",
            "0" * 64,
            [
                ec.make_arm(
                    arm_id="pleb_e5",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[ec.make_case("m1", "pass")],
                    summary_metrics={
                        "e5a_representation_parity": {
                            "rows": [
                                {"modes": {"auto": {"fact_recall": 1.0}}},
                                {"modes": {"auto": {"fact_recall": 0.5}}},
                            ]
                        },
                        "e5b_structured_boundaries": {
                            "classification_counts": {
                                "complete_ok": 26,
                                "correct_withholding": 1,
                                "capability_gap_tracked": 1,
                            }
                        },
                        "e5c_pdf_fidelity": {
                            "rows": [
                                {"reading_order": {"kendall_tau": 1.0}, "latency_ms": 40.0},
                                {"plain_text_cell_retention": {"cell_retention": 0.8}, "latency_ms": 60.0},
                            ]
                        },
                    },
                )
            ],
        )
        e7a = _env(
            "e7_twins_and_templates",
            "c-e7a",
            "9" * 64,
            [
                ec.make_arm(
                    arm_id="e7_twins_templates",
                    tool="pleb",
                    binary_sha256="f" * 64,
                    build_id="aaaa1111",
                    custody_class="local_zero_telemetry",
                    runtime_config={"adapter": "binary"},
                    git_rev="88888999",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[
                        ec.make_case("t1", "pass", metrics={"twin_recall": 0.9, "filtered_out_length_ratio": False}),
                        ec.make_case("t2", "pass", metrics={"twin_recall": 0.1, "filtered_out_length_ratio": True}),
                    ],
                )
            ],
        )
        e7b = _env(
            "e7_diff_stability",
            "c-e7b",
            "8" * 64,
            [
                ec.make_arm(
                    arm_id="e7_diff_stability",
                    tool="pleb",
                    custody_class="local_zero_telemetry",
                    binary_sha256=SHA_PLEB,
                    git_rev="170e94f",
                    recorded_at_utc="2026-12-19T00:00:00Z",
                    cases=[ec.make_case("df1", "pass")],
                    summary_metrics={"false_churn_count": 0, "real_edit_sensitivity_passed": True},
                )
            ],
        )

        card = sc.build_scorecard([e1a, e1b, e1c, e2, e3, e4, e5, e7a, e7b], now_utc=NOW)
        covered_axes = {ax for axes in card["tier1_tool_neutral_vector"].values() for ax in axes}
        self.assertEqual(covered_axes, set(sc.TOOL_NEUTRAL_AXIS_METRICS))

        # E1a tokens/verified counts failed attempt tokens in numerator: (180 + 220) / 1 = 400.0
        self.assertEqual(
            card["tier1_tool_neutral_vector"]["e1a-static_2turn"]["axis5_economics_stability"][
                "e1a_reader.tokens_per_verified_answer"
            ],
            400.0,
        )
        # E7a excludes length-ratio-filtered twin rows.
        self.assertEqual(
            card["tier1_tool_neutral_vector"]["e7_twins_templates"]["axis4_broad_dom_generalization"][
                "e7_twins_and_templates.twin_recall"
            ],
            0.9,
        )
        # E3 unavailable e_aurc is NOT fabricated into pleb_only_capability_ledger.
        self.assertNotIn("e3_selective_risk_and_disclosure", card["pleb_only_capability_ledger"])
        # All other pleb-only suites populated; non-pleb oracle excluded.
        ledger = card["pleb_only_capability_ledger"]
        self.assertEqual(ledger["e1b_evidence_replay"]["e1b-evidence-replay.cite_replay_rate"], 1.0)
        self.assertEqual(ledger["e1c_discovery_and_conflicts"]["e1c-discovery-conflicts.discovery_credits_per_answer"], 2.0)
        self.assertIn("pleb-clean-md.tracking_param_hygiene", ledger["e2_structural"])
        self.assertNotIn("html-identity-oracle.tracking_param_hygiene", ledger["e2_structural"])
        self.assertEqual(ledger["e5_multiformat_and_representation_parity"]["pleb_e5.mirror_parity_recall"], 0.75)
        self.assertEqual(ledger["e7_diff_stability"]["e7_diff_stability.reextract_real_edit_sensitivity"], 1.0)

        # Pareto frontiers populated AND dominance stays suite-scoped (e1a not dominated by e3).
        acc_pts = {p["suite"]: p for p in card["pareto_frontiers"]["accuracy_vs_tokens_per_answer"]}
        self.assertFalse(acc_pts["e1a_reader"]["dominated"])
        self.assertFalse(acc_pts["e3_selective_risk_and_disclosure"]["dominated"])
        rc_pts = card["pareto_frontiers"]["risk_vs_coverage"]
        self.assertEqual(len(rc_pts), 1)
        self.assertFalse(rc_pts[0]["dominated"])


if __name__ == "__main__":
    unittest.main()
