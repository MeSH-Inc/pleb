"""Exercise the supported decision with controlled mutations of real task contracts."""
import json
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import evaluate
from focus_budgets import mutex_evidence


TABLE = r"""| Engine | p50 Latency | p99 Latency | Throughput |
| --- | --- | --- | --- |
| GroupCommit-v2 | 290 us | 710 us | 1,210 MiB/s |
| GroupCommit-v3 | 185 us | 412 us | 1,840 MiB/s |

fsync=on, 4 KiB blocks. Sequencer.
T_{\text{commit}} + T_{\text{sync}} valid only for batch size N >= 64"""
CHANGE = """## v3.8.2
Default `max_frame_bytes` was **reduced from 16 MiB to bound per-connection memory**.
The new default is **4 MiB**.

## v3.8.1
Default `max_frame_bytes` at 16 MiB."""


def swap(text, left, right):
    return text.replace(left, "PLACEHOLDER").replace(right, left).replace("PLACEHOLDER", right)


class JudgeTests(unittest.TestCase):
    tasks = {t["id"]: t for t in json.loads(evaluate.TASKS_PATH.read_text())["tasks"]}
    table = tasks["benchmark_table_formula_figure_answerable"]
    change = tasks["changelog_version_diff_answerable"]

    def score(self, task, body, origin="https://fixture.test"):
        payload = dict(content_outcome="complete", content=body, resources=[
            {"url": origin + "/papers/wal-commit-2026.pdf"}])
        with patch("evaluate.run_pleb", return_value=(0, payload, json.dumps(payload), 1)):
            report = evaluate.evaluate_strategy(
                "pleb_focus_cli", [task], "https://fixture.test", "pleb", 4000,
                SimpleNamespace(count=len))
        return report["tasks"][0]

    def test_mutex_facts_belong_to_the_right_method(self):
        valid = """#### pub fn [clear_poison](#clear_poison)(&self)
1.77.0

##### pub fn into_inner(self) -> LockResult<T> > Errors
If another user of this mutex panicked while holding the mutex, then this call
will return an error containing the underlying data instead."""
        self.assertTrue(mutex_evidence(valid))
        for extra in ["#### Other method\n1.77.0", "1.77.0-preview"]:
            self.assertFalse(mutex_evidence(valid.replace("1.77.0", extra)))
        self.assertFalse(mutex_evidence(valid.replace("> Errors", "> Examples")))
        self.assertFalse(mutex_evidence(valid.replace("If another", "##### replace > Errors\nIf another")))
        self.assertFalse(mutex_evidence(valid.replace("underlying data", "provided value")))

    def test_supported_controls(self):
        for task, body in [(self.table, TABLE), (self.change, CHANGE),
                           (self.table, TABLE.replace("GroupCommit-v3", "`GroupCommit-v3`")),
                           (self.change, CHANGE.replace("## ", "### ").replace("**", ""))]:
            with self.subTest(body=body):
                self.assertTrue(self.score(task, body)["supported"])

    def test_corruptions_preserving_all_substrings(self):
        for name, task, mutated in (
            ("latency row", self.table, swap(TABLE, "710 us", "412 us")),
            ("throughput row", self.table, swap(TABLE, "1,210 MiB/s", "1,840 MiB/s")),
            ("latency column", self.table, swap(TABLE, "p50", "p99")),
            ("wrong quantity", self.table, TABLE.replace("412 us", "1412 us")),
            ("wrong unit", self.table, TABLE.replace("412 us", "412 ms") + "\n412 us"),
            ("wrong release", self.change, swap(CHANGE, "v3.8.2", "v3.8.1")),
            ("wrong value", self.change, CHANGE.replace("4 MiB", "64 MiB")),
        ):
            with self.subTest(corruption=name):
                row = self.score(task, mutated)
                self.assertEqual(row["evidence_hits"], row["evidence_total"])
                self.assertFalse(row["supported"])
                self.assertFalse(row["relations_matched"])

    def test_wrong_source_missing_caveat_and_hidden_marker(self):
        self.assertFalse(self.score(self.table, TABLE, "https://other.test")["supported"])
        self.assertFalse(self.score(self.table, TABLE.split("valid only")[0])["supported"])
        self.assertFalse(self.score(self.table, TABLE + "\nCookie Notice")["supported"])
