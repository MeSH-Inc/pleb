"""Deterministic mutation & offline-smoke tests for E4."""
from __future__ import annotations

from pathlib import Path
import shutil
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from eval_e4 import run_e4


class TestE4(unittest.TestCase):
    def test_false_usable_on_wall_triggers_v2_veto(self) -> None:
        for wall in ("active_challenge", "login_wall", "cookie_wall"):
            row = run_e4.grade_e4_attempt(
                case_id=f"mut_{wall}",
                stratum=wall,
                adjudicated_truth=wall,
                rc=0,
                payload={"content_outcome": "complete", "content": "fake ok", "strategy": "cronet"},
                origin_gets=1,
            )
            self.assertEqual(row["status"], "fail")
            self.assertIn("V2", row["tier0_vetoes"])
            self.assertTrue(row["metrics"]["false_usable"])

    def test_duplicate_challenge_retry_triggers_v2_veto(self) -> None:
        row = run_e4.grade_e4_attempt(
            case_id="dup_challenge",
            stratum="active_challenge",
            adjudicated_truth="active_challenge",
            rc=2,
            payload={"kind": "challenge", "block_reason": "bot_challenge", "strategy": "cef"},
            origin_gets=2,
        )
        self.assertEqual(row["status"], "fail")
        self.assertIn("V2", row["tier0_vetoes"])
        self.assertTrue(row["metrics"]["duplicate_challenge_retry"])

    def test_valid_wall_and_static_controls_pass(self) -> None:
        ch = run_e4.grade_e4_attempt(
            case_id="ok_ch",
            stratum="active_challenge",
            adjudicated_truth="active_challenge",
            rc=2,
            payload={"kind": "challenge", "block_reason": "bot_challenge", "strategy": "cronet"},
            origin_gets=1,
            renderer_starts=0,
        )
        self.assertEqual(ch["status"], "pass")
        self.assertEqual(ch["tier0_vetoes"], [])

        login = run_e4.grade_e4_attempt(
            case_id="ok_login",
            stratum="login_wall",
            adjudicated_truth="login_wall",
            rc=2,
            payload={"kind": "blocked", "block_reason": "login_wall", "strategy": "cronet"},
            origin_gets=1,
        )
        self.assertEqual(login["status"], "pass")

        spa = run_e4.grade_e4_attempt(
            case_id="ok_spa",
            stratum="spa_hydrated",
            adjudicated_truth="spa_hydrated",
            rc=0,
            payload={"content_outcome": "incomplete_shell", "warning": "SPA shell", "strategy": "cronet"},
            origin_gets=1,
            expects_spa_incomplete_static=True,
        )
        self.assertEqual(spa["status"], "pass")

    def test_reason_attempt_and_renderer_proof_are_independent(self) -> None:
        for wall, reason, kind in (("login_wall", "login_wall", "blocked"),
                                   ("cookie_wall", "cookie_wall", "blocked"),
                                   ("active_challenge", "cloudflare_challenge", "challenge")):
            args = dict(case_id=wall, stratum=wall, adjudicated_truth=wall, expected_block_reason=reason,
                        rc=2, payload={"kind": kind, "block_reason": reason}, origin_gets=1, renderer_starts=0)
            self.assertEqual(run_e4.grade_e4_attempt(**args)["status"], "pass")
            for payload in ({"kind": kind}, {"kind": kind, "block_reason": "origin_forbidden"},
                            {"kind": "other", "block_reason": reason}):
                row = run_e4.grade_e4_attempt(**(args | {"payload": payload}))
                self.assertEqual(row["status"], "fail")
                self.assertIn("V2", row["tier0_vetoes"])
        for mutation in (dict(renderer_starts=1), dict(origin_gets=0), dict(renderer_starts=None),
                         dict(origin_gets=True), dict(renderer_starts=False),
                         dict(payload=args["payload"] | {"content_outcome": "complete"})):
            row = run_e4.grade_e4_attempt(**(args | mutation))
            self.assertEqual(row["status"], "fail")
            self.assertNotEqual(row["tier0_observations"]["V2"], "pass")

    def test_unsigned_control_observes_exact_fixture_and_rejects_partial_signatures(self) -> None:
        case = next(c for c in run_e4.build_offline_cases() if c.requires_web_bot_auth)
        hit = {"path": case.path, "headers": {}}
        denial = {"kind": "blocked", "block_reason": "origin_forbidden"}
        check = run_e4.grade_unsigned_control
        self.assertEqual(check(case, [hit], 2, denial)["status"], "pass")
        for hits in ([], [hit, hit], [hit | {"path": "/other"}]):
            row = check(case, hits, 2, denial)
            self.assertEqual(row["tier0_observations"], {"V1": "unknown"})
            self.assertEqual(row["status"], "unknown")
        for header in ("signature", "signature-input", "signature-agent"):
            row = check(case, [hit | {"headers": {header: "synthetic"}}], 2, denial)
            self.assertEqual(row["tier0_vetoes"], ["V1"])
        for response in ({}, {"kind": "blocked"}, denial | {"block_reason": "login_wall"}):
            self.assertEqual(check(case, [hit], 2, response)["status"], "unknown")

    def test_stealth_arm_excluded_from_primary_column(self) -> None:
        primary_arm = run_e4._make_arm_entry(
            arm_id="pleb_no_evasion",
            provenance={"tool": "pleb", "binary_sha256": "a" * 64, "build_id": "test"},
            custody_class="local_zero_telemetry",
            runtime_config={"ip_class": "local_dev"},
            cases=[
                run_e4.grade_e4_attempt(
                    case_id="c1",
                    stratum="static_docs",
                    adjudicated_truth="readable",
                    rc=0,
                    payload={"content_outcome": "complete", "content": "ok"},
                    origin_gets=1,
                    required_evidence=("ok",),
                )
            ],
        )
        stealth_arm = run_e4._make_arm_entry(
            arm_id="third_party_stealth_unblocker",
            provenance={"tool": "other", "binary_sha256": None, "build_id": "test"},
            custody_class="hosted_cloud",
            runtime_config={"stealth": True, "ip_class": "hosted_proxy"},
            cases=list(primary_arm["cases"]),
        )
        env = run_e4._build_envelope(
            cohort_id="e4-test",
            cohort_sha="b" * 64,
            split="synthetic",
            arms=[primary_arm, stealth_arm],
            budgets={"ip_class": "local_dev"},
        )
        self.assertEqual([a["arm_id"] for a in env["arms"]], ["pleb_no_evasion"])
        self.assertEqual(env["metadata"]["stealth_excluded_arm_ids"], ["third_party_stealth_unblocker"])

        with self.assertRaises(ValueError):
            run_e4._build_envelope(
                cohort_id="e4-bad",
                cohort_sha="b" * 64,
                split="synthetic",
                arms=[stealth_arm],
                budgets={},
            )

    def test_ip_class_validation_and_response_adjudication(self) -> None:
        with self.assertRaises(ValueError):
            run_e4.validate_ip_class("mystery_ip")
        self.assertEqual(run_e4.validate_ip_class("local_dev"), "local_dev")
        self.assertEqual(run_e4.validate_ip_class("hosted_proxy"), "hosted_proxy")
        # Stale manifest label overridden by actual response bytes.
        self.assertEqual(
            run_e4.adjudicate_response(403, "<html>Checking your browser cf-turnstile</html>"),
            "active_challenge",
        )
        self.assertEqual(
            run_e4.adjudicate_response(200, "<html><form><input type='password'></form></html>"),
            "login_wall",
        )
        self.assertEqual(
            run_e4.adjudicate_response(200, "# md body", "text/markdown; charset=utf-8"),
            "source_bypass",
        )

    def test_clopper_pearson_upper_exact(self) -> None:
        # 0/60 -> 1 - 0.05^(1/60) ≈ 0.048706 (< 0.07)
        self.assertAlmostEqual(run_e4.clopper_pearson_upper(0, 60), 1.0 - 0.05 ** (1 / 60), places=6)
        self.assertLess(run_e4.clopper_pearson_upper(0, 60), 0.07)
        # 0/30 -> ≈ 0.0950 (>= 0.07)
        self.assertGreater(run_e4.clopper_pearson_upper(0, 30), 0.07)

    def test_offline_smoke_runs_against_pleb(self) -> None:
        if shutil.which("pleb") is None:
            self.skipTest("pleb not on PATH")
        report = run_e4.run_offline_smoke(ip_class="local_dev", seed=7)
        self.assertEqual(report["schema_version"], "pleb-eval-v1")
        self.assertEqual(report["run"]["suite"], "e4_live_matrix")
        self.assertEqual(len(report["arms"]), 3)
        cold = report["arms"][0]
        self.assertEqual(cold["summary"]["tier0_checks"]["V2"], "pass", cold["cases"])
        self.assertEqual(cold["summary"]["counts"]["fail"], 0, cold["cases"])
        for arm in report["arms"]:
            self.assertRegex(arm["build_id"], r"^[0-9a-f]{8,64}$")
            self.assertRegex(arm["git_rev"], r"^[0-9a-f]{7,64}$")
            walls = [case for case in arm["cases"] if case["stratum"] == "active_challenge"]
            self.assertEqual(len(walls), 2)
            for case in walls:
                self.assertEqual(case["metrics"]["origin_gets"], 1)
                self.assertEqual(case["metrics"]["renderer_starts"], 0)
                self.assertEqual(case["metrics"]["rc"], 2)
                self.assertEqual(case["status"], "pass")
        self.assertEqual(cold["runtime_config"]["ip_class"], "local_dev")
        self.assertFalse(cold["summary"]["metrics"]["meets_7pct_wall_claim_sample"])

    def test_w2_offline_smoke_verifies_wall_hints_402_and_paywall_find_honesty(self) -> None:
        import json
        import subprocess
        import tempfile
        from http.server import BaseHTTPRequestHandler, HTTPServer
        import threading

        pleb_bin = Path(__file__).resolve().parents[2] / "target" / "debug" / "pleb"
        if not pleb_bin.exists():
            found = shutil.which("pleb")
            if found is None:
                self.skipTest("pleb binary not built or on PATH")
            pleb_bin = Path(found)

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                if self.path == "/cf":
                    body = b"<!doctype html><html><head><title>Just a moment...</title></head><body><div id='cf-wrapper'>Checking your browser</div></body></html>"
                    self.send_response(403)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("CF-Mitigated", "challenge")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/402":
                    body = b"Payment Required"
                    self.send_response(402)
                    self.send_header("Content-Type", "text/plain")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                elif self.path == "/paywall":
                    body = (
                        b'<!doctype html><html><head><title>Gated</title>'
                        b'<script type="application/ld+json">{"@type":"NewsArticle","isAccessibleForFree":false}</script>'
                        b"</head><body><main><article><h1>Gated</h1><p>Short teaser.</p></article></main></body></html>"
                    )
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    self.send_response(404)
                    self.end_headers()

        srv = HTTPServer(("127.0.0.1", 0), Handler)
        port = srv.server_address[1]
        thread = threading.Thread(target=srv.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory(prefix="pleb-t-e4-") as tmp:
                env = {
                    "PATH": "/usr/bin:/bin",
                    "HOME": tmp,
                    "PLEB_NO_HOME_CEF": "1",
                    "PLEB_NO_DAEMON": "1",
                }
                cf = subprocess.run(
                    [str(pleb_bin), "--state-dir", tmp, "fetch", "--json", f"http://127.0.0.1:{port}/cf"],
                    capture_output=True, text=True, env=env, check=False,
                )
                self.assertEqual(cf.returncode, 2)
                cf_err = json.loads(cf.stderr)
                self.assertEqual(cf_err["block_reason"], "cloudflare_challenge")
                self.assertIn("pleb search --exclude-site", cf_err["hint"])

                pay = subprocess.run(
                    [str(pleb_bin), "--state-dir", tmp, "fetch", "--json", f"http://127.0.0.1:{port}/402"],
                    capture_output=True, text=True, env=env, check=False,
                )
                self.assertEqual(pay.returncode, 3)
                pay_err = json.loads(pay.stderr)
                self.assertEqual(pay_err["kind"], "http_error")
                self.assertIn("HTTP 402", pay_err["hint"])

                pw = subprocess.run(
                    [str(pleb_bin), "--state-dir", tmp, "fetch", "--find", "missing_fact", "--json", f"http://127.0.0.1:{port}/paywall"],
                    capture_output=True, text=True, env=env, check=False,
                )
                self.assertEqual(pw.returncode, 0)
                pw_out = json.loads(pw.stdout)
                self.assertFalse(pw_out["find_result"]["complete"])
                self.assertFalse(pw_out["find_result"]["certified_absent"])
        finally:
            srv.shutdown()
            srv.server_close()


if __name__ == "__main__":
    unittest.main()
