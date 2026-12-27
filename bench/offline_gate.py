"""Bind a reviewed, fixed offline protocol to a package before measuring it."""
from __future__ import annotations

from dataclasses import dataclass
import json
from pathlib import Path
import subprocess

from bench import corpus_controls as rust, eval_contract as ec, offline_inventory as inputs, scorecard

LOCAL = "local_zero_telemetry"
IDENTITY = ("tool", "binary_sha256", "build_id", "git_rev", "features")


def require(condition, message):
    if not condition:
        raise ec.ContractError(message)


def equal(actual, expected, context):
    # JSON distinguishes integer counters from booleans and null from zero.
    require(ec.sha256_json(actual) == ec.sha256_json(expected), f"unexpected {context}")


def fields(actual, expected, context):
    require(expected.keys() <= actual.keys(), f"missing {context}")
    equal({k: actual[k] for k in expected}, expected, context)


def active_manifest(plan: dict, candidate: dict) -> dict:
    """The scorecard accepts only active pleb arms. Check the rest separately."""
    manifest = {}
    for suite, spec in plan.items():
        if spec["run"]["cohort_status"] != "active":
            continue
        for name, panel in spec["arms"].items():
            if name == inputs.ORACLE:
                continue
            rows = [{"case_id": key, "tier0_observations": dict.fromkeys(item["eligible"], "unattempted"),
                     "tier0_vetoes": []} for key, item in panel["cases"].items()]
            arm = {**candidate, "custody_class": LOCAL, "runtime_config": panel["runtime_config"], "cases": rows}
            manifest.setdefault(suite, {})[name] = scorecard._arm_inventory(spec["run"], arm)
    return manifest


def source() -> dict:
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=rust.ROOT, text=True, timeout=30).strip()

    require(not git("status", "--porcelain", "--untracked-files=normal"),
            "package qualification needs a clean checkout and external output directory")
    return {"commit": git("rev-parse", "HEAD"), "tree": git("rev-parse", "HEAD^{tree}")}


@dataclass(frozen=True)
class Frozen:
    protocol: dict
    manifest: dict
    hashes: dict[str, str]

    def verify(self, output: Path, prepared: rust.Prepared):
        rust.check_prepared(prepared)
        equal(source(), self.protocol["source"], "checkout after qualification")
        for name, value in (("plan", self.protocol), ("manifest", self.manifest)):
            path = output / f"{name}.json"
            require(ec.sha256_file(path) == self.hashes[name], f"{name} modified during evaluation")
            equal(json.loads(path.read_bytes()), value, f"{name} in memory")


def freeze(output: Path, prepared: rust.Prepared, verify_os_egress: bool) -> Frozen:
    rust.check_prepared(prepared)
    candidate = {k: prepared.candidate[k] for k in IDENTITY}
    plan = inputs.bind(candidate["binary_sha256"], prepared.runtime)
    # A missing OS run retains its mandatory V1 slot and can never certify it.
    plan["e6_egress_custody"]["arms"]["pleb-egress-v1"]["runtime_config"]["verify_os_egress"] = verify_os_egress
    protocol = {"source": source(), "candidate": candidate, "prepared_at_utc": ec.utc_now_iso(),
                "protocol_sha256": inputs.PLAN_SHA256, "studies": plan}
    manifest = active_manifest(plan, candidate)
    hashes = {}
    for name, value in (("plan", protocol), ("manifest", manifest)):
        path = output / f"{name}.json"
        with path.open("x", encoding="utf-8") as handle:
            json.dump(value, handle, indent=2, ensure_ascii=False, allow_nan=False)
            handle.write("\n")
        path.chmod(0o400)
        hashes[name] = ec.sha256_file(path)
    return Frozen(protocol, manifest, hashes)


def check_egress(case, candidate, requested):
    key, metrics = case["case_id"], case["metrics"]
    if key == inputs.OS_CASE:
        checked = inputs.egress_check._grade_cronet(
            candidate, metrics, (metrics.get("allowed_packets"), metrics.get("dropped_packets")))
        equal(case["status"], checked["status"], "Cronet observation")
        if case["status"] == "pass":
            require(requested, "OS pass without a requested observation")
            fields(metrics, {"proxy_used": 0, "os_counters_executed": 1}, "Cronet OS counters")
        if not requested:
            equal(case["tier0_observations"], {"V1": "unattempted"}, "unmeasured OS check")
    elif key == inputs.PROXY and case["status"] == "pass":
        fields(metrics, {"strategy": "http1", "exit_code": 0, "certifies_default_cronet": 0,
                         "unexpected_destinations": 0, "direct_origin_bypasses": 0}, "proxy observation")
        count = metrics.get("observed_destinations")
        require(type(count) is int and count > 0, "missing proxy traffic")
    elif case["stratum"] == "static_wiring" and case["status"] == "pass":
        count = metrics.get("expected_markers")
        require(type(count) is int and count > 0, "empty static check")
        equal(metrics.get("matched_markers"), count, "static marker count")


def check_exclusion(suite, metrics):
    if suite == "e1c_discovery_and_conflicts":
        fields(metrics, {"ledger_ok": True, "supported": False, "public_only_ssrf_omitted": 1,
                         "origin_requests": 0, "provider_requests": 1}, "public-only refusal")
        credits = metrics.get("provider_credits")
        require(type(credits) in (float, int) and credits == 0, "unexpected loopback charges")
    elif suite == "e4_live_matrix":
        fields(metrics, {"rfc9421_signed": False, "origin_gets": 1}, "unsigned control")
    else:
        raise ec.ContractError(f"no approved exclusion for {suite}")


def check_case(suite, case, spec, candidate, runtime):
    key = case["case_id"]
    actual = inputs.row(
        key, case.get("tier0_observations", {}), family=case.get("family_id"),
        stratum=case.get("stratum"), exclude=case["status"] == "inapplicable",
    )[1]
    equal(actual, spec, f"eligibility, family, stratum or exclusion for {suite}/{key}")
    if spec["inapplicable"]:
        check_exclusion(suite, case["metrics"])
    if suite == "e6_egress_custody":
        check_egress(case, candidate, runtime["verify_os_egress"])
    if suite == "e2_relationship_frontier" and case.get("tier0_observations", {}).get("V2") == "pass":
        fields(case["metrics"], {"incomplete_find": True}, "unsupported MathML absence control")


def control_failures(suite, arm):
    """Protocol and contract checks in addition to the four per-case vetoes."""
    failures = []
    name = arm["arm_id"]
    for case in arm["cases"]:
        key = case["case_id"]
        label = f"{suite}/{name}/{key}"
        required = (suite in {"corpus_evaluation", "e1b_evidence_replay", "e4_live_matrix",
                              "e6_egress_custody", "e7_diff_stability"} or name == inputs.ORACLE
                    or suite == "e5_multiformat_and_representation_parity" and key.startswith("e5b::"))
        if case["tier0_vetoes"] or (required and case["status"] == "fail"):
            failures.append(label)
        if (suite == "e1c_discovery_and_conflicts" and key.startswith("discovery:")
                and case["metrics"].get("ledger_ok") is not True):
            failures.append(f"{label} unverified provider ledger")
    return failures


def validate(plan: dict, candidate: dict, reports: list[dict]) -> list[str]:
    """Account for every row, even those excluded from active qualification."""
    by_suite = {report["run"]["suite"]: report for report in reports}
    require(len(reports) == len(plan) and by_suite.keys() == plan.keys(), "missing or duplicate study")
    failures = []
    for suite, spec in plan.items():
        report = by_suite[suite]
        fields(report["run"], {**spec["run"], "aggregate_only": False}, f"run settings for {suite}")
        arms = {arm["arm_id"]: arm for arm in report["arms"]}
        require(len(arms) == len(report["arms"]) and arms.keys() == spec["arms"].keys(),
                f"missing or duplicate arms in {suite}")
        for name, panel in spec["arms"].items():
            arm = arms[name]
            identity = ({"tool": "html_identity", "binary_sha256": None, "build_id": None,
                         "features": [], "git_rev": candidate["git_rev"]} if name == inputs.ORACLE else
                        {k: candidate[k] for k in IDENTITY})
            fields(arm, {**identity, "custody_class": LOCAL, "runtime_config": panel["runtime_config"]},
                   f"provenance or runtime for {suite}/{name}")
            cases = {case["case_id"]: case for case in arm["cases"]}
            require(len(cases) == len(arm["cases"]) and cases.keys() == panel["cases"].keys()
                    and set(report["run"]["expected_case_ids"]) == cases.keys(),
                    f"changed cases in {suite}/{name}")
            for key, item in panel["cases"].items():
                check_case(suite, cases[key], item, candidate, panel["runtime_config"])
            failures.extend(control_failures(suite, arm))
            metrics = arm["summary"]["metrics"]
            if suite == "corpus_evaluation" and not arm["summary"]["counts"]["fail"]:
                equal(metrics, {"ratchet_passed": 222, "ratchet_total": 222, "corpus_ratchet_rate": 1.0,
                                "metamorphic_variants": 559, "metamorphic_silent_losses": 0,
                                "untyped_error_matches": 0}, "Rust regression results")
            if suite == "w7_mcp_guidance":
                wire = metrics.get("wire_bytes_max_id")
                require(type(wire) is int and wire > 0, f"missing wire measurement for {name}")
                if wire >= inputs.guidance.LIMIT:
                    failures.append(f"{suite}/{name} over wire budget")
    return failures
