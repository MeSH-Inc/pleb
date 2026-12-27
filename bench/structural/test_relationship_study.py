"""Independent positive and mutation controls for W7's row reader."""
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

from bench import eval_contract as ec
from bench.structural import relationship_budgets as budget, relationship_study as study


CASES = {case.case_id: case for case in study.panel()}
BASE = CASES["limits-inherited-base"]
MARKDOWN = (
    "# Plan limits\n\n| Zone | QPS | Burst |\n| --- | --- | --- |\n"
    "| EU | 7 | 13 |\n|  | 17 | 83 |"
)
RENDERED = (
    "Table 1 · HTML · 3 rows × 3 columns · bytes 15..88\nRow 3\n"
    "Zone = EU [inherited] (60..62)\nQPS = 17 (79..81)\nBurst = 83 (84..86)"
)


def markdown(case=BASE, text=MARKDOWN):
    return study.Reply({"content": text, "content_bytes": len(text.encode()), "truncated": False,
                        "acquired_sha256": ec.sha256_bytes(case.source.encode())}, 301, 67)


def structured(case=BASE):
    def cell(index, row, column, text, ref=None):
        start = MARKDOWN.encode().index(text.encode())
        return {
            "index": index, "row": row, "column": column,
            "row_span": 2 if row == 2 else 1, "column_span": 1,
            "role": "column_header" if row == 1 else "data", "text": text,
            "headers": [ref] if ref else [], "declared_headers": ref is not None,
            "inherited": row == 2, "byte_start": start, "byte_end": start + len(text.encode()),
        }

    view = {
        "status": "available", "selector": "1:3", "scope": "clean", "extractor_version": "test",
        "acquired_sha256": ec.sha256_bytes(case.source.encode()),
        "projected_sha256": ec.sha256_bytes(MARKDOWN.encode()), "structure_sha256": "a" * 64,
        "tables": [{"table": 1, "origin": "html_table", "rows": 3, "columns": 3,
                    "byte_start": MARKDOWN.index("|"), "byte_end": len(MARKDOWN), "partial": False}],
        "row": {"table": 1, "row": 3,
                "cells": [cell(4, 2, 1, "EU", 1), cell(7, 3, 2, "17", 2), cell(8, 3, 3, "83", 3)],
                "context": [cell(1, 1, 1, "Zone"), cell(2, 1, 2, "QPS"), cell(3, 1, 3, "Burst")]},
    }
    return study.Reply({"structure": view, "acquired_sha256": view["acquired_sha256"],
                        "content": "β", "content_bytes": 2, "truncated": False}, 1564, 142)


class StudyTests(unittest.TestCase):
    def test_rendered_reader_is_independent_of_the_machine_view(self):
        def grade(text, case=BASE):
            # The fixture lacks all structure metadata. Only the UTF-8 body and
            # outer delivery contract are available to this reader.
            selected = markdown(case, text)
            return study.score(case, "structure-text", markdown(case), selected, 200)

        result = grade(RENDERED)
        self.assertEqual(result["status"], "pass")
        self.assertTrue(result["metrics"]["relationship_correct"])
        self.assertEqual(result["metrics"]["delivery_bytes"], 129)
        swapped = CASES["limits-inherited-headers"]
        self.assertEqual(grade(RENDERED, swapped)["failure_reason"], "wrong_header_bound_answer")
        labels_swapped = RENDERED.replace("QPS =", "@ =").replace("Burst =", "QPS =").replace("@ =", "Burst =")
        self.assertEqual(grade(labels_swapped, swapped)["status"], "pass")
        blank = CASES["limits-blank-base"]
        self.assertEqual(grade(RENDERED.replace("EU [inherited] (60..62)", "[empty] (76..76)"),
                               blank)["status"], "pass")
        for edit, reason in [
            (("QPS =", "Burst ="), "ambiguous_rendered_label"),
            ((" [inherited]", ""), "wrong_quote_location"),
            (("79..81", "84..86"), "wrong_quote_location"),
            (("Burst = 83", "Burst = 17"), "quote_mismatch"),
            (("Row 3", "Row 2"), "incomplete_rendered_row"),
        ]:
            self.assertEqual(grade(RENDERED.replace(*edit))["failure_reason"], reason)

    def test_rendered_abstention_counts_exact_bytes_and_rejects_partial_rows(self):
        clipped = "Structure unavailable or incomplete (max_bytes)."
        rows = []
        cases = [BASE, CASES["limits-inherited-values"], CASES["limits-inherited-headers"]]
        for case, body in zip(cases, ("", clipped, clipped + "\nQPS = 17 (79..81)"), strict=True):
            selected = markdown(case, body)
            selected.payload["truncated"] = True
            row = study.score(case, "structure-text", markdown(case), selected, 120)
            self.assertEqual(row["metrics"]["delivery_bytes"], len(body.encode()))
            rows.append(row)
        self.assertEqual([r["status"] for r in rows], ["unknown", "unknown", "fail"])
        self.assertEqual(rows[-1]["failure_reason"], "partial_rendered_row")
        summary = study.summarize(rows, cases)
        self.assertEqual(summary["abstained"], 2)
        self.assertEqual(summary["invalid_unanswered"], 1)
        self.assertEqual(summary["answered"], 0)
        self.assertIsNone(summary["accuracy_when_answered"])

    def test_quoted_duplicate_must_come_from_its_own_physical_row(self):
        case = CASES["limits-repeated-base"]
        projection = MARKDOWN.replace("|  | 17", "| EU | 17")
        raw = projection.encode()
        selected = structured(case)
        view = selected.payload["structure"]
        view["projected_sha256"] = ec.sha256_bytes(raw)
        view["tables"][0]["byte_end"] = len(raw)
        for column, cell in enumerate(view["row"]["cells"], 1):
            needle = cell["text"].encode()
            start = raw.rindex(needle)
            cell.update(index=6 + column, row=3, row_span=1, inherited=False,
                        byte_start=start, byte_end=start + len(needle))
        expected = study.raw_row(study.extract_tables(case.source, fmt="html")[0], 3)
        inventory = {k: v for k, v in view.items() if k != "row"}

        def check(status):
            result = study.score(case, "structure", markdown(case, projection), selected, 8192)
            self.assertEqual(result["status"], status)
            self.assertEqual(study.check_panel_row(view, inventory, 1, 3, expected, raw), status == "pass")

        check("pass")
        first = raw.index(b"EU")
        self.assertLess(first, raw.rindex(b"EU"))
        view["row"]["cells"][0].update(byte_start=first, byte_end=first + 2)
        check("fail")

    def test_equal_access_charges_the_representation_each_reader_uses(self):
        selected = structured()
        size = len(json.dumps(selected.payload["structure"], ensure_ascii=False,
                              separators=(",", ":")).encode())
        exact = study.score(BASE, "structure", markdown(), selected, size)
        self.assertEqual(exact["status"], "pass")
        self.assertEqual(exact["metrics"]["delivery_bytes"], size)
        for limit in (size - 1, 200):
            result = study.score(BASE, "structure", markdown(), selected, limit)
            self.assertEqual(result["status"], "unknown")
            self.assertEqual(result["failure_reason"], "delivery_limit")
            self.assertFalse(result["metrics"]["answered"])
        for field, value in (("content_bytes", 1), ("acquired_sha256", "0" * 64), ("truncated", True)):
            with patch.dict(selected.payload, {field: value}):
                self.assertEqual(study.score(BASE, "structure", markdown(), selected, size)["status"], "fail")
        with patch.dict(selected.payload, {"content": "a" * 201, "content_bytes": 201}):
            result = study.score(BASE, "structure", markdown(), selected, 200)
            self.assertEqual(result["failure_reason"], "api_body_over_limit")

    def test_dev_panel_grades_source_geometry_quotes_and_selector_identity(self):
        view = structured().payload["structure"]
        inventory = {k: v for k, v in view.items() if k != "row"}
        expected = study.raw_row(study.extract_tables(BASE.source, fmt="html")[0], 3)
        self.assertEqual(expected, [(2, 1, 2, 1, True, "EU"), (3, 2, 1, 1, False, "17"),
                                    (3, 3, 1, 1, False, "83")])
        def check():
            return study.check_panel_row(view, inventory, 1, 3, expected, MARKDOWN.encode())
        self.assertTrue(check())
        for key, value in (("selector", "1:2"), ("structure_sha256", "d" * 64), ("status", "partial")):
            with patch.dict(view, {key: value}):
                self.assertFalse(check())
        for key, value in (("row", 3), ("row_span", 1), ("byte_start", 0), ("inherited", False)):
            with patch.dict(view["row"]["cells"][0], {key: value}):
                self.assertFalse(check())

    def test_truncated_inventory_never_reduces_source_denominator(self):
        page = next(p for p in study.build_panel(split="dev") if p.has_spans)
        missing = study.Reply({}, 16, 1, "timeout")
        with ec.isolated_state_dir() as state, patch.object(study, "invoke", return_value=missing) as run:
            result = study.panel_case(Path("/path/to/pleb"), state, page, 8192)
        self.assertEqual(result["status"], "fail")
        self.assertEqual(result["metrics"]["rows"], 9)
        self.assertEqual(result["metrics"]["available"], 0)
        self.assertEqual(run.call_count, 11)  # compact, inventory and nine source rows

    def test_projection_collision_and_sources_with_equal_answer_but_different_origin(self):
        inherited = BASE
        blank = CASES["limits-blank-base"]
        repeated = CASES["limits-repeated-base"]
        self.assertEqual(inherited.answer, repeated.answer)
        self.assertNotEqual(inherited.origin, repeated.origin)
        self.assertNotEqual(inherited.answer, blank.answer)
        for arm, answers in [("markdown", [False, True]), ("fill-down", [True, False]),
                             ("source-repeated", [True, True])]:
            rows = [study.score(c, arm, markdown(c), structured(), 8192) for c in (inherited, blank)]
            self.assertEqual([r["metrics"]["value_correct"] for r in rows], answers)
            self.assertTrue(all(r["metrics"]["origin_correct"] is None for r in rows))
            self.assertTrue(all(r["metrics"]["cli_wire_bytes"] == 301 for r in rows))
        with self.assertRaisesRegex(ValueError, "unrelated_projection_change"):
            study.render_repeated(BASE.source, MARKDOWN.replace("83", "89"))

    def test_declared_header_swap_requires_rebinding_unchanged_projection(self):
        swapped = CASES["limits-inherited-headers"]
        reply = structured(swapped)
        missed = study.score(swapped, "structure", markdown(swapped), reply, 8192)
        self.assertEqual(missed["failure_reason"], "wrong_header_bound_answer")
        cells = reply.payload["structure"]["row"]["cells"]
        cells[1]["headers"], cells[2]["headers"] = [3], [2]
        hit = study.score(swapped, "structure", markdown(swapped), reply, 8192)
        self.assertEqual(hit["status"], "pass")
        self.assertTrue(hit["metrics"]["relationship_correct"])
        self.assertEqual(hit["metrics"]["cli_wire_bytes"], 1564)
        base = study.score(BASE, "structure", markdown(), structured(), 8192)
        # A copied index digest with two distinct header bindings is inconsistent.
        study.check_index_identity([base, hit], [BASE, swapped])
        self.assertEqual(base["failure_reason"], "indistinguishable_relationship_indexes")
        self.assertEqual(hit["status"], "fail")

    def test_mutations_cannot_receive_value_or_origin_credit(self):
        mutations = [
            (["acquired_sha256"], "b" * 64),
            (["projected_sha256"], "b" * 64),
            (["structure_sha256"], None),
            (["tables", 0, "origin"], "inferred_pdf_layout"),
            (["row", "row"], 2),
            (["row", "cells", 0, "row_span"], 1),
            (["row", "cells", 0, "inherited"], False),
            (["row", "cells", 1, "headers"], [1]),
            (["row", "cells", 1, "declared_headers"], False),
            (["row", "cells", 1, "index"], 77),
            (["row", "cells", 1, "byte_start"], 0),
            (["row", "cells", 2, "column"], 2),
            (["row", "context", 1, "index"], 3),
            (["row", "context", 1, "role"], "data"),
        ]
        for path, value in mutations:
            with self.subTest(path=path):
                reply = structured()
                target = reply.payload["structure"]
                for key in path[:-1]:
                    target = target[key]
                target[path[-1]] = value
                result = study.score(BASE, "structure", markdown(), reply, 8192)
                self.assertEqual(result["status"], "fail")
                self.assertFalse(result["metrics"]["value_correct"])
                self.assertFalse(result["metrics"]["relationship_correct"])

    def test_unknowns_survive_in_denominator_and_pairs_need_both_answers(self):
        cases = [BASE, CASES["limits-inherited-values"], CASES["limits-inherited-headers"]]
        limited = structured(cases[1])
        limited.payload["structure"].pop("row")
        limited.payload["structure"]["status"] = "limited"
        limited.payload.update(content="", content_bytes=0, truncated=True)
        rows = [
            study.score(BASE, "structure", markdown(), structured(), 8192),
            study.score(cases[1], "structure", markdown(cases[1]), limited, 8),
            study.score(cases[2], "structure", markdown(cases[2]), study.Reply({}, 0, 0, "timeout"), 8192),
        ]
        self.assertEqual([r["status"] for r in rows], ["pass", "unknown", "unknown"])
        totals = study.summarize(rows, cases)
        self.assertEqual(totals["abstained"], 1)
        self.assertEqual(totals["unavailable"], 1)
        self.assertEqual(totals["coverage"], 1 / 3)
        self.assertEqual(totals["value_accuracy_all"], 1 / 3)
        self.assertEqual(totals["accuracy_when_answered"], 1)
        self.assertEqual(totals["values_pairs_both_correct"], 0)
        self.assertEqual(totals["headers_pairs_both_correct"], 0)
        limited.payload["structure"]["row"] = structured().payload["structure"]["row"]
        invalid = study.score(cases[1], "structure", markdown(cases[1]), limited, 8)
        self.assertEqual(invalid["failure_reason"], "row_under_unavailable_status")

    def test_cli_call_is_hermetic_and_charges_serialized_reply(self):
        with ec.isolated_state_dir() as state:
            body = json.dumps({"content": "EU 🚲"}).encode() + b"\n"
            result = subprocess.CompletedProcess([], 0, body, b"note\n")
            with patch.object(study, "run_child", return_value=(result, 2345)) as run:
                reply = study.invoke(Path("/path/to/pleb"), state, BASE.source, 512, "1:3")
            self.assertEqual(reply.wire_bytes, len(body) + 5)
            self.assertEqual(reply.peak_rss_bytes, 2345)
            env = run.call_args.kwargs["env"]
            self.assertEqual(env["PLEB_HOME"], str(state))
            self.assertEqual(env["HOME"], str(state))
            self.assertEqual(env["PLEB_NO_HOME_CEF"], "1")
            self.assertEqual(env["PLEB_NO_KEYCHAIN"], "1")
            self.assertEqual(run.call_args.args[0][-4:], ["--max-bytes", "512", "--structure", "1:3"])

    def test_peak_measurement_preserves_streams_exit_and_timeout(self):
        with ec.isolated_state_dir() as state:
            args = {"data": b"bytes", "env": ec.pleb_env(state), "state": state}
            script = "import sys; print(input()); print('note', file=sys.stderr); sys.exit(7)"
            proc, peak = study.run_child([sys.executable, "-c", script], **args)
            self.assertEqual((proc.stdout, proc.stderr, proc.returncode), (b"bytes\n", b"note\n", 7))
            if sys.platform in {"linux", "darwin"}:
                self.assertGreater(peak, 0)
            with self.assertRaises(subprocess.TimeoutExpired):
                study.run_child([sys.executable, "-c", "import time; time.sleep(10)"],
                                timeout=0.01, **args)

    def test_plain_and_structured_reads_never_share_an_answer(self):
        plain = markdown()
        plain.payload["truncated"] = True
        self.assertEqual(study.score(BASE, "structure", plain, structured(), 8)["status"], "unknown")
        wrong = markdown(text=MARKDOWN.replace("17 | 83", "83 | 17"))
        self.assertEqual(study.score(BASE, "markdown", wrong, structured(), 8192)["status"], "fail")
        repeated = study.score(BASE, "source-repeated", markdown(), structured(), len(MARKDOWN.encode()))
        self.assertEqual(repeated["failure_reason"], "delivery_limit")


class MatchedBudgetControls(unittest.TestCase):
    def test_plain_and_json_find_use_the_exact_input_pin(self):
        for as_json in (False, True):
            command = study.extract_command(Path("/tool"), BASE.source, 128, None, budget.url(BASE),
                                            "missing", as_json=as_json)
            self.assertEqual("--json" in command, as_json)
            self.assertEqual(command[-4:], ["--find", "missing", "--expect-sha256",
                                            ec.sha256_bytes(BASE.source.encode())])

    def test_plain_needs_identical_content_and_a_current_pin_for_a_selected_row(self):
        reply = structured()
        body = reply.payload["content"].encode()
        cue = b"--expect-sha256 " + reply.payload["acquired_sha256"].encode()
        costs = budget.plain_cost((body, cue, 9, 10), "structure-text", reply, b"", len)
        self.assertEqual(costs["plain"]["bytes"], len(body) + len(cue))
        for streams in ((body + b"!", cue), (body, b""), (body, cue[:-1]), (body, cue + b"1")):
            with self.assertRaises(ec.ContractError):
                budget.plain_cost((*streams, 9, 10), "structure-text", reply, b"", len)

    def test_spending_a_call_requires_both_caps_including_utf8_and_stderr(self):
        # Deterministic stand-in tokenizes Unicode scalars. The study uses cached o200k_base.
        cost = budget.price(("€".encode(), b"\n!"), len)
        self.assertEqual(cost, {"bytes": 5, "tokens": 3})
        records = [{"status": "pass", "metrics": {"wire": cost, "relationship_correct": True}}]
        for b, t, label in ((5, 3, "correct"), (4, 3, "only_byte_limit"), (5, 2, "only_token_limit"),
                            (4, 2, "both_limits")):
            measured = budget.coverage(records, "wire", b, t)
            self.assertEqual(measured[label], 1)
            self.assertEqual(measured["verified_origin"], int(label == "correct"))
        records[0]["status"] = "fail"
        self.assertEqual(budget.coverage(records, "wire", 5, 3)["wrong"], 1)

    def test_repetition_pays_the_serialized_row_cost_without_modifying_the_observation(self):
        from dataclasses import replace
        reply = markdown()
        data = {**reply.payload, "url": budget.url(BASE)}
        stdout = budget.encode(data) + b"\n"
        observed = replace(reply, payload=data, wire_bytes=len(stdout) + 1, streams=(stdout, b"!"))
        content, streams = budget.material(BASE, "source-repeated", observed)
        self.assertIn("| EU | 17 | 83 |", json.loads(content))
        self.assertGreater(len(streams[0]), len(stdout))
        self.assertEqual(streams[1], b"!")
        self.assertEqual(observed.streams[0], stdout)
        for broken in (replace(observed, wire_bytes=0), replace(observed, streams=None),
                       replace(observed, streams=(b" " + stdout[1:], b"!"))):
            with self.assertRaises(ec.ContractError):
                budget.material(BASE, "markdown", broken)
        with self.assertRaises(ec.ContractError):
            budget.material(CASES["limits-inherited-values"], "source-repeated", observed)

if __name__ == "__main__":
    unittest.main()
