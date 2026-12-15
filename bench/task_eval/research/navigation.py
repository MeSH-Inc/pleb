"""Known-source retrieval on long documents. No evidence store or answer credit."""
import argparse
import json
from pathlib import Path
import re
import shutil
import sys
from unittest.mock import patch

import panel
from client import Client, Failure, token_counter
from journey import isolated, origin, digest
from evaluate import normalize_for_evidence, table_has_row

# Every positive literal appears in the question. Negative controls are plausible
# near misses, checked against complete clean scope, never just against an excerpt.
CASES = {
    "api_patch_v2_flag": (
        "For NetPool migration to v2.4, what replaced plaintext fallback, with the exact CLI flag and Rust idle timeout?",
        "plaintext fallback", "allow_plaintext_v9",
        ["v2.4 removes implicit plaintext fallback when TLS certificate validation fails",
         "CLI callers must pass --tls-verify=strict",
         "explicit idle timeout via PoolOptions::with_idle_timeout(Duration::from_secs(30))"]),
    "cli_quoting_exception": (
        "For sync-index, what shell quoting prevents regex exceptions with unquoted brackets? Give the full command.",
        "unquoted brackets", "escape-glob=automatic",
        ["Unquoted brackets expand against the working directory before sync-index parses them",
         "sync-index --filter 'tag:^v[0-9]+' --escape-glob=literal ./workspace"]),
    "rfc_retry_idempotency": (
        "For transfer submission, what are the Idempotency-Key expiry and replay rules for identical versus changed payloads?",
        "Idempotency-Key", "Idempotency-Key-V2",
        ["POST /v1/transfers with an Idempotency-Key header",
         "each Idempotency-Key record for exactly 86400 seconds (24 hours) measured from first commit timestamp",
         "returns the cached response when request bytes match",
         "HTTP 409 Conflict when the payload SHA-256 differs",
         "Keys replayed after 86400 seconds are treated as fresh transfers"]),
    "benchmark_table_formula": (
        "Give GroupCommit-v3 p99 latency and throughput, measurement settings and batch size validity of the model.",
        "GroupCommit-v3", "GroupCommit-v4",
        ["All rows measured with fsync=on, 4 KiB blocks", "valid only for batch size N >= 64"]),
    "wild_sqlite_wal": (
        "How do SQLite read-only databases work with WAL? Give the minimum version, alternatives to the immutable query parameter and advice for read-only media.",
        "immutable query parameter", "unlimited snapshots",
        ["This constraint was relaxed beginning with SQLite version 3.22.0",
         "one or more of the following conditions", "-shm and -wal files already exist and are readable",
         "write permission on the directory containing the database",
         "connection is opened using the immutable query parameter",
         "PRAGMA journal_mode=DELETE prior to burning"]),
    "wild_rust_mutex": (
        "Which Rust Mutex version introduced clear_poison and when is marking a poisoned mutex recovered justified?",
        "clear_poison", "repair_panic",
        ["pub fn clear_poison(&self) 1.77.0",
         "if the value is overwritten by a known-good value",
         "inspected to determine if it is in a consistent state"]),
}
MODES = ("full", "focus", "outline", "recover", "find", "absent")


def supports(task, content):
    if task == "benchmark_table_formula" and not table_has_row(content, {
        "Engine": "GroupCommit-v3", "p99 Latency": "412 us", "Throughput": "1,840 MiB/s",
    }):
        return False
    text = normalize_for_evidence(content.replace("**", ""))
    return ("--allow-unverified-remote" not in text
            and all(clause in text for clause in CASES[task][3]))


def headings(question, outline):
    """Select up to two headings using only the question and the returned outline."""
    def words(text):
        return set(re.findall(r"[\w-]{4,}", text.lower())) - {"what", "give", "with", "which"}

    choices = []
    for line in outline.splitlines():
        match = re.search(r"\[(#\d+)\]", line)
        if match:
            score = len(words(question) & words(line))
            if score:
                choices.append((-score, match[1]))
    return [selector for _, selector in sorted(choices)[:2]]


def find_valid(result, absent):
    proof = result.get("find_result", {})
    return (proof.get("complete") is True and proof.get("checked_scope") == "clean"
            and proof.get("digest") == result["acquired_sha256"]
            and proof.get("certified_absent") is absent
            and (proof.get("total_matches") == 0 if absent else proof.get("total_matches", 0) > 0))


def retrieve(client, url, **opts):
    common = dict(url=url, no_links=True, no_cache=True)
    if client.surface == "mcp":
        return client.tool("fetch", "pleb_fetch", **common, **opts)
    args = [url, "--no-daemon", "--no-links", "--no-cache", "--json"]
    for key, value in opts.items():
        if key == "sections":
            for section in value:
                args.extend(["--section", section])
        else:
            args.append("--" + key.replace("_", "-"))
            if value is not True:
                args.append(str(value))
    return client.cli("fetch", "fetch", *args)


def navigate(client, url, sha, task, mode):
    question, literal, missing, _ = CASES[task]
    if literal.casefold() not in question.casefold():
        raise ValueError("find anchor absent from the question")
    opts = dict(max_bytes=3200)
    if mode in ("outline", "recover"):
        index = retrieve(client, url, outline=True, max_bytes=3200)
        if index.get("acquired_sha256") != sha:
            raise Failure(index.get("kind", "outline acquisition"))
        picks = headings(question, index["content"])
        if not picks:
            raise Failure("no heading")
        opts.update(sections=picks, expected_sha256=index["acquired_sha256"])
    elif mode == "focus":
        opts.update(focus=question)
    elif mode in ("find", "absent"):
        opts.update(find=missing if mode == "absent" else literal)
    else:
        opts.clear()
    response = retrieve(client, url, **opts)
    if (mode == "recover" and response.get("truncated")
            and response.get("acquired_sha256") == sha and not response.get("kind")):
        response = retrieve(client, url, find=literal, expected_sha256=sha, max_bytes=3200)
        if not find_valid(response, False):
            raise Failure("recovery control")
    if (response.get("acquired_sha256") != sha or response.get("final_url") != url
            or response.get("content_outcome") != "complete"):
        raise Failure(response.get("kind", "acquisition"))
    if mode in ("find", "absent") and not find_valid(response, mode == "absent"):
        raise Failure("literal control")
    return response["content"], opts.get("sections")


def run(binary, count):
    rows = []
    for task in CASES:
        body = (panel.FIXTURES / (task + ".html")).read_bytes()
        sha = digest(body)
        # Same instrumented server and isolated process environment as the short panel.
        def publish(path, visit):
            if path == "/" + task:
                return 200, "text/html; charset=utf-8", body
            return 404, "text/plain", b"unknown"

        with patch.object(panel, "publication", publish):
            for surface in ("cli", "mcp"):
                for mode in MODES:
                    with isolated() as home, origin() as (base, requests, _, _):
                        c = Client(binary, home, surface, count)
                        row = dict(task=task, mode=mode, surface=surface, source_sha256=sha,
                                   size=len(body), passed=False)
                        try:
                            try:
                                c.start()
                                text, selectors = navigate(c, base + "/" + task, sha, task, mode)
                                row.update(content=text, selectors=selectors,
                                           passed=mode == "absent" or supports(task, text))
                            finally:
                                c.close()
                        except (Failure, TimeoutError, ValueError, OSError, KeyError) as error:
                            row.update(error=str(error), passed=False)
                        row.update(requests=requests, calls=c.calls, tokens=sum(x["tokens"] for x in c.calls))
                        rows.append(row)
    return rows


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default="pleb")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    binary = Path(shutil.which(args.pleb_bin))
    binary_sha = digest(binary.read_bytes())
    rows = run(binary, token_counter())
    if binary_sha != digest(binary.read_bytes()):
        raise Failure("binary changed")
    args.out.write_text(json.dumps(dict(binary=binary_sha, rows=rows), indent=2))
    failed = False
    for surface in ("cli", "mcp"):
        for mode in MODES:
            selected = [r for r in rows if r["surface"] == surface and r["mode"] == mode]
            print(surface, mode, [sum(r["passed"] and r["tokens"] <= b for r in selected)
                                  for b in (1200, 2000, 4000, float("inf"))],
                  sum(r["tokens"] for r in selected), [r["task"] for r in selected if not r["passed"]])
            for row in selected:
                known = mode == "outline" and row["task"] in {
                    "api_patch_v2_flag", "cli_quoting_exception", "wild_rust_mutex"}
                if "error" in row or (not known and not row["passed"]):
                    failed = True
    sys.exit(int(failed))
