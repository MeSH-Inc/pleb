"""The comparison judge requires independent custody and a valid opposing peer."""
import hashlib
import unittest

from dated_claims import CASES, FixtureHTTPServer, install, judge


class DatedClaimsTests(unittest.TestCase):
    def test_edition_and_disagreement_controls(self):
        with FixtureHTTPServer([]) as server:
            for case in CASES:
                install(server, case, False)
                pages = []
                for i, (heading, passage) in enumerate((case.left, case.right)):
                    path = ["/manual/81", "/manual/13"][i]
                    digest = hashlib.sha256(server.routes[path]["body"]).hexdigest()
                    outcome = "edition_conflict" if not i and case.kind == "date" else "ranked"
                    page = dict(url=server.base_url + path, title=case.titles[i], status_code=200, acquired_sha256=digest,
                                content_outcome="complete", content=f"# {heading}\n\n{passage}",
                                focus_outcome=outcome, truncated=False)
                    if case.kind in ("quantity", "polarity"):
                        page["claim_conflict"] = dict(peer_index=1-i, kind=case.kind)
                    pages.append(page)
                with self.subTest(case=case.name):
                    a, b = pages
                    self.assertTrue(judge(case, pages, server))
                    self.assertFalse(judge(case, [a], server))
                    self.assertFalse(judge(case, [a, a], server))
                    for change in (dict(acquired_sha256="0"*64), dict(final_url=b["url"]),
                                   dict(content=a["content"].split(".")[0]), dict(truncated=True),
                                   dict(claim_conflict=dict(peer_index=0, kind="quantity")),
                                   dict(focus_outcome="ranked" if case.kind == "date" else "edition_conflict")):
                        self.assertFalse(judge(case, [dict(a, **change), b], server), change)
                    if case.kind in ("quantity", "polarity"):
                        self.assertFalse(judge(case, [dict(a, claim_conflict=None), b], server))
