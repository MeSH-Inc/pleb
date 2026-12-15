"""Dev only. Estimate the cost of escalating short article projections."""
import argparse
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from webmainbench.score import in_split  # noqa: E402


def ratios(path):
    pages = {}
    with path.open() as f:
        for line in f:
            row = json.loads(line)
            key, strategy = row["track_id"], row["strategy"]
            if not in_split(key, "dev"):
                raise ValueError("requires a dev-only file")
            page = pages.setdefault(key, {})
            if strategy in page or row["exit"]:
                raise ValueError("duplicate or unsuccessful projection")
            page[strategy] = row
    if len(pages) != 1497:
        raise ValueError("incomplete development panel")
    for page in pages.values():
        article = page["pleb-article-md"]
        clean = page["pleb-clean-md"]
        ratio = article["pred_chars"] / max(1, clean["pred_chars"])
        yield ratio, page["pleb-article-md-renorm"]["rec"] < .50


def counts(rows, cutoff):
    accepted = [tail for ratio, tail in rows if ratio >= cutoff]
    caught = sum(tail for ratio, tail in rows if ratio < cutoff)
    return dict(cutoff=cutoff, accepted=len(accepted), misses=sum(accepted),
                caught=caught, other_flags=len(rows) - len(accepted) - caught)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dev_pages", type=Path)
    rows = list(ratios(parser.parse_args().dev_pages))
    print(json.dumps([counts(rows, cut) for cut in (0, .25, .50, .75, .90, 1)], indent=2))
