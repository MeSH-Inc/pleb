"""One request per source. Reverse the question, the sections and the source order independently."""
import argparse
import hashlib
import json
from pathlib import Path

from answer_ranking import BACKGROUND, run
from sufficiency import Probe, grade

BOOK = "How long can I hold a workspace"
HOLD = "How long does a workspace hold last"
HOME = "How long can I take a tablet home"
SITE = "How long can I use a tablet on site"
ASK = " and who is exempt?"
RESERVATION = ("Bookings", "Workspace reservations last {} hours.", "Except for visiting artists.")
PENDING = ("Before confirmation", "Workspace holds expire after {} minutes.", "Except for staff.")
LOAN = ("Circulation", "Tablet loans last {} days.", "Except for teachers.")
LOCAL = ("Reading room", "On-site tablet use is limited to {} hours.", "Except for volunteers.")


def scenarios():
    pairs = [
        ("reservation", BOOK, RESERVATION, PENDING),
        ("expiry", HOLD, PENDING, RESERVATION),
        ("loan", HOME, LOAN, LOCAL),
        ("site", SITE, LOCAL, LOAN),
    ]
    for name, ask, right, wrong in pairs:
        title, rule, scope = right
        for pos, blocks in (("first", (right, wrong)), ("last", (wrong, right))):
            yield Probe(name + "-" + pos, ask + ASK, blocks, (rule, scope), rule)
        yield Probe(name + "-partial", ask + ASK, (wrong, (title, rule, "")),
                    (rule, None), rule, "partial")
        yield Probe(name + "-absent", ask + ASK, (wrong,), (None, None), category="unresolved")

    for name, ask, right, wrong in [
        ("pre-confirm", "How long can I hold a workspace before confirming", PENDING, RESERVATION),
        ("pending-passive", "How long is a workspace held before payment", PENDING, RESERVATION),
        ("on-object", "When does the hold on my workspace expire", PENDING, RESERVATION),
        ("direct-expiry", "When does a workspace hold expire", PENDING, RESERVATION),
        ("booking", "How long may I hold a workspace",
         ("Terms", "Workspace bookings last {} hours.", "Except for members."), PENDING),
        ("passive", "How long may a tablet be taken home", LOAN, LOCAL),
        ("off-site", "How long may I borrow a tablet off-site", LOAN, LOCAL),
        ("inside", "How long may I use a tablet in the library", LOCAL, LOAN),
        ("location", "How long can a tablet be used on-site",
         ("On-site use", "Tablet loans last {} hours.", "Except for instructors."), LOAN),
        ("take-home", HOME, LOAN, ("On-site use", "Tablet loans last {} hours.", "Except for staff.")),
        ("named-loans", HOME, ("Tablets", "Loans last {} days.", "Except for members."), LOCAL),
        ("named-reservations", BOOK, ("Workspaces", "Reservations last {} hours.", "Except for staff."), PENDING),
    ]:
        yield Probe(name, ask + ASK, (wrong, right), right[1:], right[1])

    # Evidence must survive a noisy section and an echo without any second request.
    for name, ask, right in [("workspace", BOOK, RESERVATION), ("device", HOME, LOAN)]:
        heading, rule, scope = right
        prompt = ask.replace("can", "may") + " and who is excluded?"
        terms = (heading, f"{BACKGROUND}</p><p>{rule}", scope)
        yield Probe(name + "-faq", ask + ASK, (("Questions", prompt, ""), terms), (rule, scope), rule)
        yield Probe(name + "-reversed", "Who is exempt and " + ask.lower() + "?",
                    (right,), (scope, rule), rule)
        appeal = "Send a signed appeal to the coordinator."
        yield Probe(name + "-appeal", ask + " and how can I appeal?",
                    (right, ("Appeals", appeal, "")), (rule, appeal), rule)

    for name, ask, blocks in [
        ("unclear-use", "How long can I use a tablet", (LOCAL, LOAN)),
        ("unclear-held", "How long is a workspace held", (RESERVATION, PENDING)),
        ("accessory", HOME, (("Tablets", "Tablet case loans last {} days.", ""),)),
        ("locker", BOOK, (("Terms", "Workspace locker reservations last {} hours.", ""),)),
        ("different-device", HOME, (("Tablet counter", "Laptop loans last {} days.", ""),)),
        ("on-site-only", HOME, (("On-site use only", "Tablet loans last {} hours.", ""),)),
        ("temporary-only", BOOK, (("Pending confirmation", "Workspace reservations last {} minutes.", ""),)),
        ("reminders", HOLD, (("Terms", "Workspace hold reminders expire after {} minutes.", ""),)),
    ]:
        yield Probe(name, ask + "?", blocks, (None,), category="unresolved")


def replay(binary, cases):
    panel = {case.name: case for case in cases}
    for row in run(binary, panel.values(), (7, 12), grade=grade, caps=(800, 4000)):
        row["category"] = panel[row["task"]].category
        row["passed"] = row["supported"]
        row["supported"] &= row["category"] == "complete"
        yield row


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True, type=Path)
    parser.add_argument("--require-all", action="store_true")
    args = parser.parse_args()
    suite = [Path(__file__).with_name(n) for n in ("context_questions.py", "sufficiency.py", "answer_ranking.py")]
    rows = list(replay(args.driver, scenarios()))
    print(json.dumps(dict(driver_sha256=hashlib.sha256(args.driver.read_bytes()).hexdigest(),
                          suite_sha256=hashlib.sha256(b"".join(p.read_bytes() for p in suite)).hexdigest(),
                          rows=rows)))
    if args.require_all and not all(r["passed"] for r in rows):
        raise SystemExit(1)
