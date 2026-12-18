"""Cost of complete CLI workflows. Only verified evidence earns a success."""
from collections import defaultdict
from math import ceil

from evaluate import compact_json


def input_tokens(counter, *args):
    # A reproducible tool-input proxy. Include every URL, question, flag and
    # follow-up pin. Exclude local harness paths and process management.
    return counter.count(compact_json(args))


def summarize(rows):
    groups = defaultdict(list)
    for row in rows:
        name = row.get("strategy") or f'{row["budget"]}_reserve_{row["reserved"]}'
        groups[name].append(row)

    summary = {}
    for name, group in groups.items():
        successes = sum(row["supported"] for row in group)
        latencies = sorted(row["ms"] for row in group)
        # Failures cost time and calls too. Never divide by a fictional success.
        totals = {key: sum(row[key] for row in group)
                  for key in ("turns", "input_tokens", "tokens", "origin_requests",
                              "provider_calls", "provider_credits")}
        totals["tool_tokens"] = totals["input_tokens"] + totals["tokens"]
        summary[name] = dict(
            attempts=len(group), supported=successes,
            one_call_successes=sum(row["supported"] and row["turns"] == 1 for row in group),
            p50_ms=latencies[ceil(len(group) * .50) - 1],
            p95_ms=latencies[ceil(len(group) * .95) - 1],
            totals=totals,
            per_success={key: total / successes if successes else None for key, total in totals.items()},
        )
    return summary
