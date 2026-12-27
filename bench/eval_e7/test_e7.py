"""Deterministic mutation tests for E7 (oracle strip, caveat exemption, empty-diff rejection, custody)."""
from __future__ import annotations

from pathlib import Path
import shutil
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from eval_e7 import diff_stability, twins_and_templates


class TestE7(unittest.TestCase):
    def test_oracle_strip_enforcement(self) -> None:
        html = (
            '<html><head>'
            '<script type="application/ld+json">{"@context":"https://schema.org","text":"LEAK_JSONLD_VALUE"}</script>'
            '<link rel="alternate" type="text/markdown" href="/secret.md">'
            '<link rel="stylesheet alternate" href="/alt.css">'
            '<meta name="alternate" content="LEAK_META_VALUE">'
            '</head><body><main data-twin-oracle="LEAK_ATTR"><!-- twin-oracle: LEAK_COMMENT -->'
            '<p>Visible body prose remains intact.</p></main></body></html>'
        )
        hdrs = {"Link": '</secret.md>; rel="alternate", </style.css>; rel="preload"', "Content-Type": "text/html"}
        stripped, clean_hdrs, counts = twins_and_templates.strip_oracle_leaks(html, hdrs)
        self.assertEqual(counts["json_ld_removed"], 1)
        self.assertEqual(counts["link_alternate_removed"], 2)
        self.assertEqual(counts["meta_alternate_removed"], 1)
        self.assertEqual(counts["data_oracle_attr_removed"], 1)
        self.assertEqual(counts["comment_oracle_removed"], 1)
        self.assertEqual(counts["header_alternate_removed"], 1)
        self.assertIn("Visible body prose remains intact.", stripped)
        self.assertIn("rel=\"preload\"", clean_hdrs["Link"])
        twins_and_templates.assert_no_oracle_leak(
            stripped,
            ("LEAK_JSONLD_VALUE", "LEAK_META_VALUE", "LEAK_ATTR", "LEAK_COMMENT", "/secret.md"),
            clean_hdrs,
        )

        # Bypassed strip must be caught loudly.
        with self.assertRaises(ValueError):
            twins_and_templates.assert_no_oracle_leak(html, ("LEAK_JSONLD_VALUE",), hdrs)

    def test_twin_length_ratio_filtering(self) -> None:
        pair = twins_and_templates.TwinPair(
            case_id="summary_twin",
            twin_kind="llms_txt",
            html="<p>Short.</p>",
            twin_text="This is a full authoritative technical document with multiple long sentences explaining retry policy and error handling.",
            min_ratio=0.35,
            max_ratio=4.0,
        )
        res = twins_and_templates.score_twin_recall(pair, "Tiny summary.")
        self.assertEqual(res["status"], "inapplicable")
        self.assertTrue(res["metrics"]["filtered_out_length_ratio"])

    def test_caveat_exemption_preserves_exceptions_rs_cues(self) -> None:
        must_exempt = [
            ("Exceptions", "Refunds exclude digital downloads."),
            ("Special Cases — Enterprise", "Custom SLA terms apply."),
            ("Body", "Except gift cards, returns expire in 30 days."),
            ("Body", "Unless revoked, tokens last 24 hours."),
            ("Body", "Only if dual-sign mode is enabled."),
            ("Body", "This does not apply to archived snapshots."),
            ("Body", "For EU customers only."),
            ("Body", "Warning: API v1 is deprecated and removed in v3.0."),
            ("Body", "Notice: breaking change in pagination cursor format."),
        ]
        for heading, block in must_exempt:
            self.assertTrue(twins_and_templates.is_caveat_exempt(block, heading), f"missed cue: {heading} / {block}")
        self.assertFalse(twins_and_templates.is_caveat_exempt("Copyright 2026 Example Corp. All rights reserved.", "Footer"))

        siblings = [
            [
                ("Footer", "Copyright 2026 Example Corp. All rights reserved."),
                ("Exceptions", "Except gift cards, all orders are refundable within 30 days."),
                ("Notice", "Warning: v1 endpoint is deprecated."),
                ("Body", f"Unique content paragraph for page number {i}."),
            ]
            for i in range(8)
        ]
        out = twins_and_templates.induce_template_boilerplate(siblings)
        self.assertEqual(out["boilerplate_blocks"], ["Copyright 2026 Example Corp. All rights reserved."])
        self.assertEqual(len(out["caveat_exempt_retained"]), 2)
        self.assertEqual(len(out["unique_body_blocks"]), 8)

    def test_calibration_helper_readiness(self) -> None:
        # < 25 samples must NOT be ready for Axis 4.
        small = twins_and_templates.calibrate_oracle([True] * 10, [True] * 10, is_caveat_flags=[False] * 10)
        self.assertFalse(small["ready_for_axis4"])
        # >= 25 samples with 0 caveat FP is ready.
        ready = twins_and_templates.calibrate_oracle([True] * 25 + [False] * 5, [True] * 25 + [False] * 5, is_caveat_flags=[False] * 25 + [True] * 5)
        self.assertTrue(ready["ready_for_axis4"])
        self.assertEqual(ready["precision"], 1.0)
        self.assertEqual(ready["recall"], 1.0)
        # Any caveat falsely labeled boilerplate blocks Axis 4 readiness.
        bad_cav = twins_and_templates.calibrate_oracle([True] * 26, [True] * 25 + [False], is_caveat_flags=[False] * 25 + [True])
        self.assertFalse(bad_cav["ready_for_axis4"])
        self.assertEqual(bad_cav["caveat_false_boilerplate_rate"], 1.0)

    def test_empty_diff_and_empty_projection_rejected(self) -> None:
        # Empty diff on real edit MUST FAIL.
        ok, reason = diff_stability.evaluate_diff_result(
            diff_payload={"comparison_mode": "reextracted", "changed_units": [], "added_units": [], "removed_units": []},
            expect_changed=True,
            left_projected_bytes=120,
            right_projected_bytes=120,
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "empty_diff_on_real_edit_sensitivity_control")

        # Empty projection MUST FAIL even if diff matches.
        ok2, reason2 = diff_stability.evaluate_diff_result(
            diff_payload={"comparison_mode": "reextracted", "changed_units": [{"alignment_key": "x"}]},
            expect_changed=True,
            left_projected_bytes=0,
            right_projected_bytes=120,
        )
        self.assertFalse(ok2)
        self.assertEqual(reason2, "empty_projection_detected")

        # False churn on unchanged body MUST FAIL.
        ok3, reason3 = diff_stability.evaluate_diff_result(
            diff_payload={"comparison_mode": "reextracted", "changed_units": [{"alignment_key": "h:a"}]},
            expect_changed=False,
            left_projected_bytes=120,
            right_projected_bytes=120,
        )
        self.assertFalse(ok3)
        self.assertIn("false_churn", reason3 or "")

    def test_diff_requires_both_imported_snapshots_and_the_actual_edit(self) -> None:
        left, right = "cite:e7diff/base#doc", "cite:e7diff/edited#doc"
        text = ("-Maximum payload size is 4 MiB. Exceptions: streaming uploads are exempt.\n"
                "+Maximum payload size is 8 MiB. Exceptions: streaming uploads are exempt.")
        def unit(ref):
            return {"citation": ref.replace("#doc", "#sec:0"), "heading": "Service Limits", "locator": "sec:0"}

        hunk = {"left": unit(left), "right": unit(right), "line_diff": text, "line_diff_truncated": False,
                "line_diff_window_bytes": len(text), "line_diff_total_bytes": len(text)}
        edited = {"comparison_mode": "reextracted", "truncated": False, "changed_units": [hunk],
                  "added_units": [], "removed_units": [], "ambiguous_units": [],
                  "unchanged_unit_count": 0, "left_citation": left, "right_citation": right,
                  "source_bytes_changed": True, "projected_text_changed": True, "passage_changed": True}

        def check(payload, changed=True):
            return diff_stability.evaluate_diff_result(
                diff_payload=payload, expect_changed=changed, left_projected_bytes=90,
                right_projected_bytes=90, left_citation=left, right_citation=right,
            )[0]

        self.assertTrue(check(edited))
        churn = edited | {"changed_units": [], "unchanged_unit_count": 1,
                          "projected_text_changed": False, "passage_changed": False}
        self.assertTrue(check(churn, False))
        self.assertFalse(check({"comparison_mode": "reextracted"}, False))
        for mutation in ({"truncated": True}, {"left_citation": right}, {"ambiguous_units": ["x"]},
                         {"changed_units": ["irrelevant"]}, {"passage_changed": False},
                         {"changed_units": [hunk | {"right": unit(left)}]},
                         {"changed_units": [hunk | {"line_diff_truncated": True}]},
                         {"changed_units": [hunk | {"line_diff": text.replace("8 MiB", "6 MiB")}]},
                         {"changed_units": [hunk | {"line_diff": text.replace("exempt", "denied")}]}):
            self.assertFalse(check(edited | mutation))

    def test_30day_manifest_wave0_custody_guards(self) -> None:
        # Ephemeral /tmp forbidden for durable cohorts.
        with self.assertRaises(ValueError):
            diff_stability.init_capture_manifest(
                cohort_id="bad_tmp",
                storage_root="/tmp/pleb-eval-ephemeral",
                entries=[{"case_id": "a", "url": "https://example.org/a"}],
            )
        # Forbidden raw headers & non-synthetic presigned tokens rejected.
        for bad_entry in (
            {"case_id": "cookie", "url": "https://example.org/a", "response_headers": {"Set-Cookie": "sid=abc"}},
            {"case_id": "priv", "url": "https://example.org/a", "response_headers": {"Cache-Control": "private"}},
            {"case_id": "nostore", "url": "https://example.org/a", "response_headers": {"Cache-Control": "no-store"}},
            {"case_id": "vary", "url": "https://example.org/a", "response_headers": {"Vary": "Cookie"}},
            {"case_id": "sig", "url": "https://example.org/a?X-Amz-Signature=deadbeef123456"},
        ):
            with self.assertRaises(ValueError, msg=bad_entry["case_id"]):
                diff_stability.init_capture_manifest(
                    cohort_id="bad_hdr",
                    storage_root="/Volumes/rabbitx10/build/pleb-eval/e7-test",
                    entries=[bad_entry],
                )
        # Valid synthetic manifest succeeds with day 0/7/14/30 checkpoints.
        good = diff_stability.init_capture_manifest(
            cohort_id="good_clock",
            storage_root="/Volumes/rabbitx10/build/pleb-eval/e7-test",
            entries=[{"case_id": "ok", "url": "https://example.org/a?X-Amz-Signature=SYNTHETIC_DEMO"}],
        )
        self.assertEqual([c["day"] for c in good["checkpoints"]], [0, 7, 14, 30])

    def test_twins_and_templates_envelope(self) -> None:
        report = twins_and_templates.run_reference()
        self.assertEqual(report["schema_version"], "pleb-eval-v1")
        self.assertEqual(report["arms"][0]["summary"]["counts"]["fail"], 0)

    def test_family_split_and_label_inverses(self) -> None:
        tt = twins_and_templates
        dev = tt.template_cases("dev")
        hold = tt.template_cases("holdout")
        self.assertFalse({t.family for _, t in dev} & {t.family for _, t in hold})
        for name, item in dev + hold:
            clean = " ".join(item.retain)
            self.assertEqual(tt.grade_template(name, item, clean)["status"], "pass")
            for mutation in [clean.replace(fact, "") for fact in item.retain] + [
                clean + " " + fact for fact in item.suppress
            ]:
                self.assertEqual(tt.grade_template(name, item, mutation)["status"], "fail")
            self.assertEqual(tt.grade_template(name, item, "")["metrics"]["template_suppression"], 0)

    def test_binary_templates_do_not_use_oracle(self) -> None:
        from unittest.mock import patch
        tt = twins_and_templates
        binary = shutil.which("pleb")
        if not binary:
            self.skipTest("pleb not on PATH")
        with patch.object(tt, "_html_to_text", side_effect=AssertionError("reference used")):
            dev = tt.run_twins_and_templates(binary)
            held = tt.run_twins_and_templates(binary, "holdout")
        self.assertNotEqual(dev["run"]["cohort_sha256"], held["run"]["cohort_sha256"])
        self.assertEqual(dev["arms"][0]["binary_sha256"], tt.ec.sha256_file(binary))
        self.assertEqual(dev["arms"][0]["tool"], "pleb")
        self.assertTrue(held["run"]["aggregate_only"])
        self.assertEqual(held["arms"][0]["cases"], [])
        self.assertEqual(held["arms"][0]["summary"]["counts"]["total"], 9)
        with patch.object(tt, "_extract", return_value=("", "extractor_failure")):
            bad = tt.run_twins_and_templates(binary)["arms"][0]
            self.assertEqual(bad["summary"]["counts"]["fail"], 9)
            for metric in ("twin_recall", "template_retention", "template_suppression"):
                self.assertEqual(bad["summary"]["metrics"][metric], 0)

    def test_live_diff_adjudication_weak_headers(self) -> None:
        silent = diff_stability.adjudicate_live_diff(
            "<html><body><p>Limit 10</p></body></html>",
            "<html><body><p>Limit 20</p></body></html>",
            last_modified_changed=False,
        )
        self.assertTrue(silent["silent_content_drift"])
        churn = diff_stability.adjudicate_live_diff(
            "<html><body><p>Limit 10</p></body></html>",
            "<html><body><p>Limit 10</p></body></html>",
            last_modified_changed=True,
        )
        self.assertTrue(churn["header_only_churn"])

    def test_diff_stability_runs_against_pleb(self) -> None:
        if shutil.which("pleb") is None:
            self.skipTest("pleb not on PATH")
        report = diff_stability.run_diff_stability()
        self.assertEqual(report["schema_version"], "pleb-eval-v1")
        self.assertEqual(report["arms"][0]["summary"]["counts"]["fail"], 0, report["arms"][0]["cases"])


if __name__ == "__main__":
    unittest.main()
