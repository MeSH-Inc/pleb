import unittest

from journey_cost import summarize


class JourneyCostTests(unittest.TestCase):
    def test_charge_failed_calls_and_separate_http_from_turns(self):
        first = dict(strategy="crawl", supported=True, turns=1, tokens=100, input_tokens=20,
                     provider_calls=0, provider_credits=0, origin_requests=3, ms=12)
        rows = [first, dict(first, turns=2, ms=24),
                dict(first, supported=False, ms=60, provider_calls=1, provider_credits=2)]
        report = summarize(rows)["crawl"]
        self.assertEqual((report["attempts"], report["supported"], report["one_call_successes"]), (3, 2, 1))
        self.assertEqual((report["p50_ms"], report["p95_ms"]), (24, 60))
        self.assertEqual(report["per_success"], dict(turns=2, tokens=150, input_tokens=30, tool_tokens=180,
                                                     provider_calls=.5, provider_credits=1, origin_requests=4.5))
        failure = summarize([rows[-1]])["crawl"]
        self.assertEqual(failure["one_call_successes"], 0)
        self.assertIsNone(failure["per_success"]["turns"])
        self.assertEqual(failure["totals"]["turns"], 1)
