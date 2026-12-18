"""Check evidence per question clause independently of ranking and peer agreement."""
import argparse
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path

from answer_ranking import run

BOOK = "How many books can I renew"
RULE = "Book renewals are limited to {} items."
SCOPE = "Except for volunteers."
APPEAL = "Send a signed appeal to the librarian."


@dataclass(frozen=True)
class Probe:
    name: str
    query: str
    # Each block is (heading, sentence, optional qualification).
    blocks: tuple
    facts: tuple
    dispute: str = ""
    category: str = "complete"

    def render(self, value):
        def fill(text):
            return text.format(value, other=72 if value == 7 else 96)
        html = "<main><h1>Member guide — été</h1>"
        for heading, sentence, qualifier in self.blocks:
            html += f"<h2>{heading}</h2><p>{fill(sentence)}</p>"
            if qualifier:
                html += f"<p>{qualifier}</p>"
        return ((html + "</main>").encode(), [fill(t) if t else None for t in self.facts],
                fill(self.dispute))

    def source(self, value):
        return self.render(value)[:2]


def cases():
    for name, ask, distractor, alternative, answer in [
        ("due", BOOK, "Books you renew are due after {other} days.",
         "When are books you renew due?", RULE),
        ("fines", BOOK, "Fines for books you renew start after {other} days.",
         "When do fines for books you renew start?", RULE),
        ("locker", "How long can I rent a bicycle", "Bicycle owners may rent a locker for {other} days.",
         "How long may bicycle owners rent a locker?", "Bicycle rentals are limited to {} days."),
        ("renewal", "How long can I apply for a permit", "Permit renewals are limited to {other} weeks.",
         "How long can I renew a permit for?", "Permit applications are limited to {} weeks."),
    ]:
        q = ask + " and who is exempt?"
        foil = ("Other rules", distractor, "Except for staff.")
        rule = ("Terms", answer, SCOPE)
        yield Probe(name + "-only", q, (foil,), (None, None), category="unresolved")
        yield Probe(name + "-asked", alternative, (foil,), (distractor,), distractor)
        yield Probe(name + "-both", q, (foil, rule), (answer, SCOPE), answer)
        yield Probe(name + "-partial", q, (foil, ("Terms", answer, "")),
                    (answer, None), answer, "partial")
    rule = ("Terms", RULE, "")
    appeal = ("Appeals", APPEAL, "")
    full = BOOK + " and how can I appeal?"
    yield Probe("appeal", full, (rule, appeal), (RULE, APPEAL), RULE)
    yield Probe("missing-first", full, (appeal,), (None, APPEAL), category="partial")
    yield Probe("missing-second", full, (rule,), (RULE, None), RULE, "partial")
    yield Probe("reversed", "Who is exempt and how many books can be renewed?", (rule,),
                (None, RULE), RULE, "partial")
    yield Probe("headed", BOOK + " and who is exempt?",
                (rule, ("Exceptions", SCOPE, "")), (RULE, SCOPE), RULE)
    yield Probe("independent", BOOK + " and how long can I rent a bicycle?",
                (rule, ("Rentals", "Bicycle rentals are limited to 3 days.", "")),
                (RULE, "Bicycle rentals are limited to 3 days."), RULE)
    yield Probe("agree", BOOK + "?", (("Terms", RULE.format(5), ""),), (RULE.format(5),))
    yield Probe("condition", BOOK + " and who is exempt?", (("Terms", RULE, "Only for paid plans."),),
                (RULE, None), RULE, "partial")

    weekly = BOOK + " per week?"
    week = RULE[:-1] + " per week."
    monthly = RULE[:-1] + " per month."
    yield Probe("weekly", weekly, (("Terms", week, ""),), (week,), week)
    for name, other in [("month", monthly), ("missing", RULE)]:
        yield Probe("rate-" + name, weekly, (("Terms", other, ""),), (None,), category="unresolved")
    query = "When do visitor badges expire?"
    expiry = "Visitor badges expire in {} days."
    for name, other in [("subject", "Passwords expire in {} days."),
                        ("modifier", "Visitor badge requests expire in {} days.")]:
        yield Probe("clock-" + name, query, (("Visitor badges", other, ""),), (None,), category="unresolved")
        yield Probe("clock-both-" + name, query, (("Visitor badges", other, ""), ("Terms", expiry, "")),
                    (expiry,), expiry)
    yield Probe("incomplete-exception", BOOK + " and who is exempt?",
                (("Terms", RULE, "Except for ..."),), (RULE, None), RULE, "partial")
    yield Probe("echo", BOOK + " and who is exempt?",
                (("Questions", BOOK + " and who is exempt?", ""),), (None, None), category="unresolved")
    yield Probe("new-measure", "How many science books can I renew?", (rule,), (None,), category="unresolved")
    science = "Science book renewals are limited to {} items."
    yield Probe("new-measure-both", "How many science books can I renew?",
                (rule, ("Science", science, "")), (science,), science)
    yield Probe("permission", BOOK + " and can members export reports?",
                (rule, ("Access", "Members cannot export reports.", "")),
                (RULE, "Members cannot export reports."), RULE)


def grade(case, order, pages, urls, cap):
    errors = []
    for i, (value, page, url) in enumerate(zip(order, pages, urls, strict=True)):
        raw, facts, dispute = case.render(value)
        text = page["content"].encode()
        visible = text.partition(b"<!-- Collapsed")[0]
        if not (page["url"] == page.get("final_url", url) == url and page["status_code"] == 200
                and page.get("content_outcome") == "complete" and not page.get("truncated")
                and len(text) <= cap and page["acquired_sha256"] == hashlib.sha256(raw).hexdigest()
                and page.get("focus_outcome") == "ranked" and not page.get("find_result")):
            errors.append("source")
        def span(phrase):
            if not phrase:
                return None
            # Repeated exception text belongs to the requested rule, even
            # when a different rule happens to use identical wording.
            anchor = 0
            if dispute and phrase != dispute and visible.count(phrase.encode()) > 1:
                anchor = max(0, visible.find(dispute.encode()))
            start = visible.find(phrase.encode(), anchor)
            if start < 0:
                errors.append("passage")
            return [start, start + len(phrase.encode())]
        if case.category == "unresolved":
            span(case.blocks[0][1].format(value, other=72 if value == 7 else 96))
        expected = dict(status="supported" if all(facts) else case.category, spans=list(map(span, facts)))
        if page.get("focus_support") != expected:
            errors.append("assessment")
        flag = page.get("claim_conflict")
        if not dispute:
            if flag:
                errors.append("unrelated")
        elif (not flag or flag.get("kind") != "quantity" or flag.get("peer_index") != 1-i
              or flag.get("span") != span(dispute)
              or flag.get("peer_span") != pages[1-i].get("claim_conflict", {}).get("span")):
            errors.append("witness")
    return sorted(set(errors))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True, type=Path)
    parser.add_argument("--require-all", action="store_true")
    args = parser.parse_args()
    panel = {p.name: p for p in cases()}
    rows = []
    for row in run(args.driver, panel.values(), (7, 12), grade=grade, caps=(800, 4000)):
        # A correct partial or unresolved assessment is a guard, never a completed answer.
        row["category"] = panel[row["task"]].category
        row["passed"] = row["supported"]
        row["supported"] &= row["category"] == "complete"
        rows.append(row)
    print(json.dumps(dict(driver_sha256=hashlib.sha256(args.driver.read_bytes()).hexdigest(),
                          suite_sha256=hashlib.sha256(Path(__file__).read_bytes() +
                                                     Path(__file__).with_name("answer_ranking.py").read_bytes()).hexdigest(), rows=rows)))
    if args.require_all and not all(r["passed"] for r in rows):
        raise SystemExit(1)
