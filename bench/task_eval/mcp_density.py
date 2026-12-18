"""Paired MCP density test. Feed test-only serve_io sessions exclusively loopback fixtures."""
import argparse
from contextlib import contextmanager
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess

import dated_claims as dates
import peer_claims as peers
from evaluate import FixtureHTTPServer, TokenCounter, compact_json, pleb_environment


@contextmanager
def driver(binary, *, searxng_url=None):
    env = pleb_environment()
    if searxng_url:
        env["SEARXNG_URL"] = searxng_url
    with subprocess.Popen([binary, "--ignored", "--nocapture", "--test-threads=1", "replay"],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                          env=env) as child:
        def call(name, args):
            rpc = dict(jsonrpc="2.0", id=2, method="tools/call", params=dict(name=name, arguments=args))
            print(compact_json(rpc), file=child.stdin, flush=True)
            for line in child.stdout:
                if "MCP_REPLY " in line:
                    return line.split("MCP_REPLY ", 1)[1]
            raise RuntimeError("MCP fixture driver exited before replying")

        try:
            yield call
        finally:
            child.stdin.close()
            if child.wait(timeout=30):
                raise RuntimeError("MCP replay failed")


def decode(raw, mode, compact):
    reply = json.loads(raw)
    if reply.get("id") != 2 or "result" not in reply or reply["result"].get("isError") is not False:
        raise ValueError(f"no successful MCP response: {reply!r}")
    result = reply["result"]
    meta = result["structuredContent"]
    texts = [x["text"] for x in result["content"]]
    if mode == "map":
        if compact and texts:
            raise ValueError("unexpected duplicate map text")
        return meta, []
    rows = meta["items" if mode == "batch" else "pages"]
    if compact:
        if meta.get("compact") is not True or len(texts) != len(rows):
            raise ValueError("each row needs its own original body")
    else:
        # The full formatter appends a body after each numbered header.
        parts = re.split(r"\n\n---\n## \[\d+/\d+\] ", texts[0])[1:]
        if len(parts) != len(rows):
            raise ValueError("missing full MCP item")
        texts = []
        for row, part in zip(rows, parts, strict=True):
            wire = part.encode()
            split = len(wire) - row["content_bytes"]
            header, body = wire[:split].decode(), wire[split:].decode()
            texts.append(body)
            if mode == "crawl":
                outcome = re.search(r" \| Outcome: ([^ |]+)", header)
                row["content_outcome"] = outcome[1] if outcome else "complete"
                warning = re.search(r"^Warning: (.+)$", header, re.M)
                if warning:
                    row["warning"] = warning[1]
    return meta, [dict(row, content=text) for row, text in zip(rows, texts)]


def validate(case, mode, server, meta, pages):
    if mode == "map":
        return meta["urls"] == [server.base_url + "/manual/13"] and not meta.get("focus_tie")
    if mode == "crawl":
        if meta.get("failed_pages") or not pages or pages[0]["url"] != server.base_url + "/manual":
            return False
    if isinstance(case, peers.Pair):
        return peers.judge(case, pages, server, int(mode == "crawl"))
    if mode == "crawl":
        pages = [dict(p) for p in pages[1:]]
        for p in pages:
            if "claim_conflict" in p:
                p["claim_conflict"] = dict(p["claim_conflict"], peer_index=p["claim_conflict"]["peer_index"]-1)
    return dates.judge(case, pages, server)


def arguments(server, case, mode, reverse):
    root = server.base_url + "/manual"
    focus = case.query if isinstance(case, dates.Case) else "Report policy"
    if mode == "batch":
        urls = [root + "/81", root + "/13"]
        name, args = "pleb_fetch", dict(urls=urls[::-1] if reverse else urls, max_bytes=1200)
    elif mode == "map":
        name, args = "pleb_map", dict(url=root, limit=1, max_attempts=1, no_sitemap=True)
    else:
        name, args = "pleb_crawl", dict(url=root, max_pages=3, max_attempts=3, depth=1)
    return name, dict(args, focus=focus)


def check(call, counter, server, case, mode, reverse, compact):
    name, args = arguments(server, case, mode, reverse)
    if compact:
        args.update(max_tokens=2000, reserve_tokens=500)
    before = len(server.requests)
    raw = call(name, args)
    gets = len(server.requests)-before
    meta, pages = decode(raw, mode, compact)
    tokens = counter.count(raw)
    if (gets != (4 if mode == "crawl" else 2) or tokens > 1500
            or not validate(case, mode, server, meta, pages)):
        raise AssertionError((case.name, mode, reverse, compact, gets, tokens, meta, pages))
    return dict(tokens=tokens, requests=gets, bytes=len(raw.encode())), meta, pages


def check_boundary(call, counter, server, case, mode, reverse, size):
    """Cross-check the Rust tokenizer with the independent Python encoding."""
    name, args = arguments(server, case, mode, reverse)
    before = len(server.requests)
    raw = call(name, dict(args, max_tokens=size + 99, reserve_tokens=100))
    result = json.loads(raw)["result"]
    meta = result["structuredContent"]
    if (len(server.requests) - before != (4 if mode == "crawl" else 2)
            or counter.count(raw) >= size or result["isError"] is not True or result["content"]
            or meta.get("kind") != "token_budget" or meta.get("required_tokens") != size):
        raise AssertionError(("one token short", mode, case.name, size, meta))
    return dict(mode=mode, case=case.name, required=size, error_tokens=counter.count(raw))


def run(binary, baseline):
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires cached o200k_base")
    fingerprint = sha256(Path(binary).read_bytes()).hexdigest()
    rows, boundaries = [], {}
    with FixtureHTTPServer([]) as server, driver(binary) as call:
        for panel, cases in [(dates, dates.CASES), (peers, peers.PAIRS)]:
            for case in cases:
                for reverse in (False, True):
                    panel.install(server, case, reverse)
                    for mode in ["batch", "crawl"] + (["map"] if case.kind == "date" else []):
                        full, meta, pages = check(call, counter, server, case, mode, reverse, False)
                        row = dict(case=case.name, panel=panel.__name__, reverse=reverse, mode=mode, full=full)
                        if not baseline:
                            small, other, bodies = check(call, counter, server, case, mode, reverse, True)
                            for field in ("focus_tie", "stop_reason", "truncated", "pages_attempted", "failed_pages",
                                          "document_leaves", "seed_url", "urls"):
                                if meta.get(field) != other.get(field):
                                    raise AssertionError((case.name, mode, field))
                            for left, right in zip(pages, bodies, strict=True):
                                for field in ("url", "content", "acquired_sha256", "focus_outcome", "focus_section", "focus_support",
                                              "claim_conflict", "title", "status_code", "depth", "content_outcome"):
                                    if left.get(field) != right.get(field):
                                        raise AssertionError((case.name, mode, field))
                                if left.get("warning") and left["warning"] != right.get("warning"):
                                    raise AssertionError("lost warning")
                                if right.get("focus_outcome") == "edition_conflict" and not right.get("warning"):
                                    raise AssertionError("lost edition warning")
                            if mode not in boundaries and (mode == "map" or any(p.get("claim_conflict") for p in pages)):
                                boundaries[mode] = check_boundary(call, counter, server, case, mode, reverse, small["tokens"])
                            row["compact"] = small
                        rows.append(row)
    if fingerprint != sha256(Path(binary).read_bytes()).hexdigest():
        raise RuntimeError("driver changed during test")
    if not baseline and set(boundaries) != {"batch", "crawl", "map"}:
        raise AssertionError("missing over-budget probe")
    return dict(driver_sha256=fingerprint, tokenizer=counter.name, rows=rows, boundaries=boundaries)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True)
    parser.add_argument("--baseline", action="store_true")
    opts = parser.parse_args()
    data = run(opts.driver, opts.baseline)
    print(json.dumps(data, indent=2))
    if not opts.baseline:
        totals = [sum(row[key]["tokens"] for row in data["rows"]) for key in ("full", "compact")]
        if totals[1] > 0.7 * totals[0]:
            raise SystemExit(f"missed the 30% reduction target: {totals}")
