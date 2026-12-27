"""Exercise the negotiated MCP matrix and a synthetic search ledger in temporary homes."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from itertools import product
import json
from pathlib import Path
import stat
import statistics
import subprocess
from threading import Barrier
from time import monotonic_ns

from bench.eval_contract import isolated_state_dir, pleb_env, sha256_bytes, sha256_file


VERSIONS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")
CORE = {"pleb_fetch", "pleb_search", "pleb_status"}
FULL = CORE | {"pleb_map", "pleb_crawl", "pleb_extract", "pleb_evidence"}
COSTS = {"exa": 1, "brave": 1, "serper": 1, "tavily": 1, "firecrawl": 2}


def require(condition, context):
    if not condition:
        raise RuntimeError(context)


def negotiate(binary, root, document, version, profile, public):
    cmd = [binary, "mcp", "--no-daemon", "--profile", profile]
    if public:
        cmd.append("--public-only")
    maximum = "x" * 1022  # JSON string including quotes occupies 1,024 bytes.
    calls = [
        (1, "initialize", {"protocolVersion": version, "capabilities": {},
                           "clientInfo": {"name": "fixture", "version": "1"}}),
        (maximum, "tools/list", {}),
        (maximum + "x", "tools/list", {}),
        (3, "ping", {}),
        (4, "tools/call", {"name": "pleb_status", "arguments": {}}),
    ]
    if profile == "full":
        arguments = {"content": document, "content_type": "text/html",
                     "structure": "1:3", "expected_sha256": sha256_bytes(document.encode())}
        calls.append((5, "tools/call", {"name": "pleb_extract", "arguments": arguments}))
    requests = [dict(jsonrpc="2.0", id=i, method=m, params=p) for i, m, p in calls]
    requests.insert(1, dict(jsonrpc="2.0", method="notifications/initialized", params={}))
    data = b"".join(json.dumps(r, separators=(",", ":")).encode() + b"\n" for r in requests)
    result = subprocess.run(cmd, env=pleb_env(root), input=data, check=True,
                            capture_output=True, timeout=20)
    lines = result.stdout.splitlines(keepends=True)
    replies = [json.loads(line) for line in lines]
    by_id = {r["id"]: r for r in replies}
    context = (version, profile, public)
    require(len(by_id) == len(replies) == len(calls), ("correlation", context))
    require(all(r["jsonrpc"] == "2.0" for r in replies), ("envelope", context))
    require(by_id[1]["result"]["protocolVersion"] == version, ("revision", context))
    require(by_id[None]["error"]["code"] == -32600 and by_id[3]["result"] == {},
            ("recovery after oversized id", context))
    tools = by_id[maximum]["result"]["tools"]
    expected = FULL if profile == "full" else CORE
    require(len(tools) == len(expected) and {t["name"] for t in tools} == expected,
            ("discovery", context))
    wire = next(line for line, r in zip(lines, replies) if r["id"] == maximum)
    require(wire.endswith(b"\n") and len(wire) < (12288 if profile == "full" else 4096),
            ("catalog bytes", context, len(wire)))
    status = by_id[4]["result"]
    require(not status["isError"] and ("structuredContent" in status) == (version in VERSIONS[:2]),
            ("status", context))
    if profile == "full":
        row = by_id[5]["result"]
        text = "\n".join(x["text"] for x in row["content"] if x["type"] == "text")
        require(not row["isError"] and "structuredContent" not in row
                and all(t in text for t in ("North", "09:40", "$15")), ("extract", context))
    require(not (root / "daemon.sock").exists(), ("unexpected daemon", context))
    return len(wire)


def populate(ledger, count):
    """Seed valid one-time grants with count unexpired holds per provider."""
    book = ledger["book"]
    for provider, cost in COSTS.items():
        grant = ledger["providers"][provider]
        keys = [format(i, "016x") for i in range(min(count, 64))]
        book["accounts"][provider] = {
            k: dict(confirmed=0, report=None, revision=0) for k in keys
        }
        for i in range(count):
            book["next_id"] += 1
            book["pending"][str(book["next_id"])] = dict(
                provider=provider, key=keys[i % len(keys)], cost=cost,
                started=grant["declared_at_epoch_secs"], grant=grant["spent_period_key"],
                report_end=None, expires=None, confirmed_at_start=0,
            )


def pressure(binary, root, count, width):
    env = dict(pleb_env(root), PLEB_NO_DAEMON="1")

    def call(*args):
        proc = subprocess.run([binary, "auth", "budget", *args, "--json"], env=env, check=True,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=15)
        return json.loads(proc.stdout)

    for provider in COSTS:
        call(provider, "--once", "4096", "--free")
    path = root / "search-credits.json"
    seed = json.loads(path.read_bytes())
    if count:
        populate(seed, count)
        path.write_text(json.dumps(seed, separators=(",", ":")), encoding="utf-8")
    call("--policy", "balanced")
    before = path.stat()
    gate = Barrier(width, timeout=15)

    def writer(index):
        gate.wait()
        times = []
        for i in range(20):
            start = monotonic_ns()
            call("--policy", ("balanced", "free-only")[(i + index) % 2])
            times.append(round((monotonic_ns() - start) / 1e6, 3))
        return times

    with ThreadPoolExecutor(width) as pool:
        start = monotonic_ns()
        latencies = sorted(x for series in pool.map(writer, range(width)) for x in series)
        elapsed = (monotonic_ns() - start) / 1e9
    saved = json.loads(path.read_bytes())
    require(all(saved[k] == seed[k] for k in ("version", "providers", "book")), "lost accounting")
    require(all(stat.S_IMODE(s.st_mode) == 0o600 for s in (before, path.stat())), "ledger mode")
    holds = count * len(COSTS)
    require(len(saved["book"]["pending"]) == holds, "incorrect load")
    if holds:
        call("exa", "--resolve", "1", "--charged")
        charged = json.loads(path.read_bytes())
        pending = saved["book"]["pending"].copy()
        del pending["1"]
        require(charged["book"]["pending"] == pending
                and charged["providers"]["exa"]["spent"] == 1, "settlement")
    return dict(holds=holds, bytes=before.st_size, workers=width, attempts=len(latencies),
                elapsed_s=round(elapsed, 4), median_ms=statistics.median(latencies),
                p95_ms=latencies[(95 * len(latencies) + 99) // 100 - 1],
                peak_ms=max(latencies), sample_ms=latencies)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    binary = parser.parse_args().pleb_bin.resolve(strict=True)
    digest = sha256_file(binary)
    examples = Path(__file__).resolve().parents[1] / "tests/golden/contracts-v2.json"
    document = json.loads(examples.read_bytes())["document"]
    sessions, samples = [], []
    for version, profile, public in product(VERSIONS, ("core", "full"), (False, True)):
        with isolated_state_dir() as root:
            size = negotiate(binary, root, document, version, profile, public)
            sessions.append([version, profile, public, size])
    for count, width in product((0, 1, 512), (1, 4)):
        with isolated_state_dir() as root:
            samples.append(pressure(binary, root, count, width))
    require(sha256_file(binary) == digest, "binary changed during measurement")
    print(json.dumps(dict(sha256=digest, sessions=sessions, samples=samples)))


if __name__ == "__main__":
    main()
