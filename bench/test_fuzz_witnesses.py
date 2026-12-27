"""Regression checks for the fixed-input libFuzzer replay audit."""
from pathlib import Path
import unittest

from bench.fuzz_witnesses import completed, witnesses


class ReplayTests(unittest.TestCase):
    def test_complete_in_order_only(self):
        expected = [Path("/fixture/a"), Path("/fixture/b")]
        a = b"Executed /fixture/a in 2 ms\n"
        b = b"Executed /fixture/b in 0 ms\n"
        self.assertTrue(completed(b"Running\n" + a + b, expected))
        for invalid in (a, b, a + a, b + a, a + b + a, b"Running: /fixture/a\n" + b):
            self.assertFalse(completed(invalid, expected))
        self.assertFalse(completed(b"", []))

    def test_latches_and_operation_modes_are_reachable(self):
        controls = witnesses()
        self.assertEqual([len(set(v)) for v in controls.values()], [26, 16, 64])
        for i in (0, 4, 8):
            for bit in range(7):
                row = bytearray(12)
                row[i] = 1 << bit
                self.assertIn(bytes(row), controls["fuzz_citation_and_cache"])
        yaml = [seed for seed in controls["fuzz_markdown_and_data"] if seed[0] == 3]
        self.assertEqual(len(yaml), 16)
        self.assertEqual({(v[1] % 2, v[2] % 2) for v in yaml}, {(0, 0), (1, 0), (0, 1), (1, 1)})
