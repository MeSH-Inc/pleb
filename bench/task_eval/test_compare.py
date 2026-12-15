from copy import deepcopy
import json
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from compare import compare
import evaluate
import retrieval


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        self.meta = dict(tokenizer="tiktoken:o200k_base", contract_sha256="a" * 64)
        self.manifest = json.loads(evaluate.TASKS_PATH.read_text())
        rows = [dict(task=key, mode=mode, supported=True, tokens=100)
                for mode in retrieval.MODES for key, _, _ in retrieval.CASES]
        for (key, _, absent), present in zip(retrieval.ABSENT, retrieval.PRESENT):
            for face in ("cli", "mcp"):
                for kind, literal in (("absent", absent), ("present", present)):
                    rows.append(dict(task=key, mode=kind + "_" + face, literal=literal,
                                     supported=True, tokens=10))
        self.retrieval = dict(self.meta, rows=rows)

    def test_pairing_uses_ids_even_when_the_mean_does_not_move(self):
        self.retrieval["rows"][0]["supported"] = False
        candidate = deepcopy(self.retrieval)
        candidate["rows"][0]["supported"] = True
        candidate["rows"][1]["supported"] = False
        candidate["rows"].reverse()
        result = compare(self.retrieval, candidate)
        group = next(r for r in result if r["mode"] == "original")
        self.assertEqual((group["base"], group["candidate"]), (8, 8))
        self.assertEqual(group["lost"], [retrieval.CASES[1][0]])
        self.assertEqual(group["gained"], [retrieval.CASES[0][0]])
        self.assertEqual(group["candidate_tokens"], 900)

    def test_default_caps_are_inclusive_and_charge_failed_attempts(self):
        candidate = deepcopy(self.retrieval)
        row = next(r for r in candidate["rows"] if r["mode"] == "default_question_mcp")
        row["tokens"] = 2000
        groups = [g for g in compare(self.retrieval, candidate) if g["mode"] == row["mode"]]
        self.assertEqual([(g["budget"], g["candidate"]) for g in groups],
                         [(1200, 8), (2000, 9), (4000, 9)])
        self.assertEqual(groups[0]["candidate_tokens"], 2800)

    def test_rejects_contract_tokenizer_and_cohort_drift(self):
        rows = self.retrieval["rows"]
        for changes in (dict(tokenizer="fallback"), dict(contract_sha256="b" * 64),
                        dict(rows=rows[1:]), dict(rows=rows[:-1] + [rows[0]]),
                        dict(rows=rows + [rows[0]])):
            with self.assertRaises(ValueError):
                compare(self.retrieval, dict(self.retrieval, **changes))
        incomplete = dict(self.retrieval, rows=rows[:-1])
        with self.assertRaises(ValueError):
            compare(incomplete, incomplete)

    def test_offline_requires_the_full_task_budget_and_batch_matrix(self):
        def run(strategy, budget, track):
            return dict(strategy=strategy, budget_tokens=budget,
                        tasks=[dict(task_id=t["id"], tokens=10, supported=True)
                               for t in self.manifest[track]])
        runs = [run(s, b, "tasks") for s in evaluate.PLEB_STRATEGIES for b in (1200, 2000, 4000)]
        batch = [run(s, 4000, "batch_tasks") for s in ("pleb_batch_clean", "pleb_batch_focus")]
        report = dict(self.meta, runs=runs, batch_track=dict(runs=batch))
        self.assertEqual(len(compare(report, report)), 23)
        for bad in ([runs[0]] + runs[:-1], runs[1:]):
            with self.assertRaises(ValueError):
                compare(report, dict(report, runs=bad))
        batch[0]["tasks"].pop()
        with self.assertRaises(ValueError):
            compare(report, report)

    def test_defaults_omit_byte_overrides_on_both_surfaces(self):
        task = self.manifest["tasks"][0]
        with patch("evaluate.run_pleb", return_value=(1, {}, "", 0)) as cli, \
                patch("evaluate.run_pleb_mcp_fetch", return_value=(1, {}, "", 0)) as mcp:
            for name in ("pleb_focus_cli_default", "pleb_mcp_focus_default"):
                evaluate.evaluate_strategy(name, [task], "https://fixture.test", "pleb", 1200, SimpleNamespace(count=len))
        self.assertEqual(cli.call_args.args[-1], ["--focus", task["query"]])
        self.assertEqual(mcp.call_args.args[-1], {"url": "https://fixture.test" + task["path"],
                                                  "focus": task["query"]})
