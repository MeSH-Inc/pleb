"""End-to-end offline research panel. Run as a script from any directory."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import shutil
import sys
import time
from urllib.parse import urlsplit

from client import Client, Failure, token_counter
from panel import BLOCKS, QUESTIONS, FIXTURES, digest, origin

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from evaluate import isolated  # noqa: E402


def discover(question, catalogue, base):
    """Rank visible link labels only. A tie is an unresolved source choice."""
    def words(text):
        return set(re.findall(r"\w{3,}", text.casefold()))

    ranked = []
    for label, link, pin in re.findall(r"\[([^]]+)\]\(([^)]+)\)(?: ([0-9a-f]{64}))?", catalogue):
        if link.startswith(base + "/"):
            ranked.append((len(words(question) & words(label)), link, pin))
    ranked.sort(reverse=True)
    if not ranked or not ranked[0][0] or len(ranked) > 1 and ranked[0][0] == ranked[1][0]:
        raise Failure("ambiguous discovery")
    return ranked[0][1:]


def verify(url, sha, receipt, read):
    # A local import asserts no independently authenticated remote provenance.
    text = read.get("content", "")
    if not (text and receipt["citation"] == read["citation"]
            and receipt["origin_kind"] == "local_import"
            and read["provenance"]["origin_kind"] == "local_import"
            and url == receipt["final_url"] == read["provenance"]["final_url"]
            and sha == receipt["acquired_sha256"] == read["provenance"]["acquired_sha256"]
            and digest(text.encode()) == read["slice_sha256"] == receipt["projected_sha256"]
            == read["provenance"]["projected_sha256"]
            and read["truncated"] is False
            and all(read["integrity"].get(name + "_verified") is True
                    for name in ("blob", "unit", "record", "projection"))):
        raise Failure("unverified citation")


def complete(result):
    if result.get("content_outcome") != "complete" or result.get("truncated") or not result.get("content"):
        raise Failure(result.get("kind") or result.get("content_outcome") or "empty")


def research(c, base, row):
    catalogue = c.fetch("discover", base + "/")
    complete(catalogue)
    url, pin = discover(row["question"], catalogue["content"], base)
    row["route"] = urlsplit(url).path
    row["url"] = url
    doc = c.fetch("acquire", url, pin)
    if pin and doc.get("kind") == "digest_mismatch":
        row["blocker"] = "stale_digest"
        doc = c.fetch("refresh", url)
    if "block_reason" in doc:
        row["reason"] = doc["block_reason"]
    complete(doc)
    row["acquired"] = True
    path = c.download(url)
    sha = digest(path.read_bytes())
    if sha != doc["acquired_sha256"]:
        if row.get("blocker"):
            raise Failure("multiple changes")
        row["blocker"] = "changed_bytes"
        doc = c.fetch("refresh", url, sha)
        complete(doc)
        if doc["acquired_sha256"] != sha:
            raise Failure("unconfirmed change")
    if doc["final_url"] != url:
        raise Failure("unexpected source")
    row["sha256"] = sha
    # Never submit unclassified bytes to the evidence store.
    receipt = c.store(url, path, doc["content_type"])
    if "citation" not in receipt:
        raise Failure(receipt.get("kind", "import"))
    read = c.replay(receipt["citation"])
    verify(url, sha, receipt, read)
    if read["content"] != doc["content"]:
        raise Failure("projection drift")
    row.update(citation=read["citation"], passage=read["content"], replay=True,
               projected=doc["content"], terminal="read")


def attempt(binary, surface, task, count, cold=False):
    row = dict(task=task, question=QUESTIONS[task], surface=surface)
    with isolated() as home, origin() as (base, requests, _, _):
        started = time.perf_counter()
        if cold:
            binary = shutil.copy2(binary, Path(home) / "pleb")
        c = Client(binary, home, surface, count)
        try:
            try:
                c.start()
                if cold:
                    c.cli("help", "fetch", "-h")
                research(c, base, row)
                row["passage_ms"] = round(1000 * (time.perf_counter() - started), 2)
            finally:
                c.close()
        except (Failure, TimeoutError, ValueError, KeyError, OSError) as error:
            row.update(terminal=str(error), replay=False)
        row["elapsed_ms"] = round(1000 * (time.perf_counter() - started), 2)
        row["requests"] = list(requests)
        row["calls"] = c.calls
        row["tokens"] = sum(call["tokens"] for call in c.calls)
        row["bytes"] = sum(call["bytes"] for call in c.calls)
        return row


def contract():
    root = Path(__file__).resolve().parent
    files = [root / name for name in ("panel.py", "journey.py", "client.py")]
    files.append(root.parent / "evaluate.py")
    files += [FIXTURES / file for _, file, _ in BLOCKS.values()]
    return digest(b"".join(path.read_bytes() for path in files))


def collect(binary, count, repeats):
    return [dict(attempt(binary, surface, key, count), run=i)
            for i in range(repeats) for key in QUESTIONS for surface in ("cli", "mcp")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default="pleb")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    if args.repeats < 1 or not shutil.which(args.pleb_bin):
        parser.error("provide at least one run and an executable --pleb-bin")
    binary = Path(shutil.which(args.pleb_bin)).resolve()
    import tiktoken
    count = token_counter()

    identity = digest(binary.read_bytes())
    rows = collect(binary, count, args.repeats)
    cold = [dict(attempt(binary, "cli", "conditions", count, cold=True), run=i) for i in range(3)]
    if digest(binary.read_bytes()) != identity:
        raise Failure("binary changed")
    # The installer hint on unavailable pages includes its absolute path.
    scripts = binary.parent.parent / "share/pleb/scripts"
    layout = dict(path_sha256=digest(str(binary).encode()),
                  installers=sorted(p.name for p in scripts.glob("install-cef-*.sh")))
    result = dict(binary=identity, layout=layout, contract=contract(), encoding="o200k_base",
                  tokenizer=tiktoken.__version__, runs=args.repeats, rows=rows, cold=cold)
    args.out.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n")
    print(Counter((r["surface"], r["terminal"]) for r in rows))


if __name__ == "__main__":
    main()
