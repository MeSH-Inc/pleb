"""Run every offline contract test against one explicit build of pleb."""

import argparse
import os
from pathlib import Path
import shutil
import unittest


MODULES = (
    "bench.test_eval_contract",
    "bench.test_scorecard",
    "bench.test_offline_qualification",
    "bench.eval_e1.test_e1",
    "bench.structural.test_e2",
    "bench.structural.test_relationship_study",
    "bench.eval_e3.test_e3",
    "bench.eval_e4.test_e4",
    "bench.eval_e5.test_e5",
    "bench.eval_e6.test_e6",
    "bench.eval_e7.test_e7",
    "bench.test_release_qualification",
    "bench.test_fuzz_witnesses",
    "bench.test_mcp_guidance",
    "bench.test_search_allocation",
    "bench.test_read_recovery",
)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True, type=Path)
    binary = parser.parse_args().pleb_bin.absolute()
    if binary.name != "pleb" or not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error("expected an executable named pleb at --pleb-bin")

    # Several standalone CLI tests discover pleb by name. Limit the path
    # change to this process and verify resolution before loading tests.
    os.environ["PATH"] = os.pathsep.join((str(binary.parent), os.environ["PATH"]))
    if shutil.which("pleb") != str(binary):
        parser.error("the requested pleb executable did not win PATH resolution")
    print(f"Testing {binary}", flush=True)
    suite = unittest.defaultTestLoader.loadTestsFromNames(MODULES)
    result = unittest.TextTestRunner().run(suite)
    if not result.testsRun or result.skipped:
        raise SystemExit(f"Incomplete contracts. Ran {result.testsRun}, skipped {result.skipped}")
    return int(not result.wasSuccessful())


if __name__ == "__main__":
    raise SystemExit(main())
