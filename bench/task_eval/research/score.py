"""Grade delivery of the independently reviewed passages, including every attempt."""
import argparse
from collections import Counter
from itertools import product
import json
import math
from pathlib import Path
import statistics
import sys

from client import Failure, token_counter
from journey import QUESTIONS, contract, digest, discover, verify
from panel import publication

REVIEW = json.loads(Path(__file__).with_name("review.json").read_text())
BUDGETS = (1200, 2000, 4000)
RECOVERY = {"api": "stale_digest", "dataset": "changed_bytes"}


def payload(call):
    out, err = call["streams"]
    record = json.loads(out or err)
    if "jsonrpc" not in record:
        return record
    result = record["result"]
    data = result["structuredContent"]
    if not result["isError"]:
        data["content"] = result["content"][0]["text"].partition("\n\n")[2]
    return data


def approved(row, cold=False):
    try:
        return check(row, cold)
    except (Failure, KeyError, TypeError, ValueError, IndexError):
        return False


def check(row, cold):
    key = row["task"]
    ref = REVIEW[key]
    route = ref["route"]
    if (row["question"] != ref["question"] or row["route"] != route
            or row["terminal"] != ref["terminal"] or row.get("reason") != ref.get("reason")
            or row.get("blocker") != RECOVERY.get(key)):
        return False
    positive = "passage_sha256" in ref
    visits = 1 + int(positive) + int(key in RECOVERY)
    if row["requests"] != ["/"] + [route] * visits:
        return False

    mcp = row["surface"] == "mcp"
    steps = (["help"] if cold else []) + (["initialize"] if mcp else []) + ["discover", "acquire"]
    if positive:
        steps.extend({"api": ["refresh", "download"], "dataset": ["download", "refresh"]}.get(
            key, ["download"]))
        steps += (["grant"] if mcp else []) + ["import", "read"]
    calls = [c for c in row["calls"] if c["operation"] != "stderr"]
    if [c["operation"] for c in calls] != steps:
        return False
    error = {"api": "digest_mismatch", "challenge": "challenge",
             "missing": "http_error", "login": "blocked"}.get(key)
    if any(c["error"] != (error if c["operation"] == "acquire" else None) for c in calls):
        return False
    data = {c["operation"]: payload(c) for c in calls
            if c["operation"] in ("discover", "acquire", "refresh", "import", "read")}
    base = data["discover"]["final_url"].rstrip("/")
    url, pin = discover(row["question"], data["discover"]["content"], base)
    if url != row["url"] or url != base + route or bool(pin) != (key == "api"):
        return False
    acquired = data["acquire"]
    if not positive:
        return (not any(row.get(k) for k in ("acquired", "passage", "replay", "citation"))
                and (acquired.get("kind") or acquired.get("content_outcome")) == ref["terminal"]
                and acquired.get("block_reason") == ref.get("reason"))
    if key == "api" and acquired.get("kind") != "digest_mismatch":
        return False
    if key == "dataset" and acquired["acquired_sha256"] != digest(publication(route, 1)[2]):
        return False
    projected = data.get("refresh", acquired)
    read = data["read"]
    verify(url, row["sha256"], data["import"], read)
    text = read["content"].replace(base + "/", "/")
    return (row["acquired"] and row["replay"] and row["citation"] == read["citation"]
            and row["projected"] == projected["content"] == row["passage"] == read["content"]
            and projected["final_url"] == url and projected["content_outcome"] == "complete"
            and projected["truncated"] is False
            and projected["acquired_sha256"] == row["sha256"] == digest(publication(route, visits)[2])
            and digest(text.encode()) == ref["passage_sha256"])


def validate(report, count):
    if set(REVIEW) != set(QUESTIONS) or report["contract"] != contract():
        raise ValueError("panel or collector drift")
    if report["runs"] < 1:
        raise ValueError("empty panel")
    for group, expected in [
        ("rows", product(range(report["runs"]), ("cli", "mcp"), QUESTIONS)),
        ("cold", product(range(3), ["cli"], ["conditions"])),
    ]:
        actual = [(row["run"], row["surface"], row["task"]) for row in report[group]]
        if Counter(actual) != Counter(expected):
            raise ValueError("missing, extra or duplicate attempts")
        for row in report[group]:
            for c in row["calls"]:
                streams = c["streams"]
                if (len(streams) != 2 or c["bytes"] != sum(len(s.encode()) for s in streams)
                        or c["tokens"] != sum(map(count, streams))):
                    raise ValueError("altered call or cost")
            for unit in ("tokens", "bytes"):
                if row[unit] != sum(c[unit] for c in row["calls"]):
                    raise ValueError("inconsistent cost ledger")


def summarize(rows, cold=False):
    costs = Counter()
    for row in rows:
        for call in row["calls"]:
            costs[call["operation"]] += call["tokens"]
    successes = [r for r in rows if approved(r, cold)]
    times = sorted(r["passage_ms"] for r in successes if r.get("replay"))
    return dict(attempts=len(rows), approved=len(successes),
                by_budget={b: sum(r["tokens"] <= b for r in successes) for b in BUDGETS},
                losses=[(r["run"], r["task"], r["terminal"]) for r in rows if not approved(r, cold)],
                tokens=sum(costs.values()), tokens_by_operation=dict(costs),
                calls=sum(c["operation"] != "stderr" for r in rows for c in r["calls"]),
                errors=sum(c["error"] is not None for r in rows for c in r["calls"]),
                requests=sum(len(r["requests"]) for r in rows),
                median_ms=statistics.median(times) if times else None,
                p95_ms=times[math.ceil(.95 * len(times))-1] if times else None)


def score(report, count):
    validate(report, count)
    summary = {}
    for surface in ("cli", "mcp"):
        rows = [r for r in report["rows"] if r["surface"] == surface]
        for group, wanted in (("answers", True), ("unavailable", False)):
            subset = [r for r in rows if ("passage_sha256" in REVIEW[r["task"]]) == wanted]
            summary[surface + "/" + group] = summarize(subset)
    summary["cold"] = summarize(report["cold"], cold=True)
    return summary


def compare(base, candidate):
    """The caller validates both reports before matching."""
    if any(base[k] != candidate[k] for k in ("contract", "encoding", "tokenizer", "runs", "layout")):
        raise ValueError("incomparable cohorts")
    def passes(report):
        return {(r["run"], r["surface"], r["task"], budget)
                for r in report["rows"] if approved(r)
                for budget in BUDGETS if r["tokens"] <= budget}
    a, b = passes(base), passes(candidate)
    return dict(lost=sorted(a - b), gained=sorted(b - a))


if __name__ == "__main__":
    import tiktoken

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    count = token_counter()

    def load(path):
        report = json.loads(path.read_text())
        if report["encoding"] != "o200k_base" or report["tokenizer"] != tiktoken.__version__:
            raise ValueError("tokenizer mismatch")
        return report, score(report, count)

    report, summary = load(args.report)
    failed = any(group["losses"] for group in summary.values())
    if args.baseline:
        base, _ = load(args.baseline)
        summary["delta"] = compare(base, report)
        failed |= bool(summary["delta"]["lost"])
    print(json.dumps(summary, indent=2))
    sys.exit(int(failed))
