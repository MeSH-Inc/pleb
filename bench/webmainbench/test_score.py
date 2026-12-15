"""Synthetic page scores only. No benchmark data or extractor dependencies."""
from contextlib import redirect_stderr, redirect_stdout
import io
import json
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import score


def row(page, f1=0.8, rec=0.8, strategy="a"):
    return dict(track_id=page, f1=f1, rec=rec, prec=0.8, strategy=strategy)


class ComparisonTests(unittest.TestCase):
    def test_restricted_splits_never_list_ids(self):
        for split in ("open", "holdout", "vault", "all"):
            argv = ["score.py", "compare", "base", "candidate", "--split", split,
                    "--milestone-claim", "--worst", "1"]
            with self.subTest(split=split), patch("sys.argv", argv), \
                    patch.object(score, "_load_pages") as load, redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as exit_status:
                    score.main()
                self.assertEqual(exit_status.exception.code, 2)
                load.assert_not_called()

    def compare(self, base, candidate, strategies=None, size=2):
        args = SimpleNamespace(base="base", candidate="candidate", strategies=strategies,
                               split="dev", worst=1)
        files = [io.StringIO("".join(json.dumps(r) + "\n" for r in rows))
                 for rows in (base, candidate)]
        out = io.StringIO()
        with patch("builtins.open", side_effect=files), patch.object(score, "in_split", return_value=True), \
                patch.object(score, "SPLIT_SIZES", {"dev": size}), redirect_stdout(out):
            score.cmd_compare(args)
        return out.getvalue()

    def test_worst_includes_every_required_review_even_beyond_limit(self):
        base = [row("a-first"), row("b-second"), row("c-recall"), row("d-tail", rec=0.51),
                row("e-boundary"), row("f-stable")]
        candidate = [row("a-first", 0.6), row("b-second", 0.67), row("c-recall", 0.85, 0.69),
                     row("d-tail", rec=0.49), row("e-boundary", 0.7, 0.7), row("f-stable")]
        output = self.compare(base, candidate, size=len(base))
        for case in base[:4]:
            self.assertIn(case["track_id"], output)
        self.assertNotIn("e-boundary", output)
        self.assertNotIn("f-stable", output)
        self.assertIn("Rec −0.10", output)

    def test_compare_rejects_dropped_extra_duplicate_and_unpaired_rows(self):
        base = [row("x"), row("y")]
        for invalid in ([], base[:1], base + [row("z")], base + [row("x")],
                        [row("x"), row("z")], base + [row("x", strategy="b")]):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                self.compare(base, invalid)
        with self.assertRaises(ValueError):
            self.compare(base[:1], base[:1])
        with self.assertRaises(ValueError):
            self.compare(base, base, ["missing"])

    def test_explicit_subset_pairs_by_id_and_checks_each_selected_strategy(self):
        base = [row("x"), row("y"), row("x", strategy="b"), row("y", strategy="b")]
        self.compare(base, list(reversed(base[:2])), ["a"])
        wrong = base[:3] + [row("z", strategy="b")]
        with self.assertRaises(ValueError):
            self.compare(wrong, wrong)
        output = self.compare(base, base[:3] + [row("y", rec=0.6, strategy="b")], ["a", "b"])
        self.assertIn("rec -0.200", output)
