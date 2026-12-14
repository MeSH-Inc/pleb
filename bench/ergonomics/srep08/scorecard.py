"""Combine audited SREP08 outcomes with complete, byte-checked output captures."""
from collections import Counter, defaultdict
import json
from pathlib import Path
from statistics import median
import sys


HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from score_traces import anchored, cache_observation, load_traces, summarize_workers


def captures(root, workers, encode):
    # A row without both captures, including a missing empty file, is unscorable.
    expected = Counter()
    seen = Counter()
    tokens, sizes = Counter(), Counter()
    for name, rows in workers.items():
        for row in rows:
            task = row["task_id"]
            out = row["resp_bytes"] if "tool" in row else row["stdout_bytes"]
            expected[name, task, out, row.get("stderr_bytes", 0)] += 1
        for path in (root / "captures").glob(name + "-*.out"):
            task = path.stem.split("-")[1]
            out, err = path.read_bytes(), path.with_suffix(".err").read_bytes()
            seen[name, task, len(out), len(err)] += 1
            key = name if task == "guide" else task
            sizes[key] += len(out) + len(err)
            tokens[key] += sum(len(encode(stream.decode("utf-8", "replace")))
                               for stream in (out, err))
    if seen != expected:
        raise ValueError(f"capture mismatch: missing {expected - seen}, unexpected {seen - expected}")
    return tokens, sizes


def reuse_counts(workers):
    # Include cold overlaps and non-cacheable responses. No cross-process clock assumptions.
    groups = defaultdict(list)
    for rows in workers.values():
        for r in rows:
            if (r.get("subcommand") == "fetch" or r.get("tool") == "pleb_fetch") and not (
                    r.get("is_error") or r.get("exit_code")) and len(r["urls"]) == 1:
                hit = cache_observation(r)
                if hit is not None:
                    groups[r["urls"][0]].append(hit)
    return (sum(min(len(g) - 1, sum(g)) for g in groups.values()),
            sum(len(g) - 1 for g in groups.values()))


def score(root, holdout=False):
    data = json.loads((HERE / "dossiers.json").read_text())
    tasks = {k for group, items in data.items() if (group == "holdout") == holdout
             for k, _ in items}
    audit = json.loads((root / "audit.json").read_text())
    stop = json.loads((root / "state-snapshot/stopped.json").read_text())
    workers = {w: rows for w, rows in load_traces(root).items() if (w == "holdout") == holdout}
    mechanical = summarize_workers(str(root), workers)["mechanical_aggregate"]
    if (not audit["gate_b"] or stop["running"] or stop["cef_renderers_alive"]
            or mechanical["total_challenge_retries"]):
        raise ValueError("Gate B failed")
    if audit["gate_b"] is not True or any(type(e["success"]) is not bool for e in audit["recovery"]):
        raise ValueError("Expected boolean verdicts")
    verified = tasks.intersection(audit["verified"])
    failed = tasks.intersection(audit["failed"])
    if (verified | failed) != tasks or verified & failed:
        raise ValueError("Each task needs exactly one verdict")
    recovery = [e for e in audit["recovery"] if e["task"] in tasks]
    import tiktoken
    tokens, sizes = captures(root, workers, tiktoken.get_encoding("o200k_base").encode_ordinary)
    apportioned = {}
    guide = 0
    for worker, rows in workers.items():
        assigned = {r["task_id"] for r in rows} - {"guide"}
        if not assigned or assigned & apportioned.keys():
            raise ValueError("Each task must have one worker")
        if worker != "control" and not tokens[worker]:
            raise ValueError("Missing skill print")
        guide += tokens[worker]
        for key in assigned:
            apportioned[key] = sizes[key] + sizes[worker] / len(assigned)
    if set(apportioned) != tasks:
        raise ValueError("Missing or unknown task in traces")
    hits, repeats = reuse_counts(workers)
    cost = sum(tokens.values())
    info = dict(verified=len(verified), tasks=len(tasks), tokens=cost, guide_tokens=guide,
                verified_per_10k=round(10000 * len(verified) / cost, 3),
                tokens_by_task={t: tokens[t] for t in sorted(tasks)},
                recovered=sum(e["success"] for e in recovery), events=len(recovery),
                calls=sum(map(len, workers.values())), mechanical=mechanical,
                cache_hits=hits, repeat_reads=repeats)
    if holdout:
        return info

    def components(keys):
        selected = {w: [r for r in rows if r["task_id"] in keys] for w, rows in workers.items()}
        m = summarize_workers(str(root), {w: rows for w, rows in selected.items() if rows})["mechanical_aggregate"]
        good = verified.intersection(keys)
        typical = median(apportioned[t] for t in good) if good else float("inf")
        signal = anchored(m["total_context_blowups"], 0, 2, 5, 15) * min(1, 24576 / max(1, typical))
        # G1 is the intended HTTP 404. It belongs to D5 and the verified task count.
        reachable = keys - {"G1"}
        return [m["d1_mechanical_score_of_15"], m["d2_mechanical_score_of_20"], round(signal, 2),
                anchored(len(good & reachable) / len(reachable), .95, .75, .5, 15)]

    def gap(pairs):
        a, b = map(set, zip(*pairs))
        return round(abs(sum(components(a)) - sum(components(b))) * 100 / 65, 2)

    if not repeats or not recovery:
        raise ValueError("Insufficient observations for D5 or D6")
    gaps = {k: gap(data[k]) for k in ("control_cli", "control_mcp")}
    dimensions = components(tasks) + [
        anchored(info["recovered"] / len(recovery), .95, .75, .5, 15),
        0 if mechanical["total_daemon_errors"] else round(5 + 5 * min(1, hits / repeats / .8), 2),
        anchored(max(gaps.values()), 8, 15, 25, 10)]
    return dict(info, median_verified_bytes=median(apportioned[t] for t in verified),
                surface_gaps=gaps, dimensions=dimensions, sei=round(sum(dimensions), 2))


if __name__ == "__main__":
    root = Path(sys.argv[1])
    result = {"matched": score(root)}
    if (root / "traces/holdout.jsonl").exists():
        result["holdout"] = score(root, True)
    print(json.dumps(result, indent=2))
