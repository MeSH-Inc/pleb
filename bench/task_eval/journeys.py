"""Compare agent-visible MCP stages from the same starting information on loopback."""
import argparse
import hashlib
import json
from pathlib import Path
import time
import urllib.parse

import comparison
import dated_editions
import discovery
import editions
from evaluate import FixtureHTTPServer, TASKS_PATH, TokenCounter, compact_json, score_batch_result
from focus_budgets import missing_evidence
from journey_cost import summarize
import mcp_density
from retrieval import CASES as QUESTIONS


# Not in the original four questions. A scoped search also sees an off-scope
# copy first. Both readers must verify the publisher's bytes and the exception.
HOLDOUT = (
    discovery.Case("exports", "When do archived exports expire?", "retention", "Export retention",
                   "Archived exports expire after 72 hours. Pinned exports are exempt.",
                   (("logs", "Job logs"), ("live", "Live exports"))),
    discovery.Case("pass", "Can I transfer a visitor pass under v1.4?", "passes", "Visitor passes v1.4",
                   "Visitor passes may be transferred once. Staff passes cannot be transferred.",
                   (("old", "Visitor passes v1.3"), ("issue", "Issuing cards")), scoped=True),
)


def controls(server):
    # Adversarial pairs are separate checks, never extra answered questions.
    # Two authorized reads. The provider names the stale page first.
    for name in ("historical", "unavailable", "same_edition", "iso"):
        if name == "unavailable":
            case = editions.install(server, name, False)
            question, judge = case.question, editions.judge
        else:
            case = next(c for c in dated_editions.CASES if c.name == name)
            dated_editions.install(server, case, False)
            question, judge = case.query, dated_editions.judge
        query = urllib.parse.quote(f"site:{server.base_url.removeprefix('http://')}/manual {question}", safe="")
        results = [dict(url=f"{server.base_url}/manual/{key}", title=question, content="Current policy")
                   for key in ("81", "13")]
        server.routes[f"/search?format=json&q={query}&pageno=1"] = dict(
            status=200, content_type="application/json", body=json.dumps(dict(results=results)).encode())
        yield name, question, lambda pages, case=case, judge=judge: judge(case, pages, server)


class Journey:
    def __init__(self, server, call, counter):
        self.server, self.call, self.counter = server, call, counter
        self.start = len(server.requests)
        self.turns = self.inputs = self.tokens = 0
        self.elapsed = 0.0

    def invoke(self, name, **args):
        args["compact"] = True
        rpc = dict(jsonrpc="2.0", id=2, method="tools/call", params=dict(name=name, arguments=args))
        self.inputs += self.counter.count(compact_json(rpc) + "\n")
        self.turns += 1
        start = time.perf_counter()
        raw = self.call(name, args)
        self.elapsed += time.perf_counter() - start
        self.tokens += self.counter.count(raw)
        return raw

    def row(self, strategy, task, verified, **extra):
        paths = self.server.requests[self.start:]
        providers = sum(p.startswith("/search?") for p in paths)
        # The fixture provider is unmetered. No other provider is configured.
        return dict(strategy=strategy, task=task, turns=self.turns, input_tokens=self.inputs,
                    tokens=self.tokens, ms=round(self.elapsed*1000, 1), provider_calls=providers,
                    provider_credits=0, origin_requests=len(paths)-providers,
                    supported=bool(verified and self.tokens <= 2000), **extra)

    def search(self, question, scoped, limit, adaptive):
        args = dict(query=question, provider="searxng", limit=limit)
        if scoped:
            args["site"] = self.server.base_url + "/manual"
        cap = 1600 // limit
        if adaptive:
            raw = self.invoke("pleb_search", **args, read_bytes=cap)
        else:
            found = json.loads(self.invoke("pleb_search", **args))["result"]["structuredContent"]
            urls = [r["url"] for r in found["results"]]
            if len(urls) != limit or any(not u.startswith(self.server.base_url + "/") for u in urls):
                raise ValueError("unexpected fixture destination")
            raw = self.invoke("pleb_fetch", urls=urls, focus=question, max_bytes=cap)
        meta, pages = mcp_density.decode(raw, "batch", True)
        paths = self.server.requests[self.start:]
        if (sum(p.startswith("/search?") for p in paths) != 1 or len(paths) != limit + 1
                or len(pages) != limit or (adaptive and meta.get("provider") != "searxng")):
            raise ValueError("provider, origin or result count changed")
        return pages


def known(server, new, manifest):
    tasks = {t["id"]: t for t in manifest["tasks"]}
    for key, question, _ in QUESTIONS:
        task = tasks[key]
        url = server.base_url + task["path"]
        digest = hashlib.sha256(server.routes[task["path"]]["body"]).hexdigest()
        j = new()
        raw = j.invoke("pleb_fetch", url=url, focus=question, max_bytes=4000)
        result = json.loads(raw)["result"]
        page = dict(result["structuredContent"], content=result["content"][0]["text"])
        missing = missing_evidence(url, task, 4000, digest, result["isError"], page, raw)
        yield j.row("url", key, not missing and server.requests[j.start:] == [task["path"]])
    for task in manifest["batch_tasks"]:
        j = new()
        urls = [server.base_url + path for path in task["paths"]]
        raw = j.invoke("pleb_fetch", urls=urls, focus=task["query"], max_bytes=1600)
        _, pages = mcp_density.decode(raw, "batch", True)
        score = score_batch_result(task, server.base_url, pages, raw, 2000, j.counter)
        custody = all(page["url"] == url and (not page["ok"] or (
            page.get("final_url", url) == url and page["acquired_sha256"] ==
            hashlib.sha256(server.routes[path]["body"]).hexdigest()))
            for page, url, path in zip(pages, urls, task["paths"], strict=True))
        yield j.row("sources", task["id"], score["supported"] and custody
                    and comparison.primary_evidence(task, server.base_url, pages, {})
                    and sorted(server.requests[j.start:]) == sorted(task["paths"]))
    for case in discovery.CASES:
        discovery.install_routes(server, case, False)
        j = new()
        raw = j.invoke("pleb_crawl", url=server.base_url + "/manual", focus=case.question, depth=1,
                       max_pages=2, max_attempts=2, max_output_bytes=3000, path_filter="/manual/")
        meta, pages = mcp_density.decode(raw, "crawl", True)
        yield j.row("site", case.name, len(pages) == 2 and meta["pages_attempted"] <= 2
                    and discovery.supported_page(pages[1], case, server))


def replay(server, new, manifest, adaptive):
    rows = list(known(server, new, manifest))
    checks = []
    for case in (*discovery.CASES, *HOLDOUT):
        discovery.install_routes(server, case, False)
        j = new()
        pages = j.search(case.question, case.scoped, 1, adaptive)
        rows.append(j.row("scoped_search" if case.scoped else "question", case.name,
                          discovery.supported_page(pages[0], case, server), holdout=case in HOLDOUT))
        if case.scoped or case in HOLDOUT:
            continue
        # Reverse actual provider hits. Identical text and titles give no
        # basis for choosing the publisher. Require both attributable pages.
        route = next(v for k, v in server.routes.items() if k.startswith("/search?"))
        hits = json.loads(route["body"])["results"][::-1]
        route["body"] = json.dumps(dict(results=hits)).encode()
        j = new()
        pages = j.search(case.question, False, 2, adaptive)
        copy = "/manual-notes/copy"
        url = server.base_url + copy
        valid = (pages[0]["url"] == pages[0].get("final_url", url) == url
                 and pages[0]["acquired_sha256"] == hashlib.sha256(server.routes[copy]["body"]).hexdigest()
                 and pages[0]["content_outcome"] == "complete" and pages[0]["content"] == pages[1]["content"]
                 and discovery.supported_page(pages[1], case, server))
        checks.append(j.row("ambiguity", case.name, valid))
    for name, query, judge in controls(server):
        j = new()
        pages = j.search(query, True, 2, adaptive)
        checks.append(j.row("peer", name, judge(pages)))
    return rows, checks


def boundaries(server, new):
    # Only the new publisher-read operation promises to enforce search scope
    # across redirects. Never grant the page reached outside it as evidence.
    case = discovery.CASES[0]
    for kind in ("location", "refresh"):
        discovery.install_routes(server, case, False)
        path = "/manual/" + case.target
        other = "/manual-notes/copy"
        if kind == "location":
            server.routes[path] = dict(status=302, location=other, content_type="text/html", body=b"")
        else:
            body = f'<html><head><meta http-equiv="refresh" content="0;url={other}"></head></html>'
            server.routes[path]["body"] = body.encode()
        j = new()
        pages = j.search(case.question, True, 1, True)
        if pages[0]["ok"] or pages[0]["content"] or server.requests[-1] != path:
            raise ValueError(f"{kind} escaped scope or was returned as evidence")
    discovery.install_routes(server, case, False)
    j = new()
    raw = j.invoke("pleb_search", provider="searxng", query=case.question, limit=1,
                   site=server.base_url + "/manual", read_bytes=1600, max_tokens=128)
    reply = json.loads(raw)["result"]
    if (not reply["isError"] or reply["structuredContent"].get("kind") != "token_budget"
            or j.tokens > 128 or reply["content"]):
        raise ValueError("partial evidence returned on budget failure")
    # The same SearXNG payload includes a second distinct peer after
    # a fragment alias. Spending both slots on the first URL hides a conflict.
    for name, query, judge in controls(server):
        if name != "same_edition":
            continue
        route = next(v for k, v in server.routes.items() if k.startswith("/search?"))
        hits = json.loads(route["body"])["results"]
        for first, second in (hits, hits[::-1]):
            alias = dict(first, url=first["url"] + "#terms")
            route["body"] = json.dumps(dict(results=[first, alias, second])).encode()
            pages = new().search(query, True, 2, True)
            if [p["url"] for p in pages] != [first["url"], second["url"]] or not judge(pages):
                raise ValueError("duplicate displaced a disagreeing peer")
    return ["location", "refresh", "token_budget", "fragment_alias", "fragment_alias_reverse"]


def identity(binary):
    modules = (discovery, editions, dated_editions, mcp_density)
    files = [Path(__file__), *(Path(m.__file__) for m in modules)]
    return dict(**comparison.identity(binary),
                journeys_sha256=hashlib.sha256(b"".join(f.read_bytes() for f in files)).hexdigest())


def run(binary, adaptive):
    before = identity(binary)
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires cached o200k_base")
    manifest = json.loads(TASKS_PATH.read_text())
    with FixtureHTTPServer(manifest["tasks"]) as server, mcp_density.driver(
            binary, searxng_url=server.base_url) as call:
        def new():
            return Journey(server, call, counter)

        rows, checks = replay(server, new, manifest, adaptive)
        probes = boundaries(server, new) if adaptive else []
    if identity(binary) != before:
        raise ValueError("driver or harness changed during replay")
    groups = summarize(rows)
    groups.update(summarize([dict(row, strategy="overall") for row in rows]))
    groups.update(summarize([dict(row, strategy="search") for row in rows if "holdout" in row]))
    return dict(**before, tokenizer=counter.name, adaptive=adaptive, journeys=groups, rows=rows, checks=checks, probes=probes)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True)
    parser.add_argument("--adaptive", action="store_true")
    args = parser.parse_args()
    data = run(args.driver, args.adaptive)
    print(json.dumps(data, indent=2))
    raise SystemExit(any(not row["supported"] for row in data["rows"] + data["checks"]))
