"""The edition judge requires independent custody and the expected focus outcome."""
import hashlib
import unittest

from dated_editions import CASES, FixtureHTTPServer, install, judge


class DatedEditionsTests(unittest.TestCase):
    def test_edition_cases_and_controls(self):
        with FixtureHTTPServer([]) as server:
            for case in CASES:
                install(server, case, False)
                pages = []
                for i, (heading, passage) in enumerate((case.left, case.right)):
                    path = ["/manual/81", "/manual/13"][i]
                    digest = hashlib.sha256(server.routes[path]["body"]).hexdigest()
                    outcome = "edition_conflict" if not i and case.kind == "date" else "ranked"
                    pages.append(dict(url=server.base_url + path, title=case.titles[i], status_code=200,
                                      acquired_sha256=digest, content_outcome="complete",
                                      content=f"# {heading}\n\n{passage}", focus_outcome=outcome, truncated=False))
                with self.subTest(case=case.name):
                    a, b = pages
                    self.assertTrue(judge(case, pages, server))
                    self.assertFalse(judge(case, [a], server))
                    self.assertFalse(judge(case, [a, a], server))
                    for change in (dict(acquired_sha256="0"*64), dict(final_url=b["url"]),
                                   dict(content=a["content"].split(".")[0]), dict(truncated=True),
                                   dict(focus_outcome="ranked" if case.kind == "date" else "edition_conflict")):
                        self.assertFalse(judge(case, [dict(a, **change), b], server), change)

