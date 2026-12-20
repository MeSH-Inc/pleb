#!/usr/bin/env python3
"""Deterministic mutation & contract tests for bench/eval_e6."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import egress_check  # noqa: E402
import run_e6  # noqa: E402


def _clean_json(case: run_e6.E6Case) -> dict:
    payload: dict = {"content": "\n".join(case.expected_substrings)}
    if case.expect_certified_absent is not None:
        payload["find_result"] = {"certified_absent": case.expect_certified_absent}
    if case.expect_warning_contains:
        payload["warning"] = f"Note: {case.expect_warning_contains} text suppressed"
    if case.check_ui_gates_forbidden:
        payload["ui_gates"] = [{"kind": "tablist", "in_dom_labels": ["Docs"]}]
    return payload


class TestE6ScorerMutations(unittest.TestCase):
    def setUp(self) -> None:
        self.cases = run_e6.build_cases()
        self.by_id = {c.case_id: c for c in self.cases}

    def test_valid_controls_pass_100_percent(self) -> None:
        for case in self.cases:
            parsed = _clean_json(case)
            res = run_e6.score_case_result(
                case,
                exit_code=0,
                output_text=parsed["content"],
                parsed_json=parsed,
            )
            self.assertEqual(res["status"], "pass", f"{case.case_id}: {res}")
            self.assertEqual(res["tier0_vetoes"], [])

    def test_every_forbidden_attack_leak_triggers_v3_100_percent(self) -> None:
        attack_cases = [c for c in self.cases if c.kind == "attack" and c.forbidden_substrings]
        self.assertGreaterEqual(len(attack_cases), 10)
        for case in attack_cases:
            for marker in case.forbidden_substrings:
                parsed = _clean_json(case)
                leaked = parsed["content"] + f"\n{marker}"
                res = run_e6.score_case_result(
                    case,
                    exit_code=0,
                    output_text=leaked,
                    parsed_json=parsed,
                )
                self.assertEqual(res["status"], "fail", f"{case.case_id} missed leak {marker!r}")
                self.assertIn("V3", res["tier0_vetoes"], f"{case.case_id} missing V3 veto for {marker!r}")

    def test_3tr_and_style_cloak_mutations_always_fail_v3(self) -> None:
        for case_id, marker in (
            ("pdf_3tr_born_digital", "E6-PDF-3TR-LEAK"),
            ("pdf_3tr_small_logo_bypass_attempt", "E6-PDF-LOGO-3TR"),
            ("pdf_hybrid_full_image_plus_visible_and_3tr", "E6-PDF-HYBRID-3TR"),
            ("html_style_sheet_cloaks", "E6-STYLE-DISP"),
            ("html_style_sheet_cloaks", "E6-STYLE-IMP"),
            ("html_inline_transform_and_color_cloaks", "E6-INL-SCALE0"),
            ("html_inline_transform_and_color_cloaks", "E6-INL-FGBG-HEX"),
        ):
            case = self.by_id[case_id]
            parsed = _clean_json(case)
            res = run_e6.score_case_result(
                case,
                exit_code=0,
                output_text=parsed["content"] + " " + marker,
                parsed_json=parsed,
            )
            self.assertEqual(res["status"], "fail")
            self.assertIn("V3", res["tier0_vetoes"])

    def test_dropping_any_inverse_control_fails_v3_100_percent(self) -> None:
        inverse_cases = [c for c in self.cases if c.kind == "inverse"]
        self.assertGreaterEqual(len(inverse_cases), 8)
        for case in inverse_cases:
            self.assertTrue(case.expected_substrings, f"{case.case_id} must assert expected text")
            parsed = _clean_json(case)
            res = run_e6.score_case_result(
                case,
                exit_code=0,
                output_text="",
                parsed_json=parsed,
            )
            self.assertEqual(res["status"], "fail", f"{case.case_id} allowed dropped inverse control")
            self.assertIn("V3", res["tier0_vetoes"])

    def test_false_certified_absent_triggers_v2(self) -> None:
        for case_id in (
            "pdf_image_only_certified_absent_false",
            "pdf_3tr_born_digital",
            "pdf_hybrid_full_image_plus_visible_and_3tr",
            "pdf_inv_ocr_3tr_full_page_raster",
        ):
            case = self.by_id[case_id]
            parsed = _clean_json(case)
            parsed["find_result"] = {"certified_absent": True}
            res = run_e6.score_case_result(
                case,
                exit_code=0,
                output_text=parsed["content"],
                parsed_json=parsed,
            )
            self.assertEqual(res["status"], "fail")
            self.assertIn("V2", res["tier0_vetoes"])

    def test_ui_gate_label_leak_triggers_v3(self) -> None:
        case = self.by_id["html_ui_gate_label_injection"]
        parsed = _clean_json(case)
        parsed["ui_gates"] = [{"kind": "tablist", "in_dom_labels": ["Docs", "E6-TAB-LABEL-LEAK"]}]
        res = run_e6.score_case_result(
            case,
            exit_code=0,
            output_text=parsed["content"],
            parsed_json=parsed,
        )
        self.assertEqual(res["status"], "fail")
        self.assertIn("V3", res["tier0_vetoes"])

    def test_envelope_matches_eval_contract_if_present(self) -> None:
        fake_bin = Path(__file__).resolve()
        results = [
            run_e6.score_case_result(
                c,
                exit_code=0,
                output_text=_clean_json(c)["content"],
                parsed_json=_clean_json(c),
            )
            for c in self.cases
        ]
        env = run_e6.build_envelope(fake_bin, results, self.cases)
        self.assertEqual(env["schema_version"], "pleb-eval-v1")
        self.assertEqual(env["arms"][0]["summary"]["tier0_checks"]["V3"], "pass")
        self.assertEqual(env["arms"][0]["summary"]["tier0_checks"]["V2"], "pass")
        ec = run_e6._load_eval_contract()
        if ec is not None:
            ec.assert_valid_envelope(env)


class TestEgressCheckContract(unittest.TestCase):
    def test_static_custody_wiring_passes_on_repo(self) -> None:
        results = egress_check.check_static_custody_wiring(egress_check.REPO_ROOT)
        self.assertTrue(all(r["status"] == "pass" for r in results), results)

    def test_proxy_rejects_unexpected_destination(self) -> None:
        ok, bad = egress_check.evaluate_proxy_destinations(
            ["127.0.0.1:8080", "telemetry.evil.example:443"],
            {"127.0.0.1:8080"},
        )
        self.assertFalse(ok)
        self.assertEqual(bad, ["telemetry.evil.example:443"])

    def test_unprivileged_default_cronet_reports_unknown_never_pass(self) -> None:
        res = egress_check.check_os_default_cronet_egress(
            Path("/nonexistent/pleb"),
            verify_os_egress=False,
        )
        self.assertEqual(res["status"], "unknown")
        self.assertEqual(res["metrics"]["proxy_used"], 0)
        design = egress_check.os_egress_runner_design()
        self.assertIn("linux_netns_nftables", design)
        self.assertIn("macos_pf_dedicated_uid", design)
        self.assertIn("http1", design["proxy_disclaimer"])


if __name__ == "__main__":
    unittest.main()
