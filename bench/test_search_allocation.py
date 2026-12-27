"""Independent negative controls for the client search allocation experiment."""
import unittest

from bench import eval_contract as ec
from bench import search_allocation as study


class AllocationTests(unittest.TestCase):
    def test_held_budget_and_no_editions_in_allocator(self):
        high, low = (3, 780, "#2"), (2, 320, "#3")
        for order, caps in [([high, low], [880, 240]), ([low, high], [240, 880]),
                            ([high, high], [560, 560]), ([low, (1, 810, "#4")], [560, 560])]:
            self.assertEqual(study.allocate("adaptive", order), caps)
            self.assertEqual(study.allocate("uniform", order), [560, 560])
            self.assertEqual(sum(caps) + study.PROBE * 2, study.BUDGET["content_bytes"])

    def test_kib_titles_must_not_silently_select_contact(self):
        outline = "- # Title (2 KiB) [#1]\n  - ## Contact (14 B) [#2]\n  - ## Plan 2026 (1.5 KiB) [#3]"
        self.assertEqual(study.heading("Plan 2026", outline), (2, 1536, "#3"))
        for bad in (outline.replace("1.5 KiB", "bad"), outline.replace("Plan 2026", "Other")):
            with self.assertRaises(ec.ContractError):
                study.heading("Plan 2026", bad)

    def test_reader_cannot_combine_fragments_from_different_editions(self):
        choices = [(2, 300, "#2"), (1, 200, "#2")]
        a, b = "Policy: One day.", "Exception: Late returns."
        self.assertIsNone(study.reader(choices, [a, b]))
        self.assertIsNone(study.reader(choices, [a + "\n" + b[:-1], b]))
        self.assertEqual(study.reader(choices, [a, a + "\n" + b]), (1, "One day.", "Late returns."))

    def test_pinned_identity_size_and_selector(self):
        page = {"url": "doc", "final_url": "doc", "status_code": 200, "content": "駅",
                "content_bytes": 3, "acquired_sha256": "a" * 64,
                "sections": [{"selector": "#2", "matched": True}]}

        def verify(payload):
            return study.verify_page(payload, "doc", "a" * 64, 3, "#2")

        self.assertEqual(verify(page), 3)
        for change in [{"acquired_sha256": "b" * 64}, {"final_url": "archive"}, {"content_bytes": 1},
                       {"content": "駅!", "content_bytes": 4}, {"status_code": 403},
                       {"sections": [{"selector": "#3", "matched": True}]},
                       {"sections": [{"selector": "#2", "matched": False}]}]:
            with self.assertRaises(ec.ContractError):
                verify(page | change)

    def test_provider_requests_and_ledger_must_correspond(self):
        ledger = {"total_provider_requests": 1, "total_credits": 0}
        order = ["a", "b"]
        paths = ["search", *order, *order]
        study.check_requests(paths, "search", order, ledger)
        for bad in (paths[:-1], paths + ["a"], ["search", "search"] + paths[1:]):
            with self.assertRaises(ec.ContractError):
                study.check_requests(bad, "search", order, ledger)
        for change in ({}, ledger | {"total_credits": 1}, ledger | {"total_provider_requests": True}):
            with self.assertRaises(ec.ContractError):
                study.check_requests(paths, "search", order, change)

    def test_both_arms_and_orders_cover_all_scenarios(self):
        cases = study.panel()
        self.assertEqual(len({case.name for case in cases}), 20)
        for case in cases:
            matches = [c for c in cases if c.query == case.query and c.scenario == case.scenario]
            self.assertEqual({c.reverse for c in matches}, {True, False})
            self.assertEqual(len({(c.current, c.archive) for c in matches}), 1)
            self.assertIn(case.answer, case.current)
            self.assertIn(case.exception, case.current)
            self.assertNotIn(case.answer, case.archive)
