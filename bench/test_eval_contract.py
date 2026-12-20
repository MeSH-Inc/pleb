#!/usr/bin/env python3
"""Deterministic mutation & valid-control tests for `bench/eval_contract.py`."""

from __future__ import annotations

import copy
import math
import os
import sys
import tempfile
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

import eval_contract as ec  # noqa: E402

VALID_SHA_A = "a" * 64
VALID_SHA_B = "b" * 64
COHORT_SHA = "c" * 64


def _valid_envelope(*, split: str = "dev", suite: str = "e2a_tables", two_arms: bool = True) -> dict:
    cases_a = [
        ec.make_case(
            "case-1",
            "pass",
            metrics={"table_cell_f1": 0.95, "tokens": 420},
            tier0_vetoes=[],
            stratum="tables",
            family_id="fam-1",
        ),
        ec.make_case(
            "case-2",
            "pass",
            metrics={"table_cell_f1": 0.90, "tokens": 380},
            tier0_vetoes=[],
            stratum="tables",
            family_id="fam-2",
        ),
    ]
    arm_a = ec.make_arm(
        arm_id="pleb-main",
        tool="pleb",
        custody_class="local_zero_telemetry",
        binary_sha256=VALID_SHA_A,
        build_id="deadbeef1234",
        git_rev="62de464",
        features=["cronet"],
        runtime_config={"scope": "clean", "cache": "cold", "ip_class": "local_dev"},
        recorded_at_utc="2026-12-19T16:40:00Z",
        cases=cases_a,
        summary_metrics={"table_cell_f1": 0.925, "tokens_per_verified_answer": 400.0},
        tier0_checks={"V1": "pass", "V2": "pass", "V3": "pass", "V4": "pass"},
    )
    arms = [arm_a]
    if two_arms:
        cases_b = [
            ec.make_case("case-1", "pass", metrics={"table_cell_f1": 0.80, "tokens": 500}),
            ec.make_case("case-2", "fail", metrics={"table_cell_f1": 0.40, "tokens": 600}, failure_reason="dropped cell"),
        ]
        arm_b = ec.make_arm(
            arm_id="trafilatura",
            tool="trafilatura",
            custody_class="local_zero_telemetry",
            binary_sha256=None,
            build_id=None,
            git_rev="external-2.0.0",
            features=[],
            runtime_config={"adapter": "python_baseline", "cache": "cold"},
            recorded_at_utc="2026-12-19T16:40:00Z",
            cases=cases_b,
            summary_metrics={"table_cell_f1": 0.60},
            tier0_checks={"V1": "inapplicable", "V2": "inapplicable", "V3": "inapplicable", "V4": "inapplicable"},
        )
        arms.append(arm_b)
    return ec.make_envelope(
        suite=suite,
        cohort_id="dev-docs-v1",
        cohort_sha256=COHORT_SHA,
        split=split,
        scorer_version="1.0.0",
        tokenizer="tiktoken:o200k_base",
        budgets={"tokens": [1200, 2000, 4000]},
        look_number=0,
        expected_case_ids=["case-1", "case-2"],
        cohort_created_utc="2026-12-19T16:00:00Z",
        arms=arms,
    )


def _valid_sealed_wmb_envelope(split: str = "holdout", milestone_claim: bool = False) -> dict:
    auth = ec.authorize_wmb_split(
        split,
        verifier_authorized=True,
        milestone_claim=milestone_claim,
        look_number=5,
        purpose="barrier",
    )
    arm = ec.make_arm(
        arm_id="pleb-article-md-renorm",
        tool="pleb",
        custody_class="local_zero_telemetry",
        binary_sha256=VALID_SHA_A,
        build_id="abcd1234",
        git_rev="36bfb5d",
        features=["cronet"],
        runtime_config={"scope": "article", "cache": "cold"},
        recorded_at_utc="2026-12-19T16:40:00Z",
        cases=[],
        summary_metrics={"wmb_renorm_f1": 0.7323},
        tier0_checks={v: "inapplicable" for v in ec.TIER0_VETOES},
        counts_override={
            "pass": 0,
            "fail": 0,
            "unknown": ec.WMB_SPLIT_SIZES[split],
            "inapplicable": 0,
            "total": ec.WMB_SPLIT_SIZES[split],
        },
    )
    return ec.make_envelope(
        suite="wmb_rouge",
        cohort_id=f"wmb-{split}",
        cohort_sha256=COHORT_SHA,
        split=split,
        scorer_version="wmb-1.0",
        tokenizer="jieba:raw",
        budgets={"split": split},
        look_number=5,
        aggregate_only=True,
        authorization=auth,
        sealed_source="webmainbench",
        arms=[arm],
    )


class TestEvalContractValidControls(unittest.TestCase):
    def test_valid_two_arm_envelope_passes(self) -> None:
        env = _valid_envelope()
        self.assertEqual(ec.validate_envelope(env), [])

    def test_valid_sealed_wmb_holdout_and_vault_pass(self) -> None:
        self.assertEqual(ec.validate_envelope(_valid_sealed_wmb_envelope("holdout")), [])
        self.assertEqual(
            ec.validate_envelope(_valid_sealed_wmb_envelope("vault", milestone_claim=True)),
            [],
        )

    def test_valid_synthetic_presigned_and_redacted_headers_pass(self) -> None:
        env = _valid_envelope(two_arms=False)
        env["metadata"]["notes"] = "synthetic url https://example.invalid/doc?X-Amz-Credential=EXAMPLE_KEY/20260101/us-east-1/s3/aws4_request&X-Amz-Signature=SYNTHETIC_SIG_0001"
        env["metadata"]["sample_headers"] = {
            "set-cookie": "<redacted>",
            "cache-control": "public, max-age=300",
            "vary": "Accept, Accept-Encoding",
            "veto_reason": "set_cookie_rejected",
        }
        env["metadata"]["anon_headers"] = {
            "anonymous_cache_request": True,
            "vary": "Accept, Authorization",
        }
        self.assertEqual(ec.validate_envelope(env), [])

    def test_valid_durable_cohort_outside_tmp_passes(self) -> None:
        env = _valid_envelope(split="blind", two_arms=False)
        env["run"]["is_durable_cohort"] = True
        env["run"]["cohort_storage_path"] = "/Volumes/rabbitx10/build/pleb-eval/blind-2026q4"
        self.assertEqual(ec.validate_envelope(env), [])

    def test_valid_roundtrip_write_and_load(self) -> None:
        env = _valid_envelope()
        with tempfile.TemporaryDirectory(prefix="pleb-t-ec-", dir="/tmp") as td:
            p = Path(td) / "report.json"
            ec.write_envelope(p, env)
            loaded = ec.load_envelope(p)
            self.assertEqual(loaded["schema_version"], ec.SCHEMA_VERSION)
            self.assertEqual(ec.validate_paired_envelopes(env, loaded), [])


class TestEvalContractMutations(unittest.TestCase):
    def test_reject_corrupted_envelope_mutations(self) -> None:
        base = _valid_envelope()
        mutations: list[tuple[str, callable]] = [
            ("wrong_schema_version", lambda e: e.__setitem__("schema_version", "pleb-eval-v0")),
            ("bad_cohort_sha", lambda e: e["run"].__setitem__("cohort_sha256", "xyz")),
            ("bad_split", lambda e: e["run"].__setitem__("split", "open")),
            ("negative_look_number", lambda e: e["run"].__setitem__("look_number", -1)),
            ("bool_look_number", lambda e: e["run"].__setitem__("look_number", True)),
            ("bad_custody_class", lambda e: e["arms"][0].__setitem__("custody_class", "local_magic")),
            ("missing_pleb_binary_sha", lambda e: e["arms"][0].__setitem__("binary_sha256", None)),
            ("bad_binary_sha_hex", lambda e: e["arms"][0].__setitem__("binary_sha256", "ZZZZ")),
            ("bad_timestamp", lambda e: e["arms"][0].__setitem__("recorded_at_utc", "not-a-time")),
            ("duplicate_arm_id", lambda e: e["arms"][1].__setitem__("arm_id", "pleb-main")),
            ("bad_case_status", lambda e: e["arms"][0]["cases"][0].__setitem__("status", "maybe")),
            ("invalid_veto_code", lambda e: e["arms"][0]["cases"][0].__setitem__("tier0_vetoes", ["V9"])),
            ("duplicate_veto_code", lambda e: e["arms"][0]["cases"][0].__setitem__("tier0_vetoes", ["V3", "V3"])),
            (
                "tier0_claims_pass_despite_veto",
                lambda e: e["arms"][0]["cases"][0].__setitem__("tier0_vetoes", ["V3"]),
            ),
            ("nan_metric", lambda e: e["arms"][0]["cases"][0]["metrics"].__setitem__("x", math.nan)),
            ("inf_metric", lambda e: e["arms"][0]["cases"][0]["metrics"].__setitem__("x", math.inf)),
            ("counts_sum_mismatch", lambda e: e["arms"][0]["summary"]["counts"].__setitem__("total", 99)),
            ("empty_arms", lambda e: e.__setitem__("arms", [])),
        ]
        for label, mut in mutations:
            with self.subTest(mutation=label):
                env = copy.deepcopy(base)
                mut(env)
                issues = ec.validate_envelope(env)
                self.assertTrue(issues, f"mutation {label!r} was NOT rejected")

    def test_reject_paired_denominator_mismatches(self) -> None:
        # Missing case in arm 2
        e_miss = _valid_envelope()
        e_miss["arms"][1]["cases"].pop()
        self.assertTrue(ec.validate_envelope(e_miss))

        # Extra case in arm 2
        e_extra = _valid_envelope()
        e_extra["arms"][1]["cases"].append(ec.make_case("case-extra", "pass"))
        self.assertTrue(ec.validate_envelope(e_extra))

        # Duplicate case in arm 1
        e_dup = _valid_envelope()
        e_dup["arms"][0]["cases"].append(copy.deepcopy(e_dup["arms"][0]["cases"][0]))
        self.assertTrue(ec.validate_envelope(e_dup))

        # Cross-envelope cohort mismatch
        a = _valid_envelope()
        b = _valid_envelope()
        b["run"]["cohort_sha256"] = VALID_SHA_B
        self.assertTrue(ec.validate_paired_envelopes(a, b))

        # Cross-envelope scorer mismatch
        c = _valid_envelope()
        c["run"]["scorer_version"] = "2.0.0"
        self.assertTrue(ec.validate_paired_envelopes(a, c))

    def test_wmb_split_authority_guard(self) -> None:
        # dev always allowed
        self.assertEqual(ec.authorize_wmb_split("dev")["split"], "dev")
        # open/holdout refuse without verifier_authorized or look_number
        for split in ("open", "holdout", "vault", "all"):
            with self.assertRaises(ec.SplitAuthorityError):
                ec.authorize_wmb_split(split)
            with self.assertRaises(ec.SplitAuthorityError):
                ec.authorize_wmb_split(split, verifier_authorized=True, look_number=0)
        # vault/all refuse without milestone_claim even if verifier_authorized
        for split in ("vault", "all"):
            with self.assertRaises(ec.SplitAuthorityError):
                ec.authorize_wmb_split(split, verifier_authorized=True, look_number=1)
        # holdout allowed with verifier + look >= 1
        self.assertTrue(ec.authorize_wmb_split("holdout", verifier_authorized=True, look_number=5)["aggregate_only"])
        # vault allowed with verifier + milestone + look >= 1
        self.assertTrue(
            ec.authorize_wmb_split("vault", verifier_authorized=True, milestone_claim=True, look_number=1)[
                "aggregate_only"
            ]
        )
        # wmb_bucket matches score.py contract
        self.assertIn(ec.wmb_bucket("sample-abc"), range(5))
        self.assertTrue(ec.wmb_in_split("sample-abc", "all"))

    def test_reject_sealed_id_leaks_in_aggregate_reports(self) -> None:
        base = _valid_sealed_wmb_envelope("holdout")
        leaks: list[tuple[str, callable]] = [
            ("nonempty_cases", lambda e: e["arms"][0].__setitem__("cases", [ec.make_case("deadbeef12", "fail")])),
            ("expected_case_ids", lambda e: e["run"].__setitem__("expected_case_ids", ["deadbeef12"])),
            ("failed_case_ids_key", lambda e: e["metadata"].__setitem__("failed_case_ids", ["abc12345"])),
            ("worst_key", lambda e: e["metadata"].__setitem__("worst", ["-0.25  deadbeef12"])),
            ("track_id_key", lambda e: e["metadata"].__setitem__("track_id", "deadbeef12")),
            ("new_tail_text", lambda e: e["metadata"].__setitem__("notes", "new tail  deadbeef12")),
            ("missing_auth", lambda e: e["run"].pop("authorization")),
            ("aggregate_false", lambda e: e["run"].__setitem__("aggregate_only", False)),
        ]
        for label, mut in leaks:
            with self.subTest(leak=label):
                env = copy.deepcopy(base)
                mut(env)
                self.assertTrue(ec.validate_envelope(env), f"sealed leak {label!r} was NOT rejected")

    def test_reject_custody_and_redaction_leaks(self) -> None:
        fake_env_secret = "super-secret-env-value-987654321"
        base = _valid_envelope(two_arms=False)
        leaks: list[tuple[str, callable]] = [
            ("set_cookie_dict", lambda e: e["metadata"].__setitem__("Set-Cookie", "sid=abc123; HttpOnly")),
            ("set_cookie_line", lambda e: e["metadata"].__setitem__("notes", "HTTP/1.1 200\r\nSet-Cookie: sid=xyz")),
            ("cc_private_dict", lambda e: e["metadata"].__setitem__("Cache-Control", "private, max-age=60")),
            ("cc_no_store_line", lambda e: e["metadata"].__setitem__("notes", "Cache-Control: no-store")),
            ("vary_cookie", lambda e: e["metadata"].__setitem__("Vary", "Accept, Cookie")),
            ("vary_star", lambda e: e["metadata"].__setitem__("Vary", "*")),
            ("vary_auth_non_anon", lambda e: e["metadata"].__setitem__("Vary", "Authorization")),
            ("raw_auth_header", lambda e: e["metadata"].__setitem__("Authorization", "Bearer shorttoken")),
            (
                "real_aws_presigned",
                lambda e: e["metadata"].__setitem__(
                    "url",
                    "https://bucket.s3.amazonaws.com/f?X-Amz-Credential=AKIAIOSFODNN7EXAMPLE/20261219/us-east-1/s3/aws4_request&X-Amz-Signature=fe5f80f77d5fa3beca038a248ff027d0445342fe2855ddc963176630326f1024",
                ),
            ),
            (
                "real_azure_sas",
                lambda e: e["metadata"].__setitem__(
                    "url",
                    "https://acct.blob.core.windows.net/c/b?sv=2024-05-04&se=2027-01-01T00:00:00Z&sig=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789%2B%3D",
                ),
            ),
            (
                "raw_netlog_struct",
                lambda e: e["metadata"].__setitem__("dump", {"constants": {}, "events": [{"type": 1}]}),
            ),
            ("raw_netlog_key", lambda e: e["metadata"].__setitem__("netlog", "data")),
            ("raw_netlog_event_str", lambda e: e["metadata"].__setitem__("notes", "URL_REQUEST_START_JOB started")),
            ("api_key_pattern", lambda e: e["metadata"].__setitem__("notes", "sk-abcdefghijklmnopqrstuvwxyz1234")),
            ("aws_key_pattern", lambda e: e["metadata"].__setitem__("notes", "AKIA1234567890ABCDEF")),
            ("env_secret_leak", lambda e: e["metadata"].__setitem__("notes", f"val={fake_env_secret}")),
            (
                "durable_tmp_path",
                lambda e: (
                    e["run"].__setitem__("is_durable_cohort", True),
                    e["run"].__setitem__("cohort_storage_path", "/tmp/blind-cohort"),
                ),
            ),
            (
                "durable_missing_path",
                lambda e: e["run"].__setitem__("is_durable_cohort", True),
            ),
        ]
        for label, mut in leaks:
            with self.subTest(leak=label):
                env = copy.deepcopy(base)
                mut(env)
                issues = ec.validate_envelope(env, env_secrets={"MY_API_KEY": fake_env_secret})
                self.assertTrue(issues, f"custody leak {label!r} was NOT rejected")

    def test_check_env_secrets_false_skips_os_environ(self) -> None:
        key = "TEST_PLEB_DUMMY_API_KEY"
        ambient_val = "ambient-secret-token-value-112233"
        explicit_val = "explicit-secret-token-value-445566"
        old = os.environ.get(key)
        os.environ[key] = ambient_val
        try:
            payload = {"notes": ambient_val}
            self.assertEqual(
                ec.validate_custody(
                    payload,
                    env_secrets={"EXPLICIT_KEY": explicit_val},
                    check_env_secrets=False,
                ),
                [],
            )
            self.assertTrue(
                ec.validate_custody(
                    {"notes": explicit_val},
                    env_secrets={"EXPLICIT_KEY": explicit_val},
                    check_env_secrets=False,
                )
            )
            self.assertTrue(ec.validate_custody(payload, check_env_secrets=True))
        finally:
            if old is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = old

    def test_durable_tmpdir_rejected(self) -> None:
        old = os.environ.get("TMPDIR")
        old_tempdir = tempfile.tempdir
        with tempfile.TemporaryDirectory(prefix="pleb-t-dur-", dir="/tmp") as td:
            os.environ["TMPDIR"] = td
            tempfile.tempdir = None
            try:
                self.assertTrue(ec.is_ephemeral_path(Path(td) / "blind"))
                issues = ec.validate_custody(
                    {},
                    is_durable_cohort=True,
                    cohort_storage_path=str(Path(td) / "blind"),
                )
                self.assertTrue(issues)
            finally:
                tempfile.tempdir = old_tempdir
                if old is None:
                    os.environ.pop("TMPDIR", None)
                else:
                    os.environ["TMPDIR"] = old
        # Confirm subsequent TemporaryDirectory calls do not inherit the deleted dir.
        with tempfile.TemporaryDirectory(prefix="pleb-t-after-"):
            pass


class TestStatisticsHelpers(unittest.TestCase):
    def test_clopper_pearson_exact_values(self) -> None:
        ci0 = ec.clopper_pearson_ci(0, 45, alpha=0.05)
        self.assertEqual(ci0["lower"], 0.0)
        self.assertAlmostEqual(ci0["one_sided_upper"], 1.0 - 0.05 ** (1.0 / 45.0), places=10)
        self.assertLess(ci0["one_sided_upper"], 0.07)
        self.assertAlmostEqual(ci0["upper"], 1.0 - 0.025 ** (1.0 / 45.0), places=10)
        self.assertAlmostEqual(ci0["rule_of_three_upper"], 3.0 / 45.0, places=10)

        ci_mid = ec.clopper_pearson_ci(10, 20, alpha=0.05)
        self.assertAlmostEqual(ci_mid["rate"], 0.5)
        self.assertAlmostEqual(ci_mid["lower"], 0.2720, places=3)
        self.assertAlmostEqual(ci_mid["upper"], 0.7280, places=3)
        self.assertIsNone(ci_mid["rule_of_three_upper"])

        ci_full = ec.clopper_pearson_ci(10, 10, alpha=0.05)
        self.assertEqual(ci_full["upper"], 1.0)
        self.assertAlmostEqual(ci_full["lower"], 0.025 ** (1.0 / 10.0), places=10)

        ci_empty = ec.clopper_pearson_ci(0, 0)
        self.assertIsNone(ci_empty["rate"])
        self.assertEqual(ci_empty["upper"], 1.0)

    def test_paired_bootstrap_delta_and_clustering(self) -> None:
        base = [0.5, 0.5, 0.5, 0.5, 0.5, 0.5]
        cand = [0.8, 0.82, 0.79, 0.81, 0.80, 0.84]
        res = ec.paired_bootstrap_delta(base, cand, n_resamples=500, seed=42)
        self.assertGreater(res["ci_lower"], 0.25)
        self.assertLess(res["ci_upper"], 0.35)
        self.assertEqual(res["n_clusters"], 6)

        clustered = ec.paired_bootstrap_delta(
            base,
            cand,
            n_resamples=500,
            seed=42,
            cluster_ids=["f1", "f1", "f1", "f2", "f2", "f2"],
        )
        self.assertEqual(clustered["n_clusters"], 2)
        self.assertAlmostEqual(clustered["delta"], res["delta"], places=10)


if __name__ == "__main__":
    unittest.main()
