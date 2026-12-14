#!/usr/bin/env python3
"""Paired A/B of Exa `lite` vs `auto` search through pleb (docs/39).

    exa_ab.py run      --pleb BIN --out DIR [--limit N] [--only STRATUM]
    exa_ab.py analyze  --out DIR            # metrics, writes report.json and judge-*.json
    exa_ab.py judged   --out DIR            # folds blind verdicts into report.json

Each query is sent to both arms concurrently, in a seeded random order, with the same
options. A fifth of the queries (chosen by a hash of the text) is held out: it is scored
only once, for the final report, and never used to fit routing rules.
"""

import argparse
import concurrent.futures as cf
import hashlib
import json
import os
import random
import statistics
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent
QUERIES = HERE / "exa-ab-queries.tsv"
ARMS = ("lite", "auto")
# Exa list prices per 1,000 requests with up to 10 results (exa.ai/pricing, 2026-12-14).
PRICE_PER_1K = {"lite": 4.0, "auto": 7.0}
SEED = 20261214


def load_queries():
    rows = []
    for line in QUERIES.read_text().splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        cols = (line.split("\t") + ["", "", "", ""])[:5]
        stratum, query, freshness, site, known = (c.strip() for c in cols)
        digest = hashlib.sha256(query.encode()).digest()[0]
        rows.append(
            {
                "id": hashlib.sha256(query.encode()).hexdigest()[:10],
                "stratum": stratum,
                "query": query,
                "freshness": freshness or None,
                "site": site or None,
                "known": [k for k in known.split(",") if k],
                "holdout": digest % 5 == 0,
            }
        )
    return rows


def run_arm(pleb, q, arm, limit):
    cmd = [pleb, "--json", "search", "--provider", "exa", "--limit", str(limit)]
    if q["freshness"]:
        cmd += ["--freshness", q["freshness"]]
    if q["site"]:
        cmd += ["--site", q["site"]]
    cmd.append(q["query"])
    env = dict(os.environ, PLEB_EXA_SEARCH_TYPE=arm)
    started = time.monotonic()
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
    elapsed_ms = round((time.monotonic() - started) * 1000)
    out = {"arm": arm, "elapsed_ms": elapsed_ms, "exit": proc.returncode}
    try:
        body = json.loads(proc.stdout)
        out["results"] = [
            {k: r.get(k) for k in ("title", "url", "snippet", "published_date")}
            for r in body.get("results", [])
        ]
    except json.JSONDecodeError:
        out["results"] = []
        out["error"] = (proc.stderr or proc.stdout)[-400:]
    return out


def cmd_run(args):
    out = Path(args.out)
    (out / "raw").mkdir(parents=True, exist_ok=True)
    queries = load_queries()
    if args.only:
        queries = [q for q in queries if q["stratum"] == args.only]
    rng = random.Random(SEED)
    rng.shuffle(queries)
    done = 0
    for q in queries:
        path = out / "raw" / f"{q['id']}.json"
        if path.exists():
            continue
        arms = list(ARMS)
        rng.shuffle(arms)
        with cf.ThreadPoolExecutor(2) as pool:
            futures = {arm: pool.submit(run_arm, args.pleb, q, arm, args.limit) for arm in arms}
            arms_out = {arm: f.result() for arm, f in futures.items()}
        path.write_text(json.dumps({**q, "arms": arms_out}, indent=1))
        done += 1
        errs = [a for a, r in arms_out.items() if r["exit"] != 0]
        print(f"{done:3d} {q['stratum']:12s} {'ERR ' + ','.join(errs) if errs else 'ok':8s} {q['query'][:60]}",
              flush=True)
        time.sleep(0.25)


# ---------- metrics ----------

def url_key(url):
    parts = urlsplit(url or "")
    host = (parts.hostname or "").lower()
    if host.startswith("www."):
        host = host[4:]
    path = parts.path.rstrip("/") or "/"
    return f"{host}{path}" + (f"?{parts.query}" if parts.query else "")


def host_of(url):
    host = (urlsplit(url or "").hostname or "").lower()
    return host[4:] if host.startswith("www.") else host


def rbo(a, b, p=0.9):
    """Rank-biased overlap (extrapolated) of two ranked lists of keys."""
    if not a and not b:
        return 1.0
    depth = max(len(a), len(b))
    if depth == 0:
        return 0.0
    seen_a, seen_b, overlap, total = set(), set(), 0, 0.0
    for d in range(1, depth + 1):
        x = a[d - 1] if d <= len(a) else None
        y = b[d - 1] if d <= len(b) else None
        if x is not None and x == y:
            overlap += 1
        else:
            if x is not None and x in seen_b:
                overlap += 1
            if y is not None and y in seen_a:
                overlap += 1
        if x is not None:
            seen_a.add(x)
        if y is not None:
            seen_b.add(y)
        total += (overlap / d) * p ** d
    return (1 - p) / p * total + (overlap / depth) * p ** depth


def known_rank(keys, known):
    prefixes = [url_key("https://" + k) if "://" not in k else url_key(k) for k in known]
    for i, key in enumerate(keys, 1):
        if any(key.startswith(pre.rstrip("/")) for pre in prefixes):
            return i
    return None


def age_days(date, now):
    if not date:
        return None
    try:
        ts = time.mktime(time.strptime(date[:10], "%Y-%m-%d"))
    except ValueError:
        return None
    return max(0.0, (now - ts) / 86400)


def pct(values, q):
    values = sorted(values)
    if not values:
        return None
    return values[min(len(values) - 1, int(q * len(values)))]


def load_raw(out):
    return [json.loads(p.read_text()) for p in sorted((Path(out) / "raw").glob("*.json"))]


def cmd_analyze(args):
    out = Path(args.out)
    rows = load_raw(out)
    now = time.time()
    per_query = []
    for r in rows:
        lite, auto = r["arms"]["lite"], r["arms"]["auto"]
        lk = [url_key(x["url"]) for x in lite["results"]]
        ak = [url_key(x["url"]) for x in auto["results"]]
        rec = {
            "id": r["id"], "stratum": r["stratum"], "holdout": r["holdout"], "query": r["query"],
            "rbo": round(rbo(lk, ak), 3),
            "jaccard5": round(len(set(lk[:5]) & set(ak[:5])) / max(1, len(set(lk[:5]) | set(ak[:5]))), 3),
        }
        for arm, keys, data in (("lite", lk, lite), ("auto", ak, auto)):
            rec[f"{arm}_ms"] = data["elapsed_ms"]
            rec[f"{arm}_n"] = len(keys)
            rec[f"{arm}_error"] = data["exit"] != 0
            rec[f"{arm}_hosts"] = len({host_of(x["url"]) for x in data["results"]})
            if r["known"]:
                rec[f"{arm}_known_rank"] = known_rank(keys, r["known"])
            ages = [a for a in (age_days(x.get("published_date"), now) for x in data["results"]) if a is not None]
            rec[f"{arm}_dated"] = len(ages)
            rec[f"{arm}_median_age_days"] = statistics.median(ages) if ages else None
        per_query.append(rec)

    def summarize(recs):
        s = {"n": len(recs)}
        if not recs:
            return s
        s["rbo_median"] = statistics.median(r["rbo"] for r in recs)
        s["jaccard5_mean"] = round(statistics.mean(r["jaccard5"] for r in recs), 3)
        for arm in ARMS:
            ok = [r for r in recs if not r[f"{arm}_error"]]
            s[f"{arm}_errors"] = len(recs) - len(ok)
            s[f"{arm}_ms_p50"] = pct([r[f"{arm}_ms"] for r in ok], 0.5)
            s[f"{arm}_ms_p90"] = pct([r[f"{arm}_ms"] for r in ok], 0.9)
            s[f"{arm}_short"] = sum(1 for r in ok if r[f"{arm}_n"] < 5)
            s[f"{arm}_hosts_mean"] = round(statistics.mean(r[f"{arm}_hosts"] for r in ok), 2) if ok else None
            known = [r for r in recs if f"{arm}_known_rank" in r]
            if known:
                ranks = [r[f"{arm}_known_rank"] for r in known]
                s[f"{arm}_known_n"] = len(known)
                s[f"{arm}_hit1"] = sum(1 for k in ranks if k == 1)
                s[f"{arm}_hit5"] = sum(1 for k in ranks if k and k <= 5)
                s[f"{arm}_mrr"] = round(statistics.mean(1 / k if k else 0 for k in ranks), 3)
            ages = [r[f"{arm}_median_age_days"] for r in ok if r[f"{arm}_median_age_days"] is not None]
            s[f"{arm}_dated_share"] = round(sum(r[f"{arm}_dated"] for r in ok) / max(1, sum(r[f"{arm}_n"] for r in ok)), 2)
            s[f"{arm}_median_age_days"] = round(statistics.median(ages), 1) if ages else None
        return s

    strata = sorted({r["stratum"] for r in per_query})
    report = {
        "dev": {s: summarize([r for r in per_query if r["stratum"] == s and not r["holdout"]]) for s in strata},
        "holdout": {s: summarize([r for r in per_query if r["stratum"] == s and r["holdout"]]) for s in strata},
        "all": summarize(per_query),
        "cost_usd": {arm: round(len(rows) * PRICE_PER_1K[arm] / 1000, 3) for arm in ARMS},
    }
    (out / "per_query.json").write_text(json.dumps(per_query, indent=1))
    (out / "report.json").write_text(json.dumps(report, indent=1))

    # Blind judging packets: every pair whose lists differ (RBO < threshold). Sides are
    # randomized per query; the key that maps A/B back to arms is kept apart.
    rng = random.Random(SEED + 1)
    by_id = {r["id"]: r for r in rows}
    packets, key = [], {}
    for rec in per_query:
        if rec["rbo"] >= args.agree:
            continue
        raw = by_id[rec["id"]]
        sides = list(ARMS)
        rng.shuffle(sides)
        key[rec["id"]] = {"A": sides[0], "B": sides[1]}
        packets.append({
            "id": rec["id"], "query": raw["query"],
            "constraints": {k: raw[k] for k in ("freshness", "site") if raw[k]},
            "A": [{k: x[k] for k in ("title", "url", "snippet", "published_date")} for x in raw["arms"][sides[0]]["results"]],
            "B": [{k: x[k] for k in ("title", "url", "snippet", "published_date")} for x in raw["arms"][sides[1]]["results"]],
        })
    rng.shuffle(packets)
    (out / "judge-packets.json").write_text(json.dumps(packets, indent=1))
    (out / "judge-key.json").write_text(json.dumps(key, indent=1))
    print(json.dumps(report, indent=1))
    print(f"{len(packets)} pairs below RBO {args.agree} written for blind judging", file=sys.stderr)


def cmd_judged(args):
    """Fold blind verdicts (judge-verdicts*.json: [{id, winner: A|B|tie}]) into the report."""
    out = Path(args.out)
    key = json.loads((out / "judge-key.json").read_text())
    per_query = {r["id"]: r for r in json.loads((out / "per_query.json").read_text())}
    verdicts = {}
    for path in sorted(out.glob("judge-verdicts*.json")):
        for v in json.loads(path.read_text()):
            verdicts[v["id"]] = v
    tally = {}
    for qid, v in verdicts.items():
        rec = per_query[qid]
        winner = v["winner"] if v["winner"] == "tie" else key[qid][v["winner"]]
        rec["judged"] = winner
        bucket = tally.setdefault(("holdout" if rec["holdout"] else "dev", rec["stratum"]), {"lite": 0, "auto": 0, "tie": 0})
        bucket[winner] += 1
    report = json.loads((out / "report.json").read_text())
    for (split, stratum), counts in sorted(tally.items()):
        report[split][stratum]["judged"] = counts
    (out / "report.json").write_text(json.dumps(report, indent=1))
    (out / "per_query.json").write_text(json.dumps(list(per_query.values()), indent=1))
    print(json.dumps({f"{s}/{t}": c for (s, t), c in sorted(tally.items())}, indent=1))


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--pleb", required=True)
    r.add_argument("--out", required=True)
    r.add_argument("--limit", type=int, default=10)
    r.add_argument("--only")
    a = sub.add_parser("analyze")
    a.add_argument("--out", required=True)
    a.add_argument("--agree", type=float, default=0.6)
    j = sub.add_parser("judged")
    j.add_argument("--out", required=True)
    args = ap.parse_args()
    {"run": cmd_run, "analyze": cmd_analyze, "judged": cmd_judged}[args.cmd](args)


if __name__ == "__main__":
    main()
