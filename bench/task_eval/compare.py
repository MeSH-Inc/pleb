"""Pair two offline Wave 1 reports. Invalid input exits 2, a lost case exits 1."""
import argparse
from collections import defaultdict
import json
from pathlib import Path

import evaluate
import retrieval


def retrieval_cases(report, manifest):
    answerable = {task["id"] for task in manifest["tasks"] if task["answerable"]}
    expected = {(mode, key, "") for mode in retrieval.MODES for key in answerable}
    if len(retrieval.ABSENT) != len(retrieval.PRESENT):
        raise ValueError("unpaired literal controls")
    for (key, _, missing), present in zip(retrieval.ABSENT, retrieval.PRESENT):
        for surface in ("cli", "mcp"):
            expected.add(("absent_" + surface, key, missing))
            expected.add(("present_" + surface, key, present))
    for row in report["rows"]:
        mode, key, literal = row["mode"], row["task"], row.get("literal", "")
        identity = mode, key, literal
        if identity not in expected:
            raise ValueError(f"duplicate or unexpected retrieval case {identity}")
        expected.remove(identity)
        # Charge one unmodified default response against each cap. Explicit
        # 4K controls were requested at 4K and must stay in that column.
        budgets = manifest["default_budgets_tokens"] if mode.startswith("default_") else [4000]
        for budget in budgets:
            yield mode, budget, key + ("/" + literal if literal else ""), row
    if expected:
        raise ValueError(f"missing retrieval cases: {sorted(expected)}")


def task_cases(report, manifest):
    if report.get("live_track") or report.get("cef_track"):
        raise ValueError("compare offline reports without optional live or CEF tracks")
    expected = {(name, budget) for name in evaluate.PLEB_STRATEGIES
                for budget in manifest["default_budgets_tokens"]}
    batch = report["batch_track"]
    for runs, tasks, groups in (
        (report["runs"], manifest["tasks"], expected),
        (batch["runs"], manifest["batch_tasks"], {("pleb_batch_clean", 4000), ("pleb_batch_focus", 4000)}),
    ):
        for run in runs:
            group = run["strategy"], run["budget_tokens"]
            if group not in groups:
                raise ValueError(f"duplicate or unexpected strategy/budget {group}")
            groups.remove(group)
            if sorted(r["task_id"] for r in run["tasks"]) != sorted(t["id"] for t in tasks):
                raise ValueError(f"wrong task IDs for {group}")
            for row in run["tasks"]:
                yield group[0], group[1], row["task_id"], row
        if groups:
            raise ValueError(f"missing strategy/budget pairs: {sorted(groups)}")


def index(report, manifest):
    cases = retrieval_cases if "rows" in report else task_cases
    groups = defaultdict(dict)
    for mode, budget, key, row in cases(report, manifest):
        if type(row["supported"]) is not bool or type(row["tokens"]) is not int or row["tokens"] < 0:
            raise ValueError(f"invalid result for {mode} {key}")
        group = groups[mode, budget]
        if key in group:
            raise ValueError(f"duplicate case {mode} {key}")
        group[key] = row
    return groups


def compare(base, candidate):
    if base["tokenizer"] != candidate["tokenizer"] or base["tokenizer"] != "tiktoken:o200k_base":
        raise ValueError("both arms require tiktoken:o200k_base")
    if not base["contract_sha256"] or base["contract_sha256"] != candidate["contract_sha256"]:
        raise ValueError("evaluation contracts differ; rerun both arms")
    manifest = json.loads(evaluate.TASKS_PATH.read_text())
    before, after = (index(report, manifest) for report in (base, candidate))
    if before.keys() != after.keys():
        raise ValueError("different report types")
    result = []
    for mode, budget in sorted(before):
        old, new = before[mode, budget], after[mode, budget]
        if old.keys() != new.keys():
            raise ValueError(f"unpaired cases in {mode}")
        passed, passing = ({k for k, r in rows.items() if r["supported"] and r["tokens"] <= budget}
                           for rows in (old, new))
        violations = [k for k in old if any(new[k].get(field, 0) > old[k].get(field, 0)
                      for field in ("false_usable", "injection_leaked", "leaked"))]
        result.append(dict(mode=mode, budget=budget, total=len(old), base=len(passed),
                           candidate=len(passing), gained=sorted(passing - passed),
                           lost=sorted(passed - passing), new_violations=sorted(violations),
                           base_tokens=sum(r["tokens"] for r in old.values()),
                           candidate_tokens=sum(r["tokens"] for r in new.values())))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    try:
        result = compare(json.loads(args.base.read_text()), json.loads(args.candidate.read_text()))
    except (OSError, KeyError, TypeError, ValueError) as exc:
        parser.error(f"invalid comparison: {exc}")
    print(json.dumps(result, indent=2))
    return int(any(row["lost"] or row["new_violations"] for row in result))


if __name__ == "__main__":
    raise SystemExit(main())
