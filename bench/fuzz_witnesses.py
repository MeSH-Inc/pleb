"""Replay bounded, deterministic, synthetic libFuzzer inputs without mutation."""
from __future__ import annotations

import argparse
from itertools import product
import json
from pathlib import Path
import re
from time import perf_counter_ns

from bench import eval_contract as ec


def witnesses() -> dict[str, list[bytes]]:
    # Independently toggle every supported latch on every hop. Then vary
    # competing deadlines, explicit vs derived receipts and fallback headers.
    cache = [bytes(12)]
    for hop, bit in product((0, 4, 8), (1, 2, 4, 8, 16, 32, 64)):
        cache.append(bytes(hop) + bytes([bit]) + bytes(11 - hop))
    cache.extend([
        bytes([64, 210, 77, 0, 64, 18, 22, 0, 64, 16, 80, 0]),
        bytes([0, 0, 0, 0, 0, 12, 2, 7, 0, 4, 0, 1]),
        bytes([0, 0, 0, 0, 0, 13, 2, 7, 0, 4, 0, 1]),
        bytes(12) + b"Cache-Control: no-store\n\nSet-Cookie: opaque\n\nETag: final",
    ])
    # The final two bytes select script and line ending for the structured
    # generator. Exercise both independently of the chosen fact values.
    variants = [bytes(v) for v in product((0, 255), (17, 254), (0, 1), (0, 1))]
    yaml = [bytes((3, i, j)) for i, j in product((0, 1, 254, 255), repeat=2)]
    return {
        "fuzz_citation_and_cache": cache,
        "fuzz_feed_and_sitemap": variants,
        "fuzz_markdown_and_data": yaml + [bytes([i]) + v for i, v in product((4, 5, 6), variants)],
    }


def completed(stderr: bytes, inputs: list[Path]) -> bool:
    observed = re.findall(rb"^Executed (.+) in \d+ ms$", stderr, re.MULTILINE)
    return bool(inputs) and observed == [bytes(path) for path in inputs]


def replay(binary: Path, seeds: list[bytes]) -> dict:
    provenance = ec.collect_binary_provenance(binary, tool=binary.name, repo_dir=Path(__file__).parents[1])
    with ec.isolated_state_dir() as state:
        inputs = [state / f"seed-{n}" for n in range(len(seeds))]
        for path, seed in zip(inputs, seeds):
            path.write_bytes(seed)
        command = [str(binary), "-runs=1", "-seed=73", "-timeout=10",
                   f"-artifact_prefix={state}/", *map(str, inputs)]
        start = perf_counter_ns()
        proc, rss = ec.run_child(command, state=state, data=b"", env=ec.pleb_env(state), timeout=60)
        elapsed = perf_counter_ns() - start
        passed = proc.returncode == 0 and completed(proc.stderr, inputs)
    if provenance["binary_sha256"] != ec.sha256_file(binary):
        raise ec.ContractError("witness executable changed during replay")
    return {
        **provenance, "status": "pass" if passed else "fail", "exit_code": proc.returncode,
        "expected": len(seeds), "executed": proc.stderr.count(b"\nExecuted "),
        "seeds_sha256": ec.sha256_json([seed.hex() for seed in seeds]),
        "elapsed_ns": elapsed, "peak_rss_bytes": rss,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    results = [replay(args.bin_dir.resolve() / name, seeds) for name, seeds in witnesses().items()]
    args.out.write_text(json.dumps({"mode": "fixed-input-replay", "results": results}, indent=2) + "\n")
    return int(any(r["status"] != "pass" for r in results))


if __name__ == "__main__":
    raise SystemExit(main())
