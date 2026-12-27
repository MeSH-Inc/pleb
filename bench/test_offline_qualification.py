"""Hard negative controls for the offline driver and measured Rust receipts."""
from copy import deepcopy
import json
import unittest
from unittest import mock

from bench import corpus_controls as rust
from bench import eval_contract as ec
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
