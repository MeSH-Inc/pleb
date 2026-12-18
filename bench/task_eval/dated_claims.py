"""Date-labelled editions and peer disagreements in both input orders, using loopback only."""
import argparse
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path
import subprocess

from evaluate import FixtureHTTPServer, TokenCounter, isolated, normalize_for_evidence, pleb_environment, run_identity


@dataclass(frozen=True)
class Case:
    name: str
    query: str
    left: tuple[str, str]
    right: tuple[str, str]
    kind: str = ""
    titles: tuple[str, str] = ("", "")


TOPIC = "Refund window"
OLD = "Claims expire in 30 days. Excludes transfers."
NEW = "Claims expire in 14 days. Excludes gift cards."
APRIL = "Refund window — 2025-04-01 edition"
GUIDES = ("Billing guide", "Billing guide")
CASES = (
    Case("iso", "Refund window 2025-04-01",
         ("Refund window — 2024-04-01 edition", OLD + " See the 2025-04-01 edition."), (APRIL, NEW), "date"),
    Case("named", "Refund window April 1, 2025",
         ("Refund window — April 2, 2025 edition", OLD), ("Refund window — 2025-04-01 edition", NEW), "date", GUIDES),
    Case("historical", "Refund window 2024-02-29",
         ("Refund window — 2025-02-28 edition", OLD), ("Refund window — 29 Feb 2024 edition", NEW), "date"),
    Case("monthly", "Refund window April 2025 edition",
         ("Refund window — April 2024 edition", OLD), ("Refund window — 2025-04 edition", NEW), "date"),
    Case("annual", "Refund window 2025 edition",
         ("Refund window — 2024 edition", OLD + " See the 2025 edition."), ("Refund window — 2025 edition", NEW), "date"),
    Case("same_edition", "Refund window 2025-04-01", (APRIL, OLD), (APRIL, NEW), "quantity"),
    Case("cross_format", "Refund window 2025-04-01",
         ("Refund window — 1 April 2025 edition", OLD), (APRIL, NEW), "quantity", GUIDES),
    Case("publishers", TOPIC, (TOPIC, OLD), (TOPIC, NEW), "quantity",
         ("Refund window | 2025-04-01 | Publisher A", "Refund window | 1 April 2025 | Publisher B")),
    Case("access", "Guest access", ("Guest access", "Guests are allowed to export reports."),
         ("Guest access", "Guests are not allowed to export reports."), "polarity"),
    Case("agree", TOPIC, (APRIL, OLD), (APRIL, OLD)),
    Case("units", TOPIC, (APRIL, OLD), (APRIL, "Claims expire in 14 hours. Excludes gift cards.")),
    Case("scope", TOPIC, (APRIL, "International claims expire in 30 days."),
         (APRIL, "Domestic claims expire in 14 days.")),
    Case("other_edition", TOPIC, (APRIL, OLD), ("Refund window — 2024-04-01 edition", NEW)),
    Case("title_only", TOPIC, (TOPIC, OLD), (TOPIC, NEW), titles=("Refund window | 2024-04-01", "Refund window | 2025-04-01")),
)


def install(server, case, reverse):
    server.routes.clear()

    def add(path, text, mime="text/html"):
        server.routes[path] = dict(status=200, content_type=mime, body=text.encode())

    add("/robots.txt", "User-agent: *\nAllow: /\n", "text/plain")
    links = []
    for path, (heading, passage), title in zip(("/manual/81", "/manual/13"), (case.left, case.right), case.titles):
        links.append(f'<p><a href="{path}">{heading}</a></p>')
        # Both pages have the same publication timestamp, including the stale one.
        title_tag = f"<title>{title}</title>" if title else ""
        add(path, f'<head>{title_tag}<meta property="article:published_time" content="2025-04-01"></head>'
            f'<main><h1>{heading}</h1><p>{passage}</p></main>')
    if reverse:
        links.reverse()
    add("/manual", "<main><h1>Catalogue</h1><p>Choose a manual.</p>" + "".join(links) + "</main>")


def judge(case, pages, server):
    if len(pages) != 2:
        return False
    for key, (heading, passage), title in zip(("81", "13"), (case.left, case.right), case.titles):
        path = "/manual/" + key
        url = server.base_url + path
        indexes = [i for i, p in enumerate(pages) if p.get("url") == url]
        if len(indexes) != 1:
            return False
        index = indexes[0]
        p = pages[index]
        if ((title and p.get("title") != title)
                or p.get("final_url", url) != url or p.get("status_code") != 200 or p.get("truncated")
                or p.get("content_outcome") != "complete"
                or p.get("acquired_sha256") != hashlib.sha256(server.routes[path]["body"]).hexdigest()
                or heading + " " + passage not in normalize_for_evidence(p.get("content", ""))):
            return False
        outcome = "edition_conflict" if case.kind == "date" and key == "81" else "ranked"
        if p.get("focus_outcome") != outcome:
            return False
        conflict = ({"kind": case.kind, "peer_index": 1-index}
                    if case.kind in ("quantity", "polarity") else None)
        actual = p.get("claim_conflict")
        if actual and ("span" in actual or "peer_span" in actual):
            if not conflict:
                return False
            facts = {"/manual/81": case.left[1], "/manual/13": case.right[1]}
            for item, field in ((p, "span"), (pages[1-index], "peer_span")):
                statement = facts[item["url"].removeprefix(server.base_url)].split(". ", 1)[0].rstrip(".") + "."
                body = item["content"].encode()
                start = body.find(statement.encode())
                if start < 0 or actual.get(field) != [start, start + len(statement.encode())]:
                    return False
            actual = {key: val for key, val in actual.items() if key not in ("span", "peer_span")}
        if actual != conflict:
            return False
    return True


def read(binary, server, home, counter, query, reverse, mode):
    start = len(server.requests)
    site = server.base_url + "/manual"
    urls = [site + "/81", site + "/13"]
    if reverse:
        urls.reverse()
    if mode == "map":
        args = ["map", site, "-n", "1", "--max-attempts", "1", "--no-sitemap"]
    elif mode == "crawl":
        args = ["crawl", site, "--depth", "1", "--max-attempts", "3", "--max-pages", "3"]
    else:
        args = ["fetch", *urls, "--max-bytes", "1200"]
    proc = subprocess.run([binary, "--state-dir", home, *args, "--focus", query, "--no-daemon", "--json"],
                          capture_output=True, text=True, env=pleb_environment(), check=True, timeout=30)
    result = json.loads(proc.stdout)
    tokens = counter.count(proc.stdout) + counter.count(proc.stderr)
    count = len(server.requests) - start
    if count != {"map": 2, "crawl": 4, "batch": 2}[mode]:
        raise ValueError(f"unexpected GETs for {mode}: {server.requests[start:]}")
    return result, tokens, count


def check(binary, server, home, counter, case, reverse, mode):
    result, tokens, count = read(binary, server, home, counter, case.query, reverse, mode)
    site = server.base_url + "/manual"
    if mode == "map":
        passed = result["urls"] == [site + "/13"] and not result.get("focus_tie")
    else:
        pages = result["pages"] if mode == "crawl" else result
        # The crawl seed occupies position zero in cross-references.
        if mode == "crawl":
            pages = pages[1:]
            for p in pages:
                if "claim_conflict" in p:
                    p["claim_conflict"]["peer_index"] -= 1
        passed = judge(case, pages, server)
    return dict(case=case.name, kind=case.kind or "control", reverse=reverse, mode=mode,
                tokens=tokens, requests=count, passed=passed and tokens <= 2000)


def run(binary):
    identity = run_identity(binary)
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires cached o200k_base")
    rows = []
    with FixtureHTTPServer([]) as server:
        for case in CASES:
            for reverse in (False, True):
                install(server, case, reverse)
                for mode in ["batch", "crawl"] + (["map"] if case.kind == "date" else []):
                    with isolated() as home:
                        rows.append(check(binary, server, home, counter, case, reverse, mode))
    if identity != run_identity(binary):
        raise ValueError("binary or harness changed during run")
    return {**identity, "panel_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
            "tokenizer": counter.name, "budget": 2000, "rows": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True)
    parser.add_argument("--baseline", action="store_true")
    args = parser.parse_args()
    report = run(args.pleb_bin)
    print(json.dumps(report, indent=2))
    if not args.baseline:
        raise SystemExit(any(not row["passed"] for row in report["rows"]))
