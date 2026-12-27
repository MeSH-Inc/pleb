"""Run only the protected corpus and the two AST error checks with guarded Cargo."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
from time import perf_counter_ns

from bench import eval_contract as ec

ROOT = Path(__file__).resolve().parents[1]
RATCHET = "corpus_evaluation_scorecard"
WAVE = "metamorphic::wave2_silent_losses"
UNTYPED = "adversarial_zero_untyped_error_matches_in_transport_and_daemon"
TESTS = {
    RATCHET: "V4",
    "metamorphic::structure_controls": "V4",
    WAVE: "V2",
    UNTYPED: "V4",
    "ast_error_gate_catches_violations_after_inline_cfg_test_and_allows_test_only_items": "V4",
}
VERSION = "corpus-controls-v1"
WAVE_INPUTS = "11e35a66969ab2b8c8b8c52f605696206244fca10e80d94883b467c430f17d16"


def cohort() -> str:
    tests = ROOT / "tests"
    files = [tests / "corpus_evaluation.rs", tests / "daemon_tests.rs",
             *sorted((tests / "corpus_evaluation").glob("*.*")), *sorted((tests / "corpus").glob("*.html"))]
    return ec.sha256_json([(p.relative_to(ROOT).as_posix(), ec.sha256_file(p)) for p in files])


def artifacts(stdout: str, target: Path, features: list[str]) -> dict[str, Path]:
    expected = {"pleb": "src/main.rs", "corpus_evaluation": "tests/corpus_evaluation.rs",
                "daemon_tests": "tests/daemon_tests.rs"}
    found = {}
    builds = []
    for line in stdout.splitlines():
        if not line.startswith("{"):
            continue
        event = json.loads(line)
        if event.get("reason") == "build-finished":
            builds.append(event.get("success"))
        if event.get("reason") != "compiler-artifact" or not event.get("executable"):
            continue
        name = event["target"]["name"]
        if name not in expected:
            continue
        test = name != "pleb"
        path = Path(event["executable"]).resolve()
        if (name in found or event["profile"]["test"] is not test
                or event["target"]["kind"] != (["test"] if test else ["bin"])
                or Path(event["manifest_path"]).resolve() != ROOT / "Cargo.toml"
                or Path(event["target"]["src_path"]).resolve() != ROOT / expected[name]
                or event["features"] != features or not path.is_file() or not path.is_relative_to(target)):
            raise ec.ContractError("unexpected compiler artifact or feature set")
        found[name] = path
    if found.keys() != expected.keys() or len(builds) != 1 or builds[0] is not True:
        raise ec.ContractError("missing or unsuccessful compiler artifact record")
    if found["pleb"] != target / "debug" / "pleb":
        raise ec.ContractError("unexpected candidate executable")
    return found


def single(pattern: str, text: str):
    values = re.findall(pattern, text, re.MULTILINE)
    if len(values) != 1:
        raise ec.ContractError("missing or duplicate Rust control result")
    return values[0]


def grade(stdout: str, stderr: str, returncode: int, html: int) -> tuple[list[dict], dict]:
    names = re.findall(r"^test (\S+) \.\.\. ", stdout, re.MULTILINE)
    summaries = re.findall(r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured;",
                           stdout, re.MULTILINE)
    if len(names) != len(TESTS) or set(names) != TESTS.keys() or len(summaries) != 2:
        raise ec.ContractError("incomplete Rust test selection")
    passing = {name: single(rf"^test {re.escape(name)} \.\.\. (ok|FAILED)$", stdout) == "ok"
               for name in TESTS if name != RATCHET}
    passing[RATCHET] = single(r"^test corpus_evaluation_scorecard \.\.\. \[PROMOTED\][^\n]*\n"
                               r"\[SCORECARD\][^\n]*\n(ok|FAILED)$", stdout) == "ok"
    n_ok = sum(passing.values())
    if (sum(int(s[1]) for s in summaries) != n_ok or sum(int(s[2]) for s in summaries) != len(TESTS) - n_ok
            or any(s[3:] != ("0", "0") or (s[0] == "ok") != (s[2] == "0") for s in summaries)
            or (returncode == 0) != all(passing.values())):
        raise ec.ContractError("Rust test status and process exit disagree")
    counted, inline = map(int, single(r"\[PROMOTED\] html=(\d+) other=(\d+)$", stdout))
    passed, total = map(int, single(r"^\[SCORECARD\] ratchet=(\d+)/(\d+) ", stdout))
    if counted != html or inline != 7 or total != counted + inline or passed > total:
        raise ec.ContractError("protected corpus membership mismatch")
    if single(r"^\[WAVE2-INPUTS\] ([a-f0-9]{64})$", stderr) != WAVE_INPUTS:
        raise ec.ContractError("changed perturbation panel")
    wave = json.loads(single(r"^\[WAVE2\] (.*)$", stderr))
    # Alternative acceptance policies see the same inputs. Count the
    # complete-policy panel once and check all four reported denominators.
    for policy in ("complete", "clear", "agree", "no_ui"):
        counts = wave[f"{policy}/all"]
        if not all(type(counts[k]) is int and counts[k] >= 0
                   for k in ("attempts", "accepted", "silent", "flagged", "needless")):
            raise ec.ContractError("invalid perturbation counts")
        if (counts["attempts"] != 559 or counts["accepted"] + counts["flagged"] + counts["needless"] != 559
                or counts["silent"] > counts["accepted"]
                or (passing[WAVE] and (counts["silent"] or counts["flagged"]))):
            raise ec.ContractError("inconsistent perturbation counts")
    complete = wave["complete/all"]
    if passing[RATCHET] and passed != total:
        raise ec.ContractError("ratchet test passed despite reported loss")
    metrics = {
        "ratchet_passed": passed, "ratchet_total": total, "corpus_ratchet_rate": passed / total,
        "metamorphic_variants": complete["attempts"], "metamorphic_silent_losses": complete["silent"],
        "untyped_error_matches": 0 if passing[UNTYPED] else None,
    }
    cases = [
        ec.make_case(name, "pass" if passing[name] else "fail",
                     tier0_observations={code: "pass" if passing[name] else "fail"},
                     tier0_vetoes=[] if passing[name] else [code],
                     failure_reason=None if passing[name] else "Rust assertion failed")
        for name, code in TESTS.items()
    ]
    return cases, metrics


def run(cronet: bool) -> dict:
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
    if target.is_relative_to(ROOT):
        raise ec.ContractError("use external build storage")
    features = ["cronet"] if cronet else []
    args = [str(Path.home() / ".local/bin/cargo"), "test", "--offline", "--locked", "--no-fail-fast",
            "--test", "corpus_evaluation", "--test", "daemon_tests", "--message-format=json"]
    if cronet:
        args += ["--features", "cronet"]
    args += ["--", "--nocapture", "--test-threads=1", "--exact", *TESTS]
    revision = subprocess.check_output(["git", "rev-parse", "--short=12", "HEAD"], cwd=ROOT, text=True).strip()
    inputs = cohort()
    with ec.isolated_state_dir() as state:
        # Keep host build admission, Cargo home and the selected Rust toolchain.
        env = {k: v for k, v in os.environ.items() if not k.startswith("PLEB_")}
        env.update(PLEB_HOME=str(state), PLEB_NO_HOME_CEF="1", PLEB_NO_KEYCHAIN="1",
                   CARGO_BUILD_JOBS="2", CARGO_TARGET_DIR=str(target))
        start = perf_counter_ns()
        proc = subprocess.run(args, env=env, cwd=ROOT, capture_output=True, text=True)
        elapsed = (perf_counter_ns() - start) // 1000
    paths = artifacts(proc.stdout, target, features)
    candidate = ec.collect_binary_provenance(paths.pop("pleb"), repo_dir=ROOT)
    if (candidate["git_rev"] != revision or not candidate["build_id"] or candidate["features"] != features
            or cohort() != inputs):
        raise ec.ContractError("changed revision, corpus, features or unknown build ID")
    html = len((ROOT / "tests/corpus_evaluation/ratchet.txt").read_text().splitlines())
    cases, metrics = grade(proc.stdout, proc.stderr, proc.returncode, html)
    arm = ec.make_arm(
        arm_id="pleb-corpus", **candidate, custody_class="local_zero_telemetry", cases=cases,
        runtime_config={"test_binaries": {k: ec.sha256_file(p) for k, p in paths.items()},
                        "profile": "test", "jobs": 2},
        summary_metrics=metrics,
        confidence_bounds={
            "ratchet_rate": ec.clopper_pearson_ci(metrics["ratchet_passed"], metrics["ratchet_total"]),
            "metamorphic_loss_rate": ec.clopper_pearson_ci(metrics["metamorphic_silent_losses"], 559),
        },
    )
    return ec.make_envelope(
        suite="corpus_evaluation", cohort_id=VERSION, cohort_sha256=inputs, split="synthetic",
        scorer_version=VERSION, tokenizer="none", arms=[arm], expected_case_ids=list(TESTS),
        metadata={"redacted": True, "elapsed_including_build_and_queue_us": elapsed,
                  "rustc": subprocess.check_output(["rustc", "-vV"], text=True, cwd=ROOT).strip(),
                  "wave_inputs": WAVE_INPUTS, "scope": "Five named Rust controls, no general judge calibration."},
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--features", choices=("cronet",))
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        evidence = run(args.features == "cronet")
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        parser.error(str(exc))
    args.out.write_text(json.dumps(evidence, indent=2, allow_nan=False) + "\n")
    arm = evidence["arms"][0]
    print(arm["binary_sha256"], arm["summary"]["metrics"])
    return int(arm["summary"]["counts"]["fail"] > 0)


if __name__ == "__main__":
    raise SystemExit(main())
