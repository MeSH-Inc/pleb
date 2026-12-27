#!/usr/bin/env python3
"""Compare a private calendar module and a private path crate in disposable exports."""

import argparse
import io
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
from pathlib import Path


BASE = "a6f2b0ae7987811daeeee80ba68e6927549b8409"
REPO = Path(__file__).resolve().parents[2]
BUILD = Path("/Volumes/rabbitx10/build/pleb-workers")
BIN = Path.home() / ".local/bin"
CARGO = BIN / "cargo"
LOCKED = ["--offline", "--locked"]
LEAF = "src/calendar.rs"
CONSUMER = "src/search/state.rs"


def emit(**row):
    print(json.dumps(row, sort_keys=True), flush=True)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def edit(path, before, after):
    source = path.read_text()
    require(source.count(before) == 1, f"unexpected input in {path}: {before}")
    path.write_text(source.replace(before, after))
    return source


def prepare(root, variant, archive):
    with tarfile.open(fileobj=io.BytesIO(archive)) as tree:
        tree.extractall(root, filter="data")
    # Same public exception for the single external HTTP-date consumer.
    edit(
        root / "src/http_evidence.rs",
        "use crate::calendar::{now_unix_secs, parse_http_date_unix};",
        "use crate::calendar::now_unix_secs;\npub use crate::calendar::parse_http_date_unix;",
    )
    edit(
        root / "tests/transport_tests/page_cache.rs",
        "use pleb::calendar::parse_http_date_unix;",
        "use pleb::http_evidence::parse_http_date_unix;",
    )
    declaration = "pub(crate) mod calendar;"
    leaf = root / LEAF
    if variant == "crate":
        declaration = "pub(crate) use pleb_calendar as calendar;"
        package = root / "src/calendar"
        package.mkdir()
        leaf = leaf.rename(package / "lib.rs")
        (package / "Cargo.toml").write_text(
            '[package]\nname = "pleb-calendar"\nversion = "0.0.0"\n'
            'edition = "2021"\nrust-version = "1.92"\npublish = false\n'
            '[lib]\npath = "lib.rs"\n'
        )
        with (root / "Cargo.toml").open("a") as manifest:
            manifest.write(
                '\n[dependencies.pleb-calendar]\npath = "src/calendar"\n'
                '\n[workspace]\nmembers = ["src/calendar"]\n'
                'default-members = [".", "src/calendar"]\nresolver = "2"\n'
            )
        # Rust under src/ already participates in the daemon's build identity.
        edit(
            root / "build.rs",
            '    "cef/reveal_script.js",',
            '    "src/calendar/Cargo.toml",\n    "cef/reveal_script.js",',
        )
    edit(root / "src/lib.rs", "#[doc(hidden)]\npub mod calendar;", declaration)
    return leaf


def environment(target, home):
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("CARGO_PROFILE_", "CARGO_BUILD_", "CARGO_TARGET_"))
        and k not in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_INCREMENTAL")
    }
    # Keep rustc inside the supervised process tree even on a host using sccache.
    env.update(
        CARGO_TARGET_DIR=str(target),
        CARGO_BUILD_JOBS="2",
        RUSTC_WRAPPER="",
        RUSTC_WORKSPACE_WRAPPER="",
        CARGO_NET_OFFLINE="true",
        PLEB_HOME=str(home),
        PLEB_NO_HOME_CEF="1",
        PLEB_NO_KEYCHAIN="1",
        MACOSX_DEPLOYMENT_TARGET="14.0",
        LC_ALL="C",
    )
    return env


def command(root, env, args, *, timed=False, failure=None):
    cmd = [CARGO, *args]
    # Allow another queued job to acquire admission between invocations.
    # This delay, like any other time outside /usr/bin/time, is unscored.
    if args[0] != "tree":
        time.sleep(5)
    if timed:
        # Wait for both guards before starting the clock. The standard Cargo
        # wrapper inherits the admitted slot and retains its storage checks.
        cmd = [
            BIN / "with-host-build-admission",
            "--wait",
            "--",
            BIN / "build-resource-guard",
            "--",
            "/usr/bin/time",
            "-lp",
            *cmd,
        ]
    result = subprocess.run(cmd, cwd=root, env=env, text=True, capture_output=True)
    diagnostic = result.stdout + result.stderr
    if failure:
        require(
            result.returncode != 0 and failure in diagnostic,
            f"expected {failure}: {diagnostic[-4000:]}",
        )
    else:
        require(result.returncode == 0, f"{args}: {diagnostic[-4000:]}")
    return result


def resolve(root, env, variant):
    # Cargo may add the local package only. Check every version, checksum and
    # dependency list before timing anything with the resulting locked graph.
    lock = root / "Cargo.lock"
    expected = tomllib.loads(lock.read_text())["package"]
    if variant == "crate":
        pleb = next(p for p in expected if p["name"] == "pleb")
        pleb["dependencies"] = sorted([*pleb["dependencies"], "pleb-calendar"])
        expected.append({"name": "pleb-calendar", "version": "0.0.0"})
        expected.sort(key=lambda p: p["name"])
    tree = command(
        root,
        env,
        [
            "tree",
            "--offline",
            "-p",
            "pleb",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p} {f}",
            "--no-dedupe",
        ],
    )
    require(tomllib.loads(lock.read_text())["package"] == expected, "dependency graph changed")
    # Workspace membership can change feature selection even on a locked graph.
    return {
        line.rstrip()
        for line in tree.stdout.splitlines()
        if not line.startswith(("pleb ", "pleb-calendar "))
    }


def measure(root, target, env, variant, pair, phase):
    release = phase == "release"
    profile = target / ("release" if release else "debug")
    cold = phase in ("clean", "release")
    require(profile.exists() != cold, f"unexpected profile state at {phase}")
    args = ["build", *LOCKED, "--bin", "pleb", "--message-format=json"]
    if release:
        args.append("--release")
    start = time.monotonic()
    result = command(root, env, args, timed=True)
    elapsed = time.monotonic() - start
    wall = float(re.search(r"^real\s+([0-9.]+)$", result.stderr, re.M)[1])
    rss = int(re.search(r"^\s*(\d+)\s+maximum resident set size$", result.stderr, re.M)[1])
    local = []
    dependencies = 0
    for msg in map(json.loads, result.stdout.splitlines()):
        if msg["reason"] != "compiler-artifact" or msg["fresh"]:
            continue
        artifact = msg["target"]
        if Path(artifact["src_path"]).is_relative_to(root):
            local.append(artifact["name"] + "/" + artifact["kind"][0])
        else:
            dependencies += 1
    require(cold == bool(dependencies), f"unexpected registry rebuilds: {dependencies}")
    require("pleb/bin" in local and "pleb/lib" in local, f"missing pleb rebuild: {local}")
    require(
        ("pleb_calendar/lib" in local) == (variant == "crate" and phase != "consumer"),
        f"unexpected leaf rebuild: {local}",
    )
    emit(
        pair=pair,
        variant=variant,
        phase=phase,
        wall_s=wall,
        max_rss_bytes=rss,
        outside_timer_s=round(elapsed - wall, 2),
        rebuilt=sorted(local),
        dependency_artifacts=dependencies,
        binary_bytes=(profile / "pleb").stat().st_size,
    )


def measurements(root, target, env, leaf, variant, pair):
    def run(phase):
        measure(root, target, env, variant, pair, phase)

    run("clean")
    original = edit(leaf, "hour > 23", "hour >= 24")
    run("leaf")
    consumer = root / CONSUMER
    previous = edit(consumer, "let delta = target_secs.", "let delta: u64 = target_secs.")
    run("consumer")
    leaf.write_text(original)
    consumer.write_text(previous)
    run("release")


def checks(root, env, leaf, variant):
    env["PLEB_UPDATE_GOLDENS"] = "0"
    env["CARGO_TERM_COLOR"] = "never"
    for args, cases in [
        (
            ["--lib"],
            [
                "civil_and_days_round_trip_across_leap_and_century_boundaries",
                "rfc3339_and_http_date_parsing_preserve_exact_semantics",
            ],
        ),
        (
            ["--test", "transport_tests", "--test", "architecture_dag", "--test", "cli_tests"],
            [
                "multi_hop_monotonic_reduction_and_three_custody_owners_stay_independent",
                "architecture_module_dag_blocks_new_reverse_edges",
                "schema_cli_is_offline_and_deterministic",
                "contract_golden_snapshots_are_current",
            ],
        ),
    ]:
        result = command(root, env, ["test", *LOCKED, *args, "--", *cases])
        for case in cases:
            require(f"{case} ... ok" in result.stdout, f"test was not discovered: {case}")
        emit(variant=variant, passed=cases)

    # Local archive production only. No publish, network or install step.
    denial = "dependency `pleb-calendar` does not specify a version"
    package = command(
        root,
        env,
        ["package", *LOCKED, "--no-verify", "-p", "pleb"],
        failure=denial if variant == "crate" else None,
    )
    emit(variant=variant, archive_created=package.returncode == 0)

    # Both roots are private. A sibling binary still shares every direct
    # package dependency, which is a different boundary from a library user.
    probe = root / "src/bin/foundation_probe.rs"
    probe.parent.mkdir(exist_ok=True)
    build = ["build", *LOCKED, "--bin", "foundation_probe"]
    probe.write_text("fn main() { let _ = pleb::calendar::calendar_date(1970, 1, 1); }\n")
    command(root, env, build, failure="error[E0603]")
    probe.write_text("fn main() { let _ = pleb_calendar::calendar_date(1970, 1, 1); }\n")
    command(root, env, build, failure="error[E0433]" if variant == "module" else None)
    probe.unlink()

    # A reverse edge either fails compilation or compiles and fails the gate.
    with leaf.open("a") as source:
        source.write("\nfn upward(bytes: &[u8]) -> String { crate::fetch::sha256_hex(bytes) }\n")
    denial = (
        "error[E0433]" if variant == "crate" else "calendar (foundation, L0) -> fetch (fetch, L7)"
    )
    command(
        root,
        env,
        [
            "test",
            *LOCKED,
            "--test",
            "architecture_dag",
            "--",
            "architecture_module_dag_blocks_new_reverse_edges",
        ],
        failure=denial,
    )
    emit(
        variant=variant,
        private_root="E0603",
        direct_dependency=variant == "crate",
        upward_denial=denial,
    )
    if variant == "crate":
        # A change of spelling to pleb::fetch cannot grant access either.
        # The dependency graph itself must resolve before compilation.
        with (leaf.parent / "Cargo.toml").open("a") as manifest:
            manifest.write('\n[dependencies.pleb]\npath = "../.."\n')
        command(root, env, ["tree", *LOCKED], failure="cyclic package dependency")
        emit(variant=variant, dependency_cycle_rejected=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["measure", "check"])
    args = parser.parse_args()
    require(sys.platform == "darwin" and BUILD.is_dir(), "requires the guarded Mac build volume")
    os.umask(0o077)
    archive = subprocess.check_output(["git", "archive", BASE], cwd=REPO)
    emit(
        revision=BASE,
        mode=args.mode,
        system=platform.platform(),
        rustc=subprocess.check_output(["rustc", "--version"], text=True).strip(),
        cargo=subprocess.check_output([CARGO, "--version"], text=True).strip(),
        jobs=2,
    )
    order = ["module", "crate"]
    if args.mode == "measure":
        order += ["crate", "module"]
    baseline = None
    for i, variant in enumerate(order):
        with tempfile.TemporaryDirectory(dir=BUILD, prefix="pleb-foundation-") as directory:
            root, target = Path(directory) / "source", Path(directory) / "build"
            home = Path(f"/tmp/pleb-t-{os.getpid()}-{i}")
            home.mkdir(mode=0o700)
            try:
                env = environment(target, home)
                leaf = prepare(root, variant, archive)
                activated = resolve(root, env, variant)
                if baseline is None:
                    baseline = activated
                    emit(registry_feature_sets=len(baseline))
                require(
                    activated and activated == baseline, "activated dependency features changed"
                )
                if args.mode == "measure":
                    measurements(root, target, env, leaf, variant, 1 + i // 2)
                else:
                    checks(root, env, leaf, variant)
            finally:
                shutil.rmtree(home)


if __name__ == "__main__":
    main()
