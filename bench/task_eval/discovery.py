"""Replay question-to-passage discovery with local SearXNG, maps and bounded crawls."""
import argparse
from dataclasses import dataclass
import hashlib
from html import escape
import json
from pathlib import Path
import subprocess
import time
import urllib.parse

from journey_cost import input_tokens, summarize
from evaluate import (FixtureHTTPServer, TokenCounter, isolated, json_object, pleb_environment,
                      normalize_for_evidence, run_identity)


@dataclass(frozen=True)
class Case:
    name: str
    question: str
    target: str
    title: str
    passage: str
    other: tuple[tuple[str, str], ...]
    scoped: bool = False
    sitemap: bool = False


CASES = (
    Case("policy", "What is the refund window in v3.2 and which purchases are excluded?",
         "17", "Refund window v3.2",
         "Refunds are available within 14 days of payment. Gift cards are excluded.",
         (("11", "Refund window v3.1"), ("12", "Receipt retention")), scoped=True),
    Case("api", "How does submit_job v5.1 handle a retry after a timeout?",
         "v5.1/submit_job", "Job submission v5.1",
         "Retry submit_job with the same job key after a timeout. Keys expire after 24 hours.",
         (("v5.0/submit_job", "Job submission v5.0"), ("v5.1/dashboard", "Dashboard")),
         scoped=True, sitemap=True),
    Case("guide", "When should I rotate signing keys for a release?",
         "key-maintenance", "Rotate signing keys",
         "Rotate signing keys before a release. Preserve the previous key for seven days.",
         (("announcements", "Release news"), ("a", "Overview"))),
    Case("reference", "What does the upload quota count?",
         "a", "Upload quota",
         "The upload quota counts accepted files. Failed uploads do not count.",
         (("b", "Download quota"), ("c", "Other limits")), sitemap=True),
)


def install_routes(server, case, reverse):
    site = server.base_url + "/manual"
    url = site + "/" + case.target
    links = [(case.target, case.title), *case.other]
    if case.name != "reference":
        links = links[1:] + links[:1]
    if reverse:
        links.reverse()
    server.routes.clear()

    def add(path, body, mime="text/html"):
        server.routes[path] = dict(status=200, content_type=mime, body=body.encode())

    add("/robots.txt", "User-agent: *\nAllow: /\n", "text/plain")
    anchors = "".join(f'<p><a href="/manual/{p}">{escape(t)}</a></p>' for p, t in links)
    # Repeated menu destinations have short labels. The article names the editions.
    menu = "".join(f'<a href="/manual/{p}">Details</a>' for p, _ in links)
    add("/manual", f"<nav>{menu}</nav><main><h1>Manual</h1><p>Choose a reference page.</p>{anchors}</main>")
    for path, title in case.other:
        add("/manual/" + path, f"<h1>{title}</h1><p>Archived instructions. See the latest manual.</p>")
    add("/manual/" + case.target, f"<main><h1>{case.title}</h1><p>{case.passage}</p></main>")
    if case.sitemap:
        entries = "".join(f"<url><loc>{site}/{p}</loc></url>" for p, _ in links)
        add("/sitemap.xml", f"<urlset>{entries}</urlset>", "application/xml")

    # Identical words on an unofficial page or in a snippet cannot earn credit.
    mirror = "/manual-notes/copy"
    add(mirror, f"<h1>{case.title}</h1><p>{case.passage}</p>")
    results = [dict(url=url, title=case.title, content="See the reference for exceptions.")]
    query = case.question
    if case.scoped:
        query = f"site:{site.removeprefix('http://')} {query}"
        results.insert(0, dict(url=server.base_url + mirror, title=case.title, content=case.passage))
    else:
        results.append(dict(url=server.base_url + mirror, title=case.title, content=case.passage))
    encoded = urllib.parse.quote(query, safe="")
    add(f"/search?format=json&q={encoded}&pageno=1", json.dumps(dict(results=results)), "application/json")


def supported_page(page, case, server):
    path = "/manual/" + case.target
    url = server.base_url + path
    digest = hashlib.sha256(server.routes[path]["body"]).hexdigest()
    content = normalize_for_evidence(page.get("content", ""))
    return (page.get("url") == url and page.get("final_url", url) == url
            and page.get("status_code") == 200 and page.get("content_outcome") == "complete"
            and page.get("acquired_sha256") == digest
            and case.title + " " + case.passage in content)


def check(binary, server, home, case, mode, reverse, counter):
    install_routes(server, case, reverse)
    site = server.base_url + "/manual"
    start = len(server.requests)
    tokens = inputs = turns = 0
    elapsed = 0.0
    env = dict(pleb_environment(), SEARXNG_URL=server.base_url)

    def call(*args):
        nonlocal tokens, inputs, turns, elapsed
        turns += 1
        inputs += input_tokens(counter, *args, "--json")
        started = time.perf_counter()
        proc = subprocess.run([binary, "--state-dir", home, *args, "--json", "--no-daemon"],
                              env=env, capture_output=True, text=True, timeout=20)
        elapsed += time.perf_counter() - started
        tokens += counter.count(proc.stdout) + counter.count(proc.stderr)
        if proc.returncode:
            raise ValueError(f"{mode} failed: {proc.stderr[:300]}")
        return json_object(proc.stdout)

    focus = ["--focus", case.question]
    if mode == "crawl":
        result = call("crawl", site, "--depth", "1", "--max-pages", "2", "--max-attempts", "2",
                      "--max-output-bytes", "3000", "--path-filter", "/manual/", *focus)
        if result["pages_attempted"] > 2:
            raise ValueError("crawl exceeded its page budget")
        pages = result["pages"][1:]
    else:
        if mode == "search":
            scoped = ["--site", site] if case.scoped else []
            result = call("search", "--provider", "searxng", "-n", "1", *scoped, case.question)
            urls = [row["url"] for row in result["results"]]
        else:
            extra = focus if mode == "focused_map" else []
            sitemap = [] if case.sitemap else ["--no-sitemap"]
            result = call("map", site, "-n", "1", "--max-attempts", "1",
                          "--path-filter", "/manual/", *sitemap, *extra)
            if result["pages_attempted"] > 1:
                raise ValueError("map exceeded its page budget")
            urls = result["urls"]
        if len(urls) > 1:
            raise ValueError("candidate cap exceeded")
        pages = []
        if urls:
            if not urls[0].startswith(server.base_url + "/"):
                raise ValueError("fixture escaped its origin")
            pages.append(call("fetch", urls[0], "--max-bytes", "1600", *focus))
    requests = server.requests[start:]
    searches = sum(p.startswith("/search?") for p in requests)
    if searches != int(mode == "search") or len(pages) > 1:
        raise ValueError("unexpected provider or page count")
    # Audit after the workflow. This ledger read is never shown to the reader.
    stats = json.loads(subprocess.check_output(
        [binary, "--state-dir", home, "stats", "--section", "search", "--json"],
        env=env, text=True, timeout=10))["search"]
    if stats["total_provider_requests"] != searches:
        raise ValueError("provider ledger and server disagree")
    return dict(task=case.name, strategy=mode, reverse=reverse, tokens=tokens,
                turns=turns, input_tokens=inputs, ms=round(elapsed * 1000, 1),
                requests=len(requests), provider_calls=searches,
                provider_credits=stats["total_credits"], origin_requests=len(requests)-searches,
                selected=pages[0]["url"].removeprefix(server.base_url) if pages else None,
                supported=bool(pages and supported_page(pages[0], case, server) and tokens <= 2000))


def identity(binary):
    digest = hashlib.sha256(Path(__file__).read_bytes())
    digest.update(Path(__file__).with_name("journey_cost.py").read_bytes())
    return {**run_identity(binary), "discovery_sha256": digest.hexdigest()}


def run(binary, baseline):
    before = identity(binary)
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires cached o200k_base")
    modes = ["search", "map", "crawl"] + ([] if baseline else ["focused_map"])
    rows = []
    with FixtureHTTPServer([]) as server:
        for case in CASES:
            for reverse in (False, True):
                for mode in modes:
                    with isolated() as home:
                        rows.append(check(binary, server, home, case, mode, reverse, counter))
    if before != identity(binary):
        raise ValueError("binary or harness changed during run")
    return {**before, "journeys": summarize(rows),
            "tokenizer": counter.name, "budget": 2000, "rows": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True)
    parser.add_argument("--baseline", action="store_true", help="omit the new map --focus option")
    args = parser.parse_args()
    report = run(args.pleb_bin, args.baseline)
    print(json.dumps(report, indent=2))
    if not args.baseline:
        raise SystemExit(any(not r["supported"] for r in report["rows"]))
