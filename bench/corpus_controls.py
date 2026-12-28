"""Run only the protected corpus and the two AST error checks with guarded Cargo."""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import os
from pathlib import Path
import platform
import re
import shutil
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
VERSION = "corpus-controls-v2"
INLINE_CASES = 7
WAVE_INPUTS = "11e35a66969ab2b8c8b8c52f605696206244fca10e80d94883b467c430f17d16"


def protected_html_count() -> int:
    # The reviewed cohort digest covers both this manifest and the HTML files.
    return len((ROOT / "tests/corpus_evaluation/ratchet.txt").read_text().splitlines())


def cohort() -> str:
    tests = ROOT / "tests"
    files = [tests / "corpus_evaluation.rs", tests / "daemon_tests.rs",
             *sorted((tests / "corpus_evaluation").glob("*.*")), *sorted((tests / "corpus").glob("*.html"))]
    return ec.sha256_json([(p.relative_to(ROOT).as_posix(), ec.sha256_file(p)) for p in files])


def artifacts(stdout: str, target: Path, features: list[str], *,
              release: bool = False, tests: bool = True) -> dict[str, Path]:
    expected = {"pleb": "src/main.rs", "corpus_evaluation": "tests/corpus_evaluation.rs",
                "daemon_tests": "tests/daemon_tests.rs"}
    if not tests:
        expected = {"pleb": expected["pleb"]}
    folder = target / ("release" if release else "debug")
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
                or event["features"] != features or not path.is_file() or not path.is_relative_to(folder)
                or (release and (event["profile"].get("opt_level") != "s"
                                 or event["profile"].get("debug_assertions") is not False))
                or (test and release and path.parent != folder / "deps")):
            raise ec.ContractError("unexpected compiler artifact or feature set")
        found[name] = path
    if found.keys() != expected.keys() or len(builds) != 1 or builds[0] is not True:
        raise ec.ContractError("missing or unsuccessful compiler artifact record")
    if found["pleb"] != folder / "pleb":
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
    if counted != html or inline != INLINE_CASES or total != counted + inline or passed > total:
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


@dataclass(frozen=True)
class Prepared:
    binary: Path
    tests: dict[str, Path]
    candidate: dict
    runtime: dict
    inputs: str


def external_target() -> Path:
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
    if target.is_relative_to(ROOT):
        raise ec.ContractError("use external build storage")
    return target


def build_env(target: Path, state: Path, jobs: int) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLEB_")}
    env.update(PLEB_HOME=str(state), PLEB_NO_HOME_CEF="1", PLEB_NO_KEYCHAIN="1",
               CARGO_BUILD_JOBS=str(jobs), CARGO_TARGET_DIR=str(target))
    return env


def library_hash(binary: Path) -> str | None:
    system = platform.system()
    if system == "Darwin" and platform.machine() == "arm64":
        return None  # The release links the checked-in build input statically.
    suffix = {"x86_64": "linux_amd64", "aarch64": "linux_arm64"}.get(platform.machine())
    if system != "Linux" or not suffix:
        raise ec.ContractError("no supported Cronet package on this host")
    library = binary.with_name("libcronet.so")
    if library.is_symlink() or ec.sha256_file(library) != ec.sha256_file(ROOT / "lib" / suffix / library.name):
        raise ec.ContractError("packaged Cronet library does not match the build input")
    return ec.sha256_file(library)


def developer_id_payload(binary: Path, state: Path, team: str) -> Path:
    """Verify the original and remove only the signature from a disposable copy."""
    if not re.fullmatch(r"[A-Z0-9]{10}", team):
        raise ec.ContractError("invalid Developer ID team")
    requirement = ('anchor apple generic and identifier "pleb" and '
                   f'certificate leaf[subject.OU] = "{team}" and '
                   'certificate leaf[field.1.2.840.113635.100.6.1.13] exists')
    copy = state / "developer-id"
    shutil.copyfile(binary, copy)
    subprocess.run(["codesign", "--verify", "--strict", "--all-architectures",
                    "-R=" + requirement, copy], check=True)
    info = subprocess.run(["codesign", "-dvvv", copy], check=True,
                          capture_output=True, text=True).stderr.splitlines()
    if (not any(line.startswith("CodeDirectory ") and "(runtime)" in line for line in info)
            or not any(line.startswith("Timestamp=") and line[10:].strip() for line in info)):
        raise ec.ContractError("missing hardened runtime or trusted timestamp")
    subprocess.run(["codesign", "--remove-signature", copy], check=True)
    return copy


def verify_package(binary: Path, product: Path, state: Path) -> None:
    """Compare the packaged executable to an independent build without changing either."""
    if binary.name != "pleb" or binary.is_symlink() or product.samefile(binary):
        raise ec.ContractError("expected a relocated pleb release executable")
    expected = ec.sha256_file(binary)
    observed = binary
    staged = state / "pleb"
    shutil.copyfile(product, staged)
    staged.chmod(0o755)
    if platform.system() == "Darwin":
        subprocess.run(["strip", staged], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", staged], check=True)
        if "PLEB_APPLE_TEAM_ID" in os.environ:
            observed = developer_id_payload(binary, state, os.environ["PLEB_APPLE_TEAM_ID"])
            subprocess.run(["codesign", "--remove-signature", staged], check=True)
    elif platform.system() == "Linux":
        subprocess.run(["strip", "--strip-all", staged], check=True)
    else:
        raise ec.ContractError("no package transform on this host")
    if ec.sha256_file(staged) != ec.sha256_file(observed) or ec.sha256_file(binary) != expected:
        raise ec.ContractError("package bytes do not match the release build")


def revision() -> str:
    return subprocess.check_output(["git", "rev-parse", "--short=12", "HEAD"], cwd=ROOT, text=True).strip()


def clean_checkout() -> None:
    subprocess.run(["git", "diff", "--exit-code", "--quiet", "HEAD", "--"], cwd=ROOT, check=True)


def prepare_release(binary: Path) -> Prepared:
    """Freeze a release and the independent Rust controls before looking at any outcomes."""
    target, inputs, rev = external_target(), cohort(), revision()
    clean_checkout()
    if binary.resolve().is_relative_to(target):
        raise ec.ContractError("relocate the package outside Cargo's output directory")
    cargo = str(Path.home() / ".local/bin/cargo")
    shared = ["--locked", "--offline", "--release", "--features", "cronet", "--message-format=json"]
    with ec.isolated_state_dir() as state:
        env = build_env(target, state, 1)
        # Test-only dependencies (notably tokio/test-util) may change Cargo's CLI.
        # Compile the test executables first and use the package for their child processes.
        testing = subprocess.run(
            [cargo, "test", *shared, "--no-run", "--test", "corpus_evaluation", "--test", "daemon_tests"],
            env={**env, "PLEB_CORPUS_BINARY": str(binary)}, cwd=ROOT, stdout=subprocess.PIPE,
            text=True, check=True,
        )
        tests = artifacts(testing.stdout, target, ["cronet"], release=True)
        tests.pop("pleb")
        production = subprocess.run(
            [cargo, "build", *shared], env={**env, "PLEB_RELEASE_RPATH": "1"}, cwd=ROOT,
            stdout=subprocess.PIPE, text=True, check=True,
        )
        product = artifacts(production.stdout, target, ["cronet"], release=True, tests=False)["pleb"]
        verify_package(binary, product, state)
        library = library_hash(binary)
        runtime = {"profile": "release", "jobs": 1, "test_binaries": hashes(tests),
                   "cargo_binary_sha256": ec.sha256_file(product), "libcronet_sha256": library}
        candidate = ec.collect_binary_provenance(binary, repo_dir=ROOT)
        if (candidate["git_rev"] != rev or not candidate["build_id"]
                or candidate["features"] != ["cronet"] or cohort() != inputs):
            raise ec.ContractError("candidate does not match prepared checkout")
        clean_checkout()
        return Prepared(binary, tests, candidate, runtime, inputs)


def hashes(paths: dict[str, Path]) -> dict[str, str]:
    return {name: ec.sha256_file(path) for name, path in paths.items()}


def check_prepared(prepared: Prepared) -> None:
    clean_checkout()
    if (prepared.inputs != cohort() or prepared.candidate["git_rev"] != revision()
            or prepared.candidate["binary_sha256"] != ec.sha256_file(prepared.binary)
            or prepared.runtime["libcronet_sha256"] != library_hash(prepared.binary)
            or prepared.runtime["test_binaries"] != hashes(prepared.tests)):
        raise ec.ContractError("prepared release, control executable or input changed")


def measure_release(prepared: Prepared) -> dict:
    check_prepared(prepared)
    with ec.isolated_state_dir() as state:
        start = perf_counter_ns()
        observed = [
            subprocess.run([path, "--nocapture", "--test-threads=1", "--exact", *TESTS],
                           env=ec.pleb_env(state), cwd=ROOT, capture_output=True, text=True, timeout=180)
            for path in prepared.tests.values()
        ]
        elapsed = (perf_counter_ns() - start) // 1000
    check_prepared(prepared)
    return evidence(prepared.candidate, prepared.runtime, prepared.inputs,
                    "\n".join(p.stdout for p in observed), "\n".join(p.stderr for p in observed),
                    int(any(p.returncode != 0 for p in observed)), elapsed)


def run(cronet: bool) -> dict:
    target = external_target()
    features = ["cronet"] if cronet else []
    args = [str(Path.home() / ".local/bin/cargo"), "test", "--offline", "--locked", "--no-fail-fast",
            "--test", "corpus_evaluation", "--test", "daemon_tests", "--message-format=json"]
    if cronet:
        args += ["--features", "cronet"]
    args += ["--", "--nocapture", "--test-threads=1", "--exact", *TESTS]
    rev = revision()
    inputs = cohort()
    with ec.isolated_state_dir() as state:
        # Keep host build admission, Cargo home and the selected Rust toolchain.
        env = build_env(target, state, 2)
        start = perf_counter_ns()
        proc = subprocess.run(args, env=env, cwd=ROOT, capture_output=True, text=True)
        elapsed = (perf_counter_ns() - start) // 1000
    paths = artifacts(proc.stdout, target, features)
    candidate = ec.collect_binary_provenance(paths.pop("pleb"), repo_dir=ROOT)
    if (candidate["git_rev"] != rev or not candidate["build_id"] or candidate["features"] != features
            or cohort() != inputs):
        raise ec.ContractError("changed revision, corpus, features or unknown build ID")
    runtime = {"test_binaries": hashes(paths), "profile": "test", "jobs": 2}
    return evidence(candidate, runtime, inputs, proc.stdout, proc.stderr, proc.returncode, elapsed)


def evidence(candidate: dict, runtime: dict, inputs: str, stdout: str, stderr: str,
             returncode: int, elapsed: int) -> dict:
    if single(r"^\[CORPUS-CANDIDATE\] ([a-f0-9]{64})$", stderr) != candidate["binary_sha256"]:
        raise ec.ContractError("corpus executable differs from candidate")
    cases, metrics = grade(stdout, stderr, returncode, protected_html_count())
    arm = ec.make_arm(
        arm_id="pleb-corpus", **candidate, custody_class="local_zero_telemetry", cases=cases,
        runtime_config=runtime,
        summary_metrics=metrics,
        confidence_bounds={
            "ratchet_rate": ec.clopper_pearson_ci(metrics["ratchet_passed"], metrics["ratchet_total"]),
            "metamorphic_loss_rate": ec.clopper_pearson_ci(metrics["metamorphic_silent_losses"], 559),
        },
    )
    return ec.make_envelope(
        suite="corpus_evaluation", cohort_id=VERSION, cohort_sha256=inputs, split="synthetic",
        scorer_version=VERSION, tokenizer="none", arms=[arm], expected_case_ids=list(TESTS),
        metadata={"redacted": True, "elapsed_us": elapsed, "includes_build": runtime["profile"] == "test",
                  "rustc": subprocess.check_output(["rustc", "-vV"], text=True, cwd=ROOT).strip(),
                  "wave_inputs": WAVE_INPUTS, "scope": "Five named Rust controls, no general judge calibration."},
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--features", choices=("cronet",))
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--packaged-bin", type=Path, help="Relocated native Cronet release executable")
    args = parser.parse_args()
    try:
        if args.packaged_bin:
            evidence = measure_release(prepare_release(args.packaged_bin.absolute()))
        else:
            evidence = run(args.features == "cronet")
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        parser.error(str(exc))
    args.out.write_text(json.dumps(evidence, indent=2, allow_nan=False) + "\n")
    arm = evidence["arms"][0]
    print(arm["binary_sha256"], arm["summary"]["metrics"])
    return int(arm["summary"]["counts"]["fail"] > 0)


if __name__ == "__main__":
    raise SystemExit(main())
