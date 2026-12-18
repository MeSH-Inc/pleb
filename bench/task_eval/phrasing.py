"""Vary the caller's wording independently of the publisher's FAQ and measured rule."""
import argparse
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path

from answer_ranking import BACKGROUND, run

BOOKS = "How many books can I renew and who is exempt?"
PROMPT = BOOKS.replace("can I", "may I")
PASSIVE = "How many books can be renewed and who is exempt?"
BOOK_RULE = "Book renewals are limited to {} items."
BARE = "Renewals are limited to {} items."
MEMBERS = "Membership renewals are limited to {} months."


@dataclass(frozen=True)
class Case:
    name: str
    query: str
    prompt: str = PROMPT
    rule: str = BOOK_RULE
    foil: str = MEMBERS
    title: str = "Library access"
    heading: str = "Terms"
    extra: tuple = ()
    negative: bool = False
    split_scope: bool = False

    @property
    def conflicts(self):
        return not (self.negative or self.split_scope)

    @property
    def forbidden(self):
        return ("limited to",) if self.negative else ()

    def source(self, n):
        scope = ("Except for new staff." if self.split_scope and n == 12
                 else "Except for volunteers.")
        claim = self.rule.format(n)
        required = [self.title]
        blocks = [f"<h1>{self.title}</h1>", f"<h2>Questions</h2><p>{self.prompt}</p>"]
        if self.foil:
            other = self.foil.format(72 if n == 7 else 96)
            blocks.append(f"<h2>Other policies</h2><p>{other}</p><p>Except for supervisors.</p>")
        blocks.append(f"<h2>{self.heading}</h2><p>{BACKGROUND}</p><p>{claim}</p><p>{scope}</p>")
        if not self.negative:
            required.extend([claim, scope])
        if self.extra:
            title, text = self.extra
            blocks.append(f"<h2>{title}</h2><p>{text}</p>")
            required.extend(self.extra)
        return ("<main>" + "".join(blocks) + "</main>").encode(), required


def question(name, ask, rule, foil="", title="Member guide", **kwargs):
    # Fix a near match rather than generating the prompt from each caller's words.
    return Case(name, ask + " and who is exempt?", ask.replace("can", "may") + " and who is excluded?",
                rule, foil, title, **kwargs)


CASES = (
    Case("passive", PASSIVE),
    Case("reversed", "Who is exempt and how many books can be renewed"),
    Case("gerund", "What is the limit for renewing books and who is exempt?"),
    Case("noun", "How many book renewals are allowed and who is exempt?"),
    Case("appeal", "How many books can be renewed and how can I appeal?",
         extra=("Appeals", "Send a signed appeal to the librarian.")),
    Case("edition", "How many books can be renewed and what changed under v6.2?",
         extra=("Changes under v6.2", "Borrowers can use a sponsor.")),
    Case("scope", PASSIVE, split_scope=True),
    Case("anonymous", BOOKS, rule=BARE),
    Case("library", PASSIVE, rule=BARE, title="Library", foil=""),
    Case("same_unit", PASSIVE, rule=BARE, foil="Membership renewals are limited to {} items."),
    question("rental", "How long can a bicycle be rented", "Bicycle rentals are limited to {} days.",
             "Bicycle rental receipts expire after {} days."),
    question("reservation", "How long can a room be reserved", "Room reservations are limited to {} hours.",
             "Room reservation logs expire after {} hours."),
    question("submission", "How many files can be submitted", "Submissions are limited to {} files.",
             "Submissions are limited to {} requests."),
    question("extension", "How long can a loan be extended", "Loan extensions are limited to {} days."),
    question("withdrawal", "How soon can I withdraw a request", "Request withdrawals take {} hours."),
    question("size", "How many MB can I submit", "File submissions are limited to {} MB.",
             "File submissions are limited to {} requests."),
    question("borrow", "How long can I borrow a book", "Book loans are limited to {} days.",
             "Equipment loans are limited to {} days."),
    question("keep", "How long can I keep a book", "Book loans are limited to {} weeks.",
             "Book loan records expire after {} weeks."),
    question("borrowed", "How long can equipment be borrowed", "Equipment loans last {} hours.",
             "Equipment loan reminders expire after {} hours."),
    question("mail", "How many messages can I send", "Outgoing mail is limited to {} items.",
             "Incoming mail is limited to {} items."),
    question("sent", "How many emails can be sent per week", "Outgoing mail is limited to {} items per week.",
             "Outgoing mail is limited to {} GB."),
    Case("unrelated_title", PASSIVE, rule=BARE, title="Magazine subscriptions", foil="", negative=True),
    Case("unrelated_section", PASSIVE, rule=BARE, heading="Book clubs", foil="", negative=True),
    Case("other_question", BOOKS, prompt="How many cards can I renew and who is exempt?",
         rule=BARE, foil="", negative=True),
    Case("competing", BOOKS, rule=BARE, foil=BARE, negative=True),
    question("only_receipts", "How long can I rent a bicycle",
             "Bicycle rental receipts are limited to {} days.", negative=True),
    question("only_incoming", "How many messages can I send",
             "Incoming mail is limited to {} items.", negative=True),
    question("other_unit", "How many files can be submitted",
             "Submissions are limited to {} requests.", negative=True),
)

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True, type=Path)
    parser.add_argument("--retry", action="store_true", help="Original passive with a known active-form retry")
    parser.add_argument("--require-all", action="store_true")
    args = parser.parse_args()
    rows = list(run(args.driver, CASES[:1] if args.retry else CASES, (7, 12), BOOKS if args.retry else None))
    suite = [Path(__file__), Path(__file__).with_name("answer_ranking.py")]
    print(json.dumps(dict(driver_sha256=hashlib.sha256(args.driver.read_bytes()).hexdigest(),
                          suite_sha256=hashlib.sha256(b"".join(p.read_bytes() for p in suite)).hexdigest(),
                          controls=[c.name for c in CASES if c.negative], rows=rows)))
    if args.require_all and not all(r["supported"] for r in rows):
        raise SystemExit(1)
