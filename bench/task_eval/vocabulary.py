"""Action and noun variants in question-only FAQs and independent policy sections."""
import argparse
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path

from answer_ranking import BACKGROUND, run

BOOKS = "How many books can I renew and who is exempt?"
RULE = "Renewals are limited to {} items."
EXCEPTION = "Except for library volunteers."


@dataclass(frozen=True)
class Policy:
    name: str
    query: str = BOOKS
    topic: str = "Books"
    rule: str = RULE
    exception: str = EXCEPTION
    conflicts: bool = True
    forbidden: tuple = ()

    def source(self, n):
        prompt = self.query.replace("can I", "may I").replace("can we", "may we")
        faq = f"<h2>Common questions</h2><p>{prompt}</p>"
        decoy = (f"<h2>Memberships</h2><p>Membership renewals are limited to {72 if n==7 else 96} months.</p>"
                 "<p>Except for staff.</p>")
        exception = self.exception
        if self.name == "different_scope" and n == 12:
            exception = "Except for senior readers."
        rule = self.rule.format(n)
        required = [self.topic, rule, exception]
        terms = f"<h2>Terms</h2><p>{BACKGROUND}</p><p>{rule}</p><p>{exception}</p>"
        if self.name == "plain":
            terms = terms.replace(f"<p>{BACKGROUND}</p>", "")
        if self.name == "before":
            terms = decoy + terms
        if self.name == "after":
            terms += decoy
        if self.name in ("wrong_quantity", "wrong_object"):
            value = 72 if n == 7 else 96
            other = ("Books you renew are due after" if self.name == "wrong_quantity"
                     else "Bicycle owners may rent a locker for")
            terms = f"<h2>Other policies</h2><p>{other} {value} days.</p><p>Except for staff.</p>" + terms
        if self.name in ("weekly", "storage", "receipts", "clubs"):
            value = 72 if n == 7 else 96
            other = {
                "weekly": "Book renewals are limited to {} days.",
                "storage": "Book renewals are limited to {} GB.",
                "receipts": "Bicycle rental receipts expire after {} days.",
                "clubs": "Renewals for book clubs are limited to {} items.",
            }[self.name].format(value)
            terms = f"<h2>Other policies</h2><p>{other}</p><p>Except for staff.</p>" + terms
        if self.name == "version":
            fact = "Borrowers can use a sponsor."
            terms += f"<h2>Changes under v6.2</h2><p>{fact}</p>"
            required.extend(["Changes under v6.2", fact])
        if self.name == "separate":
            fact = "Send a signed appeal to the librarian."
            terms += f"<h2>Appeals</h2><p>{fact}</p>"
            required.append(fact)
        if self.name == "wrong_subject":
            terms = decoy
            required = [self.topic]
        if self.name == "wrong_heading":
            terms = decoy.replace("Membership renewals", "Renewals")
            required = [self.topic]
        if self.name == "without_prompt":
            faq = ""
        return f"<main><h1>{self.topic}</h1>{faq}{terms}</main>".encode(), required


CASES = (
    Policy("plain"), Policy("without_prompt"),
    Policy("before", rule="Book renewals are limited to {} items."),
    Policy("after", rule="Book renewals are limited to {} items."),
    Policy("reversed", "Who is exempt and how many books can I renew?"),
    Policy("separate", "How many books can I renew and how can I appeal?"),
    Policy("rent", "How long can I rent a bicycle and who is exempt?", "Transport",
           "Bicycle rentals are limited to {} days.", "Except for mechanics."),
    Policy("reserve", "How long can I reserve a room and who is exempt?", "Rooms",
           "Room reservations are limited to {} hours.", "Except for teachers."),
    Policy("extend", "How long can I extend a loan and who is exempt?", "Loans",
           "Loan extensions are limited to {} days.", "Except for partner institutions."),
    Policy("submit", "How many files can I submit and who is exempt?", "Applications",
           "Submissions are limited to {} files.", "Except for archivists."),
    Policy("withdraw", "How many requests can I withdraw and who is exempt?", "Requests",
           "Withdrawals are limited to {} requests.", "Except for tellers."),
    Policy("approve", "How long can we approve a permit for and who is exempt?", "Access",
           "Permit approvals are limited to {} weeks.", "Except for mentors."),
    Policy("remove", "How many files can I remove and who is exempt?", "Storage",
           "Removals are limited to {} files.", "Except for maintainers."),
    Policy("wrong_quantity", rule="Book renewals are limited to {} items."),
    Policy("wrong_object", "How long can I rent a bicycle and who is exempt?", "Transport",
           "Bicycle rentals are limited to {} days.", "Except for mechanics."),
    Policy("library", topic="Library access"),
    Policy("version", "How many books can I renew and what changed under v6.2?"),
    Policy("weekly", "How many books can I renew per week and who is exempt?",
           rule="Book renewals are limited to {} items per week."),
    Policy("receipts", "How long can I rent a bicycle and who is exempt?", "Transport",
           "Bicycle rentals are limited to {} days.", "Except for mechanics."),
    Policy("clubs", rule="Book renewals are limited to {} items."),
    Policy("storage", rule="Book renewals are limited to {} items."),
    Policy("different_scope", conflicts=False),
    Policy("wrong_subject", conflicts=False, forbidden=("months.",)),
    Policy("wrong_heading", conflicts=False, forbidden=("months.",)),
)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True, type=Path)
    parser.add_argument("--retry", action="store_true", help="Original library case with an oracle noun-form retry")
    parser.add_argument("--require-all", action="store_true")
    args = parser.parse_args()
    cases = [c for c in CASES if c.name == "plain"] if args.retry else CASES
    retry = "How many renewals are allowed and who is exempt?" if args.retry else None
    rows = list(run(args.driver, cases, (7, 12), retry))
    suite = [Path(__file__), Path(__file__).with_name("answer_ranking.py")]
    print(json.dumps(dict(driver_sha256=hashlib.sha256(args.driver.read_bytes()).hexdigest(),
                          suite_sha256=hashlib.sha256(b"".join(p.read_bytes() for p in suite)).hexdigest(), rows=rows)))
    if args.require_all and not all(r["supported"] for r in rows):
        raise SystemExit(1)
