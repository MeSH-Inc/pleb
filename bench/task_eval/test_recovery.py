"""Mutation checks for the loopback recovery judge. No browser required."""
import hashlib
import unittest

from recovery import Case, grade


class RecoveryTests(unittest.TestCase):
    url = "http://127.0.0.1:38081/report"
    case = Case("report", b"loading", "browser", ("North", "4721"), forbidden=("Unclaimed",))
    page = dict(url=url, final_url=url, status_code=200, strategy="cdp", escalated=True,
                content_outcome="complete", acquired_sha256=hashlib.sha256(b"rendered").hexdigest(),
                content="North | 4721")

    def test_require_source_evidence_and_render_route(self):
        def score(**changes):
            return grade(self.case, self.url, 0, {**self.page, **changes}, 2, True)

        self.assertTrue(score()["passed"])
        for change in [dict(final_url=self.url + "2"), dict(content="North | 42"),
                       dict(content="North | 4721 | Unclaimed"), dict(escalated=False),
                       dict(acquired_sha256="x" * 64), dict(content_outcome="incomplete_shell"),
                       dict(acquired_sha256=hashlib.sha256(self.case.html).hexdigest())]:
            self.assertFalse(score(**change)["passed"], change)
        self.assertTrue(score(content="Loading")["false_usable"])

    def test_count_requests_and_distinguish_walls(self):
        challenge = Case("challenge", b"wait", "challenge")
        item = dict(kind="challenge", block_reason="bot_challenge")
        self.assertTrue(grade(challenge, self.url, 2, item, 1, True)["passed"])
        self.assertFalse(grade(challenge, self.url, 2, item, 2, True)["passed"])
        login = grade(Case("login", b"form", "login_wall"), self.url, 2, item, 1, True)
        self.assertFalse(login["passed"])

    def test_stalled_renderer_must_be_explicit(self):
        stalled = Case("stalled", b"loading", "incomplete")
        item = dict(self.page, content="Loading", content_outcome="incomplete_shell")
        self.assertFalse(grade(stalled, self.url, 0, item, 2, True)["passed"])
        item["warning"] = "incomplete"
        self.assertTrue(grade(stalled, self.url, 0, item, 2, True)["passed"])
        item["content_outcome"] = "complete"
        self.assertTrue(grade(stalled, self.url, 0, item, 2, True)["false_usable"])
