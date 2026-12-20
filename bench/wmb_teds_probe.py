#!/usr/bin/env python3
"""Synthetic upstream WebMainBench `table_TEDS` characterization probe (`W0c`).

Zero dataset files are ever read or touched. Builds synthetic HTML/Markdown
table pairs covering the upstream scorer defects documented in `docs/61 §1.3 #3`:

- `APTED(str, str, TableConfig)` passing bracket-notation `str` directly
  without overriding `Config.children(node)` (every tree collapses to a single
  node whose label is the entire serialized tree, divided by dict node count).
- `TableConfig._levenshtein("", non_empty)` returning unnormalized `len(s)`.
- `_markdown_to_html` dropping empty cells (`if cell.strip()`) and collapsing
  multiple pipe tables into one `<table>`.
- `_parse_html_table` reading only the first `<table>` via `soup.find('table')`.
- APTED exception fallback to `abs(nodes1 - nodes2)`.

If `/Volumes/rabbitx10/build/wmb/venv/bin/python` (or `--wmb-python`) is
available with `apted`, `beautifulsoup4`, and `rapidfuzz`, the probe executes
the exact upstream `TableConfig`/`TEDSMetric` logic (loaded from
`teds_metrics.py` when present) alongside a proper ordered-tree `APTED`
reference. In `--self-test` mode (or when the venv is absent), it runs purely
offline using stdlib Python and emits a valid `pleb-eval-v1` JSON report
recording environment availability.
"""

from __future__ import annotations

import argparse
import html.parser
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import eval_contract as ec  # noqa: E402

DEFAULT_WMB_PYTHON = Path("/Volumes/rabbitx10/build/wmb/venv/bin/python")
DEFAULT_TEDS_CANDIDATES: tuple[Path, ...] = (
    Path("/tmp/wmb_teds_metrics.py"),
    Path("/tmp/wmb-src/WebMainBench/webmainbench/metrics/teds_metrics.py"),
)
PROBE_VERSION = "1.0.0"

# Each pair is strictly synthetic (zero dataset content).
SYNTHETIC_CASES: tuple[dict[str, Any], ...] = (
    {
        "case_id": "identical_html",
        "stratum": "baseline",
        "pred": "<table><tr><th>Metric</th><th>Value</th></tr><tr><td>p99</td><td>12ms</td></tr></table>",
        "gt": "<table><tr><th>Metric</th><th>Value</th></tr><tr><td>p99</td><td>12ms</td></tr></table>",
        "expect_upstream_defect": False,
        "defect_kind": "none",
    },
    {
        "case_id": "equal_size_corrupted_cells",
        "stratum": "cell_corruption",
        "pred": "<table><tr><th>Metric</th><th>Value</th></tr><tr><td>Latency</td><td>999ms</td></tr><tr><td>Errors</td><td>88%</td></tr></table>",
        "gt": "<table><tr><th>Metric</th><th>Value</th></tr><tr><td>Throughput</td><td>120rps</td></tr><tr><td>Uptime</td><td>99.9%</td></tr></table>",
        "expect_upstream_defect": True,
        "defect_kind": "string_as_single_apted_node",
    },
    {
        "case_id": "swapped_headers",
        "stratum": "header_binding",
        "pred": "<table><tr><th>Value</th><th>Metric</th></tr><tr><td>10ms</td><td>p50</td></tr><tr><td>40ms</td><td>p99</td></tr></table>",
        "gt": "<table><tr><th>Metric</th><th>Value</th></tr><tr><td>10ms</td><td>p50</td></tr><tr><td>40ms</td><td>p99</td></tr></table>",
        "expect_upstream_defect": True,
        "defect_kind": "string_as_single_apted_node",
    },
    {
        "case_id": "swapped_rows",
        "stratum": "row_order",
        "pred": "<table><tr><th>Key</th><th>Val</th></tr><tr><td>beta</td><td>2</td></tr><tr><td>alpha</td><td>1</td></tr></table>",
        "gt": "<table><tr><th>Key</th><th>Val</th></tr><tr><td>alpha</td><td>1</td></tr><tr><td>beta</td><td>2</td></tr></table>",
        "expect_upstream_defect": True,
        "defect_kind": "string_as_single_apted_node",
    },
    {
        "case_id": "multiple_html_tables_second_corrupted",
        "stratum": "multi_table",
        "pred": (
            "<table><tr><th>T1</th></tr><tr><td>ok</td></tr></table>"
            "<table><tr><th>T2</th></tr><tr><td>WRONG_999</td></tr></table>"
        ),
        "gt": (
            "<table><tr><th>T1</th></tr><tr><td>ok</td></tr></table>"
            "<table><tr><th>T2</th></tr><tr><td>GOLD_123</td></tr></table>"
        ),
        "expect_upstream_defect": True,
        "defect_kind": "first_table_only",
    },
    {
        "case_id": "multiple_html_tables_second_deleted",
        "stratum": "multi_table",
        "pred": "<table><tr><th>T1</th></tr><tr><td>ok</td></tr></table>",
        "gt": (
            "<table><tr><th>T1</th></tr><tr><td>ok</td></tr></table>"
            "<table><tr><th>T2</th></tr><tr><td>GOLD_123</td></tr></table>"
        ),
        "expect_upstream_defect": True,
        "defect_kind": "first_table_only",
    },
    {
        "case_id": "multiple_md_tables_collapsed",
        "stratum": "multi_table",
        "pred": "| A | B |\n|---|---|\n| 1 | 2 |\n\nProse separator.\n\n| C | D |\n|---|---|\n| 3 | 4 |",
        "gt": (
            "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>"
            "<table><tr><th>C</th><th>D</th></tr><tr><td>3</td><td>4</td></tr></table>"
        ),
        "expect_upstream_defect": True,
        "defect_kind": "md_tables_collapsed_and_first_table_only",
    },
    {
        "case_id": "dropped_empty_cells_md_vs_html",
        "stratum": "empty_cells",
        "pred": "| A | B | C |\n|---|---|---|\n| x |  | z |",
        "gt": "<table><tr><th>A</th><th>B</th><th>C</th></tr><tr><td>x</td><td></td><td>z</td></tr></table>",
        "expect_upstream_defect": True,
        "defect_kind": "md_empty_cells_dropped",
    },
    {
        "case_id": "empty_vs_nonempty_cell_levenshtein",
        "stratum": "empty_cells",
        "pred": "<table><tr><th>Note</th></tr><tr><td>very long cell description value</td></tr></table>",
        "gt": "<table><tr><th>Note</th></tr><tr><td></td></tr></table>",
        "expect_upstream_defect": True,
        "defect_kind": "unnormalized_empty_levenshtein",
    },
    {
        "case_id": "single_cell_vs_multi_row",
        "stratum": "shape_mismatch",
        "pred": "<table><tr><td>only</td></tr></table>",
        "gt": (
            "<table><tr><th>H1</th><th>H2</th><th>H3</th></tr>"
            "<tr><td>a</td><td>b</td><td>c</td></tr>"
            "<tr><td>d</td><td>e</td><td>f</td></tr></table>"
        ),
        "expect_upstream_defect": True,
        "defect_kind": "string_as_single_apted_node",
    },
    {
        "case_id": "special_chars_bracket_escape",
        "stratum": "escaping",
        "pred": "<table><tr><th>Expr</th></tr><tr><td>f(a, b): {x}</td></tr></table>",
        "gt": "<table><tr><th>Expr</th></tr><tr><td>g(c, d): {y}</td></tr></table>",
        "expect_upstream_defect": True,
        "defect_kind": "string_as_single_apted_node",
    },
    {
        "case_id": "md_fenced_code_with_pipes",
        "stratum": "code_pipe_leak",
        "pred": "```sh\necho a | grep a\n```\n| Col |\n|---|\n| val |",
        "gt": "<table><tr><th>Col</th></tr><tr><td>val</td></tr></table>",
        "expect_upstream_defect": True,
        "defect_kind": "md_pipes_in_code_ingested",
    },
)


# ------------------------------------------- stdlib mini HTML/MD table helpers


class _MiniTableParser(html.parser.HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.tables: list[dict[str, Any]] = []
        self._stack: list[dict[str, Any]] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag in ("tbody", "thead", "tfoot"):
            return
        if tag in ("table", "tr", "th", "td"):
            node: dict[str, Any] = {"tag": tag, "text": "", "children": []}
            if self._stack:
                self._stack[-1]["children"].append(node)
            elif tag == "table":
                self.tables.append(node)
            self._stack.append(node)

    def handle_endtag(self, tag: str) -> None:
        if tag in ("tbody", "thead", "tfoot"):
            return
        for idx in range(len(self._stack) - 1, -1, -1):
            if self._stack[idx]["tag"] == tag:
                self._stack = self._stack[:idx]
                break

    def handle_data(self, data: str) -> None:
        if self._stack and self._stack[-1]["tag"] in ("th", "td"):
            self._stack[-1]["text"] += data


def _parse_html_tables(html_str: str) -> list[dict[str, Any]]:
    parser = _MiniTableParser()
    parser.feed(html_str)
    for tbl in parser.tables:
        _strip_text(tbl)
    return parser.tables


def _strip_text(node: dict[str, Any]) -> None:
    node["text"] = node["text"].strip()
    for c in node["children"]:
        _strip_text(c)


def _count_nodes(node: dict[str, Any] | None) -> int:
    if node is None:
        return 0
    return 1 + sum(_count_nodes(c) for c in node.get("children", []))


def _upstream_md_to_html(md: str) -> str:
    lines = [line.strip() for line in md.split("\n") if line.strip()]
    table_lines = [line for line in lines if "|" in line]
    if not table_lines:
        return ""
    data_lines = [line for line in table_lines if not re.match(r"^[\s\|\-:]+$", line)]
    parts = ["<table>"]
    for i, line in enumerate(data_lines):
        cells = [cell.strip() for cell in line.split("|") if cell.strip()]
        if cells:
            tag = "th" if i == 0 else "td"
            parts.append(f"<tr>{''.join(f'<{tag}>{c}</{tag}>' for c in cells)}</tr>")
    parts.append("</table>")
    return "".join(parts)


def _to_bracket_notation(node: dict[str, Any]) -> str:
    tag = node["tag"]
    text = node.get("text", "")
    if text:
        safe = text.replace("(", "[").replace(")", "]").replace(",", ";")
        label = f"{tag}:{safe}"
    else:
        label = tag
    if not node.get("children"):
        return label
    children_str = ",".join(_to_bracket_notation(c) for c in node["children"])
    return f"{label}({children_str})"


def _levenshtein(a: str, b: str) -> int:
    if a == b:
        return 0
    if not a:
        return len(b)
    if not b:
        return len(a)
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        curr = [i] + [0] * len(b)
        for j, cb in enumerate(b, 1):
            cost = 0 if ca == cb else 1
            curr[j] = min(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost)
        prev = curr
    return prev[-1]


def _upstream_rename_cost(s1: str, s2: str) -> float:
    tag1, text1 = s1.split(":", 1) if ":" in s1 else (s1, "")
    tag2, text2 = s2.split(":", 1) if ":" in s2 else (s2, "")
    if tag1 != tag2:
        return 1.0
    if text1 == text2:
        return 0.0
    if not text1:
        return float(len(text2))
    if not text2:
        return float(len(text1))
    return _levenshtein(text1, text2) / max(len(text1), len(text2))


def _offline_simulate_case(case: dict[str, Any]) -> dict[str, Any]:
    pred_raw, gt_raw = case["pred"], case["gt"]
    pred_html = pred_raw if "<table" in pred_raw.lower() else _upstream_md_to_html(pred_raw)
    gt_html = gt_raw if "<table" in gt_raw.lower() else _upstream_md_to_html(gt_raw)
    pred_tables = _parse_html_tables(pred_html)
    gt_tables = _parse_html_tables(gt_html)
    pred_t = pred_tables[0] if pred_tables else None
    gt_t = gt_tables[0] if gt_tables else None
    if pred_t is None or gt_t is None:
        return {
            "upstream_score": 1.0 if (pred_t is None and gt_t is None) else 0.0,
            "single_node_str_distance": None,
            "upstream_fallback": False,
            "pred_tables_found": len(pred_tables),
            "gt_tables_found": len(gt_tables),
            "pred_first_table_nodes": _count_nodes(pred_t),
            "gt_first_table_nodes": _count_nodes(gt_t),
            "empty_cell_count_pred": 0,
            "empty_cell_count_gt": 0,
            "unnormalized_empty_bug": False,
            "mode": "offline_simulation",
        }
    b1 = _to_bracket_notation(pred_t)
    b2 = _to_bracket_notation(gt_t)
    single_node_dist = _upstream_rename_cost(b1, b2)
    max_nodes = max(_count_nodes(pred_t), _count_nodes(gt_t))
    upstream_score = max(0.0, min(1.0, 1.0 - (single_node_dist / max_nodes)))

    def count_empty_cells(tbl: dict[str, Any]) -> int:
        total = 0
        for row in tbl["children"]:
            for cell in row["children"]:
                if cell["tag"] in ("td", "th") and not cell["text"]:
                    total += 1
        return total

    empty_pred = count_empty_cells(pred_t)
    empty_gt = count_empty_cells(gt_t)
    unnorm_probe = _upstream_rename_cost("td:", "td:very long cell description value")
    return {
        "upstream_score": round(upstream_score, 6),
        "single_node_str_distance": round(single_node_dist, 6),
        "upstream_fallback": False,
        "pred_tables_found": len(pred_tables),
        "gt_tables_found": len(gt_tables),
        "pred_first_table_nodes": _count_nodes(pred_t),
        "gt_first_table_nodes": _count_nodes(gt_t),
        "empty_cell_count_pred": empty_pred,
        "empty_cell_count_gt": empty_gt,
        "unnormalized_empty_levenshtein_example": unnorm_probe,
        "unnormalized_empty_bug": unnorm_probe > 1.0,
        "mode": "offline_simulation",
    }


# -------------------------------------------- venv live upstream APTED runner

_VENV_PROBE_SCRIPT = r"""
import importlib.util, json, sys, types
from pathlib import Path

payload = json.loads(sys.stdin.read())
cases = payload["cases"]
teds_path = payload.get("teds_path")

import apted
from apted import APTED, Config
from bs4 import BeautifulSoup
from rapidfuzz.distance import Levenshtein

# Minimal shim so upstream teds_metrics.py can load standalone without relative imports.
pkg_name = "_wmb_probe_pkg"
pkg = types.ModuleType(pkg_name)
base_mod = types.ModuleType(pkg_name + ".base")

class MetricResult:
    def __init__(self, metric_name="", score=0.0, details=None, success=True, error=None):
        self.metric_name = metric_name
        self.score = score
        self.details = details or {}
        self.success = success
        self.error = error
    @classmethod
    def create_error_result(cls, name, msg):
        return cls(metric_name=name, score=0.0, details={"error": msg}, success=False, error=msg)

class BaseMetric:
    def __init__(self, name="table_TEDS", config=None):
        self.name = name
        self.config = config or {}
        self._setup()
    def _setup(self):
        pass

base_mod.MetricResult = MetricResult
base_mod.BaseMetric = BaseMetric
sys.modules[pkg_name] = pkg
sys.modules[pkg_name + ".base"] = base_mod

loaded_from = None
if teds_path and Path(teds_path).is_file():
    spec = importlib.util.spec_from_file_location(pkg_name + ".teds_metrics", teds_path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    TEDSMetric = mod.TEDSMetric
    TableConfig = mod.TableConfig
    loaded_from = str(teds_path)
else:
    raise RuntimeError("teds_metrics.py not found")

class ProperTreeConfig(Config):
    def children(self, node):
        return node.get("children", [])
    def delete(self, node):
        return 1
    def insert(self, node):
        return 1
    def rename(self, node1, node2):
        if node1["tag"] != node2["tag"]:
            return 1.0
        t1, t2 = node1.get("text", ""), node2.get("text", "")
        if t1 == t2:
            return 0.0
        max_len = max(len(t1), len(t2))
        return Levenshtein.distance(t1, t2) / max_len if max_len else 0.0

metric = TEDSMetric("table_TEDS")
tcfg = TableConfig()
proper_cfg = ProperTreeConfig()
fake_ok = MetricResult(metric_name="table_edit", score=1.0, success=True)

def count_tables(html_s):
    if not html_s.strip():
        return 0
    return len(BeautifulSoup(html_s, "html.parser").find_all("table"))

def count_empty(tree):
    if not tree:
        return 0
    n = 1 if tree["tag"] in ("td", "th") and not tree.get("text") else 0
    return n + sum(count_empty(c) for c in tree.get("children", []))

def verify_single_node_behavior():
    # Confirm APTED ignores bracket children on plain strings.
    d_str = APTED("table(tr(td:alpha,td:beta))", "table(tr(td:XXXXX,td:YYYYY))", tcfg).compute_edit_distance()
    d_tree = APTED(
        {"tag": "table", "text": "", "children": [{"tag": "tr", "text": "", "children": [
            {"tag": "td", "text": "alpha", "children": []},
            {"tag": "td", "text": "beta", "children": []},
        ]}]},
        {"tag": "table", "text": "", "children": [{"tag": "tr", "text": "", "children": [
            {"tag": "td", "text": "XXXXX", "children": []},
            {"tag": "td", "text": "YYYYY", "children": []},
        ]}]},
        proper_cfg,
    ).compute_edit_distance()
    return {"raw_str_distance": float(d_str), "proper_tree_distance": float(d_tree), "collapsed_to_single_node": float(d_str) < 1.0 and float(d_tree) >= 1.5}

results = {}
for case in cases:
    pred_html = metric._normalize_to_html(case["pred"])
    gt_html = metric._normalize_to_html(case["gt"])
    pred_tree = metric._parse_html_table(pred_html)
    gt_tree = metric._parse_html_table(gt_html)
    res = metric._calculate_score(case["pred"], case["gt"], table_edit_result=fake_ok)
    fallback_used = False
    raw_dist = None
    if pred_tree is not None and gt_tree is not None:
        b1 = metric._to_bracket_notation(pred_tree)
        b2 = metric._to_bracket_notation(gt_tree)
        try:
            raw_dist = float(APTED(b1, b2, tcfg).compute_edit_distance())
        except Exception:
            fallback_used = True
            raw_dist = float(abs(metric._count_nodes(pred_tree) - metric._count_nodes(gt_tree)))
        proper_dist = float(APTED(pred_tree, gt_tree, proper_cfg).compute_edit_distance())
        max_nodes = max(metric._count_nodes(pred_tree), metric._count_nodes(gt_tree))
        proper_score = max(0.0, min(1.0, 1.0 - proper_dist / max_nodes)) if max_nodes else 1.0
    else:
        proper_dist = None
        proper_score = res.score
    results[case["case_id"]] = {
        "upstream_score": round(float(res.score), 6),
        "proper_tree_score": round(float(proper_score), 6),
        "distortion_delta": round(float(res.score) - float(proper_score), 6),
        "single_node_str_distance": round(raw_dist, 6) if raw_dist is not None else None,
        "proper_tree_distance": round(proper_dist, 6) if proper_dist is not None else None,
        "upstream_fallback": fallback_used,
        "pred_tables_found": count_tables(pred_html),
        "gt_tables_found": count_tables(gt_html),
        "pred_first_table_nodes": metric._count_nodes(pred_tree),
        "gt_first_table_nodes": metric._count_nodes(gt_tree),
        "empty_cell_count_pred": count_empty(pred_tree),
        "empty_cell_count_gt": count_empty(gt_tree),
        "unnormalized_empty_levenshtein_example": float(tcfg._levenshtein("", "very long cell description value")),
        "unnormalized_empty_bug": float(tcfg._levenshtein("", "very long cell description value")) > 1.0,
        "mode": "venv_exact_upstream",
    }

print(json.dumps({
    "loaded_from": loaded_from,
    "apted_version": getattr(apted, "__version__", "unknown"),
    "python_version": sys.version.split()[0],
    "single_node_check": verify_single_node_behavior(),
    "results": results,
}))
"""


def _find_teds_metrics(explicit: Path | None) -> Path | None:
    if explicit is not None:
        return explicit if explicit.is_file() else None
    for cand in DEFAULT_TEDS_CANDIDATES:
        if cand.is_file():
            return cand
    return None


def _probe_venv_availability(wmb_python: Path, teds_path: Path | None) -> dict[str, Any]:
    info: dict[str, Any] = {
        "wmb_python": str(wmb_python),
        "wmb_python_exists": wmb_python.is_file(),
        "teds_metrics_path": str(teds_path) if teds_path else None,
        "teds_metrics_exists": bool(teds_path and teds_path.is_file()),
        "imports_available": False,
    }
    if not wmb_python.is_file():
        return info
    try:
        proc = subprocess.run(
            [str(wmb_python), "-c", "import apted, bs4, rapidfuzz; print('ok')"],
            capture_output=True,
            text=True,
            timeout=10,
            env={**os.environ, "PLEB_NO_HOME_CEF": "1"},
        )
        info["imports_available"] = proc.returncode == 0 and proc.stdout.strip() == "ok"
    except (OSError, subprocess.SubprocessError) as exc:
        info["probe_error"] = str(exc)
    return info


def _classify_defect(case: dict[str, Any], metrics: dict[str, Any]) -> tuple[bool, str | None]:
    kind = case["defect_kind"]
    if kind == "none":
        ok = abs(metrics["upstream_score"] - 1.0) < 1e-6
        return (not ok), (None if ok else "identical tables did not score 1.0")
    if kind == "string_as_single_apted_node":
        if "distortion_delta" in metrics and abs(metrics["distortion_delta"]) > 0.05:
            return True, f"upstream_score={metrics['upstream_score']} vs proper_tree={metrics['proper_tree_score']}"
        if metrics.get("single_node_str_distance") is not None and metrics["single_node_str_distance"] <= 1.0:
            return True, f"APTED treated whole table as single string node (dist={metrics['single_node_str_distance']})"
        return False, None
    if kind == "first_table_only":
        if metrics["gt_tables_found"] > 1 and metrics["upstream_score"] >= 0.999:
            return True, f"soup.find('table') ignored table 2..{metrics['gt_tables_found']} (score={metrics['upstream_score']})"
        return False, None
    if kind == "md_tables_collapsed_and_first_table_only":
        if metrics["pred_tables_found"] < metrics["gt_tables_found"]:
            return True, f"_markdown_to_html collapsed {metrics['gt_tables_found']} tables into {metrics['pred_tables_found']}"
        return False, None
    if kind == "md_empty_cells_dropped":
        if metrics["empty_cell_count_pred"] < metrics["empty_cell_count_gt"]:
            return True, f"_markdown_to_html dropped empty cells ({metrics['empty_cell_count_pred']} < {metrics['empty_cell_count_gt']})"
        return False, None
    if kind == "unnormalized_empty_levenshtein":
        if metrics.get("unnormalized_empty_bug"):
            return True, f"TableConfig._levenshtein('', s) returned {metrics['unnormalized_empty_levenshtein_example']} > 1.0"
        return False, None
    if kind == "md_pipes_in_code_ingested":
        if metrics["pred_first_table_nodes"] > metrics["gt_first_table_nodes"]:
            return True, f"fenced code pipes ingested as table rows ({metrics['pred_first_table_nodes']} > {metrics['gt_first_table_nodes']} nodes)"
        return False, None
    return False, None


def run_probe(
    *,
    mode: str = "auto",
    wmb_python: Path = DEFAULT_WMB_PYTHON,
    teds_metrics_path: Path | None = None,
) -> dict[str, Any]:
    teds_path = _find_teds_metrics(teds_metrics_path)
    avail = _probe_venv_availability(wmb_python, teds_path)

    executed_mode = "offline_simulation"
    raw_results: dict[str, dict[str, Any]] = {}
    venv_meta: dict[str, Any] = {}

    if mode in ("auto", "venv") and avail["imports_available"] and avail["teds_metrics_exists"]:
        try:
            proc = subprocess.run(
                [str(wmb_python), "-c", _VENV_PROBE_SCRIPT],
                input=json.dumps({"cases": list(SYNTHETIC_CASES), "teds_path": str(teds_path)}),
                capture_output=True,
                text=True,
                timeout=30,
                env={**os.environ, "PLEB_NO_HOME_CEF": "1"},
            )
            if proc.returncode == 0:
                parsed = json.loads(proc.stdout)
                raw_results = parsed["results"]
                venv_meta = {
                    k: v for k, v in parsed.items() if k != "results"
                }
                executed_mode = "venv_exact_upstream"
            elif mode == "venv":
                raise RuntimeError(f"venv probe failed: {proc.stderr.strip()}")
            else:
                venv_meta["fallback_reason"] = proc.stderr.strip()[:300]
        except (OSError, subprocess.SubprocessError, ValueError, KeyError) as exc:
            if mode == "venv":
                raise
            venv_meta["fallback_reason"] = str(exc)
    elif mode == "venv":
        raise RuntimeError(f"wmb venv or teds_metrics.py unavailable: {avail}")

    if not raw_results:
        for case in SYNTHETIC_CASES:
            raw_results[case["case_id"]] = _offline_simulate_case(case)

    cases_out: list[dict[str, Any]] = []
    defects_observed = 0
    expected_defects = 0
    fallback_count = 0
    for case in SYNTHETIC_CASES:
        cid = case["case_id"]
        m = dict(raw_results[cid])
        observed, reason = _classify_defect(case, m)
        m["defect_observed"] = observed
        m["expect_upstream_defect"] = case["expect_upstream_defect"]
        m["defect_kind"] = case["defect_kind"]
        if case["expect_upstream_defect"]:
            expected_defects += 1
        if observed:
            defects_observed += 1
        if m.get("upstream_fallback"):
            fallback_count += 1
        # Case status reflects whether upstream behaved cleanly on this synthetic pair.
        cases_out.append(
            ec.make_case(
                cid,
                "fail" if observed else "pass",
                metrics=m,
                tier0_vetoes=[],
                failure_reason=reason,
                stratum=case["stratum"],
            )
        )

    cohort_sha = ec.sha256_json(SYNTHETIC_CASES)
    arm = ec.make_arm(
        arm_id="upstream-wmb-teds-probe",
        tool="webmainbench-teds-probe",
        custody_class="local_zero_telemetry",
        binary_sha256=None,
        build_id=None,
        git_rev="external-wmb-996a4fe" if executed_mode == "venv_exact_upstream" else "offline-synthetic",
        features=[executed_mode],
        runtime_config={
            "adapter": "synthetic",
            "mode": executed_mode,
            "environment": avail,
            "venv_details": venv_meta,
            "dataset_files_touched": False,
        },
        cases=cases_out,
        summary_metrics={
            "defects_observed": defects_observed,
            "expected_defects": expected_defects,
            "fallback_count": fallback_count,
            "fallback_rate": fallback_count / len(SYNTHETIC_CASES),
            "executed_mode": executed_mode,
        },
        tier0_checks={v: "inapplicable" for v in ec.TIER0_VETOES},
        confidence_bounds={
            "defect_detection_rate": ec.clopper_pearson_ci(defects_observed, len(SYNTHETIC_CASES)),
        },
    )
    return ec.make_envelope(
        suite="w0c_wmb_teds_probe",
        cohort_id="wmb-teds-synthetic-v1",
        cohort_sha256=cohort_sha,
        split="synthetic",
        scorer_version=PROBE_VERSION,
        tokenizer="none",
        budgets={},
        look_number=0,
        expected_case_ids=[c["case_id"] for c in SYNTHETIC_CASES],
        cohort_status="active",
        arms=[arm],
        metadata={"redacted": True, "dataset_files_touched": False},
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Force pure offline stdlib self-test mode")
    parser.add_argument("--mode", choices=("auto", "venv", "self-test"), default="auto")
    parser.add_argument("--wmb-python", type=Path, default=DEFAULT_WMB_PYTHON)
    parser.add_argument("--teds-metrics", type=Path, default=None)
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args(argv)

    mode = "self-test" if args.self_test else args.mode
    report = run_probe(mode=mode, wmb_python=args.wmb_python, teds_metrics_path=args.teds_metrics)
    ec.assert_valid_envelope(report)
    if args.out is not None:
        ec.write_envelope(args.out, report)
    else:
        print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
