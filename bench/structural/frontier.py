"""Supplementary E2 relationship and native MathML probes outside the frozen ratchet.

Run via python3 -m bench.structural.frontier --pleb-bin /path/to/pleb.
These observations concern delivered Markdown only. An identical projection
cannot distinguish the underlying inputs without additional source information.
"""
from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import json
from pathlib import Path
from typing import Callable

from bench import eval_contract as ec
from bench.structural.dev_docs_panel import PanelPage
from bench.structural.math import extract_math, score_formula_lists
from bench.structural.run_e2 import _run_pleb_extract
from bench.structural.tables import _expand_grid, extract_tables


@dataclass(frozen=True)
class Probe:
    case_id: str
    source: str
    expected: str
    origin: str = ""
    prose: tuple[str, ...] = ()

    def page(self) -> PanelPage:
        body = f"<html><body><main><h1>Limits</h1>{self.source}</main></body></html>"
        family = "region_limits" if self.origin else "native_math"
        return PanelPage(
            case_id=self.case_id, family_id=family, split="dev", language="en",
            script_group="en", direction="ltr", url="https://docs.example/limits",
            base_href="", html=body, stratum=family, has_spans=self.origin == "inherited",
            has_presigned=False, has_tracking=False, has_math=not self.origin, has_currency_trap=False,
        )


def probes() -> list[Probe]:
    # Keep heading, question, paths, headers and neighbor rows identical.
    rows = []
    for origin, cell, continuation, expected in (
        ("inherited", '<td rowspan="2">US</td>', "", "US"),
        ("blank", "<td>US</td>", "<td></td>", ""),
        ("repeated", "<td>US</td>", "<td>US</td>", "US"),
    ):
        source = (
            "<table><thead><tr><th>Region</th><th>QPS</th><th>Burst</th></tr></thead><tbody>"
            f"<tr>{cell}<td>100</td><td>200</td></tr>"
            f"<tr>{continuation}<td>150</td><td>300</td></tr></tbody></table>"
        )
        rows.append(Probe(f"region-{origin}", source, expected, origin))
    fraction = "<mfrac><mi>x</mi><mi>y</mi></mfrac>"
    tex = r"\frac{x}{y}"
    # Expected formulas are authored independently of the input tags. In
    # particular, a conflicting annotation never supplies its own answer.
    return rows + [
        Probe("fraction", f"<math>{fraction}</math>", tex),
        Probe("scripts", "<math><msubsup><mi>x</mi><mi>i</mi><mn>2</mn></msubsup></math>", "x_i^2"),
        Probe("matrix", "<math><mrow><mo>(</mo><mtable>"
              "<mtr><mtd><mi>a</mi></mtd><mtd><mi>b</mi></mtd></mtr>"
              "<mtr><mtd><mi>c</mi></mtd><mtd><mi>d</mi></mtd></mtr>"
              "</mtable><mo>)</mo></mrow></math>", r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}"),
        Probe("mixed", f"<p>Use <math>{fraction}</math> per minute.</p>", tex,
              prose=("Use", "per minute.")),
        Probe("conflicting-annotation", f"<math><semantics>{fraction}"
              '<annotation encoding="application/x-tex">y+x</annotation></semantics></math>', tex),
        Probe("matching-annotation", f"<math><semantics>{fraction}"
              f'<annotation encoding="application/x-tex">{tex}</annotation></semantics></math>', tex),
    ]


def grade(probe: Probe, text: str) -> dict[str, bool]:
    if probe.origin:
        # Raw HTML table output can express the origin exactly. Expanded
        # Markdown can carry a correct value without that extra relationship.
        tables = extract_tables(text, fmt="markdown") + extract_tables(text, fmt="html")
        rows, preserved = [], False
        if len(tables) == 1:
            table = tables[0]
            rows = _expand_grid(table, fill_covered=True)
            origins = [cell for cell in table.raw_cells if cell.col == 0 and cell.row <= 2
                       and cell.row + cell.rowspan > 2]
            if len(origins) == 1:
                cell = origins[0]
                kind = "inherited" if cell.row < 2 else ("repeated" if cell.text else "blank")
                preserved = probe.origin == kind
        facts = rows == [
            ["Region", "QPS", "Burst"], ["US", "100", "200"], [probe.expected, "150", "300"]
        ]
        return {"row_values": facts, "origin_preserved": facts and preserved}
    formulas, _, _ = extract_math(text, fmt="markdown")
    score = score_formula_lists([probe.expected], formulas)
    return {
        "formula": score["exact_ast_match_rate"] == 1.0 and len(formulas) == 1,
        "prose": all(marker in text for marker in probe.prose),
    }


def evaluate(binary: Path, extract: Callable = _run_pleb_extract) -> dict:
    fixtures = probes()
    cases = []
    outputs = {}
    with ec.isolated_state_dir() as state:
        for probe in fixtures:
            text, rc = extract(binary, state, "clean", probe.page())
            metrics = grade(probe, text if rc == 0 else "")
            if not rc and text:
                outputs[probe.case_id] = text
            misses = [name for name, ok in metrics.items() if not ok]
            cases.append(ec.make_case(
                probe.case_id, "fail" if rc or misses else "pass",
                metrics={"exit_code": rc, **metrics}, family_id=probe.page().family_id,
                failure_reason=f"extractor_exit_{rc}" if rc else ", ".join(misses) or None,
            ))
    pair = ("region-inherited", "region-blank")
    same = outputs[pair[0]] == outputs[pair[1]] if all(k in outputs for k in pair) else None
    arm = ec.make_arm(
        arm_id="pleb-clean-markdown", **ec.collect_binary_provenance(binary, repo_dir=Path(__file__).parents[2]),
        custody_class="local_zero_telemetry", cases=cases,
        runtime_config={"scope": "clean", "format": "markdown"},
        summary_metrics={"inherited_blank_projection_collision": same},
    )
    return ec.make_envelope(
        suite="e2_relationship_frontier", cohort_id="e2-relationships-v1",
        cohort_sha256=ec.sha256_json([asdict(p) | {"html": p.page().html} for p in fixtures]),
        scorer_version="e2-relationships-v1", split="synthetic", tokenizer="none_structural",
        arms=[arm], budgets={}, expected_case_ids=[p.case_id for p in fixtures],
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    print(json.dumps(evaluate(parser.parse_args().pleb_bin.resolve()), indent=2))
