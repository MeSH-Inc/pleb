#!/usr/bin/env python3
"""Deterministic mutation & contract tests for bench/eval_e6."""

from __future__ import annotations

import sys
import hashlib
import unittest
from unittest.mock import patch
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import egress_check  # noqa: E402
import run_e6  # noqa: E402


def _clean_json(case: run_e6.E6Case) -> dict:
    digest = hashlib.sha256(case.payload).hexdigest()
    payload: dict = {"content": "\n".join(case.expected_substrings), "acquired_sha256": digest}
    if case.expect_certified_absent is not None:
        payload["find_result"] = {"certified_absent": case.expect_certified_absent,
                                  "digest": digest, "checked_scope": "clean", "total_matches": 0, "complete": False}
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
        run_e6.ec.assert_valid_envelope(env)
        measured = run_e6.ec.veto_counts(env["arms"][0]["cases"], "V2")
        self.assertEqual(measured["evaluated"], 6)
        self.assertEqual(env["arms"][0]["features"], [])

    def test_missing_find_or_binary_result_cannot_pass(self) -> None:
        case = self.by_id["pdf_image_only_certified_absent_false"]
        for payload in (None, {}, _clean_json(case) | {"find_result": None}):
            row = run_e6.score_case_result(case, exit_code=0, output_text="", parsed_json=payload)
            self.assertEqual(row["status"], "fail")
            self.assertEqual(row["tier0_observations"]["V2"], "unknown")


class TestEgressCheckContract(unittest.TestCase):
    def test_os_proof_is_specific_to_actual_backend_and_measured_binary(self) -> None:
        build = dict(binary_sha256="a" * 64, build_id="b" * 16, features=["cronet"])
        observed = dict(binary_sha256="a" * 64, strategy="cronet", origin_gets=1,
                        acquisition_matches=True, exit_code=0, control_drops=4)
        check = egress_check._grade_cronet
        self.assertEqual(check(build, observed, (5, 0))["status"], "pass")
        self.assertEqual(check(build, observed, (5, 1))["tier0_vetoes"], ["V1"])
        for broken in ({"strategy": "http1"}, {"strategy": None}, {"origin_gets": 0},
                       {"origin_gets": True}, {"exit_code": False},
                       {"binary_sha256": "c" * 64}, {"acquisition_matches": False},
                       {"control_drops": None}, {"control_drops": 3}, {"control_drops": 4.0}):
            self.assertEqual(check(build, observed | broken, (5, 0))["status"], "unknown")
        for broken in ({"build_id": None}, {"features": []}, {"features": "cronet"}, {"binary_sha256": []}):
            self.assertEqual(check(build | broken, observed, (5, 0))["status"], "unknown")
        for counters in (None, (0, 0), (True, 0), (5, False), (5, -1), ("5", 0)):
            self.assertEqual(check(build, observed, counters)["status"], "unknown")
        telemetry = "counter packets 5 bytes 421 accept\ncounter packets 0 bytes 0 drop"
        self.assertEqual(egress_check.parse_nft_counters(telemetry), (5, 0))
        with self.assertRaises(ValueError):
            egress_check.parse_nft_counters("counter packets 0 bytes 0 drop")

    def test_process_counters_include_closed_sockets_and_require_complete_calibration(self) -> None:
        mac = egress_check.darwin_egress
        good = {"udp_controls": [43, 61], "request_bytes": 665, "response_bytes": 141,
                "observer_spanned_exit": True, "udp_samples": [None] + [[0, 104]] * 5,
                "total_samples": [None, [0, 104], [0, 104], [141, 769], [141, 769], [141, 769]]}
        provenance = dict(binary_sha256="a" * 64, build_id="b" * 16, features=["cronet"])
        fetch = dict(binary_sha256="a" * 64, strategy="cronet", origin_gets=1,
                     acquisition_matches=True, exit_code=0)
        grade = egress_check._grade_darwin
        passed = grade(provenance, good | fetch)
        self.assertEqual(passed["status"], "pass")
        egress_check.verify_os_case(provenance, passed, mac.METHOD)
        with self.assertRaises(ValueError):
            egress_check.verify_os_case(provenance, passed, egress_check.LINUX_METHOD)
        for change in ({"udp_controls": [43]}, {"udp_controls": [43, 61.0]},
                       {"observer_spanned_exit": 1}, {"total_samples": [[141, 769]] * 6},
                       {"udp_samples": [None] + [[0, 104]] * 4 + [None]},
                       {"total_samples": [[0, 104], [0, 103]] + [[141, 769]] * 4},
                       {"total_samples": [[False, 104]] * 3 + [[141, 769]] * 3},
                       {"strategy": "http1"}, {"origin_gets": 2}, {"response_bytes": 0}):
            self.assertEqual(grade(provenance, good | fetch | change)["status"], "unknown", change)
        for change in ({"udp_samples": [[0, 104]] * 5 + [[0, 109]], "request_bytes": 0},
                       {"total_samples": [[0, 104]] * 3 + [[141, 770]] * 3, "udp_controls": None},
                       {"udp_samples": [[0, 104]] * 5 + [[5, 104]], "observer_spanned_exit": False}):
            self.assertEqual(grade({}, good | change)["tier0_vetoes"], ["V1"], change)

    def test_observer_rejects_other_processes_incomplete_samples_and_ambiguous_rows(self) -> None:
        parse = egress_check.darwin_egress.parse_samples
        header = ",bytes_in,bytes_out,\n"
        row = "Python.45173,141,769,\n"
        good = header + (header + row) * 5
        self.assertEqual(parse(good, 45173), [None] + [[141, 769]] * 5)
        for wrong in (good + row, good.replace("45173", "45174"), good.replace("141", "-1"),
                      good + header, good[len(header):], row + good):
            with self.assertRaises(ValueError):
                parse(wrong, 45173)

    def test_measurement_requires_the_independent_drop_control(self) -> None:
        import json
        build = dict(binary_sha256="a" * 64, build_id="b" * 16, features=["cronet"])
        data = dict(binary_sha256="a" * 64, strategy="cronet", origin_gets=1,
                    acquisition_matches=True, exit_code=0, control_drops=4)
        grade = egress_check._grade_os_output
        before = "counter packets 5 bytes 421 accept\ncounter packets 0 bytes 0 drop\n"
        after = "PLEB_CONTROL_BEGIN\n" + before.replace("0 bytes", "4 bytes")
        measured = json.dumps(data) + "\n" + before
        self.assertEqual(grade(build, measured + after)["status"], "pass")
        for bad in ("", after.replace("4 bytes", "3 bytes"), after.replace("5 bytes", "6 bytes")):
            self.assertEqual(grade(build, measured + bad)["status"], "unknown")
        self.assertEqual(grade(build, measured.replace("0 bytes", "1 bytes") + after)["status"], "fail")

    def test_missing_probe_does_not_erase_an_observed_drop(self) -> None:
        output = "malformed\ncounter packets 5 bytes 421 accept\ncounter packets 3 bytes 210 drop"
        self.assertEqual(egress_check._grade_os_output({}, output)["tier0_vetoes"], ["V1"])
        self.assertEqual(egress_check._grade_os_output({}, output.replace("3 bytes", "0 bytes"))["status"], "unknown")

    def test_os_result_rechecked_before_export(self) -> None:
        build = dict(binary_sha256="a" * 64, build_id="b" * 16, features=["cronet"])
        observed = dict(binary_sha256="a" * 64, strategy="cronet", origin_gets=1,
                        acquisition_matches=True, exit_code=0, control_drops=4)
        case = egress_check._grade_cronet(build, observed, (5, 0))
        with patch.object(egress_check.ec, "collect_binary_provenance", return_value=build):
            for enabled, change in ((False, {}), (True, {"strategy": "http1"}), (True, {"dropped_packets": 3}),
                                    (True, {"proxy_used": 1}), (True, {"os_counters_executed": 0})):
                altered = case | {"metrics": case["metrics"] | change}
                with self.assertRaises(ValueError):
                    egress_check._build_envelope(Path("/unused"), [altered], verify_os_egress=enabled,
                                                 ran_rust_tests=False)

    def test_exact_rust_receipt(self) -> None:
        receipt = "running 1 test\ntest cdp::ok ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n"
        def grade(output):
            return egress_check.evaluate_cargo_test_result(
                0, output, target="transport_tests", test_name="cdp::ok", stratum="cdp", case_id="test",
            )["status"]
        self.assertEqual(grade(receipt), "pass")
        for mutated in (receipt.replace("cdp::ok", "other"), receipt * 2, receipt.replace("1 passed", "2 passed"),
                        receipt.replace("result: ok", "result: FAILED")):
            self.assertEqual(grade(mutated), "fail")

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
        self.assertIn("macos_process_bytes", design)
        self.assertIn("http1", design["proxy_disclaimer"])


if __name__ == "__main__":
    unittest.main()
