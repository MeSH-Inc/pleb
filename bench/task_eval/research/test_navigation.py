"""Adversarial checks for the long-document evidence judge."""
import unittest

from navigation import CASES, find_valid, headings, supports


class NavigationControls(unittest.TestCase):
    def test_preserve_the_terms_but_break_the_condition(self):
        swaps = {
            "api_patch_v2_flag": ("CLI callers must pass", "CLI callers must avoid"),
            "cli_quoting_exception": ("before sync-index", "after sync-index"),
            "rfc_retry_idempotency": ("measured from first commit", "measured from last retry"),
            "wild_sqlite_wal": ("one or more", "all"),
            "wild_rust_mutex": ("(&self) 1.77.0", "(&self) 1.76.0. Different API 1.77.0"),
        }
        for task, (old, new) in swaps.items():
            with self.subTest(task=task):
                text = "\n".join(CASES[task][3])
                self.assertTrue(supports(task, text))
                self.assertFalse(supports(task, text.replace(old, new)))

    def test_table_and_caveat(self):
        task = "benchmark_table_formula"
        table = ("| Engine | p99 Latency | Throughput |\n|---|---|---|\n"
                 "| GroupCommit-v2 | 710 us | 1,210 MiB/s |\n"
                 "| GroupCommit-v3 | 412 us | 1,840 MiB/s |\n")
        valid = table + "\n".join(CASES[task][3])
        self.assertTrue(supports(task, valid))
        self.assertFalse(supports(task, valid.replace(">= 64", "< 64")))
        self.assertFalse(supports(task, valid.replace("710 us", "TEMP")
                                  .replace("412 us", "710 us").replace("TEMP", "412 us")))

    def test_absence_requires_complete_matching_digest_and_scope(self):
        proof = dict(checked_scope="clean", complete=True, certified_absent=True,
                     digest="abc", total_matches=0)
        def check(**edit):
            return find_valid(dict(find_result=dict(proof, **edit), acquired_sha256="abc"), True)
        self.assertTrue(check())
        for edit in [dict(checked_scope="article"), dict(complete=False), dict(digest="other"),
                     dict(certified_absent=False), dict(total_matches=1)]:
            self.assertFalse(check(**edit))

    def test_navigation_uses_emitted_selectors(self):
        outline = "- ## History [#2]\n- ## Quoting [#41]\n"
        self.assertEqual(headings("shell quoting", outline), ["#41"])
        self.assertEqual(headings("a different topic", outline), [])


if __name__ == "__main__":
    unittest.main()
