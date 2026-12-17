"""Adversarial controls for mixed-source evidence and pinned follow-ups."""
import unittest

from comparison import candidate, primary_evidence, same_section
from focus_budgets import mutex_evidence


class SourceComparisonTests(unittest.TestCase):
    def setUp(self):
        self.row = dict(ok=True, url="/a", final_url="/a", acquired_sha256="f" * 64,
                        content_outcome="complete", focus_outcome="missing_literal",
                        focus_section="#02")

    def test_choose_only_a_unique_actionable_hint(self):
        for change in (dict(ok=False), dict(content_outcome="incomplete_shell"),
                       dict(focus_outcome="no_match"), dict(focus_section="title"),
                       dict(focus_section="#0"), dict(acquired_sha256=None)):
            other = dict(self.row, **change)
            self.assertIsNone(candidate([other]))
            self.assertIs(candidate([other, self.row]), self.row)
        self.assertIsNone(candidate([self.row, dict(self.row, url="/b")]))

    def test_reread_must_be_bound_to_the_same_source_and_selector(self):
        reread = dict(self.row, truncated=False,
                      sections=[dict(selector="#02", matched=True, truncated=False)])
        self.assertTrue(same_section(self.row, reread))
        for change in (dict(url="/b"), dict(final_url="/b"), dict(acquired_sha256="b" * 64),
                       dict(truncated=True), dict(sections=[]), dict(content_outcome="incomplete_shell")):
            self.assertFalse(same_section(self.row, dict(reread, **change)))
        for change in (dict(matched=False), dict(selector="#2"), dict(truncated=True)):
            parts = [dict(reread["sections"][0], **change)]
            self.assertFalse(same_section(self.row, dict(reread, sections=parts)))

    def test_one_fact_on_each_url_does_not_satisfy_a_single_source_claim(self):
        task = dict(paths=["/a", "/b"], id="api", required_evidence=["feature", "exception"])
        rows = [dict(url="/b", content="exception"), dict(url="/a", content="feature")]
        self.assertFalse(primary_evidence(task, "", rows, {}))
        self.assertFalse(primary_evidence(task, "", rows, rows[0]))
        self.assertTrue(primary_evidence(task, "", rows, dict(url="/a", content="exception")))

    def test_nested_condition_is_bound_to_the_selected_method(self):
        first = "#### pub fn clear_poison(&self)\n1.77.0"
        section = ("#### pub fn into_inner(self) -> LockResult<T>\n##### Errors\n"
                   "If another user of this mutex panicked while holding the mutex, "
                   "return the underlying data instead.")
        self.assertTrue(mutex_evidence(first, section))
        for wrong in ("##### Examples", "#### Other\n##### Errors", "##### Errors\n###### Example"):
            self.assertFalse(mutex_evidence(first, section.replace("##### Errors", wrong)))
        self.assertFalse(mutex_evidence(first, section.replace("into_inner", "replace")))
