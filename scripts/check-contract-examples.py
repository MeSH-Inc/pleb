#!/usr/bin/env python3
"""Replay contract 2 examples against a checkout or relocated binary. All inputs are local."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess

EXAMPLES = Path(__file__).resolve().parents[1] / "tests/golden/contracts-v2.json"
DOCUMENT = """<table>
<tr><th>Route</th><th>Time</th><th>Fare</th></tr>
<tr><th rowspan="2" scope="row">North</th><td>08:10</td><td>$12</td></tr>
<tr><td>09:40</td><td>$15</td></tr>
</table>
"""


def require(condition, message):
    if not condition:
        raise ValueError(message)


def observe(binary, home):
    env = {
        "PATH": os.defpath,
        "HOME": str(home),
        "PLEB_HOME": str(home),
        "PLEB_NO_KEYCHAIN": "1",
        "PLEB_NO_HOME_CEF": "1",
        "PLEB_NO_DAEMON": "1",
    }

    def execute(args, data=b"", code=0):
        proc = subprocess.run([binary, *args], input=data, capture_output=True, cwd=home,
                              env=env, timeout=30)
        require(proc.returncode == code, f"unexpected exit {proc.returncode} for {args}")
        if code:
            require(not proc.stdout and len(proc.stderr.splitlines()) == 1,
                    "failure must return a single error object on stderr")
            return proc.stderr
        return proc.stdout

    def cli(*args, **kwargs):
        return json.loads(execute([*args, "--json"], **kwargs))

    catalog = cli("schema", "status")
    require(catalog["contract_version"] == 2, "expected schema contract 2")
    fresh = cli("session", "migrate")
    entry = cli("auth", "budget", "exa", "--once", "2", "--free")
    current = cli("session", "migrate")
    budget = cli("status")["search_providers"]["exa"]["budget"]
    require(fresh["status"] == "fresh" and current["status"] == "current", "wrong activation")
    require(entry["declared"]["origin"] == "declared" and budget["balance_known"] is True and
            budget["remaining"] == 2 and budget["free"] is True and
            budget["reserved"] == budget["spent"] == 0, "wrong local allowance")
    invalid_history = json.loads(execute(["history", "list", "--jsonl", "--since", "nonsense"], code=6))
    data = DOCUMENT.encode()
    digest = hashlib.sha256(data).hexdigest()
    read = ("extract", "-", "--content-type", "text/html", "--structure", "1:3")
    limited = cli(*read, "--max-bytes", "8", data=data)
    require(not limited["content"] and "row" not in limited["structure"], "split row")
    require(limited["structure"]["acquired_sha256"] == digest, "wrong retry pin")
    amount = limited["structure"]["required_bytes"]
    live = cli(*read, "--max-bytes", str(amount), "--expect-sha256", digest, data=data)
    require(len(live["content"].encode()) == amount and live["structure"]["status"] == "available",
            "wrong retry size")
    mismatch = cli(*read, "--expect-sha256", "0" * 64, data=data, code=8)
    cli("evidence", "init", "routes", "--mcp-access", "read-only")
    preview = cli("evidence", "recover", "routes")
    receipt = cli("evidence", "import", "routes", "-", "--content-type", "text/html",
                  "--expect-sha256", digest, "--allow-mcp-exposure", data=data)
    handle = receipt["citation"]
    saved = cli("evidence", "read", handle, "--structure", "1:3", "--verify-blob")
    require(saved["content"] == live["content"] and
            saved["structure"]["structure_sha256"] == live["structure"]["structure_sha256"],
            "archived row changed")
    cells = saved["structure"]["row"]["cells"]
    require([c["text"] for c in cells] == ["North", "09:40", "$15"] and
            cells[0]["inherited"] and cells[2]["headers"] == [3, 4], "wrong source relationships")
    quote = cli("evidence", "read", cells[2]["citation"], "--verify-blob")
    require(quote["content"] == "$15" and all(quote["integrity"].values()), "bad fare citation")

    protocol = "2025-06-18"
    requests = [("initialize", {"protocolVersion": protocol, "capabilities": {},
                                "clientInfo": {"name": "contract", "version": "2"}})]
    for name, args in [
        ("pleb_extract", {"content": DOCUMENT, "content_type": "text/html", "structure": "1:3",
                          "max_bytes": 8}),
        ("pleb_evidence", {"action": "read", "citation": handle, "structure": "1:3"}),
        ("pleb_status", {}),
    ]:
        requests.append(("tools/call", {"name": name, "arguments": args}))
    wire = b"".join((json.dumps(dict(jsonrpc="2.0", id=i, method=method, params=params)) + "\n").encode()
                    for i, (method, params) in enumerate(requests))
    replies = [json.loads(line) for line in execute(["mcp"], wire).splitlines()]
    require(len(replies) == len(requests) and all(type(r["id"]) is int and r["jsonrpc"] == "2.0"
                                                 for r in replies), "RPC framing")
    by_id = {r["id"]: r["result"] for r in replies}
    require(set(by_id) == set(range(len(requests))) and by_id[0]["protocolVersion"] == protocol,
            "RPC correlation")
    require(all(by_id[i]["isError"] is False for i in (1, 2, 3)), "tool error")
    cut = json.loads(by_id[1]["content"][0]["text"])
    archive = json.loads(by_id[2]["content"][0]["text"])
    require(cut["structure"] == limited["structure"] and len(by_id[1]["content"]) == 1,
            "MCP cut changed")
    require(archive["structure"] == saved["structure"] and
            by_id[2]["content"][1]["text"] == saved["content"], "MCP archive changed")
    require(by_id[3]["structuredContent"]["search_providers"]["exa"]["budget"] == budget,
            "MCP eligibility changed")

    # Preserve the actual citation grammar and ranges. Replace only the per-import snapshot ID.
    portable = json.loads(json.dumps(archive["structure"]).replace(receipt["snapshot_id"], "ev_0123456789abcdef"))
    return {
        "contract_version": catalog["contract_version"], "document": DOCUMENT,
        "cli": {
            "session migrate --json (before configuration)": fresh,
            "session migrate --json (after exa --once 2 --free)": current,
            "status.search_providers.exa.budget": budget,
            "auth budget exa --pending --json": cli("auth", "budget", "exa", "--pending"),
            "history list --jsonl --since nonsense (stderr, exit 6)": invalid_history,
            "extract --structure 1:3 (changed digest, stderr, exit 8)": mismatch,
            "extract --structure 1:3 (retry content)": live["content"],
            "evidence recover routes (empty collection)": preview,
            "evidence read (quoted fare)": {"content": quote["content"], "integrity": quote["integrity"]},
        },
        "mcp": {"protocol": protocol, "pleb_extract.max_bytes_8.metadata": cut,
                "pleb_evidence.read.structure": portable},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True, type=Path)
    parser.add_argument("--print", dest="emit", action="store_true", help="Print a new fixture for review")
    args = parser.parse_args()
    home = Path(f"/tmp/pleb-t-{os.getpid()}-1")
    home.mkdir(mode=0o700)
    try:
        result = observe(args.pleb_bin.resolve(), home)
        encoded = json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
        if args.emit:
            print(encoded, end="")
        else:
            require(encoded == EXAMPLES.read_text(encoding="utf-8"), f"contract drift in {EXAMPLES}")
            print("Verified version 2 CLI and negotiated MCP examples, including offline citation replay.")
    finally:
        shutil.rmtree(home)


if __name__ == "__main__":
    main()
