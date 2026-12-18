"""Can a bounded reader distinguish the requested edition from a cross-reference?"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess

from discovery import Case, supported_page
from evaluate import FixtureHTTPServer, TokenCounter, isolated, pleb_environment, run_identity


TOPIC = "Refund window"
RULES = {"81": "Claims expire in 30 days. Excludes transfers.",
         "13": "Claims expire in 14 days. Excludes gift cards."}
SCENARIOS = ("visible", "accessible", "tooltip", "partial", "opaque", "sitemap", "historical",
             "cross_reference", "unavailable", "disagreement")


def install(server, scenario, reverse):
    server.routes.clear()

    def add(path, text, mime="text/html"):
        server.routes[path] = dict(status=200, content_type=mime, body=text.encode())

    add("/robots.txt", "User-agent: *\nAllow: /\n", "text/plain")
    editions = {"81": "v3.1", "13": "v3.2"}
    target = "81" if scenario == "historical" else "13"
    requested = f"{TOPIC} {editions[target]}"
    if scenario == "disagreement":
        editions["81"] = "v3.2"
    if scenario == "unavailable":
        editions["13"] = "v3.0"
    site = server.base_url + "/manual"
    links, entries = [], []
    for key in reversed(editions) if reverse else editions:
        title = f"{TOPIC} {editions[key]}"
        attr = {"accessible": f' aria-label="{title}"', "tooltip": f' title="{title}"'}.get(scenario, "")
        label = title if scenario == "visible" or (scenario == "partial" and key == "81") else TOPIC
        links.append(f'<p><a href="/manual/{key}"{attr}>{label}</a></p>')
        entries.append(f"<url><loc>{site}/{key}</loc></url>")
        note = ""
        if scenario == "unavailable" or (scenario == "cross_reference" and key == "81"):
            note = " See v3.2 for the new rules."
        add("/manual/" + key, f"<h1>{title}</h1><p>{RULES[key]}{note}</p>")
    add("/manual", "<main><h1>Billing</h1><p>Choose an edition.</p>" + "".join(links) + "</main>")
    if scenario == "sitemap":
        add("/sitemap.xml", "<urlset>" + "".join(entries) + "</urlset>", "application/xml")
    return Case(scenario, requested, target, requested, RULES[target], (), sitemap=scenario == "sitemap")


def judge(case, pages, server):
    # Reader policy: never break a remaining tie by position. The exact URL, bytes,
    # heading and full rule are checked independently after selection.
    ranked = [p for p in pages if p.get("focus_outcome") == "ranked"]
    if case.name in ("disagreement", "unavailable"):
        if {p["url"] for p in pages} != {server.base_url + "/manual/" + k for k in RULES}:
            return False
        for page in pages:
            key = page["url"].rsplit("/", 1)[1]
            edition = "v3.2" if case.name == "disagreement" else {"81": "v3.1", "13": "v3.0"}[key]
            expected = Case(case.name, case.question, key, f"{TOPIC} {edition}", RULES[key], ())
            if not supported_page(page, expected, server):
                return False
        if case.name == "disagreement":
            return len(ranked) == 2
        return all(p.get("focus_outcome") == "edition_conflict" for p in pages)
    return len(ranked) == 1 and supported_page(ranked[0], case, server)


def check(binary, server, home, case, mode, reverse, counter):
    start = len(server.requests)
    tokens = 0

    def call(*args):
        nonlocal tokens
        proc = subprocess.run([binary, "--state-dir", home, *args, "--no-daemon", "--focus", case.question],
                              capture_output=True, text=True, check=True, timeout=20, env=pleb_environment())
        tokens += counter.count(proc.stdout) + counter.count(proc.stderr)
        return proc.stdout

    site = server.base_url + "/manual"
    if mode == "crawl":
        result = json.loads(call("crawl", site, "--depth", "1", "--max-pages", "3",
                                 "--max-attempts", "3", "--max-output-bytes", "3000", "--json"))
        pages = result["pages"][1:]
    else:
        sitemap = [] if case.sitemap else ["--no-sitemap"]
        limit = 1 if mode == "one_slot" else 2
        result = json.loads(call("map", site, "-n", str(limit), "--max-attempts", "1", *sitemap, "--json"))
        urls = result["urls"]
        if len(urls) != len(set(urls)) or len(urls) != limit or not set(urls) <= {site + "/" + k for k in RULES}:
            raise ValueError("unexpected destinations")
        pages = []
        if mode != "one_slot":
            chosen = urls if result.get("focus_tie") else urls[:1]
            pages = [json.loads(line) for line in call("fetch", *chosen, "--max-bytes", "800",
                                                       "--jsonl").splitlines()]
    requests = server.requests[start:]
    if (requests.count("/manual") != 1 or len(pages) > 2 or
            sum(p.startswith("/manual/") for p in requests) != len(pages) or
            len(requests) > 2 + len(pages) + int(mode != "crawl" and case.sitemap)):
        raise ValueError(f"request budget exceeded: {requests}")
    tie = result.get("focus_tie", {}).get("candidates", 0)
    expected_tie = case.name not in ("visible", "accessible", "tooltip")
    if mode == "one_slot":
        passed = tie == 2 if expected_tie else not tie and urls[0] == site + "/" + case.target
    else:
        passed = judge(case, pages, server)
    return dict(scenario=case.name, strategy=mode, reverse=reverse, tie=tie,
                outcomes=[p.get("focus_outcome") for p in pages],
                tokens=tokens, requests=len(requests), passed=passed and tokens <= 2000)


def run(binary):
    identity = run_identity(binary)
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires cached o200k_base")
    rows = []
    with FixtureHTTPServer([]) as server:
        for scenario in SCENARIOS:
            for reverse in (False, True):
                case = install(server, scenario, reverse)
                for mode in ("one_slot", "map_then_fetch", "crawl"):
                    with isolated() as home:
                        rows.append(check(binary, server, home, case, mode, reverse, counter))
    if identity != run_identity(binary):
        raise ValueError("binary or harness changed during run")
    files = [Path(__file__), Path(__file__).with_name("discovery.py")]
    return {**identity, "editions_sha256": hashlib.sha256(b"".join(p.read_bytes() for p in files)).hexdigest(),
            "tokenizer": counter.name, "budget": 2000, "rows": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True)
    parser.add_argument("--baseline", action="store_true", help="report failures without failing the command")
    args = parser.parse_args()
    report = run(args.pleb_bin)
    print(json.dumps(report, indent=2))
    if not args.baseline:
        raise SystemExit(any(not row["passed"] for row in report["rows"]))
