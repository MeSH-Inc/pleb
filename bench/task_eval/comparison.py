"""Measure source-bound evidence in mixed CLI batches and one optional pinned reread."""
import argparse
import hashlib
import json
from pathlib import Path
import re

from evaluate import (FixtureHTTPServer, TASKS_PATH, TokenCounter, count_evidence_hits,
                      isolated, item_evidence, run_identity, run_pleb, run_pleb_batch,
                      score_batch_result)
from focus_budgets import mutex_evidence
from journey_cost import input_tokens, summarize


def candidate(items):
    # No fixture labels, answer keys, warning parsing or dependence on URL order.
    hints = [item for item in items
             if item.get("ok") is True and item.get("content_outcome") == "complete"
             and item.get("focus_outcome") == "missing_literal"
             and re.fullmatch(r"#0*[1-9][0-9]*", item.get("focus_section") or "")
             and re.fullmatch(r"[0-9a-f]{64}", item.get("acquired_sha256") or "")]
    return hints[0] if len(hints) == 1 else None


def same_section(first, follow):
    parts = follow.get("sections", [])
    return (all(first.get(k) == follow.get(k) for k in ("url", "final_url", "acquired_sha256"))
            and follow.get("content_outcome") == "complete" and follow.get("truncated") is False
            and len(parts) == 1 and parts[0].get("selector") == first["focus_section"]
            and parts[0].get("matched") is True and parts[0].get("truncated") is False)


def primary_evidence(task, base_url, items, follow):
    # The manifest's first path owns the primary facts, even with reversed input.
    url = base_url + task["paths"][0]
    first = next((item_evidence(i) for i in items if i.get("url") == url), "")
    second = item_evidence(follow) if follow.get("url") == url else ""
    needles = task["required_evidence"]
    return (count_evidence_hits(first + "\n\n" + second, needles) == len(needles)
            and (task["id"] != "batch_wild_rust_and_cloaked_3urls" or mutex_evidence(first, second)))


def check(binary, home, task, server, counter, budget, reserve, reverse):
    paths = task["paths"]
    urls = [server.base_url + path for path in paths]
    # Use the existing batch allocator and charge actual output, including metadata.
    first_budget = budget - reserve
    cap = 3 * max(250, (first_budget - 90 * len(urls)) // len(urls))
    start = len(server.requests)
    ordered = urls[::-1] if reverse else urls
    args = ["--focus", task["query"], "--max-bytes", str(cap)]
    inputs = input_tokens(counter, "fetch", *ordered, *args, "--jsonl")
    _, items, visible, ms = run_pleb_batch(binary, home, ordered, args)
    tokens = first_tokens = counter.count(visible)
    digests = {server.base_url + path: hashlib.sha256(server.routes[path]["body"]).hexdigest()
               for path in paths}
    custody = all(row.get("url") in digests and row.get("url") == row.get("final_url")
                  and row.get("acquired_sha256") == digests[row["url"]]
                  for row in items if row.get("ok"))
    selected = candidate(items) if reserve and first_tokens <= first_budget and custody else None
    follow = {}
    combined = items
    if selected:
        args = ["--section", selected["focus_section"], "--expect-sha256", selected["acquired_sha256"],
                "--max-bytes", "1800"]
        inputs += input_tokens(counter, "fetch", selected["url"], *args, "--json")
        rc, response, shown, extra_ms = run_pleb(binary, home, selected["url"], args)
        tokens += counter.count(shown)
        visible += shown
        ms += extra_ms
        custody = rc == 0 and same_section(selected, response)
        if custody:
            follow = response
            combined = [dict(row, content=item_evidence(row) + "\n\n" + item_evidence(follow))
                        if row is selected else row for row in items]
    score = score_batch_result(task, server.base_url, combined, visible, budget, counter)
    primary = primary_evidence(task, server.base_url, items, follow)
    requests = server.requests[start:]
    single_attempt = all(requests.count(path) == 1 for path in task["expected_unavailable"])
    supported = (score["supported"] and primary and custody and single_attempt and tokens <= budget
                 and first_tokens <= first_budget)
    return dict(task=task["id"], budget=budget, reserved=reserve, reverse=reverse,
                requests=len(requests), single_attempt=single_attempt,
                turns=1 + int(selected is not None), input_tokens=inputs,
                origin_requests=len(requests), provider_calls=0, provider_credits=0,
                first_tokens=first_tokens, tokens=tokens, ms=round(ms, 1),
                reread=selected["url"].removeprefix(server.base_url) if selected else None,
                selector=selected["focus_section"] if selected else None,
                custody=custody, primary=primary, hits=score["evidence_hits_by_path"],
                unavailable=score["unavailable_honest"], leaked=score["leaked"], supported=supported)


def identity(binary):
    digest = hashlib.sha256()
    for file in [Path(__file__), Path(__file__).with_name("focus_budgets.py"),
                 Path(__file__).with_name("journey_cost.py")]:
        digest.update(file.read_bytes())
    return {**run_identity(binary), "comparison_sha256": digest.hexdigest()}


def run(binary):
    manifest = json.loads(TASKS_PATH.read_text())
    before = identity(binary)
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires a cached o200k_base tokenizer")
    rows = []
    with FixtureHTTPServer(manifest["tasks"]) as server:
        for task in manifest["batch_tasks"]:
            for reverse in (False, True):
                for budget, reserve in ((1200, 0), (2000, 0), (4000, 0), (2000, 800)):
                    with isolated() as home:
                        rows.append(check(binary, home, task, server, counter, budget, reserve, reverse))
    if identity(binary) != before:
        raise ValueError("binary or inputs changed during the run")
    return {**before, "tokenizer": counter.name, "journeys": summarize(rows), "rows": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True)
    report = run(parser.parse_args().pleb_bin)
    print(json.dumps(report, indent=2))
    raise SystemExit(any(not row["supported"] for row in report["rows"]))
