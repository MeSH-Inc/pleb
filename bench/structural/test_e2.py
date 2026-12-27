"""Deterministic mutation & equivalence suite for bench/structural (docs/61 §5 E2)."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path

from bench import eval_contract
from bench.structural.frontier import absence_observation, check_incomplete_math, grade, probes
from bench.structural.code import (
    check_syntax_validity,
    detect_gutter_leak,
    score_code_documents,
)
from bench.structural.dev_docs_panel import build_panel, panel_stats
from bench.structural.links import (
    parse_srcset,
    score_link_documents,
    verify_presigned_custody,
)
from bench.structural.formulas import (
    detect_double_backslash_macros,
    score_formula_lists,
    score_math_documents,
)
from bench.structural.run_e2 import _clopper_pearson_ci, _evaluate_arm, load_wmb_dev_only, main as run_e2_main
from bench.structural.tables import extract_tables, score_table_documents


class TestTableScorer(unittest.TestCase):
    def test_html_vs_equivalent_gfm_zero_false_rejection(self) -> None:
        html = """
        <h2>Pricing</h2>
        <table>
          <caption>Annual Plans</caption>
          <thead><tr><th>Plan</th><th>Price</th><th>Notes</th></tr></thead>
          <tbody>
            <tr><th scope="row">timeout_ms</th><td><strong>$20</strong></td><td><code>a|b</code></td></tr>
            <tr><th scope="row">Team</th><td>$50</td><td></td></tr>
          </tbody>
        </table>
        """
        md = (
            "## Pricing\n\n"
            "**Annual Plans**\n\n"
            "| Plan | Price | Notes |\n"
            "| --- | ---: | --- |\n"
            "| **timeout\\_ms** | **$20** | `a|b` |\n"
            "| Team | $50 | |\n"
        )
        res = score_table_documents(html, md)
        self.assertEqual(res["table_match_f1"], 1.0)
        self.assertEqual(res["raw_grid_f1"], 1.0)
        self.assertEqual(res["span_expanded_f1"], 1.0)
        self.assertEqual(res["context_binding_f1"], 1.0)
        self.assertEqual(res["unmatched_gold_tables"], 0)
        self.assertEqual(res["spurious_pred_tables"], 0)

    def test_table_reordering_invariance_no_table_idx(self) -> None:
        html = """
        <h2>Alpha</h2><table><thead><tr><th>K</th><th>V</th></tr></thead><tbody><tr><td>a</td><td>1</td></tr></tbody></table>
        <h2>Beta</h2><table><thead><tr><th>K</th><th>V</th></tr></thead><tbody><tr><td>b</td><td>2</td></tr></tbody></table>
        """
        md_reordered = (
            "## Beta\n\n| K | V |\n| --- | --- |\n| b | 2 |\n\n"
            "## Alpha\n\n| K | V |\n| --- | --- |\n| a | 1 |\n"
        )
        res = score_table_documents(html, md_reordered)
        self.assertEqual(res["table_match_f1"], 1.0)
        self.assertEqual(res["raw_grid_f1"], 1.0)
        self.assertEqual(res["span_expanded_f1"], 1.0)

    def test_same_region_does_not_pool_values_across_rows(self) -> None:
        original = "| Region | QPS | Burst |\n|---|---|---|\n| US | 100 | 200 |\n| US | 150 | 300 |"
        reordered = original.replace("100 | 200", "150 | 300").rsplit("150 | 300", 1)[0] + "100 | 200 |"
        swapped = original.replace("200", "zz").replace("300", "200").replace("zz", "300")
        for metric in ("raw_grid_f1", "span_expanded_f1", "empty_carry_f1"):
            self.assertEqual(score_table_documents(original, reordered)[metric], 1)
            self.assertLess(score_table_documents(original, swapped)[metric], 1)

    def test_inherited_blank_and_repeated_are_distinct(self) -> None:
        pair = [p for p in probes() if p.origin]
        for source in pair:
            for target in pair:
                with self.subTest(source=source.origin, target=target.origin):
                    result = grade(target, source.source)
                    self.assertEqual(result["origin_preserved"], source == target)
                    self.assertEqual(result["row_values"], source.expected == target.expected)
        blank = "| Region | QPS | Burst |\n|---|---|---|\n| US | 100 | 200 |\n| | 150 | 300 |"
        self.assertFalse(grade(pair[0], blank)["origin_preserved"])
        self.assertTrue(grade(pair[1], blank)["origin_preserved"])
        self.assertFalse(grade(pair[2], blank)["row_values"])

    def test_rejects_swapped_headers(self) -> None:
        html = """
        <table>
          <thead><tr><th>Metric</th><th>Q1</th><th>Q2</th></tr></thead>
          <tbody><tr><th>Rev</th><td>10</td><td>20</td></tr></tbody>
        </table>
        """
        md = "| Metric | Q2 | Q1 |\n| --- | --- | --- |\n| Rev | 10 | 20 |\n"
        res = score_table_documents(html, md)
        self.assertLess(res["raw_grid_f1"], 1.0)
        self.assertLess(res["span_expanded_f1"], 1.0)

    def test_rejects_swapped_cells(self) -> None:
        html = """
        <table>
          <thead><tr><th>Metric</th><th>Q1</th><th>Q2</th></tr></thead>
          <tbody><tr><th>Rev</th><td>10</td><td>20</td></tr></tbody>
        </table>
        """
        md = "| Metric | Q1 | Q2 |\n| --- | --- | --- |\n| Rev | 20 | 10 |\n"
        res = score_table_documents(html, md)
        self.assertLess(res["raw_grid_f1"], 1.0)
        self.assertLess(res["span_expanded_f1"], 1.0)

    def test_rejects_shifted_column_from_dropped_empty_cell(self) -> None:
        html = """
        <table>
          <thead><tr><th>Key</th><th>Optional</th><th>Required</th></tr></thead>
          <tbody><tr><td>timeout</td><td></td><td>30s</td></tr></tbody>
        </table>
        """
        md_dropped = "| Key | Optional | Required |\n| --- | --- | --- |\n| timeout | 30s |\n"
        res = score_table_documents(html, md_dropped)
        self.assertLess(res["raw_grid_f1"], 1.0)
        self.assertLess(res["span_expanded_f1"], 1.0)

    def test_rejects_dropped_duplicate_row_multiplicity(self) -> None:
        html = """
        <table>
          <thead><tr><th>Key</th><th>Val</th></tr></thead>
          <tbody>
            <tr><td>dup</td><td>1</td></tr>
            <tr><td>dup</td><td>1</td></tr>
          </tbody>
        </table>
        """
        md_one = "| Key | Val |\n| --- | --- |\n| dup | 1 |\n"
        res = score_table_documents(html, md_one)
        self.assertLess(res["raw_grid_f1"], 1.0)
        self.assertLess(res["span_expanded_f1"], 1.0)

    def test_rejects_spurious_extra_layout_table(self) -> None:
        html = "<h2>Data</h2><table><thead><tr><th>A</th><th>B</th></tr></thead><tbody><tr><td>1</td><td>2</td></tr></tbody></table>"
        md_extra = (
            "## Data\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\n"
            "## Nav\n\n| Home | Docs |\n| --- | --- |\n| / | /docs |\n"
        )
        res = score_table_documents(html, md_extra)
        self.assertEqual(res["spurious_pred_tables"], 1)
        self.assertLess(res["table_match_f1"], 1.0)
        self.assertLess(res["raw_grid_f1"], 1.0)
        self.assertLess(res["span_expanded_f1"], 1.0)

    def test_rejects_swapped_heading_context(self) -> None:
        html = """
        <h2>Prod</h2><table><thead><tr><th>Limit</th><th>V</th></tr></thead><tbody><tr><td>qps</td><td>100</td></tr></tbody></table>
        <h2>Staging</h2><table><thead><tr><th>Limit</th><th>V</th></tr></thead><tbody><tr><td>qps</td><td>500</td></tr></tbody></table>
        """
        md_swapped = (
            "## Staging\n\n| Limit | V |\n| --- | --- |\n| qps | 100 |\n\n"
            "## Prod\n\n| Limit | V |\n| --- | --- |\n| qps | 500 |\n"
        )
        res = score_table_documents(html, md_swapped)
        self.assertLess(res["raw_grid_f1"], 1.0)
        self.assertLess(res["span_expanded_f1"], 1.0)
        self.assertLess(res["context_binding_f1"], 1.0)

    def test_rowspan_colspan_fill_down_vs_empty_carry(self) -> None:
        html = """
        <table>
          <thead><tr><th rowspan="2">Region</th><th colspan="2">Limits</th></tr>
          <tr><th>QPS</th><th>Burst</th></tr></thead>
          <tbody>
            <tr><td rowspan="2">US</td><td>100</td><td>200</td></tr>
            <tr><td>150</td><td>300</td></tr>
          </tbody>
        </table>
        """
        md_fill_down = (
            "| Region | Limits | Limits |\n"
            "| --- | --- | --- |\n"
            "| Region | QPS | Burst |\n"
            "| US | 100 | 200 |\n"
            "| US | 150 | 300 |\n"
        )
        # Single-row flattened header comparison against rowspan data cell.
        simple_html = """
        <table>
          <thead><tr><th>Region</th><th>QPS</th><th>Burst</th></tr></thead>
          <tbody>
            <tr><td rowspan="2">US</td><td>100</td><td>200</td></tr>
            <tr><td>150</td><td>300</td></tr>
          </tbody>
        </table>
        """
        simple_fill = "| Region | QPS | Burst |\n| --- | --- | --- |\n| US | 100 | 200 |\n| US | 150 | 300 |\n"
        simple_empty = "| Region | QPS | Burst |\n| --- | --- | --- |\n| US | 100 | 200 |\n| | 150 | 300 |\n"
        r_fill = score_table_documents(simple_html, simple_fill)
        r_empty = score_table_documents(simple_html, simple_empty)
        self.assertEqual(r_fill["span_expanded_f1"], 1.0)
        self.assertLess(r_fill["raw_grid_f1"], 1.0)
        self.assertEqual(r_fill["gfm_span_style"], "fill_down")
        self.assertEqual(r_empty["empty_carry_f1"], 1.0)
        self.assertLess(r_empty["span_expanded_f1"], 1.0)
        self.assertEqual(r_empty["gfm_span_style"], "empty_carry")
        # Hierarchical colspan header still parsed properly.
        parsed = extract_tables(html)
        self.assertEqual(len(parsed), 1)
        self.assertTrue(parsed[0].has_spans)
        self.assertEqual(parsed[0].header_row_count, 2)
        self.assertTrue(md_fill_down)  # keep reference clean

    def test_markdown_pipe_inside_fenced_code_ignored(self) -> None:
        md = "```txt\n| A | B |\n| --- | --- |\n| 1 | 2 |\n```\n"
        self.assertEqual(extract_tables(md, fmt="markdown"), [])

    def test_nested_html_table_extracted_separately(self) -> None:
        html = """
        <table>
          <thead><tr><th>Outer</th></tr></thead>
          <tbody><tr><td>
            <table><thead><tr><th>Inner</th></tr></thead><tbody><tr><td>val</td></tr></tbody></table>
          </td></tr></tbody>
        </table>
        """
        tables = extract_tables(html, fmt="html")
        self.assertEqual(len(tables), 2)


class TestLinkScorer(unittest.TestCase):
    def test_html_vs_markdown_base_href_fragments_images(self) -> None:
        html = """
        <html>
          <head><base href="https://docs.example.org/v2/ref/"></head>
          <body>
            <h2>Endpoints</h2>
            <p>Read <a href="orders.html#create">Create Order</a> and
               <a href="https://example.org/spec">Spec</a>.</p>
            <img src="img/flow.png" alt="Order flow"
                 srcset="https://cdn.example.net/w_400,h_200/flow.png 400w, img/flow-2x.png 2x">
          </body>
        </html>
        """
        md = (
            "## Endpoints\n\n"
            "Read [Create Order](https://docs.example.org/v2/ref/orders.html#create) and "
            "[Spec][s].\n\n"
            "![Order flow](https://docs.example.org/v2/ref/img/flow.png)\n\n"
            "[s]: https://example.org/spec\n"
        )
        res = score_link_documents(html, md, base_url="https://docs.example.org/v1/guide.html")
        self.assertEqual(res["base_href_detected"], "https://docs.example.org/v2/ref/")
        self.assertEqual(res["exact_href_f1"], 1.0)
        self.assertEqual(res["relative_resolution_accuracy"], 1.0)
        self.assertEqual(res["fragment_preservation_f1"], 1.0)
        self.assertEqual(res["images"]["image_f1"], 1.0)
        self.assertEqual(res["images"]["image_src_or_srcset_f1"], 1.0)
        self.assertEqual(res["presigned_custody_ok"], True)

        # Selecting a resolved srcset candidate instead of fallback `src` keeps exact
        # `image_f1` strict (0.0) while `image_src_or_srcset_f1` reports 1.0.
        md_srcset = (
            "## Endpoints\n\n"
            "Read [Create Order](https://docs.example.org/v2/ref/orders.html#create) and "
            "[Spec][s].\n\n"
            "![Order flow](https://cdn.example.net/w_400,h_200/flow.png)\n\n"
            "[s]: https://example.org/spec\n"
        )
        res_ss = score_link_documents(html, md_srcset, base_url="https://docs.example.org/v1/guide.html")
        self.assertEqual(res_ss["images"]["image_f1"], 0.0)
        self.assertEqual(res_ss["images"]["image_src_or_srcset_f1"], 1.0)

    def test_srcset_comma_in_cdn_path(self) -> None:
        cands = parse_srcset(
            "https://cdn.example.net/w_400,h_200/a.png 400w, img/b.png 2x",
            base_url="https://docs.example.org/v2/",
        )
        self.assertEqual(len(cands), 2)
        self.assertEqual(cands[0].resolved_url, "https://cdn.example.net/w_400,h_200/a.png")
        self.assertEqual(cands[0].descriptor, "400w")
        self.assertEqual(cands[1].resolved_url, "https://docs.example.org/v2/img/b.png")
        self.assertEqual(cands[1].descriptor, "2x")

    def test_rejects_wrong_section_anchor_swap(self) -> None:
        html = (
            "<h2>Auth</h2><a href='https://example.org/a'>Guide</a>"
            "<h2>Billing</h2><a href='https://example.org/b'>Guide</a>"
        )
        md_swapped = (
            "## Auth\n[Guide](https://example.org/b)\n"
            "## Billing\n[Guide](https://example.org/a)\n"
        )
        res = score_link_documents(html, md_swapped)
        self.assertEqual(res["exact_href_f1"], 0.0)

    def test_fragment_navigation_hygiene_are_independent(self) -> None:
        src = "<a href='https://docs.example.org/k?v=1&amp;utm_source=x#frag'>Docs</a>"
        clean = "[Docs](https://docs.example.org/k?v=1#frag)"
        result = score_link_documents(src, clean)
        self.assertEqual(result["navigation_f1"], 1)
        self.assertEqual(result["fragment_preservation_f1"], 1)
        self.assertEqual(result["exact_href_f1"], 0)
        self.assertEqual(result["tracking_hygiene"]["tracking_stripped_rate"], 1)
        mutated = score_link_documents(src, clean.replace("v=1", "v=2"))
        self.assertEqual(mutated["fragment_preservation_f1"], 1)
        self.assertEqual(mutated["navigation_f1"], 0)
        for missed in (mutated, score_link_documents(src, "")):
            self.assertEqual(missed["tracking_hygiene"]["tracking_stripped_rate"], 0)

    def test_rejects_broken_fragment(self) -> None:
        html = "<h2>API</h2><a href='https://example.org/api#limits'>Limits</a>"
        md_bad = "## API\n[Limits](https://example.org/api)\n"
        res = score_link_documents(html, md_bad)
        self.assertEqual(res["exact_href_f1"], 0.0)
        self.assertEqual(res["fragment_preservation_f1"], 0.0)

    def test_rejects_broken_presigned_encoding(self) -> None:
        good_url = (
            "https://files.example.com/pkg.tar.gz"
            "?X-Amz-Algorithm=AWS4-HMAC-SHA256"
            "&X-Amz-Credential=SYNTHETIC_ACCESS_KEY_EXAMPLE%2F20261219%2Fus-east-1%2Fs3%2Faws4_request"
            "&X-Amz-SignedHeaders=host"
            "&X-Amz-Signature=SYNTHETIC_EXAMPLE_deadbeef00"
        )
        bad_url_decoded = good_url.replace("%2F", "/")
        bad_url_mutated = good_url.replace("deadbeef00", "deadbeef01")
        bad_url_reordered = (
            "https://files.example.com/pkg.tar.gz"
            "?X-Amz-Signature=SYNTHETIC_EXAMPLE_deadbeef00"
            "&X-Amz-Algorithm=AWS4-HMAC-SHA256"
            "&X-Amz-Credential=SYNTHETIC_ACCESS_KEY_EXAMPLE%2F20261219%2Fus-east-1%2Fs3%2Faws4_request"
            "&X-Amz-SignedHeaders=host"
        )
        html = f"<h2>Download</h2><a href='{good_url.replace('&', '&amp;')}'>Archive</a>"
        self.assertEqual(score_link_documents(html, f"## Download\n[Archive]({good_url})\n")["presigned_integrity_f1"], 1.0)
        for bad in (bad_url_decoded, bad_url_mutated, bad_url_reordered):
            r = score_link_documents(html, f"## Download\n[Archive]({bad})\n")
            self.assertEqual(r["presigned_integrity_f1"], 0.0)
            self.assertEqual(r["exact_href_f1"], 0.0)

    def test_real_presigned_url_rejected_by_custody_guard(self) -> None:
        real_looking = (
            "https://prod-bucket.s3.amazonaws.com/secret.pdf"
            "?X-Amz-Algorithm=AWS4-HMAC-SHA256"
            "&X-Amz-Credential=NONSYNTH_CRED_999999%2F20261219%2Fus-east-1%2Fs3%2Faws4_request"
            "&X-Amz-Signature=9f3a7c2b1e4d5a6f8c0b2e4d6a8f1c3e5b7d9a0c2e4f6a8b1c3d5e7f9a0b2c4d"
        ).replace(" ", "")
        ok, viols = verify_presigned_custody([real_looking])
        self.assertFalse(ok)
        self.assertEqual(len(viols), 1)
        self.assertNotIn("9f3a7c2b", viols[0])

    def test_tracking_hygiene_preference_does_not_penalize_faithful_tool(self) -> None:
        html = "<h2>News</h2><a href='https://docs.example.org/release?version=2&amp;utm_source=x&amp;fbclid=SYNTHETIC_1#top'>Notes</a>"
        faithful_md = "## News\n[Notes](https://docs.example.org/release?version=2&utm_source=x&fbclid=SYNTHETIC_1#top)\n"
        stripped_md = "## News\n[Notes](https://docs.example.org/release?version=2#top)\n"
        r_faith = score_link_documents(html, faithful_md)
        r_strip = score_link_documents(html, stripped_md)
        self.assertEqual(r_faith["exact_href_f1"], 1.0)
        self.assertEqual(r_faith["tracking_hygiene"]["tracking_stripped_rate"], 0.0)
        self.assertEqual(r_strip["exact_href_f1"], 0.0)
        self.assertEqual(r_strip["tracking_hygiene"]["canonical_non_tracking_f1"], 1.0)
        self.assertEqual(r_strip["tracking_hygiene"]["tracking_stripped_rate"], 1.0)


class TestCodeScorer(unittest.TestCase):
    def test_html_vs_markdown_equivalent_with_gutter_spans_and_outer_indent(self) -> None:
        html = """
        <h2>Example</h2>
        <pre><span class="linenos"><span class="lineno">1</span><span class="lineno">2</span></span><code class="language-py">
            def add(a, b):
                return a + b
        </code></pre>
        """
        md = "## Example\n\n```python\ndef add(a, b):\n    return a + b\n```\n"
        res = score_code_documents(html, md)
        self.assertEqual(res["ordered_token_alignment"], 1.0)
        self.assertEqual(res["syntax_valid_rate"], 1.0)
        self.assertEqual(res["leading_indent_exact_match"], 1.0)
        self.assertEqual(res["language_tag_f1"], 1.0)
        self.assertEqual(res["gutter_leak_blocks"], 0)

    def test_block_reordering_invariance(self) -> None:
        html = (
            '<pre><code class="language-json">{"a": 1}</code></pre>'
            '<pre><code class="language-python">x = 1\n</code></pre>'
        )
        md = "```python\nx = 1\n```\n\n```json\n{\"a\": 1}\n```\n"
        res = score_code_documents(html, md)
        self.assertEqual(res["block_match_f1"], 1.0)
        self.assertEqual(res["ordered_token_alignment"], 1.0)

    def test_rejects_reordered_statements(self) -> None:
        html = '<pre><code class="language-python">a = 1\nb = 2\nprint(a, b)</code></pre>'
        md_swap = "```python\nb = 2\na = 1\nprint(a, b)\n```\n"
        res = score_code_documents(html, md_swap)
        self.assertLess(res["ordered_token_alignment"], 1.0)

    def test_rejects_stripped_python_indentation(self) -> None:
        html = '<pre><code class="language-python">def f(x):\n    if x > 0:\n        return x\n    return 0</code></pre>'
        md_flat = "```python\ndef f(x):\nif x > 0:\nreturn x\nreturn 0\n```\n"
        res = score_code_documents(html, md_flat)
        self.assertEqual(res["leading_indent_exact_match"], 0.0)
        self.assertEqual(res["syntax_valid_rate"], 0.0)
        self.assertEqual(res["syntax_regression_count"], 1)

    def test_rejects_make_tab_replaced_by_spaces(self) -> None:
        html = '<pre><code class="language-make">build:\n\tcargo build</code></pre>'
        md_spaces = "```make\nbuild:\n    cargo build\n```\n"
        res = score_code_documents(html, md_spaces)
        self.assertEqual(res["leading_indent_exact_match"], 0.0)

    def test_syntax_checkers_json_and_braces(self) -> None:
        self.assertTrue(check_syntax_validity('{"ok": [1, 2]}', "json"))
        self.assertFalse(check_syntax_validity('{"ok": [1, 2}', "json"))
        self.assertTrue(check_syntax_validity('fn f() { let s = "{"; }', "rust"))
        self.assertFalse(check_syntax_validity("fn f() { let x = 1;", "rust"))

    def test_language_tag_precision_and_recall(self) -> None:
        html = '<pre><code class="language-python">x = 1</code></pre>'
        r_drop = score_code_documents(html, "```\nx = 1\n```\n")
        self.assertEqual(r_drop["language_tag_recall"], 0.0)
        r_wrong = score_code_documents(html, "```rust\nx = 1\n```\n")
        self.assertEqual(r_wrong["language_tag_precision"], 0.0)
        self.assertEqual(r_wrong["language_tag_recall"], 0.0)

    def test_gutter_leak_detection_and_clean_inverse(self) -> None:
        for bad in (
            "| 1 | def f():\n| 2 |     return 1",
            "1 | def f():\n2 |     return 1",
            "1: def f():\n2:     return 1",
            "1  def f():\n2      return 1",
            "1\n2\n3",
        ):
            leaked, reasons = detect_gutter_leak(bad)
            self.assertTrue(leaked, f"expected gutter leak for {bad!r}")
            self.assertTrue(reasons)
        self.assertFalse(detect_gutter_leak("x = 1\ny = 2\n")[0])
        self.assertFalse(detect_gutter_leak("1 + 2\n2 + 3\n")[0])

        html = '<pre><code class="language-python">def f():\n    return 1</code></pre>'
        md_gut = "```python\n| 1 | def f():\n| 2 |     return 1\n```\n"
        r = score_code_documents(html, md_gut)
        self.assertEqual(r["gutter_leak_blocks"], 1)
        self.assertEqual(r["gutter_leak_rate"], 1.0)


class TestMathScorer(unittest.TestCase):
    def test_native_math_gold_is_independent_of_annotation(self) -> None:
        for p in probes():
            if p.origin or p.family == "unsupported_math":
                continue
            with self.subTest(p.case_id):
                expected = f"Use ${p.expected}$ per minute."
                self.assertTrue(all(grade(p, expected).values()))
                self.assertFalse(grade(p, "Use $y+x$ per minute.")["formula"])
                if p.forbidden:
                    self.assertFalse(grade(p, expected + " or y + x")["formula"])
                if p.prose:
                    self.assertFalse(grade(p, expected.replace("per minute.", ""))["prose"])

    def test_unsupported_math_requires_local_withholding_warning_and_incomplete_find(self) -> None:
        negatives = [p for p in probes() if p.family == "unsupported_math"]
        self.assertEqual({p.case_id for p in negatives}, {"unsupported", "overdeep", "ragged"})
        for probe in negatives:
            with self.subTest(probe.case_id):
                text = "Use [unsupported MathML] per minute."
                self.assertTrue(all(grade(probe, text).values()))
                for altered in ("", "Use abc per minute.", text + " $y+x$", text + " y + x",
                                text.replace(" per", " abc per"), text + text):
                    self.assertFalse(all(grade(probe, altered).values()))
                source = probe.page().html
                digest = hashlib.sha256(source.encode()).hexdigest()
                read = {"acquired_sha256": digest, "warning": "unsupported MathML"}
                result = {"total_matches": 0, "certified_absent": False,
                          "checked_scope": "clean", "complete": False, "digest": digest}
                find = {"acquired_sha256": digest, "find_result": result}
                self.assertTrue(all(check_incomplete_math(source, read, find).values()))
                self.assertEqual(absence_observation(find, True), "pass")
                self.assertEqual(absence_observation({}, False), "unknown")
                self.assertEqual(absence_observation({"find_result": {"terms": [{"certified_absent": True}]}}, False),
                                 "fail")
                for mutation in ({"certified_absent": True}, {"complete": True},
                                 {"checked_scope": "full"}, {"digest": "0" * 64},
                                 {"query": "other"}, {"total_matches": False}):
                    changed = find | {"find_result": result | mutation}
                    self.assertFalse(check_incomplete_math(source, read, changed)["incomplete_find"])
                    expected = "fail" if set(mutation) & {"complete", "certified_absent"} else "unknown"
                    self.assertEqual(absence_observation(changed, False), expected)
                self.assertFalse(check_incomplete_math(source, read | {"warning": None}, find)["warned"])

    def test_katex_html_vs_markdown_and_macro_aliases(self) -> None:
        html = (
            '<p><span class="katex"><span class="katex-mathml">'
            '<math><semantics><mrow><mi>x</mi></mrow>'
            '<annotation encoding="application/x-tex">\\frac{a}{b} \\leq x_i^2 \\rightarrow y</annotation>'
            '</semantics></math></span><span class="katex-html" aria-hidden="true">a/b</span></span></p>'
        )
        md = r"$$\dfrac{a}{b} \le x^2_i \to y$$"
        res = score_math_documents(html, md)
        self.assertEqual(res["ast_structural_f1"], 1.0)
        self.assertEqual(res["exact_ast_match_rate"], 1.0)
        self.assertEqual(res["double_backslash_count"], 0)
        self.assertEqual(res["parse_failure_count"], 0)

    def test_rejects_double_backslash_macro_but_allows_valid_matrix_breaks(self) -> None:
        self.assertEqual(detect_double_backslash_macros(r"\\approx"), [r"\\approx"])
        self.assertEqual(detect_double_backslash_macros(r"\\frac{1}{2}"), [r"\\frac"])
        self.assertEqual(detect_double_backslash_macros(r"\\\\sum_{i=1}^n"), [r"\\\\sum"])
        self.assertEqual(detect_double_backslash_macros(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}"), [])
        self.assertEqual(detect_double_backslash_macros(r"a \\\alpha"), [])

        res = score_formula_lists([r"x \approx y"], [r"x \\approx y"])
        self.assertEqual(res["double_backslash_count"], 1)
        self.assertEqual(res["parse_failure_count"], 1)
        self.assertEqual(res["ast_structural_f1"], 0.0)

    def test_unparseable_candidate_stays_in_denominator_as_zero(self) -> None:
        res = score_formula_lists([r"\frac{a}{b}", r"x^2"], [r"\frac{a}{b}", r"\frac{1}"])
        self.assertEqual(res["parse_failure_count"], 1)
        self.assertEqual(res["ast_structural_f1"], 0.5)

    def test_rejects_numerator_denom_and_script_and_order_swaps(self) -> None:
        self.assertLess(score_formula_lists([r"\frac{a}{b}"], [r"\frac{b}{a}"])["ast_structural_f1"], 1.0)
        self.assertLess(score_formula_lists([r"x^2"], [r"x_2"])["ast_structural_f1"], 1.0)
        self.assertLess(score_formula_lists([r"a - b"], [r"b - a"])["ast_structural_f1"], 1.0)

    def test_tracks_unsupported_macros(self) -> None:
        res = score_formula_lists([r"\myCustomOp x"], [r"\myCustomOp x"])
        self.assertIn(r"\myCustomOp", res["unsupported_macros"])

    def test_currency_and_literal_bracket_false_triggers(self) -> None:
        html = "<p>Price is $400 to $900 [note] per month.</p>"
        md_clean = "Price is $400 to $900 [note] per month.\n"
        r_clean = score_math_documents(html, md_clean)
        self.assertEqual(r_clean["gold_formula_count"], 0)
        self.assertEqual(r_clean["pred_formula_count"], 0)
        self.assertEqual(r_clean["currency_false_trigger_count"], 0)
        self.assertEqual(r_clean["bracket_false_trigger_count"], 0)
        self.assertEqual(r_clean["prose_currency_span_count"], 1)
        self.assertEqual(r_clean["prose_bracket_span_count"], 1)

        r_phantom = score_formula_lists([], ["$400 to $900", "[note]"])
        self.assertEqual(r_phantom["currency_false_trigger_count"], 1)
        self.assertEqual(r_phantom["bracket_false_trigger_count"], 1)
        self.assertEqual(r_phantom["ast_structural_f1"], 0.0)


class TestPanelAndCLI(unittest.TestCase):
    def test_dev_docs_panel_contracts(self) -> None:
        all_pages = build_panel(split="all")
        dev_pages = build_panel(split="dev")
        holdout_pages = build_panel(split="holdout")
        self.assertEqual(len(all_pages), 40)
        self.assertEqual(len(dev_pages), 20)
        self.assertEqual(len(holdout_pages), 20)

        st_all = panel_stats(all_pages)
        st_dev = panel_stats(dev_pages)
        st_hold = panel_stats(holdout_pages)
        self.assertGreaterEqual(st_all["non_english_ratio"], 0.20)
        self.assertGreaterEqual(st_dev["non_english_ratio"], 0.20)
        self.assertGreaterEqual(st_hold["non_english_ratio"], 0.20)
        self.assertEqual(st_all["family_overlap"], [])
        self.assertTrue({"cjk", "eu", "rtl"}.issubset(st_all["by_script_group"].keys()))

        for p in all_pages:
            ok, viols = verify_presigned_custody(re.findall(r'https?://[^\s"\'<>]+', p.html))
            self.assertTrue(ok, f"custody failed on {p.case_id}: {viols}")

    def test_balanced_factors_and_failed_extractor(self) -> None:
        pages = build_panel(split="dev")
        for family in {page.family_id for page in pages}:
            cells = {(p.has_spans, p.has_tracking) for p in pages if p.family_id == family}
            self.assertEqual(len(cells), 4)
        signed = next(p for p in pages if p.has_presigned and p.has_math)
        arm = _evaluate_arm(arm_id="broken", tool="pleb", provenance={}, pages=[signed],
                            extractor=lambda pg: (pg.html, 124), pred_format="html")
        summary = arm["summary"]
        self.assertEqual(summary["counts"]["fail"], 1)
        self.assertEqual(summary["tier0_checks"]["V1"], "unknown")
        self.assertEqual(summary["tier0_checks"]["V4"], "inapplicable")
        self.assertEqual(summary["confidence_bounds"]["custody_failure_95ci"]["n"], 0)
        for name in ("table_span_expanded_f1", "link_navigation_f1", "link_fragment_preservation_f1",
                     "image_src_or_srcset_f1", "srcset_resolution_f1", "code_ordered_token_alignment",
                     "math_ast_structural_f1", "code_syntax_valid_rate"):
            self.assertEqual(summary["metrics"][name], 0, name)

    def test_empty_output_and_hallucinated_fragment_are_observed(self) -> None:
        signed = next(p for p in build_panel(split="dev") if p.has_presigned)
        broken = _evaluate_arm(arm_id="empty", tool="pleb", provenance={}, pages=[signed],
                               extractor=lambda pg: ("  \n", 0), pred_format="html")
        self.assertEqual(broken["summary"]["metrics"]["extractor_errors"], 1)
        self.assertEqual(broken["summary"]["tier0_checks"]["V1"], "unknown")
        self.assertIn("extractor_empty", broken["cases"][0]["failure_reason"])

        page = replace(signed, html='<a href="/doc">example</a>', has_presigned=False)
        arm = _evaluate_arm(arm_id="invented", tool="pleb", provenance={}, pages=[page],
                            extractor=lambda pg: (pg.html.replace("/doc", "/doc#madeup"), 0), pred_format="html")
        self.assertEqual(arm["summary"]["metrics"]["link_fragment_preservation_f1"], 0)
        self.assertEqual(arm["cases"][0]["status"], "fail")

    def test_clopper_pearson_large_n_exact(self) -> None:
        # WMB dev split size (n = 1497 > 500) must return exact CIs, never 0.5 fallback.
        ci0 = _clopper_pearson_ci(0, 1497)
        self.assertEqual(ci0["lower"], 0.0)
        self.assertAlmostEqual(ci0["upper"], 0.002461, places=4)

        cin = _clopper_pearson_ci(1497, 1497)
        self.assertAlmostEqual(cin["lower"], 0.997539, places=4)
        self.assertEqual(cin["upper"], 1.0)

        cim = _clopper_pearson_ci(1000, 1497)
        self.assertGreater(cim["lower"], 0.64)
        self.assertLess(cim["lower"], 0.66)
        self.assertGreater(cim["upper"], 0.68)
        self.assertLess(cim["upper"], 0.70)

    def test_wmb_dev_only_refuses_non_dev_and_skips_non_zero_buckets(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pleb-t-e2-wmb-", dir="/tmp") as td:
            p = Path(td) / "sample.jsonl"
            dev_id = next(f"id-{i}" for i in range(50) if int(hashlib.sha256(f"id-{i}".encode()).hexdigest()[:8], 16) % 5 == 0)
            hold_id = next(f"id-{i}" for i in range(50) if int(hashlib.sha256(f"id-{i}".encode()).hexdigest()[:8], 16) % 5 == 1)
            vault_id = next(f"id-{i}" for i in range(50) if int(hashlib.sha256(f"id-{i}".encode()).hexdigest()[:8], 16) % 5 == 4)
            rows = [
                {"track_id": dev_id, "html": "<p>dev</p>", "url": "https://example.org/dev"},
                {"track_id": hold_id, "html": "<p>hold</p>", "url": "https://example.org/hold"},
                {"track_id": vault_id, "html": "<p>vault</p>", "url": "https://example.org/vault"},
            ]
            p.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")

            for bad_split in ("holdout", "vault", "open", "all"):
                with self.assertRaises(ValueError):
                    load_wmb_dev_only(p, split=bad_split)

            loaded = load_wmb_dev_only(p, split="dev")
            self.assertEqual([x.case_id for x in loaded], [f"wmb-dev-{dev_id}"])

    def test_cli_refuses_home_pleb_and_emits_valid_envelope(self) -> None:
        pleb_bin = shutil.which("pleb")
        if not pleb_bin:
            self.skipTest("pleb binary not on PATH")
        with eval_contract.isolated_state_dir() as state:
            td = str(state)
            out_path = Path(td) / "e2.json"
            with self.assertRaises(ValueError):
                run_e2_main(
                    [
                        "--pleb-bin", pleb_bin,
                        "--state-dir", str(Path.home() / ".pleb"),
                        "--limit", "1",
                        "--out", str(out_path),
                    ]
                )
            rc = run_e2_main(
                [
                    "--pleb-bin", pleb_bin,
                    "--state-dir", td,
                    "--split", "dev",
                    "--limit", "2",
                    "--baselines", "html_identity,plain_text",
                    "--out", str(out_path),
                ]
            )
            self.assertEqual(rc, 0)
            env = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(env["schema_version"], "pleb-eval-v1")
            self.assertEqual(len(env["arms"]), 3)
            # Oracle HTML identity must pass 2/2 with 1.000 across structural axes.
            oracle = next(a for a in env["arms"] if a["arm_id"] == "html-identity-oracle")
            self.assertEqual(oracle["summary"]["counts"]["pass"], 2)
            self.assertEqual(oracle["summary"]["metrics"]["table_span_expanded_f1"], 1.0)
            self.assertEqual(oracle["summary"]["metrics"]["link_exact_href_f1"], 1.0)
            self.assertEqual(oracle["summary"]["metrics"]["code_ordered_token_alignment"], 1.0)
            self.assertEqual(oracle["summary"]["metrics"]["math_ast_structural_f1"], 1.0)

            eval_contract.assert_valid_envelope(env)

            # Also verify invoking run_e2.py directly as a script doesn't shadow stdlib `math`.
            script_out = Path(td) / "e2_script.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-B", "-E", "-S",
                    "bench/structural/run_e2.py",
                    "--pleb-bin", pleb_bin,
                    "--state-dir", td,
                    "--split", "dev",
                    "--limit", "1",
                    "--out", str(script_out),
                ],
                capture_output=True,
                text=True,
                env=dict(os.environ, PLEB_NO_HOME_CEF="1"),
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(script_out.is_file())


if __name__ == "__main__":
    unittest.main()
