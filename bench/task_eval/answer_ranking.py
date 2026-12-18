"""Paired one-call evidence checks on the previous hill's misses, plus independent controls."""
import argparse
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path
import urllib.parse

from evaluate import FixtureHTTPServer, TokenCounter, normalize_for_evidence
from journeys import Journey
from mcp_density import decode, driver


QUESTION = "When do reserved rooms expire and who is exempt?"
BACKGROUND = ("The clock starts on the morning after a booking is confirmed. The coordinator records the "
              "primary host, the building, and the start time. A change of host does not reset the clock. "
              "Each department keeps a list of active bookings and reviews it on Friday. The host receives a "
              "reminder before the end of the period. A cancelled booking returns to the pool immediately. "
              "An extension requires written approval from the coordinator.")
EXCEPTION = "Except for rooms reserved by apprentices."
RULE = "Reserved rooms expire after {} days."


@dataclass(frozen=True)
class Case:
    name: str
    query: str = QUESTION
    prompt: str = ""
    topic: str = "Reserved rooms"
    rule: str = RULE
    exception: str = EXCEPTION
    extra: str = ""
    heading: str = "Appeals"
    conflicts: bool = True
    forbidden: tuple = ()

    def source(self, value):
        return source(self, value)


CASES = (
    Case("near", prompt=QUESTION.replace("When", "How")),
    Case("mixed_layout"),
    Case("reordered"),
    Case("unpunctuated", QUESTION[:-1], QUESTION.replace("When", "How")),
    Case("period", QUESTION[:-1] + ".", QUESTION.replace("When", "How")),
    Case("reversed_clauses", "Who is exempt and when do reserved rooms expire?",
         "Who is exempt and how do reserved rooms expire?"),
    Case("second_fact", "When do reserved rooms expire and how can I appeal?",
         "How do reserved rooms expire and how can I appeal?", extra="Send a signed appeal to the building steward."),
    Case("version_fact", "When do reserved rooms expire and what changed under v6.2?",
         "How do reserved rooms expire and what changed under v6.2?",
         extra="New bookings can use a sponsor.", heading="Changes under v6.2"),
    Case("file", "What is the deadline to file requests and who is exempt?",
         "What is the deadline to file requests and who is excluded?", "Requests",
         "File requests within {} days.", "Except for travel awards."),
    Case("new_subject", "When do visitor badges expire and which guests are exempt?",
         "How long before visitor badges expire and which guests are exempt?", "Visitor badges",
         "Visitor badges expire after {} days.", "Except for guests attending a residency."),
    Case("competing"),
    Case("opposite_order"),
    Case("different_scope", conflicts=False),
    Case("inline"),
    Case("inline_scope", conflicts=False),
    Case("swapped_owners", conflicts=False),
)


def source(case, days):
    faq = f"<h2>Examples</h2><p>{case.prompt}</p>" if case.prompt else ""
    intro = f"<p>{BACKGROUND}</p>" if faq else ""
    extra = f"<h2>{case.heading}</h2><p>{case.extra}</p>" if case.extra else ""
    exception = case.exception
    if case.name in ("different_scope", "inline_scope") and days == 28:
        exception = "Except for rooms reserved by supervisors."
    body = f"<p>{exception}</p>"
    rule = case.rule.format(days)
    required = [case.topic, rule, exception]
    if case.name == "inline_scope" or (case.name == "inline" and days == 28):
        rule += " " + exception
        body = ""
    if case.name in ("mixed_layout", "different_scope") and days == 28:
        body = "<h3>Exceptions</h3>" + body
    if case.name in ("reordered", "swapped_owners"):
        labels = ["Exceptions", "Exemptions"]
        if case.name == "swapped_owners":
            labels = ["Exceptions for staff", "Exceptions for trainees"]
            if days == 28:
                labels.reverse()
        blocks = [f"<h3>{labels[0]}</h3>{body}", f"<h3>{labels[1]}</h3><p>Staff are exempt.</p>"]
        body = "".join(blocks if days == 14 else reversed(blocks))
        required = required[:2] + [labels[0] + " " + exception, labels[1] + " Staff are exempt."]
    if case.extra:
        required.extend([case.heading, case.extra])
    terms = f"<h2>Expiry</h2>{intro}<p>{rule}</p>{body}{extra}"
    if case.name in ("competing", "opposite_order"):
        decoy = f"Reserved lockers expire after {72 if days == 14 else 96} days."
        required.extend([decoy, "Except for staff."])
        other = f"<h2>Other rules</h2><p>{decoy}</p><p>Except for staff.</p>"
        terms = terms + other if case.name == "opposite_order" and days == 28 else other + terms
    html = f"<main><h1>{case.topic}</h1>{faq}{terms}</main>"
    return html.encode(), required


def judge(case, order, pages, urls, cap):
    errors = []
    for i, (days, page, url) in enumerate(zip(order, pages, urls, strict=True)):
        original, required = case.source(days)
        text = page["content"].partition("<!-- Collapsed sections:")[0]
        if not (page["url"] == page.get("final_url", url) == url and page["status_code"] == 200
                and page.get("content_outcome") == "complete" and page.get("focus_outcome") == "ranked"
                and not page.get("truncated") and not page.get("edition_conflict")
                and len(page["content"].encode()) <= cap
                and page["acquired_sha256"] == hashlib.sha256(original).hexdigest()):
            errors.append(f"{days}:source")
        if any(term not in normalize_for_evidence(text) for term in required):
            errors.append(f"{days}:passage")
        if any(term in normalize_for_evidence(text) for term in case.forbidden):
            errors.append(f"{days}:distractor")
        flag = page.get("claim_conflict")
        if not case.conflicts:
            if flag is not None:
                errors.append(f"{days}:spurious")
            continue
        if not flag or flag.get("peer_index") != 1-i or flag.get("kind") != "quantity":
            errors.append(f"{days}:conflict")
            continue
        for j, key in ((i, "span"), (1-i, "peer_span")):
            rule = case.rule.format(order[j]).encode()
            start = pages[j]["content"].encode().find(rule)
            if start < 0 or flag[key] != [start, start + len(rule)]:
                errors.append(f"{days}:{key}")
    return errors


def run(binary, cases=CASES, values=(14, 28), retry=None, grade=judge, caps=(800, 4000, 12000)):
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires cached o200k_base")
    with FixtureHTTPServer([]) as server, driver(binary, searxng_url=server.base_url) as call:
        site = server.base_url + "/manual"
        paths = [f"/manual/{n}" for n in values]
        for case in cases:
            for days in values:
                server.routes[f"/manual/{days}"] = dict(status=200, content_type="text/html", body=case.source(days)[0])
            query = urllib.parse.quote("site:" + site.removeprefix("http://") + " " + case.query, safe="")
            key = f"/search?format=json&q={query}&pageno=1"
            for order in (values, values[::-1]):
                urls = [f"{site}/{day}" for day in order]
                hits = [dict(url=url, title="Bookings", content="Policy") for url in urls]
                server.routes[key] = dict(status=200, content_type="application/json",
                                          body=json.dumps(dict(results=hits)).encode())
                for cap in caps:
                    for tool in ("pleb_search", "pleb_fetch"):
                        job = Journey(server, call, counter)
                        search = tool == "pleb_search"
                        args = (dict(provider="searxng", query=case.query, site=site, read_bytes=cap, limit=2)
                                if search else dict(urls=urls, focus=case.query, max_bytes=cap))
                        raw = job.invoke(tool, **args)
                        meta, pages = decode(raw, "batch", True)
                        expected = paths + ([key] if search else [])
                        if sorted(server.requests[job.start:]) != sorted(expected) or meta.get("omitted_results"):
                            raise ValueError("unexpected provider query, missing page or repeated source request")
                        errors = grade(case, order, pages, urls, cap)
                        initial = errors
                        if errors and retry:
                            raw = job.invoke("pleb_fetch", urls=[p["url"] for p in pages],
                                             focus=retry, max_bytes=cap)
                            meta, pages = decode(raw, "batch", True)
                            expected.extend(paths)
                            if sorted(server.requests[job.start:]) != sorted(expected) or meta.get("omitted_results"):
                                raise ValueError("unexpected retry traffic or omissions")
                            errors = grade(case, order, pages, urls, cap)
                        yield job.row(tool, case.name, not errors, cap=cap, order=order, first_errors=initial, errors=errors)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True, type=Path)
    parser.add_argument("--require-all", action="store_true")
    parser.add_argument("--retry-near", action="store_true",
                        help="Run only the original near-FAQ case with a focused batch retry on failure")
    args = parser.parse_args()
    cases = [c for c in CASES if c.name == "near"] if args.retry_near else CASES
    rows = list(run(args.driver, cases, retry="When do reserved rooms expire?" if args.retry_near else None))
    print(json.dumps(dict(driver_sha256=hashlib.sha256(args.driver.read_bytes()).hexdigest(),
                          suite_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest(), rows=rows)))
    if args.require_all and not all(r["supported"] for r in rows):
        raise SystemExit(1)
