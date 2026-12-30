"""Hard negative controls for the offline driver and measured Rust receipts."""
from copy import deepcopy
import json
from pathlib import Path
import unittest
from unittest import mock

from bench import corpus_controls as rust
from bench import eval_contract as ec
from bench import mcp_guidance as guidance
from bench import offline_gate as gate, offline_inventory as inputs
from bench import offline_qualification as offline


class RustControls(unittest.TestCase):
    def setUp(self):
        self.stdout = (
            "test corpus_evaluation_scorecard ... [PROMOTED] html=215 other=7\n"
            "[SCORECARD] ratchet=222/222 (1.000) frontier=0/0\nok\n"
            "test metamorphic::structure_controls ... ok\n"
            "test metamorphic::wave2_silent_losses ... ok\n"
            "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
            "test adversarial_zero_untyped_error_matches_in_transport_and_daemon ... ok\n"
            "test ast_error_gate_catches_violations_after_inline_cfg_test_and_allows_test_only_items ... ok\n"
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 43 filtered out\n"
        )
        self.wave = {f"{key}/all": {"accepted": 559, "attempts": 559, "flagged": 0, "needless": 0, "silent": 0}
                     for key in ("complete", "agree", "no_ui", "clear")}

    def errors(self):
        return f"[WAVE2-INPUTS] {rust.WAVE_INPUTS}\n[WAVE2] {json.dumps(self.wave)}\n"

    def test_controls_require_complete_named_runs(self):
        cases, metrics = rust.grade(self.stdout, self.errors(), 0, 215)
        self.assertEqual([c["status"] for c in cases], ["pass"] * 5)
        self.assertEqual(metrics["ratchet_total"], 222)
        self.assertEqual(metrics["metamorphic_variants"], 559)
        for wrong in [self.stdout.replace("222/222", "221/222"), self.stdout.replace("215", "214"),
                      self.stdout.replace(rust.UNTYPED, "irrelevant"), self.stdout.replace("2 passed", "1 passed"),
                      self.stdout.replace("0 ignored", "1 ignored"), self.stdout + self.stdout]:
            with self.assertRaises(ec.ContractError):
                rust.grade(wrong, self.errors(), 0, 215)
        with self.assertRaises(ec.ContractError):
            rust.grade(self.stdout, self.errors(), 1, 215)
        with self.assertRaises(ec.ContractError):
            rust.grade(self.stdout, self.errors().replace(rust.WAVE_INPUTS, "b" * 64), 0, 215)

    def test_never_infer_zero_matches_from_failed_ast_check(self):
        failed = (self.stdout.replace(rust.UNTYPED + " ... ok", rust.UNTYPED + " ... FAILED")
                  .replace("ok. 2 passed; 0 failed", "FAILED. 1 passed; 1 failed"))
        cases, metrics = rust.grade(failed, self.errors(), 101, 215)
        self.assertIsNone(metrics["untyped_error_matches"])
        self.assertEqual(ec.veto_counts(cases, "V4")["violations"], 1)

    def test_policy_panels_cannot_be_pooled_or_lose_inputs(self):
        for change in [{"attempts": 558}, {"accepted": 555}, {"silent": True}, {"silent": 1}]:
            before = deepcopy(self.wave)
            self.wave["complete/all"].update(change)
            with self.assertRaises(ec.ContractError):
                rust.grade(self.stdout, self.errors(), 0, 215)
            self.wave = before

    def test_build_receipt_binds_target_source_and_feature_set(self):
        with ec.isolated_state_dir() as state:
            target = state.resolve()
            folder = target / "debug"
            folder.mkdir()
            artifacts = []
            for name in ("pleb", "daemon_tests", "corpus_evaluation"):
                executable = folder / name
                executable.touch()
                test = name != "pleb"
                source = rust.ROOT / (f"tests/{name}.rs" if test else "src/main.rs")
                artifacts.append({"reason": "compiler-artifact", "profile": {"test": test},
                                  "executable": str(executable), "features": [],
                                  "manifest_path": str(rust.ROOT / "Cargo.toml"),
                                  "target": {"name": name, "src_path": str(source),
                                             "kind": ["test"] if test else ["bin"]}})
            artifacts.append({"reason": "build-finished", "success": True})

            def parse(records, features=None):
                return rust.artifacts("\n".join(map(json.dumps, records)), target, features or [])

            self.assertEqual(parse(artifacts)["pleb"], folder / "pleb")
            for invalid in (artifacts[1:], artifacts[:-1], artifacts + [artifacts[0]]):
                with self.assertRaises(ec.ContractError):
                    parse(invalid)
            with self.assertRaises(ec.ContractError):
                parse(artifacts, ["cronet"])
            artifacts[0]["target"]["src_path"] = str(rust.ROOT / "src/lib.rs")
            with self.assertRaises(ec.ContractError):
                parse(artifacts)


    def test_release_requires_the_production_profile_and_relocated_payload(self):
        with ec.isolated_state_dir() as state:
            target = state.resolve()
            folder = target / "release"
            folder.mkdir()
            product = folder / "pleb"
            product.write_bytes(b"fixture")
            event = {"reason": "compiler-artifact", "profile": {
                        "test": False, "opt_level": "s", "debug_assertions": False},
                     "executable": str(product), "features": ["cronet"],
                     "manifest_path": str(rust.ROOT / "Cargo.toml"),
                     "target": {"name": "pleb", "src_path": str(rust.ROOT / "src/main.rs"),
                                "kind": ["bin"]}}

            def parse():
                output = json.dumps(event) + '\n{"reason":"build-finished","success":true}'
                return rust.artifacts(output, target, ["cronet"], release=True, tests=False)

            self.assertEqual(parse()["pleb"], product)
            for field, invalid in (("debug_assertions", True), ("test", True), ("opt_level", "0")):
                with mock.patch.dict(event["profile"], {field: invalid}), self.assertRaises(ec.ContractError):
                    parse()
            with self.assertRaises(ec.ContractError):
                rust.verify_package(product, product, state)
            package = state / "pkg/pleb"
            package.parent.mkdir()
            package.write_bytes(product.read_bytes())
            with mock.patch.object(rust.subprocess, "run"), mock.patch.object(rust.platform, "system", return_value="Linux"):
                rust.verify_package(package, product, state)
                package.write_bytes(b"changed")
                with self.assertRaises(ec.ContractError):
                    rust.verify_package(package, product, state)

    def test_developer_id_verification_requires_the_team_timestamp_and_same_payload(self):
        team = "0123456789"
        with ec.isolated_state_dir() as state, mock.patch.object(rust.subprocess, "run") as run:
            product, binary = state / "build", state / "pkg/pleb"
            binary.parent.mkdir()
            product.write_bytes(b"original")
            binary.write_bytes(b"substituted")
            with self.assertRaises(ec.ContractError):
                rust.developer_id_payload(binary, state, "")
            run.assert_not_called()
            for metadata in ("Timestamp=today", "CodeDirectory flags=0x10000(runtime)"):
                run.return_value.stderr = metadata
                with self.assertRaisesRegex(ec.ContractError, "runtime or trusted timestamp"):
                    rust.developer_id_payload(binary, state, team)
            run.return_value.stderr = "CodeDirectory flags=0x10000(runtime)\nTimestamp=today"
            with mock.patch.dict(rust.os.environ, {"PLEB_APPLE_TEAM_ID": team}), \
                    mock.patch.object(rust.platform, "system", return_value="Darwin"):
                with self.assertRaisesRegex(ec.ContractError, "package bytes"):
                    rust.verify_package(binary, product, state)
            verify = [call.args[0] for call in run.call_args_list if "--verify" in call.args[0]]
            self.assertTrue(verify)
            self.assertIn(f'certificate leaf[subject.OU] = "{team}"', " ".join(map(str, verify[-1])))
            self.assertFalse(any(binary in call.args[0] for call in run.call_args_list))

    def test_same_profile_but_another_cli_does_not_count(self):
        with self.assertRaisesRegex(ec.ContractError, "executable differs"):
            rust.evidence({"binary_sha256": "8" * 64}, {}, "", self.stdout,
                          "[CORPUS-CANDIDATE] " + "9" * 64 + "\n" + self.errors(), 0, 1)

    def test_tool_and_library_bytes_are_bound_across_measurement(self):
        with ec.isolated_state_dir() as state, mock.patch.object(rust, "clean_checkout"):
            tool, test = state / "pleb", state / "daemon_tests"
            for path in tool, test:
                path.write_bytes(b"fixture")
            tests = {"daemon_tests": test}
            with mock.patch.object(rust, "library_hash", return_value="pinned") as library, \
                    mock.patch.object(rust, "revision", return_value="abc1234"):
                prepared = rust.Prepared(tool, tests, {"git_rev": "abc1234", "binary_sha256": ec.sha256_file(tool)},
                                         {"libcronet_sha256": "pinned", "test_binaries": rust.hashes(tests)}, rust.cohort())
                rust.check_prepared(prepared)
                for path in tool, test:
                    path.write_bytes(b"changed")
                    with self.assertRaises(ec.ContractError):
                        rust.check_prepared(prepared)
                    path.write_bytes(b"fixture")
                library.return_value = "changed"
                with self.assertRaises(ec.ContractError):
                    rust.check_prepared(prepared)


class OfflineStudyTests(unittest.TestCase):
    def setUp(self):
        self.candidate = dict(tool="pleb", binary_sha256="c" * 64, git_rev="a" * 12,
                              build_id="d" * 16, features=[])
        self.study = offline.Study("control", "", "synthetic_suite", {"candidate": 2})
        arm = ec.make_arm(arm_id="candidate", **self.candidate, custody_class="local_zero_telemetry",
                          cases=[ec.make_case("negative", "fail", failure_reason="wrong edition"),
                                 ec.make_case("missing", "unknown", tier0_observations={"V1": "unattempted"})])
        self.report = ec.make_envelope(
            suite=self.study.suite, cohort_id="control", scorer_version="test", cohort_sha256="b" * 64,
            split="synthetic", tokenizer="none", arms=[arm], expected_case_ids=["negative", "missing"],
        )

    def test_failed_and_unmeasured_cases_are_distinct(self):
        offline.check_report(self.study, self.report, self.candidate)
        summary = offline.summarize(self.report)["candidate"]
        self.assertEqual(summary["checks"]["V1"], "unknown")
        self.assertEqual(summary["observations"]["fail"], ["negative"])
        self.assertEqual(summary["observations"]["unknown"], ["missing"])

    def test_mixed_candidate_receipts_and_wrong_study_invalidate_diagnostics(self):
        for change in ({"features": ["cronet"]}, {"binary_sha256": "e" * 64},
                       {"build_id": "7" * 16}, {"git_rev": "1" * 12}):
            with self.assertRaises(ec.ContractError):
                offline.check_report(self.study, self.report, self.candidate | change)
        for delta in ({"suite": "other"}, {"split": "live"}, {"expected_case_ids": ["negative"]}):
            report = deepcopy(self.report)
            report["run"].update(delta)
            with self.assertRaises(ec.ContractError):
                offline.check_report(self.study, report, self.candidate)

    def test_rust_receipt_requires_exact_inventory_and_current_inputs(self):
        arm = ec.make_arm(
            **self.candidate, arm_id="pleb-corpus", custody_class="local_zero_telemetry",
            cases=[ec.make_case(name, "pass", tier0_observations={code: "pass"})
                   for name, code in rust.TESTS.items()],
        )
        evidence = ec.make_envelope(
            suite=offline.CORPUS.suite, cohort_id=rust.VERSION, scorer_version=rust.VERSION,
            cohort_sha256=rust.cohort(), split="synthetic", tokenizer="none",
            arms=[arm], expected_case_ids=list(rust.TESTS),
        )
        offline.check_report(offline.CORPUS, evidence, self.candidate)
        for key in ("cohort_sha256", "scorer_version"):
            changed = deepcopy(evidence)
            changed["run"][key] = "9" * 64
            with self.assertRaises(ec.ContractError):
                offline.check_report(offline.CORPUS, changed, self.candidate)
        evidence["arms"][0]["cases"][0]["tier0_observations"] = {}
        with self.assertRaises(ec.ContractError):
            offline.check_report(offline.CORPUS, evidence, self.candidate)

    def test_study_allowlist_has_no_sealed_or_live_access(self):
        names = [study.key for study in offline.STUDIES]
        self.assertEqual(len(names), len(set(names)))
        for study in offline.STUDIES:
            self.assertFalse(set(study.args) & {"--live", "holdout", "all", "vault", "--verify-os-egress"})
            if study.key == "e4":
                self.assertIn("--offline-smoke", study.args)
            if study.key in ("e1a", "e2", "e7-templates"):
                self.assertEqual(study.args, ("--split", "dev"))

    def _producer_guidance_report(self, *, cronet_enabled: bool, strategy: str) -> dict:
        study = next(s for s in offline.STUDIES if s.key == "guidance")
        provenance = self.candidate | {
            "features": ["cronet"] if cronet_enabled else [],
            "recorded_at_utc": ec.utc_now_iso(),
        }
        url = "http://127.0.0.1:1/manual"
        digest = ec.sha256_bytes(guidance.SOURCE.encode())
        full_body = "Manual\nRefunds 2026\nRefunds expire within 14 days.\nExcludes gift cards.\nGold 77\n"
        full_bytes = full_body.encode()
        clip_text = full_bytes[:40].decode()
        offset = len(clip_text.encode())
        resumed = full_bytes[offset:].decode()
        cell_text = "Gold"
        row_start = full_bytes.index(cell_text.encode())
        val_text = "77"
        val_start = full_bytes.index(val_text.encode())

        tools = []
        for name in ("pleb_fetch", "pleb_search", "pleb_status"):
            props = {field: {"type": "string"} for n, field, _ in guidance.RUBRIC.values() if n == name}
            if name == "pleb_fetch":
                props["render"] = {
                    "type": "string",
                    "enum": ["auto", "cronet", "cef", "cdp"],
                    "description": "Use cef for JS-rendered pages.",
                }
            elif name == "pleb_search":
                props["limit"] = {
                    "type": "integer",
                    "description": "Max results (default 5; affects credit cost).",
                }
            tools.append({"name": name, "inputSchema": {"properties": props}})
        tools[0]["inputSchema"]["properties"]["sections"]["description"] = "Heading or #index"

        def ok_page(meta, text):
            return {"result": {"isError": False, "content": [
                {"type": "text", "text": json.dumps({"url": url, "acquired_sha256": digest,
                                                     "status_code": 200, **meta})},
                {"type": "text", "text": text},
            ]}}

        def fake_exchange(_binary, _state, requests):
            if "tools/list" in {method for method, _ in requests.values()}:
                replies = {key: {"jsonrpc": "2.0", "id": key, "result": {"tools": deepcopy(tools)}}
                           for key in requests}
                return replies, {"stdout_bytes": sum(len(guidance.encode(v)) for v in replies.values())}
            if "full" in requests:
                return {
                    "full": ok_page({}, full_body),
                    "find": ok_page({"find_result": {
                        "total_matches": 1, "certified_absent": False, "digest": digest,
                        "matches": [{"snippet": "Excludes gift cards."}],
                    }}, full_body),
                    "miss": ok_page({"find_result": {
                        "total_matches": 0, "complete": True, "certified_absent": True, "digest": digest,
                    }}, full_body),
                    "focus": ok_page({"focus_outcome": "ranked"}, "Excludes gift cards."),
                    "outline": ok_page({}, "[#2] Refunds 2026"),
                    "tables": ok_page({"structure": {
                        "status": "available", "structure_sha256": "s" * 64, "tables": [{"rows": 2}],
                    }}, ""),
                    "clip": ok_page({"truncated": True, "next_offset": offset}, clip_text),
                    "render": ok_page({"strategy": strategy}, full_body),
                }, {"wall_us": 1}
            return {
                "section": ok_page({"sections": [{"selector": "#2", "matched": True}]},
                                   "Excludes gift cards."),
                "resume": ok_page({}, resumed),
                "row": ok_page({"structure": {
                    "status": "available", "structure_sha256": "s" * 64,
                    "row": {"cells": [
                        {"column": 1, "text": cell_text, "byte_start": row_start,
                         "byte_end": row_start + len(cell_text.encode())},
                        {"column": 2, "text": val_text, "byte_start": val_start,
                         "byte_end": val_start + len(val_text.encode())},
                    ]},
                }}, ""),
                "changed": {"result": {"isError": True, "structuredContent": {"kind": "digest_mismatch"}}},
                "invalid": {"error": {"code": -32602}},
            }, {"wall_us": 1}

        class FakeServer:
            base_url = "http://127.0.0.1:1"

            def __enter__(self):
                return self

            def __exit__(self, *_):
                return False

            def set(self, *_):
                return None

        with mock.patch.object(ec, "collect_binary_provenance", return_value=provenance), \
                mock.patch.object(ec, "sha256_file", return_value=provenance["binary_sha256"]), \
                mock.patch.object(guidance, "probe_cronet_enabled", return_value=cronet_enabled), \
                mock.patch.object(guidance, "exchange", side_effect=fake_exchange), \
                mock.patch.object(guidance, "LocalFixtureServer", FakeServer):
            report = guidance.evaluate(Path("/bin/pleb"))
        return study, report, provenance

    def test_producer_shaped_12_action_guidance_report_passes_offline_validator(self):
        self.assertEqual(len(offline.ACTIONS), 12)
        for cronet_enabled, strategy in ((True, "cronet"), (False, "http1")):
            with self.subTest(cronet_enabled=cronet_enabled, strategy=strategy):
                study, report, provenance = self._producer_guidance_report(
                    cronet_enabled=cronet_enabled, strategy=strategy,
                )
                actions = report["metadata"]["fetch_actions"]
                self.assertEqual(set(actions), offline.ACTIONS)
                self.assertTrue(all(actions.values()), actions)
                self.assertEqual([len(a["cases"]) for a in report["arms"]], [10, 10, 10])
                offline.check_report(study, report, provenance)

        for cronet_enabled, wrong_strategy in ((True, "http1"), (False, "cronet")):
            with self.subTest(cronet_enabled=cronet_enabled, wrong_strategy=wrong_strategy):
                _, report, _ = self._producer_guidance_report(
                    cronet_enabled=cronet_enabled, strategy=wrong_strategy,
                )
                self.assertIs(report["metadata"]["fetch_actions"]["render_cronet"], False)

        study, valid, provenance = self._producer_guidance_report(cronet_enabled=True, strategy="cronet")
        for missing in ("render_cronet", "render_cef_guidance", "limit_credit_hint"):
            damaged = deepcopy(valid)
            del damaged["metadata"]["fetch_actions"][missing]
            with self.assertRaises(ec.ContractError):
                offline.check_report(study, damaged, provenance)
        for key, value in (("cronet_enabled", False), ("render_strategy_expected", "http1")):
            damaged = deepcopy(valid)
            damaged["metadata"][key] = value
            with self.assertRaises(ec.ContractError):
                offline.check_report(study, damaged, provenance)

class PackageProtocolTests(unittest.TestCase):
    def setUp(self):
        self.candidate = dict(tool="pleb", binary_sha256="a" * 64, build_id="b" * 16,
                              git_rev="c" * 12, features=["cronet"])
        self.spec = inputs.study("synthetic", "1" * 64, "v1", {
            "real": inputs.arm({"mock": False}, [inputs.row("case", ["V2"], family="table")])})
        self.arm = ec.make_arm(
            arm_id="real", **self.candidate, custody_class=gate.LOCAL, runtime_config={"mock": False},
            cases=[ec.make_case("case", "fail", family_id="table", tier0_observations={"V2": "pass"},
                                failure_reason="wrong row")])
        self.report = ec.make_envelope(suite="synthetic", **self.spec["run"], arms=[self.arm],
                                       expected_case_ids=["case"])

    def validate(self, report):
        return gate.validate({"synthetic": self.spec}, self.candidate, [report])

    def test_fixed_protocol_includes_reference_and_smoke_but_requires_real_evidence(self):
        plan = inputs.bind(self.candidate["binary_sha256"], {"profile": "release"})
        manifest = gate.active_manifest(plan, self.candidate)
        self.assertEqual((len(plan), len(manifest)), (17, 15))
        arms = [a for study in plan.values() for a in study["arms"].values()]
        panels = [a for study in manifest.values() for a in study.values()]
        self.assertEqual((len(arms), len(panels)), (27, 22))
        self.assertEqual((sum(len(a["cases"]) for a in arms), sum(a["cases"] for a in panels)), (450, 376))
        for group, expected in ((arms, [21, 47, 24, 4]), (panels, [20, 29, 24, 4])):
            for i, count in enumerate(expected, start=1):
                code = f"V{i}"
                total = sum((a["eligible"][code] if "eligible" in a else
                             sum(code in case["eligible"] for case in a["cases"].values())) for a in group)
                self.assertEqual(total, count)
        self.assertNotIn(inputs.ORACLE, manifest["e2_structural"])
        self.assertNotIn("e1a_reader", manifest)
        self.assertNotIn("e4_live_matrix", manifest)

    def test_cannot_repin_an_altered_protocol_by_running_a_candidate(self):
        plan = inputs.inventory()
        plan["e2_structural"]["run"]["budgets"].update(extra=100)
        with mock.patch.object(inputs, "inventory", return_value=plan), self.assertRaises(ec.ContractError):
            inputs.bind(self.candidate["binary_sha256"], {})

    def test_package_requires_the_entire_pinned_ratchet(self):
        suite = "corpus_evaluation"
        self.report["run"]["suite"] = suite
        arm = self.report["arms"][0]
        arm["cases"] = [ec.make_case("case", "pass", family_id="table", tier0_observations={"V2": "pass"})]
        total = len((rust.ROOT / "tests/corpus_evaluation/ratchet.txt").read_text().splitlines()) + 7
        metrics = dict(ratchet_passed=total, ratchet_total=total, corpus_ratchet_rate=1.0,
                       metamorphic_variants=559, metamorphic_silent_losses=0, untyped_error_matches=0)
        arm["summary"] = ec.compute_arm_summary(arm["cases"], extra_metrics=metrics)
        self.assertEqual(gate.validate({suite: self.spec}, self.candidate, [self.report]), [])
        # Even a perfect percentage on an earlier, smaller corpus must be rejected.
        for change in (dict(ratchet_passed=total - 2, ratchet_total=total - 2),
                       dict(ratchet_passed=total - 1), dict(ratchet_total=total + 1)):
            arm["summary"]["metrics"] = metrics | change
            with self.assertRaisesRegex(ec.ContractError, "Rust regression results"):
                gate.validate({suite: self.spec}, self.candidate, [self.report])

    def test_declared_conditions_and_identity_must_match_even_when_counts_match(self):
        self.assertEqual(self.validate(self.report), [])  # Quality and certification are separate.
        for group, change in (
            ("run", {"expected_case_ids": ["replaced"]}), ("run", {"split": "dev"}),
            ("run", {"scorer_version": "v0"}), ("run", {"budgets": {"tokens": 2}}),
            ("arm", {"runtime_config": {"mock": 0}}), ("arm", {"arm_id": "copy"}),
            ("arm", {"binary_sha256": "9" * 64}), ("arm", {"features": []}),
            ("arm", {"git_rev": "d" * 12}), ("arm", {"build_id": "a" * 16}),
            ("case", {"case_id": "other"}), ("case", {"tier0_observations": {}}),
            ("case", {"tier0_observations": {"V1": "pass"}}), ("case", {"family_id": "list"}),
            ("case", {"status": "inapplicable"}),
        ):
            report = deepcopy(self.report)
            arm = report["arms"][0]
            {"run": report["run"], "arm": arm, "case": arm["cases"][0]}[group].update(change)
            with self.subTest(change=change), self.assertRaises(ec.ContractError):
                self.validate(report)
        for reports in ([], [self.report, self.report]):
            with self.assertRaises(ec.ContractError):
                gate.validate({"synthetic": self.spec}, self.candidate, reports)

    def test_unexpected_veto_still_fails_a_quality_case(self):
        self.report["arms"][0]["cases"][0]["tier0_vetoes"] = ["V3"]
        self.assertEqual(self.validate(self.report), ["synthetic/real/case"])

    def test_exclusions_need_positive_evidence_of_the_expected_boundary(self):
        for suite, evidence in (
                ("e1c_discovery_and_conflicts", dict(ledger_ok=True, supported=False, provider_credits=0,
                   origin_requests=0, provider_requests=1, public_only_ssrf_omitted=1)),
                ("e4_live_matrix", dict(rfc9421_signed=False, origin_gets=1))):
            gate.check_exclusion(suite, evidence)
            for key in evidence:
                for replacement in (None, not evidence[key], bool(evidence[key]) if type(evidence[key]) is int
                                    else int(evidence[key])):
                    with self.subTest(key=key, value=replacement), self.assertRaises(ec.ContractError):
                        gate.check_exclusion(suite, {**evidence, key: replacement})

    def test_regrade_cronet_independently_of_the_pass_label(self):
        metrics = dict(exit_code=0, strategy="cronet", acquisition_matches=True, origin_gets=1,
                       binary_sha256=self.candidate["binary_sha256"], control_drops=4, proxy_used=0,
                       os_counters_executed=1, allowed_packets=8, dropped_packets=0)
        case = dict(case_id=inputs.OS_CASE, metrics=metrics, status="pass", tier0_vetoes=[])
        method = inputs.egress_check.LINUX_METHOD
        gate.check_egress(case, self.candidate, method)
        with self.assertRaises(ec.ContractError):
            gate.check_egress(case, self.candidate, "unrequested")
        for key, value in dict(strategy="http1", acquisition_matches=1, origin_gets=True, proxy_used=False,
                               binary_sha256="4" * 64, control_drops=3, os_counters_executed=True,
                               allowed_packets=0, dropped_packets=2).items():
            changed = {**case, "metrics": {**metrics, key: value}}
            with self.subTest(key=key), self.assertRaises(ec.ContractError):
                gate.check_egress(changed, self.candidate, method)

    def test_premeasurement_manifest_is_immutable_and_checked_at_close(self):
        with ec.isolated_state_dir() as output, mock.patch.object(rust, "check_prepared"), \
                mock.patch.object(gate, "source", return_value={"commit": "f" * 40, "tree": "e" * 40}):
            prepared = mock.Mock(candidate=self.candidate, runtime={"profile": "release"})
            frozen = gate.freeze(output, prepared, True)
            frozen.verify(output, prepared)
            with self.assertRaises(FileExistsError):
                gate.freeze(output, prepared, True)
            frozen.manifest["corpus_evaluation"].clear()
            with self.assertRaises(ec.ContractError):
                frozen.verify(output, prepared)
            receipt = output / "manifest.json"
            receipt.chmod(0o600)
            receipt.write_text("{}")
            with self.assertRaisesRegex(ec.ContractError, "modified"):
                frozen.verify(output, prepared)
