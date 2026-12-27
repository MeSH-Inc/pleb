"""Compare two client read allocations on an offline, matched two-hit panel."""
from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
from itertools import product
import json
from pathlib import Path
import re
import statistics
from time import perf_counter_ns
from urllib.parse import quote

from bench import eval_contract as ec
from bench.eval_e1._common import LocalFixtureServer

VERSION = "search-allocation-v1"
ARMS = ("uniform", "adaptive")
PROBE = 240
READ = 1120
WIRE = 8192
BUDGET = {"content_bytes": 2 * PROBE + READ, "cli_response_bytes": WIRE,
          "provider_requests": 1, "origin_requests": 4, "credits": 0}


@dataclass(frozen=True)
class Case:
    name: str
    scenario: str
    query: str
    reverse: bool
    current: str
    archive: str
    answer: str
    exception: str


def panel() -> list[Case]:
    facts = [
        ("alpine", "Alpine refunds", "Return within 14 days.", "Gift cards excluded.",
         "Return within 30 days.", "Cash purchases excluded."),
        ("lake", "Lake maintenance", "Close for 8 hours.", "Ferries exempt.",
         "Close for 4 hours.", "Kayaks exempt."),
    ]
    # Separate the exception from its claim. Headings may be reliable,
    # uninformative, or misleading. Both source editions remain immutable.
    scenarios = {
        "short": ("2026", 1, "2025", 1),
        "late": ("2026", 10, "2025", 1),
        "ambiguous": ("Schedule", 10, "Schedule", 1),
        "misleading": ("Schedule", 5, "History of 2026", 10),
        "overlong": ("2026", 25, "2025", 25),
    }

    def source(topic, heading, count, claim, exception):
        notes = "".join(f"<p>File record {i} with the application for internal review and tracking.</p>"
                        for i in range(count))
        return (f"<main><h1>Manual</h1><h2>{topic} {heading}</h2>"
                f"<p>Policy: {claim}</p>{notes}<p>Exception: {exception}</p>"
                "<h2>Contact</h2><p>Consult the office.</p></main>")

    cases = []
    for fact, variant, reverse in product(facts, scenarios.items(), (False, True)):
        stem, topic, claim, exception, old_claim, old_exception = fact
        scenario, (heading, n, old_heading, old_n) = variant
        current = source(topic, heading, n, claim, exception)
        archive = source(topic, old_heading, old_n, old_claim, old_exception)
        cases.append(Case(f"{stem}-{scenario}-{int(reverse)}", scenario, f"{topic} 2026", reverse,
                          current, archive, claim, exception))
    return cases


def heading(query: str, outline: str) -> tuple[int, int, str]:
    """Rank visible subsection titles by overlap, using no edition labels from gold."""
    words = set(query.lower().split())
    entries = re.findall(r"(?m)^\s*- ## (.+?) \((\d+(?:\.\d+)?) (B|KiB)\) \[(#\d+)\]$", outline)
    candidates = [(len(words.intersection(title.lower().split())),
                   round(float(size) * (1024 if unit == "KiB" else 1)), selector)
                  for title, size, unit, selector in entries]
    if len(candidates) != 2 or max(row[0] for row in candidates) == 0:
        raise ec.ContractError("missing or incomplete subsection list in measured probe")
    return max(candidates, key=lambda row: row[0])


def allocate(arm: str, choices: list[tuple[int, int, str]]) -> list[int]:
    if arm not in ARMS or len(choices) != 2:
        raise ValueError("expected two probes and a known allocation policy")
    caps = [READ // 2] * 2
    first = int(choices[1][0] > choices[0][0])
    if arm == "adaptive" and choices[0][0] != choices[1][0] and choices[first][1] > caps[first]:
        caps[first], caps[1 - first] = READ - PROBE, PROBE
    return caps


def verify_page(page: dict, url: str, digest: str, cap: int, selector: str | None = None) -> int:
    content = page["content"]
    size = len(content.encode())
    if (page["url"] != url or page["final_url"] != url or page["status_code"] != 200
            or page["acquired_sha256"] != digest):
        raise ec.ContractError("read returned a different source or edition")
    if size != page["content_bytes"] or size > cap:
        raise ec.ContractError("returned payload exceeded or misreported the allocation")
    if selector:
        rows = page.get("sections") or []
        if len(rows) != 1 or rows[0]["selector"] != selector or rows[0]["matched"] is not True:
            raise ec.ContractError("pinned section was substituted")
    elif page["truncated"] is not False:
        raise ec.ContractError("incomplete outline")
    return size


def reader(choices: list[tuple[int, int, str]], sections: list[str]) -> tuple[int, str, str] | None:
    """Take the highest-ranked complete fact pair, breaking ties in provider order."""
    for i in sorted(range(len(choices)), key=lambda j: -choices[j][0]):
        claim = re.search(r"(?m)^Policy: (.+\.)$", sections[i])
        caveat = re.search(r"(?m)^Exception: (.+\.)$", sections[i])
        if claim and caveat:
            return i, claim[1], caveat[1]
    return None


def check_requests(paths: list[str], route: str, order: list[str], ledger: dict) -> None:
    if paths != [route, *order, *order]:
        raise ec.ContractError("unexpected provider or origin dispatches")
    if (type(ledger.get("total_provider_requests")) is not int or ledger["total_provider_requests"] != 1
            or type(ledger.get("total_credits")) not in (int, float) or ledger["total_credits"] != 0):
        raise ec.ContractError("provider accounting mismatch")


def run_arm(binary: Path, server: LocalFixtureServer, case: Case, arm: str) -> dict:
    docs = {"/manual/a": case.current, "/manual/b": case.archive}
    order = list(reversed(docs)) if case.reverse else list(docs)
    urls = [server.base_url + path for path in order]
    for path, doc in docs.items():
        server.set(path, doc)
    route = f"/search?format=json&q={quote(case.query, safe='')}&pageno=1"
    search = json.dumps({"results": [{"url": url, "title": "Manual", "content": "Record"}
                                     for url in urls]})
    server.set(route, search, content_type="application/json")
    server.clear_requests()
    wire = content = 0
    peaks = []
    with ec.isolated_state_dir() as state:
        env = ec.pleb_env(state) | {"PLEB_NO_DAEMON": "1", "SEARXNG_URL": server.base_url}

        def invoke(*args):
            nonlocal wire
            proc, peak = ec.run_child([str(binary), "--json", *args, "--no-daemon", "--no-cache"],
                                      state=state, env=env, data=b"")
            if proc.returncode:
                raise ec.ContractError(f"{args[0]} failed with exit {proc.returncode}")
            wire += len(proc.stdout) + len(proc.stderr)
            if wire > WIRE:
                raise ec.ContractError("response budget exceeded")
            peaks.append(peak)
            return json.loads(proc.stdout)

        start = perf_counter_ns()
        results = invoke("search", "--provider", "searxng", "-n", "2", case.query)
        if results["provider"] != "searxng" or [r["url"] for r in results["results"]] != urls:
            raise ec.ContractError("unexpected search destination or rank")
        choices, pins, sections = [], [], []
        for url, path in zip(urls, order, strict=True):
            page = invoke("fetch", url, "--outline", "--max-bytes", str(PROBE))
            content += verify_page(page, url, ec.sha256_bytes(docs[path].encode()), PROBE)
            choices.append(heading(case.query, page["content"]))
            pins.append(page["acquired_sha256"])
        caps = allocate(arm, choices)
        for url, pin, cap, (_, _, selector) in zip(urls, pins, caps, choices, strict=True):
            page = invoke("fetch", url, "--section", selector, "--expect-sha256", pin,
                          "--max-bytes", str(cap))
            content += verify_page(page, url, pin, cap, selector)
            sections.append(page["content"])
        answer = reader(choices, sections)
        elapsed = (perf_counter_ns() - start) // 1000
        audit, _ = ec.run_child([str(binary), "--json", "stats", "--section", "search"],
                                state=state, env=env, data=b"")
        if audit.returncode:
            raise ec.ContractError("search ledger unavailable")
        check_requests([r["path"] for r in server.snapshot_requests()], route, order,
                       json.loads(audit.stdout)["search"])
    if content > BUDGET["content_bytes"] or sum(caps) != READ:
        raise ec.ContractError("unmatched allocation")
    wrong = answer is not None and pins[answer[0]] != ec.sha256_bytes(case.current.encode())
    correct = answer is not None and not wrong and answer[1:] == (case.answer, case.exception)
    failure = ("abstain" if not answer else "wrong_edition" if wrong else "wrong_facts")
    return ec.make_case(
        case.name, "pass" if correct else "fail", failure_reason=None if correct else failure,
        family_id=case.query, stratum=case.scenario,
        metrics={
            "answered": answer is not None, "wrong_edition": wrong, "verified": correct,
            "read_caps": caps, "reversed": case.reverse, "provider_requests": 1,
            "origin_requests": 4, "credits": 0, "projected_bytes": content,
            "source_body_bytes": len(search.encode()) + 2 * sum(len(doc.encode()) for doc in docs.values()),
            "cli_response_bytes": wire, "wall_us": elapsed,
            "peak_rss_bytes": max(peaks) if None not in peaks else None,
        },
    )


def summarize(cases: list[dict]) -> dict:
    metrics = [c["metrics"] for c in cases]
    counts = {key: sum(m[key] for m in metrics) for key in ("answered", "wrong_edition", "verified")}
    counts.update({
        "coverage": counts["answered"] / len(cases),
        "verified_rate": counts["verified"] / len(cases),
        "wrong_edition_rate": counts["wrong_edition"] / len(cases),
        "wrong_edition_when_answered": (counts["wrong_edition"] / counts["answered"]
                                        if counts["answered"] else None),
    })
    for key in ("projected_bytes", "source_body_bytes", "cli_response_bytes", "wall_us", "peak_rss_bytes"):
        values = [m[key] for m in metrics if m[key] is not None]
        counts[f"median_{key}"] = statistics.median(values) if values else None
        counts[f"range_{key}"] = [min(values), max(values)] if values else None
    return counts


def evaluate(binary: Path) -> dict:
    provenance = ec.collect_binary_provenance(binary, repo_dir=Path(__file__).parents[1])
    cases = panel()
    rows = {arm: [] for arm in ARMS}
    with LocalFixtureServer() as server:
        for i, case in enumerate(cases):
            for arm in (ARMS if (i + i // 2) % 2 == 0 else reversed(ARMS)):
                rows[arm].append(run_arm(binary, server, case, arm))
    if ec.sha256_file(binary) != provenance["binary_sha256"]:
        raise ec.ContractError("binary changed during search study")
    arms = [
        ec.make_arm(arm_id=arm, **provenance, custody_class="local_zero_telemetry",
                    cases=records, runtime_config={"fresh_state": True, "cache": False, "daemon": False},
                    summary_metrics=summarize(records))
        for arm, records in rows.items()
    ]
    paired = {}
    for key in ("verified", "wrong_edition", "answered", "wall_us", "projected_bytes"):
        values = [[c["metrics"][key] for c in rows[arm]] for arm in ARMS]
        paired[key] = ec.paired_bootstrap_delta(*values, cluster_ids=[c.scenario for c in cases], seed=73)
        paired[key]["increased"] = sum(b > a for a, b in zip(*values, strict=True))
        paired[key]["decreased"] = sum(b < a for a, b in zip(*values, strict=True))
    return ec.make_envelope(
        suite="w7_search_allocation", cohort_id=VERSION, scorer_version=VERSION,
        cohort_sha256=ec.sha256_json([asdict(case) for case in cases]),
        tokenizer="none_bytes_only", split="synthetic", arms=arms, budgets=BUDGET,
        expected_case_ids=[case.name for case in cases],
        metadata={
            "redacted": True, "paired_adaptive_minus_uniform": paired,
            "scope": "Client allocation and deterministic passage selection on loopback. No model or live search.",
            "timing": "Alternate arms. Include startup and reading. Exclude post-run ledger audit.",
            "memory": "Largest single CLI child peak RSS per case, where available.",
            "uncertainty": "Descriptive 95% bootstrap by five constructed scenarios. No population inference.",
            "wrong_edition": "Selected a complete claim and exception pair from the wrong source digest.",
        },
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.out.write_text(json.dumps(evaluate(args.pleb_bin.resolve()), indent=2) + "\n")


if __name__ == "__main__":
    main()
