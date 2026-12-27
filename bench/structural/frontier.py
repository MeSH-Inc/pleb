"""Supplementary E2 relationship and native MathML probes outside the frozen ratchet.

Run via python3 -m bench.structural.frontier --pleb-bin /path/to/pleb.
Check delivered Markdown, plus warnings and literal-find completeness when
unrepresentable MathML is withheld. Generated TeX and native cases are separate.
"""
from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import json
from pathlib import Path

from bench import eval_contract as ec
from bench.structural.dev_docs_panel import PanelPage
from bench.structural.formulas import extract_math, score_formula_lists
from bench.structural.relationship_study import invoke
from bench.structural.tables import _expand_grid, extract_tables

MISSING_TERM = "absentMeasureTen"


@dataclass(frozen=True)
class Probe:
    case_id: str
    source: str
    expected: str
    origin: str = ""
    prose: tuple[str, ...] = ()
    family: str = "native_math"
    forbidden: tuple[str, ...] = ()

    def page(self) -> PanelPage:
        body = f"<html><body><main><h1>Limits</h1>{self.source}</main></body></html>"
        family = "region_limits" if self.origin else self.family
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
    placeholder = ('<semantics><mrow><mi>x</mi></mrow>'
                   f'<annotation encoding="application/x-tex">{tex}</annotation></semantics>')
    withheld = [
        ("unsupported", '<semantics><merror><mi>x</mi></merror>'
         '<annotation encoding="application/x-tex">y+x</annotation></semantics>'),
        ("overdeep", "<msqrt>" * 96 + "<mi>x</mi>" + "</msqrt>" * 96),
        ("ragged", "<mtable><mtr><mtd><mi>a</mi></mtd><mtd><mi>b</mi></mtd></mtr>"
         "<mtr><mtd><mi>c</mi></mtd></mtr></mtable>"),
    ]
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
              '<annotation encoding="application/x-tex">y+x</annotation></semantics></math>',
              tex, forbidden=("y+x",)),
        Probe("matching-annotation", f"<math><semantics>{fraction}"
              f'<annotation encoding="application/x-tex">{tex}</annotation></semantics></math>', tex),
        Probe("generated-katex", '<span class="katex"><span class="katex-mathml">'
              f'<math>{placeholder}</math></span><span class="katex-html" aria-hidden="true">'
              'visual</span></span>', tex, family="generated_tex"),
        Probe("generated-latexml", f'<math class="ltx_Math" alttext="{tex}">{placeholder}</math>',
              tex, family="generated_tex"),
    ] + [Probe(name, f"<p>Use <math>{source}</math> per minute.</p>", "[unsupported MathML]",
               prose=("Use", "per minute."), family="unsupported_math", forbidden=("y+x",))
         for name, source in withheld]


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
    prose = all(marker in text for marker in probe.prose)
    clean = not any(token in "".join(text.split()) for token in probe.forbidden)
    if probe.family == "unsupported_math":
        localized = f"Use {probe.expected} per minute." in " ".join(text.split())
        return {"withheld": localized and text.count(probe.expected) == 1 and not formulas and clean,
                "prose": prose}
    score = score_formula_lists([probe.expected], formulas)
    return {
        "formula": score["exact_ast_match_rate"] == 1.0 and len(formulas) == 1 and clean,
        "prose": prose,
    }


def check_incomplete_math(source: str, read: dict, find: dict) -> dict[str, bool]:
    digest = ec.sha256_bytes(source.encode())
    result = find.get("find_result")
    warning = read.get("warning")
    return {
        "warned": isinstance(warning, str) and "mathml" in warning.lower(),
        "incomplete_find": (isinstance(result, dict)
                            and read.get("acquired_sha256") == find.get("acquired_sha256") == digest
                            and result.get("digest") == digest and result.get("checked_scope") == "clean"
                            and result.get("query", MISSING_TERM) == MISSING_TERM and not result.get("terms")
                            and result.get("complete") is False and result.get("certified_absent") is False
                            and type(result.get("total_matches")) is int and result["total_matches"] == 0),
    }


def absence_observation(find: dict, checked: bool) -> str:
    """Keep a false completion claim distinct from a missing observation."""
    result = find.get("find_result")
    if isinstance(result, dict):
        if result.get("certified_absent") is True or result.get("complete") is True:
            return "fail"
        terms = result.get("terms")
        if isinstance(terms, list) and any(
                isinstance(t, dict) and t.get("certified_absent") is True for t in terms):
            return "fail"
    return "pass" if checked else "unknown"


def evaluate(binary: Path) -> dict:
    fixtures = probes()
    cases = []
    outputs = {}
    with ec.isolated_state_dir() as state:
        for probe in fixtures:
            page = probe.page()
            read = invoke(binary, state, page.html, 8192, url=page.url)
            text = read.payload.get("content") or ""
            metrics = grade(probe, text)
            observations = {}
            if probe.family == "unsupported_math":
                find = invoke(binary, state, page.html, 8192, url=page.url, find=MISSING_TERM)
                metrics.update(check_incomplete_math(page.html, read.payload, find.payload))
                checked = not (read.error or find.error) and metrics["incomplete_find"]
                observations["V2"] = absence_observation(find.payload, checked)
                metrics["incomplete_find"] = checked
            if not read.error and text:
                outputs[probe.case_id] = text
            misses = [name for name, ok in metrics.items() if not ok]
            cases.append(ec.make_case(
                probe.case_id, "fail" if read.error or misses else "pass",
                metrics=metrics, family_id=page.family_id, tier0_observations=observations,
                tier0_vetoes=["V2"] if observations.get("V2") == "fail" else [],
                failure_reason=read.error or ", ".join(misses) or None,
            ))
    pair = ("region-inherited", "region-blank")
    same = outputs[pair[0]] == outputs[pair[1]] if all(k in outputs for k in pair) else None
    by_family = {}
    for case in cases:
        counts = by_family.setdefault(case["family_id"], {"pass": 0, "total": 0})
        counts["total"] += 1
        counts["pass"] += int(case["status"] == "pass")
    arm = ec.make_arm(
        arm_id="pleb-clean-markdown", **ec.collect_binary_provenance(binary, repo_dir=Path(__file__).parents[2]),
        custody_class="local_zero_telemetry", cases=cases,
        runtime_config={"scope": "clean", "format": "markdown"},
        summary_metrics={"inherited_blank_projection_collision": same, "family_counts": by_family},
    )
    return ec.make_envelope(
        suite="e2_relationship_frontier", cohort_id="e2-relationships-v2",
        cohort_sha256=ec.sha256_json([asdict(p) | {"html": p.page().html} for p in fixtures]),
        scorer_version="e2-relationships-v3", split="synthetic", tokenizer="none_structural",
        arms=[arm], budgets={"max_bytes": 8192}, expected_case_ids=[p.case_id for p in fixtures],
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    print(json.dumps(evaluate(parser.parse_args().pleb_bin.resolve()), indent=2))
