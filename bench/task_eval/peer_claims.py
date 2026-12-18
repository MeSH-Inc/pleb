"""Compare scoped statements in actual focused fetch and crawl responses on loopback."""
import argparse
from dataclasses import dataclass
from hashlib import sha256
from html import escape
import json
from pathlib import Path

from dated_claims import read
from evaluate import FixtureHTTPServer, TokenCounter, isolated, run_identity


@dataclass(frozen=True)
class Pair:
    name: str
    group: str
    left: str
    right: str
    kind: str = ""
    sections: tuple[str, str] = ("Report policy", "Report policy")


PAIRS = (
    Pair("permission", "paraphrase", "Members can export data.",
         "Members are not permitted to export data.", "polarity"),
    Pair("ban", "paraphrase", "Guests are allowed to download reports.",
         "Guests cannot download reports.", "polarity"),
    Pair("limit", "paraphrase", "Uploads are limited to 25 MB.",
         "Uploads must not exceed 10 MB.", "quantity"),
    Pair("deadline", "paraphrase", "You have 30 days to submit requests.",
         "Submit requests within 14 days.", "quantity"),
    Pair("expiry", "paraphrase", "Tokens expire after 48 hours.",
         "Tokens expire in 24 hours.", "quantity"),
    Pair("passive", "paraphrase", "Claims must be filed within 14 days.",
         "You have 30 days to file a claim.", "quantity"),
    Pair("prerequisite", "condition", "A receipt is mandatory.",
         "A receipt is optional.", "condition"),
    Pair("waiver", "condition", "Exports require written approval.",
         "Exports do not require written approval.", "condition"),
    Pair("same_gate", "condition", "If the account is verified, members may export data.",
         "Members cannot export data when the account is verified.", "polarity"),
    Pair("threshold", "condition", "Delivery is free only for orders over $50.",
         "Delivery is free only for orders over $75.", "condition"),
    Pair("exception", "condition", "The warranty includes batteries.",
         "The warranty excludes batteries.", "condition"),
    Pair("opposed_gate", "condition", "Members may export data only with approval.",
         "Members can export data without approval.", "condition"),
    Pair("exception_change", "condition", "Guests may export data unless the workspace is locked.",
         "Guests can export data even when the workspace is locked.", "condition"),
    Pair("negated_requirement", "condition", "A signature is required.",
         "No signature is required.", "condition"),
    Pair("later_sentence", "deep", "Records are kept for 30 days.",
         "Records are kept for 60 days.", "quantity"),
    Pair("later_section", "deep", "Guests may view invoices.",
         "Guests are not allowed to view invoices.", "polarity"),
    Pair("late_paragraph", "deep", "Files are limited to 100 MB.",
         "Files cannot exceed 40 MB.", "quantity"),
    Pair("list_item", "deep", "Managers may approve requests.",
         "Managers are not permitted to approve requests.", "polarity"),
    Pair("agreement", "control", "Members may export reports.",
         "Members are permitted to export reports."),
    Pair("equivalent", "control", "Uploads are limited to 10 MB.",
         "Uploads must not exceed 010 MB."),
    Pair("audience", "control", "Guests may view invoices.",
         "Managers cannot view invoices."),
    Pair("condition_scope", "control", "If the account is verified, members may export data.",
         "Members cannot export data when the account is locked."),
    Pair("different_scope", "control", "Members may export data only with approval.",
         "Members may export data without registration."),
    Pair("not_required", "control", "Guests are not required to export reports.",
         "Guests may export reports."),
    Pair("units", "control", "Tokens expire after 48 hours.", "Tokens expire in 2 days."),
    Pair("different_triggers", "control", "Claims must be filed within 14 days of delivery.",
         "Claims must be filed within 30 days of purchase."),
    Pair("opposite_scopes", "control", "Members may export data only if verified.",
         "Members may not export data if not verified."),
    Pair("different_sections", "control", "Reports expire in 14 days.", "Reports expire in 30 days.",
         sections=("Report policy for guests", "Report policy for staff")),
    Pair("code_sample", "control", "Members may export reports.", "Members may not export reports."),
    Pair("unrelated", "control", "You have 30 days to review requests.",
         "Submit requests within 14 days."),
)


def install(server, pair, reverse):
    server.routes.clear()

    def add(path, text, mime="text/html"):
        server.routes[path] = dict(status=200, content_type=mime, body=text.encode())

    add("/robots.txt", "User-agent: *\nAllow: /\n", "text/plain")
    paths = ["/manual/81", "/manual/13"]
    for index, (path, heading, sentence) in enumerate(zip(paths, pair.sections, (pair.left, pair.right))):
        if pair.group == "deep":
            # Only the relevant section fits in the response. The prefix makes
            # Unicode character indices observably different from byte offsets.
            intro = "Référence A." if not index else "See résumé B for more information."
            background = "<h2>Overview</h2><p>" + "Review our glossary. " * 600 + "</p>"
            context = "<p>Review your plan.</p>" * 8 if pair.name == "late_paragraph" else ""
            body = f"<p>{intro} {escape(sentence)} Check the appendix.</p>"
            if pair.name == "list_item":
                body = f"<ul><li>Read the checklist.</li><li>{escape(sentence)}</li></ul>"
            document = (f"<h1>Handbook v2</h1>{background}<h2>{heading}</h2>"
                        f"<p>Read this notice carefully.</p>{context}{body}")
        else:
            # Isolate wording and scope changes from the position of a fact.
            body = f"<p>{escape(sentence)} Check the appendix.</p>"
            if pair.name == "code_sample" and index:
                body = f"<pre><code>{escape(sentence)}</code></pre>"
            document = f"<h1>{heading}</h1>{body}"
        add(path, f"<main>{document}</main>")
    links = "".join(f'<p><a href="{p}">Report policy</a></p>' for p in paths[::(-1 if reverse else 1)])
    add("/manual", "<main><h1>Guides</h1>" + links + "</main>")


def judge(pair, pages, server, start):
    if len(pages) != 2 + start:
        return False
    expected = []
    for path, heading, claim in zip(("/manual/81", "/manual/13"), pair.sections, (pair.left, pair.right)):
        url = server.base_url + path
        indices = [i for i, p in enumerate(pages) if p["url"] == url]
        if len(indices) != 1 or indices[0] < start:
            return False
        index = indices[0]
        page = pages[index]
        body = page.get("content", "").encode()
        offset = body.find(claim.encode())
        if (page.get("final_url", url) != url or page.get("status_code") != 200 or page.get("truncated")
                or page.get("content_outcome") != "complete" or page.get("focus_outcome") != "ranked"
                or page.get("acquired_sha256") != sha256(server.routes[path]["body"]).hexdigest()
                or offset < 0 or heading.encode() not in body[:offset]):
            return False
        expected.append((index, [offset, offset+len(claim.encode())]))
    for i, (index, span) in enumerate(expected):
        peer, peer_span = expected[1-i]
        target = dict(kind=pair.kind, peer_index=peer, span=span, peer_span=peer_span) if pair.kind else None
        if pages[index].get("claim_conflict") != target:
            return False
    return not start or not pages[0].get("claim_conflict")


def run(binary):
    counter = TokenCounter()
    if counter.name != "tiktoken:o200k_base":
        raise ValueError("requires cached o200k_base")
    identity = run_identity(binary)
    rows = []
    with FixtureHTTPServer([]) as server:
        for pair in PAIRS:
            for reverse in (False, True):
                install(server, pair, reverse)
                for mode in ("batch", "crawl"):
                    with isolated() as home:
                        result, tokens, count = read(binary, server, home, counter, "Report policy", reverse, mode)
                    crawl = mode == "crawl"
                    pages = result["pages"] if crawl else result
                    passed = judge(pair, pages, server, int(crawl))
                    flags = sum("claim_conflict" in p for p in pages)
                    rows.append(dict(case=pair.name, group=pair.group, mode=mode, reverse=reverse, tokens=tokens,
                                     requests=count, flags=flags, passed=passed and tokens <= 2000))
    if identity != run_identity(binary):
        raise ValueError("binary or judge changed during run")
    digest = sha256(Path(__file__).read_bytes() + Path(__file__).with_name("dated_claims.py").read_bytes())
    return {**identity, "panel_sha256": digest.hexdigest(), "tokenizer": counter.name, "budget": 2000, "rows": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True)
    parser.add_argument("--baseline", action="store_true")
    args = parser.parse_args()
    report = run(args.pleb_bin)
    print(json.dumps(report, indent=2))
    if not args.baseline:
        raise SystemExit(any(not row["passed"] for row in report["rows"]))
