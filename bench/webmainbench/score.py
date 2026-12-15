#!/usr/bin/env python3
"""Score `pleb extract` on WebMainBench with the benchmark's own metric code.

Two tracks, matching the two leaderboards in the WebMainBench README:

  rouge  ROUGE-5 F1 (jieba tokens) over `webmainbench.jsonl` (7,809 pages),
         scored by `calc_rouge_n_score` from a MinerU-HTML checkout.
  fine   text/code/formula/table edit metrics over `WebMainBench_545.jsonl`,
         scored by the `webmainbench` toolkit's `Evaluator`.

`report` re-aggregates a finished rouge run for one split and `compare` gives
the paired page-level delta between two runs (the acceptance gate in docs/36).

Nothing here reimplements a metric: this file only feeds pages to extractors
and aggregates. Baseline rows (trafilatura, readability, ...) run through the
benchmark's own extractor classes so the harness can be calibrated against the
published leaderboard before a pleb number is trusted. See README.md.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import multiprocessing
import os
import random
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

# name -> (scope, format, extra flags, renormalise Markdown through the benchmark's html2text)
#
# `pleb extract --format html` returns the input page, not a pruned main-HTML
# subtree, so pleb cannot run in the leaderboard's "Html+MD" mode. It is scored
# on its direct output, like the benchmark's own `trafilatura-md` / `-text` rows.
# The `-renorm` rows are diagnostic only: they re-render pleb's Markdown to HTML
# and back through html2text, which removes Markdown-dialect differences from
# the score and leaves content selection.
PLEB_STRATEGIES = {
    "pleb-article-md": ("article", "markdown", ["--no-links", "--no-images"], False),
    "pleb-clean-md": ("clean", "markdown", ["--no-links", "--no-images"], False),
    "pleb-article-text": ("article", "text", [], False),
    "pleb-clean-text": ("clean", "text", [], False),
    "pleb-article-md-renorm": ("article", "markdown", ["--no-links", "--no-images"], True),
    "pleb-clean-md-renorm": ("clean", "markdown", ["--no-links", "--no-images"], True),
}

_STATE: dict = {}


def in_split(track_id: str, split: str) -> bool:
    """Fixed 20/60/20 dev/holdout/vault partition keyed on the page id (docs/36 §3).

    `open` is dev plus holdout. `vault` and `all` include sealed pages and are refused
    unless --milestone-claim is given.
    """
    if split == "all":
        return True
    bucket = int(hashlib.sha256(track_id.encode()).hexdigest()[:8], 16) % 5
    if split == "open":
        return bucket != 4
    return {0: "dev", 4: "vault"}.get(bucket, "holdout") == split


def run_pleb(strategy: str, html: str, url: str) -> tuple[str, int]:
    """Return (stdout, exit code). A non-zero exit scores as empty output."""
    scope, fmt, extra, _ = PLEB_STRATEGIES[strategy]
    cmd = [_STATE["pleb"], "extract", "-", "--scope", scope, "--format", fmt, "-q",
           "--state-dir", _STATE["state_dir"], *extra]
    if url.startswith(("http://", "https://")):
        cmd += ["--url", url]
    try:
        proc = subprocess.run(cmd, input=html.encode("utf-8", "surrogatepass"),
                              capture_output=True, timeout=120)
    except subprocess.TimeoutExpired:
        return "", 124
    if proc.returncode != 0:
        return "", proc.returncode
    return proc.stdout.decode("utf-8", "replace"), 0


def _init(pleb: str, state_dir: str, mineru: str | None, wmb: str | None) -> None:
    env = dict(os.environ, PLEB_NO_HOME_CEF="1")
    os.environ.update(env)
    _STATE.update(pleb=pleb, state_dir=state_dir, extractors={})
    for checkout in (mineru, wmb):
        if checkout:
            sys.path.insert(0, checkout)


# ---------------------------------------------------------------- rouge track

def _rouge_worker(item: tuple) -> list[dict]:
    from eval_baselines.baselines.base import html_to_text_func
    from eval_baselines.imp import ExtractorFactory
    from eval_baselines.utils import calc_rouge_n_score

    track_id, html, url, gt, meta, strategies = item
    out = []
    for name in strategies:
        code = 0
        if name in PLEB_STRATEGIES:
            pred, code = run_pleb(name, html, url)
            if pred and PLEB_STRATEGIES[name][3]:
                try:
                    import markdown
                    rendered = markdown.markdown(pred, extensions=["tables", "fenced_code"])
                    pred = html_to_text_func(rendered, url, "MD")
                except Exception:
                    pred = ""
        else:
            ext = _STATE["extractors"].get(name)
            if ext is None:
                ext = _STATE["extractors"][name] = ExtractorFactory.create_extractor(name)
            _, pred = ext.extract_batch([(html, url)])[0]
        score = calc_rouge_n_score(gt, pred or "")
        out.append({"strategy": name, "track_id": track_id, **score, "exit": code,
                    "pred_chars": len(pred or ""), "gt_chars": len(gt),
                    "level": meta.get("level"), "style": meta.get("style"),
                    "language": meta.get("language"),
                    "has_code": bool(meta.get("code")), "has_table": bool(meta.get("table")),
                    "has_equation": bool(meta.get("equation"))})
    return out


def _rouge_items(bench: Path, strategies: list[str], limit: int | None, split: str):
    with bench.open() as fh:
        n = 0
        for line in fh:
            if limit is not None and n >= limit:
                return
            d = json.loads(line)
            if not in_split(d["track_id"], split):
                continue
            n += 1
            yield (d["track_id"], d["html"], d.get("url") or "", d["convert_main_content"],
                   d.get("meta") or {}, strategies)


def cmd_rouge(args: argparse.Namespace) -> None:
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    rows = collections.defaultdict(list)
    with tempfile.TemporaryDirectory(prefix="pleb-t-wmb-", dir="/tmp") as state, \
            multiprocessing.Pool(args.jobs, _init, (args.pleb_bin, state, args.mineru_html, None)) as pool, \
            (out_dir / "rouge_pages.jsonl").open("w") as sink:
        items = _rouge_items(Path(args.bench), args.strategies, args.limit, args.split)
        for n, results in enumerate(pool.imap_unordered(_rouge_worker, items, chunksize=4), 1):
            for row in results:
                rows[row["strategy"]].append(row)
                sink.write(json.dumps(row, ensure_ascii=False) + "\n")
            if n % 500 == 0:
                print(f"  {n} pages", file=sys.stderr, flush=True)

    summary = _rouge_summary(rows, args.strategies)
    (out_dir / "rouge_summary.json").write_text(json.dumps(summary, indent=2) + "\n")


LOW_RECALL = 0.50   # a page below this has lost its main content (docs/36 §2, tail guard)
REVIEW_DELTA = 0.10  # strictly greater loss in either F1 or recall (docs/36 §5.6)
SPLIT_SIZES = {"dev": 1497, "holdout": 4723, "vault": 1589, "open": 6220, "all": 7809}


def _mean(sel: list[dict], key: str = "f1"):
    return round(statistics.fmean(x[key] for x in sel), 4) if sel else None


def _rouge_summary(rows: dict[str, list[dict]], strategies: list[str]) -> dict:
    summary = {}
    for name in strategies:
        r = rows[name]
        level = lambda lv: [x for x in r if x["level"] == lv]
        summary[name] = {
            "pages": len(r), "all": _mean(r), "simple": _mean(level("simple")),
            "mid": _mean(level("mid")), "hard": _mean(level("hard")),
            "prec": _mean(r, "prec"), "rec": _mean(r, "rec"),
            "nonzero_exit": sum(1 for x in r if x["exit"]),
            "empty_pred": sum(1 for x in r if not x["pred_chars"]),
            "low_recall": sum(1 for x in r if x["rec"] < LOW_RECALL),
        }
    print("| Strategy | Pages | All | Simple | Mid | Hard | Prec | Rec | Exit≠0 | Empty | Rec<0.50 |")
    print("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    for name, s in summary.items():
        print(f"| {name} | {s['pages']} | {s['all']} | {s['simple']} | {s['mid']} | {s['hard']} "
              f"| {s['prec']} | {s['rec']} | {s['nonzero_exit']} | {s['empty_pred']} | {s['low_recall']} |")
    return summary


def _load_pages(path: str, split: str) -> dict[str, dict[str, dict]]:
    rows: dict[str, dict[str, dict]] = collections.defaultdict(dict)
    with open(path) as fh:
        for line in fh:
            row = json.loads(line)
            if in_split(row["track_id"], split):
                if row["track_id"] in rows[row["strategy"]]:
                    raise ValueError(f"duplicate page for {row['strategy']} on {split}")
                rows[row["strategy"]][row["track_id"]] = row
    return rows


def cmd_report(args: argparse.Namespace) -> None:
    """Re-aggregate an existing rouge_pages.jsonl for one split."""
    rows = _load_pages(args.pages, args.split)
    names = args.strategies or sorted(rows)
    _rouge_summary({n: list(rows[n].values()) for n in names}, names)


def paired_ids(base, cand, names, split):
    """Check the full denominator before printing anything, including on sealed splits."""
    if not names or len(names) != len(set(names)):
        raise ValueError("expected a nonempty list of unique strategies")
    ids = set(base.get(names[0], {}))
    if len(ids) != SPLIT_SIZES[split]:
        raise ValueError(f"expected {SPLIT_SIZES[split]} pages on {split}, got {len(ids)}")
    for name in names:
        for arm, data in (("base", base), ("candidate", cand)):
            if data.get(name, {}).keys() != ids:
                raise ValueError(f"missing strategy or mismatched page IDs for {arm} {name} on {split}")
    return sorted(ids)


def cmd_compare(args: argparse.Namespace) -> None:
    """Paired page-level delta between two runs, with a bootstrap 95% interval."""
    base, cand = _load_pages(args.base, args.split), _load_pages(args.candidate, args.split)
    if not args.strategies and base.keys() != cand.keys():
        raise ValueError("strategy sets differ; select a common subset explicitly")
    names = args.strategies or sorted(base)
    ids = paired_ids(base, cand, names, args.split)
    reviews = []
    rng = random.Random(0)
    print("| Strategy | Pages | Base F1 | Cand F1 | ΔF1 | 95% CI | ΔPrec | ΔRec | Pages +0.10 | Pages −0.10 "
          f"| Rec<0.50 base | Rec<0.50 cand | Rec −{REVIEW_DELTA:.2f} |")
    print("|---|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|")
    for name in names:
        d = {k: [cand[name][i][k] - base[name][i][k] for i in ids] for k in ("f1", "prec", "rec")}
        # Avoid treating 0.8 - 0.7 as strictly greater than 0.10 due to float noise.
        gains = {i for i, x in zip(ids, d["f1"]) if round(x, 14) > REVIEW_DELTA}
        losses = {k: {i for i, x in zip(ids, d[k]) if round(x, 14) < -REVIEW_DELTA}
                  for k in ("f1", "rec")}
        boots = sorted(statistics.fmean(rng.choices(d["f1"], k=len(ids))) for _ in range(2000))
        print(f"| {name} | {len(ids)} | {statistics.fmean(base[name][i]['f1'] for i in ids):.4f} "
              f"| {statistics.fmean(cand[name][i]['f1'] for i in ids):.4f} | {statistics.fmean(d['f1']):+.4f} "
              f"| [{boots[50]:+.4f}, {boots[1949]:+.4f}] | {statistics.fmean(d['prec']):+.4f} "
              f"| {statistics.fmean(d['rec']):+.4f} | {len(gains)} "
              f"| {len(losses['f1'])} "
              f"| {sum(base[name][i]['rec'] < LOW_RECALL for i in ids)} "
              f"| {sum(cand[name][i]['rec'] < LOW_RECALL for i in ids)} "
              f"| {len(losses['rec'])} |")
        if args.worst:
            reviews.append(f"\n{name}")
            for rank, (delta, i) in enumerate(sorted(zip(d["f1"], ids))):
                if rank < args.worst or i in losses["f1"]:
                    reviews.append(f"{delta:+.3f}  {i}")
            for i, delta in zip(ids, d["rec"]):
                if i in losses["rec"]:
                    reviews.append(f"rec {delta:+.3f}  {i}")
                if cand[name][i]["rec"] < LOW_RECALL <= base[name][i]["rec"]:
                    reviews.append(f"new tail  {i}")
    if reviews:
        print("\n".join(reviews))


# ----------------------------------------------------------------- fine track

FINE_METRICS = ["overall", "text_edit", "code_edit", "formula_edit", "table_edit", "table_TEDS"]


def cmd_fine(args: argparse.Namespace) -> None:
    sys.path.insert(0, args.webmainbench)
    from webmainbench import DataLoader, Evaluator
    from webmainbench.extractors import BaseExtractor, ExtractionResult

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    dataset = DataLoader.load_jsonl(args.bench)
    dataset.samples = [x for x in dataset.samples if in_split(x.id, args.split)]
    if args.limit:
        dataset.samples = dataset.samples[: args.limit]

    exits = collections.Counter()
    state = tempfile.mkdtemp(prefix="pleb-t-wmb-", dir="/tmp")
    _init(args.pleb_bin, state, None, None)

    class Pleb(BaseExtractor):
        """Runs `pleb extract` on the toolkit-cleaned HTML; a failed extraction scores as empty."""

        def _setup(self) -> None:
            pass

        def _extract_content(self, html, url=None):
            content, code = run_pleb(self.name, html, url or "")
            exits[(self.name, code)] += 1
            return ExtractionResult(content=content, content_list=[], success=True)

    llm = {"use_llm": False}
    evaluator = Evaluator(llm_config=llm, metric_config=llm)
    summary = {}
    for name in args.strategies:
        extractor = Pleb(name) if name in PLEB_STRATEGIES else name
        result = evaluator.evaluate(dataset, extractor)
        summary[name] = {m: round(result.overall_metrics.get(m, 0.0), 4) for m in FINE_METRICS}
        summary[name]["samples"] = result.total_samples
        with (out_dir / f"fine_{name}.jsonl").open("w") as sink:
            for sr in result.sample_results:
                sink.write(json.dumps({
                    "sample_id": sr["sample_id"],
                    "success": sr.get("extraction_success"),
                    "scores": {k: v.get("score") for k, v in (sr.get("metrics") or {}).items()},
                    "pred_chars": len(sr.get("extracted_content") or ""),
                }, ensure_ascii=False) + "\n")
    summary["_pleb_exit_codes"] = {f"{n}:{c}": k for (n, c), k in sorted(exits.items())}
    (out_dir / "fine_summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print("| Extractor | " + " | ".join(FINE_METRICS) + " |")
    print("|---|" + "|".join(["---:"] * len(FINE_METRICS)) + "|")
    for name in args.strategies:
        print(f"| {name} | " + " | ".join(f"{summary[name][m]:.4f}" for m in FINE_METRICS) + " |")
    print("pleb exit codes:", summary["_pleb_exit_codes"])


SPLITS = ["open", "dev", "holdout", "vault", "all"]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="track", required=True)
    for name, fn in (("rouge", cmd_rouge), ("fine", cmd_fine)):
        p = sub.add_parser(name)
        p.add_argument("--bench", required=True, help="dataset JSONL")
        p.add_argument("--pleb-bin", required=True)
        p.add_argument("--out", required=True, help="result directory (outside the repo)")
        p.add_argument("--strategies", required=True, type=lambda s: s.split(","))
        p.add_argument("--limit", type=int)
        p.add_argument("--split", choices=SPLITS, default="open")
        p.add_argument("--milestone-claim", action="store_true",
                       help="permit --split vault or all, which score the sealed vault (docs/36 §3)")
        p.set_defaults(fn=fn)
        if name == "rouge":
            p.add_argument("--jobs", type=int, default=max(1, (os.cpu_count() or 2) - 2))
            p.add_argument("--mineru-html", required=True, help="MinerU-HTML checkout")
        else:
            p.add_argument("--webmainbench", required=True, help="WebMainBench checkout")
    for name, fn in (("report", cmd_report), ("compare", cmd_compare)):
        p = sub.add_parser(name, help=fn.__doc__.replace("%", "%%"))
        p.add_argument("--split", choices=SPLITS, default="open")
        p.add_argument("--milestone-claim", action="store_true",
                       help="permit --split vault or all, which score the sealed vault (docs/36 §3)")
        p.add_argument("--strategies", type=lambda s: s.split(","))
        p.set_defaults(fn=fn)
        if name == "report":
            p.add_argument("pages", help="rouge_pages.jsonl")
        else:
            p.add_argument("base", help="rouge_pages.jsonl from main")
            p.add_argument("candidate", help="rouge_pages.jsonl from the candidate")
            p.add_argument("--worst", type=int, default=0,
                           help="list worst N by F1 and all required reviews per strategy (dev only)")
    args = parser.parse_args()
    if args.split in ("vault", "all") and not args.milestone_claim:
        parser.error(f"--split {args.split} scores the sealed vault; it needs --milestone-claim (docs/36 §3)")
    if getattr(args, "worst", 0) and args.split != "dev":
        parser.error("--worst lists page ids and is allowed on --split dev only (docs/36 §3)")
    try:
        args.fn(args)
    except ValueError as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
