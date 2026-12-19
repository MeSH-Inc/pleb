"""Reject silent edition changes and accidental choices between competing policies."""
import hashlib
import unittest

from editions import FixtureHTTPServer, RULES, TOPIC, install, judge


class EditionTests(unittest.TestCase):
    def test_answer_and_abstention_require_the_expected_evidence(self):
        with FixtureHTTPServer([]) as server:
            def page(key, edition, outcome):
                path = "/manual/" + key
                digest = hashlib.sha256(server.routes[path]["body"]).hexdigest()
                return dict(url=server.base_url + path, status_code=200, acquired_sha256=digest,
                            content_outcome="complete", focus_outcome=outcome,
                            content=f"# {TOPIC} {edition}\n\n{RULES[key]}")

            case = install(server, "cross_reference", False)
            old = page("81", "v3.1", "ranked")
            current = page("13", "v3.2", "ranked")
            self.assertTrue(judge(case, [old, current], server))
            self.assertFalse(judge(case, [old], server))
            for wrong in (dict(content=old["content"]), dict(acquired_sha256=old["acquired_sha256"]),
                          dict(final_url=old["url"]), dict(focus_outcome="missing_literal"),
                          dict(content=current["content"].split(" Excludes")[0])):
                with self.subTest(wrong=wrong):
                    self.assertFalse(judge(case, [dict(current, **wrong)], server))

            case = install(server, "disagreement", False)
            rival = page("81", "v3.2", "ranked")
            self.assertTrue(judge(case, [current, rival], server))
            self.assertFalse(judge(case, [current], server))
            self.assertFalse(judge(case, [current, dict(rival, content=current["content"])], server))

            case = install(server, "unavailable", True)
            stale = page("13", "v3.0", "ranked")
            self.assertTrue(judge(case, [old, stale], server))
            self.assertFalse(judge(case, [old, dict(stale, focus_outcome="no_match")], server))
            self.assertFalse(judge(case, [], server))
