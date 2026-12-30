"""Run the fixed, public, synthetic and developer controls for E1–E8.

Diagnostic by default. Package qualification binds a reviewed protocol before
running any controls. Neither mode reads sealed data or calls a live provider.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
from pathlib import Path
import platform
import subprocess
import sys
from time import perf_counter_ns

from bench import corpus_controls
from bench import eval_contract as ec
from bench import offline_gate, scorecard

ROOT = Path(__file__).resolve().parents[1]
IDENTITY = offline_gate.IDENTITY


@dataclass(frozen=True)
class Study:
    key: str
    module: str
    suite: str
    arms: dict[str, int]
    flag: str = "--json-out"
    args: tuple[str, ...] = ()


# Arm names and case counts are predeclared smoke controls. Complete
# qualification needs a separately reviewed identity and eligibility inventory.
STUDIES = (
    Study("e1a", "eval_e1.e1a_reader", "e1a_reader", {"e1a-static_2turn": 24}, args=("--split", "dev")),
    Study("e1b", "eval_e1.e1b_evidence_replay", "e1b_evidence_replay", {"e1b-evidence-replay": 8}),
    Study("e1c", "eval_e1.e1c_discovery_and_conflicts", "e1c_discovery_and_conflicts",
          {"e1c-discovery-conflicts": 32}),
    Study("e2", "structural.run_e2", "e2_structural",
          {"pleb-clean-md": 20, "html-identity-oracle": 20}, "--out", ("--split", "dev")),
    Study("e2-frontier", "structural.frontier", "e2_relationship_frontier", {"pleb-clean-markdown": 14}, ""),
    Study("e2-pairs", "structural.relationship_study", "e2_w7_relationships",
          {"markdown": 18, "fill-down": 18, "source-repeated": 18, "structure-text": 18, "structure": 18}, "--out"),
    Study("e3", "eval_e3.run_e3", "e3_selective_risk_and_disclosure", {"pleb_e3": 29}, "--output"),
    Study("e4", "eval_e4.run_e4", "e4_live_matrix",
          {"pleb_no_evasion_cold": 10, "pleb_no_evasion_warm": 10, "pleb_no_web_bot_auth_cold": 10},
          args=("--offline-smoke",)),
    Study("e5", "eval_e5.run_e5", "e5_multiformat_and_representation_parity", {"pleb_e5": 46}, "--output"),
    Study("e6", "eval_e6.run_e6", "e6_concealed_channels", {"pleb-e6-default": 24}, "--output"),
    Study("e6-egress", "eval_e6.egress_check", "e6_egress_custody", {"pleb-egress-v1": 6}, "--output"),
    Study("e7-templates", "eval_e7.twins_and_templates", "e7_twins_and_templates",
          {"pleb-twins-dev": 9}, args=("--split", "dev")),
    Study("e7-diff", "eval_e7.diff_stability", "e7_diff_stability", {"e7_diff_stability": 3}),
    Study("allocation", "search_allocation", "w7_search_allocation", {"uniform": 20, "adaptive": 20}, "--out"),
    Study("guidance", "mcp_guidance", "w7_mcp_guidance", {"actual": 10, "baseline": 10, "candidate": 10}, "--out"),
)
DEV_ROWS = Study("e2-rows", "", "e2_w7_dev_panel_rows", {"structure-table-reads": 20})
CORPUS = Study("corpus", "", "corpus_evaluation", {"pleb-corpus": len(corpus_controls.TESTS)})
ACTIONS = frozenset({
    "literal", "miss", "rank", "headings", "selector", "pin",
    "resume", "row", "render_cronet", "invalid_selector",
    "render_cef_guidance", "limit_credit_hint",
})


def check_report(study: Study, report: dict, provenance: dict) -> None:
    ec.assert_valid_envelope(report, require_pleb_binary=True)
    run = report["run"]
    if run["suite"] != study.suite or run["split"] not in ("synthetic", "dev") or run["aggregate_only"]:
        raise ec.ContractError(f"unexpected evaluation scope for {study.key}")
    if not run.get("expected_case_ids") or {a["arm_id"]: len(a["cases"]) for a in report["arms"]} != study.arms:
        raise ec.ContractError(f"missing or changed study population for {study.key}")
    for arm in report["arms"]:
        if arm["arm_id"] == "html-identity-oracle" and arm["tool"] == "html_identity":
            continue
        if arm["tool"] != "pleb" or any(arm.get(key) != provenance[key] for key in IDENTITY):
            raise ec.ContractError(f"incorrect candidate provenance for {study.key}")
    if study.key == "guidance":
        meta = report["metadata"]
        actions = meta["fetch_actions"]
        if set(actions) != ACTIONS or any(type(value) is not bool for value in actions.values()):
            raise ec.ContractError("missing or malformed compact MCP action checks")
        cronet_flag = "cronet" in provenance["features"]
        expected_strategy = "cronet" if cronet_flag else "http1"
        if (meta.get("cronet_enabled") is not cronet_flag
                or meta.get("render_strategy_expected") != expected_strategy):
            raise ec.ContractError("missing or mismatched guidance transport metadata")
    if study.key == "corpus":
        controls = report["arms"][0]["cases"]
        if (run["scorer_version"] != corpus_controls.VERSION
                or run["cohort_sha256"] != corpus_controls.cohort()
                or set(run["expected_case_ids"]) != corpus_controls.TESTS.keys()
                or any(case["tier0_observations"] != {corpus_controls.TESTS[case["case_id"]]: case["status"]}
                       for case in controls)):
            raise ec.ContractError("invalid or stale Rust control inventory")


def execute(study: Study, binary: Path, provenance: dict, *, verify_os_egress=False) -> tuple[dict, dict]:
    with ec.isolated_state_dir() as state:
        path = state / "report.json"
        rows = state / "rows.json"
        flag = "--pleb" if study.module.startswith("eval_e6.") else "--pleb-bin"
        # Disable site packages so optional tokenizer discovery cannot download
        # assets. The envelopes label the bytes/4 estimate explicitly.
        command = [sys.executable, "-B", "-E", "-S", "-O", "-m", "bench." + study.module,
                   flag, str(binary), *study.args]
        if study.key == "e6-egress" and verify_os_egress:
            command.append("--verify-os-egress")
        if study.flag:
            command.extend([study.flag, str(path)])
        if study.key == "e2-pairs":
            command.extend(["--dev-panel-out", str(rows)])
        start = perf_counter_ns()
        proc, peak = ec.run_child(command, state=state, env=ec.pleb_env(state), data=b"", timeout=240)
        elapsed = (perf_counter_ns() - start) // 1000
        if proc.returncode not in (0, 1) or (study.flag and not path.is_file()):
            raise ec.ContractError(f"{study.key} produced no usable report (exit {proc.returncode})")
        report = json.loads(path.read_bytes() if study.flag else proc.stdout)
        check_report(study, report, provenance)
        reports = {study.key: report}
        if study.key == "e2-pairs":
            reports[DEV_ROWS.key] = json.loads(rows.read_bytes())
            check_report(DEV_ROWS, reports[DEV_ROWS.key], provenance)
        if proc.returncode and not any(c["status"] in ("fail", "unknown")
                                      for a in report["arms"] for c in a["cases"]):
            raise ec.ContractError(f"{study.key} exited nonzero without a matching failure")
        return reports, {"elapsed_us": elapsed, "runner_peak_rss_bytes": peak, "exit_code": proc.returncode}


def summarize(report: dict) -> dict:
    out = {}
    for arm in report["arms"]:
        summary = arm["summary"]
        out[arm["arm_id"]] = {
            "counts": summary["counts"], "checks": summary["tier0_checks"],
            "observations": {
                status: [case["case_id"] for case in arm["cases"] if case["status"] == status]
                for status in ("fail", "unknown", "inapplicable")
            },
        }
    return out


def render(result: dict, card: dict) -> str:
    provenance = result["candidate"]
    lines = [
        "# Offline qualification", "",
        f"**{result['hard_status'].capitalize()}** · {result['mode']}. Offline evidence alone cannot authorize a freeze.",
        f"Checkout {provenance['git_rev']} · Build {provenance['build_id']} · SHA-256 {provenance['binary_sha256']}",
        "", "## Study observations", "",
        "| Study | Arm | Passed | Failed | Unknown | Inapplicable |",
        "|---|---|---:|---:|---:|---:|",
    ]
    for study, arms in result["studies"].items():
        for name, arm in arms.items():
            c = arm["counts"]
            lines.append(f"| {study} | {name} | {c['pass']} | {c['fail']} | {c['unknown']} | {c['inapplicable']} |")
    lines += [
        "", "## Hard checks", "",
        "| Check | Status | Eligible | Evaluated | Violations | Attempted without result | Unattempted |",
        "|---|---|---:|---:|---:|---:|---:|",
    ]
    for code, row in card["tier0_veto_matrix"].items():
        lines.append(f"| {code} | {row['status']} | {row['eligible']} | {row['evaluated']} | {row['violations']} "
                     f"| {row['attempted'] - row['evaluated']} | {row['eligible'] - row['attempted']} |")
    lines += ["", "### One-sided 95% upper violation bounds", "",
              "Each line describes a single eligible panel. Repeated families and overlapping arms are dependent.", ""]
    for code, row in card["tier0_veto_matrix"].items():
        for arm, measured in row["suites"].items():
            bound = measured["upper_bound_95"]
            if bound is not None:
                lines.append(f"- {code} · {arm} · {measured['violations']}/{measured['evaluated']} · {bound:.2%}")
    lines += ["", "## Interpretation", "",
              "- E1a uses a mock reader. E1c public-only search reads are inapplicable to loopback.",
              "- E2 compact Markdown and structured rows have different delivery costs and scoring criteria.",
              "- E3 uses matching navigation limits. E5 scores PDF text as delivered, including line breaks.",
              "- E4 is a loopback smoke test. E6 proxy evidence covers HTTP/1 only.",
              "- E7 compares one binary with itself. Cross-version and long-term behavior remain unmeasured.",
              "- Search allocation uses a fixed reader. Compact guidance measures explicit cues.",
              f"- Compact MCP action checks passed {sum(result['fetch_actions'].values())}/{len(ACTIONS)}.",
              "", "## Remaining evidence", ""]
    lines += [f"- {gap}" for gap in result["unmeasured"]]
    if result["failed_controls"]:
        lines += ["", "## Failed controls", "", *(f"- {row}" for row in result["failed_controls"])]
    return "\n".join(lines) + "\n"


def write(path: Path, value: dict) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8")


def run(binary: Path, output: Path, corpus: Path | None = None, *,
        qualify_package: bool = False, verify_os_egress: bool = False) -> int:
    if Path.cwd().resolve() != ROOT:
        raise ec.ContractError("run from the checkout root")
    if qualify_package and (corpus is not None or output.is_relative_to(ROOT)):
        raise ec.ContractError("package mode needs external output and measures its own Rust controls")
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    prepared = corpus_controls.prepare_release(binary) if qualify_package else None
    candidate = prepared.candidate if prepared else ec.collect_binary_provenance(binary, repo_dir=ROOT)
    if not candidate["build_id"] or candidate["git_rev"] == "unknown":
        raise ec.ContractError("missing candidate build ID or working revision")
    frozen = offline_gate.freeze(output, prepared, verify_os_egress) if prepared else None
    rustc = subprocess.run(["rustc", "-vV"], text=True, capture_output=True, check=True, timeout=30)
    reports, runs = {}, {}
    if prepared or corpus:
        source = corpus_controls.measure_release(prepared) if prepared else json.loads(corpus.read_bytes())
        check_report(CORPUS, source, candidate)
        reports["corpus"] = source
        write(output / "corpus.json", source)
    for study in STUDIES:
        generated, cost = execute(study, binary, candidate, verify_os_egress=verify_os_egress)
        for key, report in generated.items():
            write(output / f"{key}.json", report)
        runs[study.key] = cost
        reports.update(generated)
        print(f"{study.key} complete in {cost['elapsed_us'] / 1e6:.2f} s", flush=True)
    final = ec.collect_binary_provenance(binary, repo_dir=ROOT)
    if any(candidate[key] != final[key] for key in IDENTITY):
        raise ec.ContractError("candidate or revision changed during evaluation")
    envelopes = list(reports.values())
    card = scorecard.build_scorecard(envelopes, require_pleb_binary=True,
                                     qualification_manifest=frozen.manifest if frozen else None)
    write(output / "e8.json", card)
    gaps = [*card["qualification_gaps"], "CEF OS observations",
            "Live publishers, held-out reader generalization and model calibration",
            "Native deployment, long-running soak and cross-version checks"]
    if "corpus" not in reports:
        gaps.append("Candidate corpus and untyped-error controls")
    if not verify_os_egress or reports["e6-egress"]["arms"][0]["summary"]["counts"]["unknown"]:
        gaps.append("Default Cronet OS observation")
    actions = reports["guidance"]["metadata"]["fetch_actions"]
    failures = [f"MCP {name}" for name, passed in actions.items() if not passed]
    status = card["internal_gate_status"]
    if frozen:
        frozen.verify(output, prepared)
        failures += offline_gate.validate(frozen.protocol["studies"], candidate, envelopes)
        if status == "pass" and any(arm["summary"]["counts"]["unknown"] for report in envelopes
                                    for arm in report["arms"]):
            status = "unknown"
            gaps.append("Incomplete reference or smoke controls")
        for name, report in {**reports, "e8": card}.items():
            offline_gate.equal(json.loads((output / f"{name}.json").read_bytes()), report, f"persisted {name}")
    result = {
        "candidate": candidate, "finished_at_utc": ec.utc_now_iso(),
        "host": {"os": platform.system(), "arch": platform.machine(), "python": platform.python_version(),
                 "rustc": rustc.stdout.strip()},
        "mode": "offline-package" if frozen else "offline-diagnostic",
        "hard_status": "fail" if failures else status, "failed_controls": failures,
        "runs": runs, "unmeasured": gaps, "fetch_actions": actions,
        "studies": {key: summarize(report) for key, report in reports.items()},
        "report_sha256": {key: ec.sha256_file(output / f"{key}.json") for key in [*reports, "e8"]},
    }
    if frozen:
        result["report_sha256"].update(frozen.hashes)
    write(output / "summary.json", result)
    (output / "summary.md").write_text(render(result, card), encoding="utf-8")
    print(output / "summary.md")
    return int(result["hard_status"] == "fail" or (qualify_package and result["hard_status"] != "pass"))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True, help="A new directory for this run")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--corpus-report", type=Path, help="Diagnostic receipt from bench.corpus_controls")
    mode.add_argument("--qualify-package", action="store_true",
                      help="Bind release artifacts and a reviewed manifest before measuring, require a complete pass")
    parser.add_argument("--verify-os-egress", action="store_true",
                        help="Attempt the scoped Linux packet or macOS process observation")
    args = parser.parse_args()
    try:
        return run(args.pleb_bin.resolve(), args.out_dir.resolve(), args.corpus_report,
                   qualify_package=args.qualify_package, verify_os_egress=args.verify_os_egress)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    raise SystemExit(main())
