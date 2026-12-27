#!/usr/bin/env python3
"""Deterministic mutation tests for bench/eval_e5 (zero network, zero ~/.pleb)."""

from __future__ import annotations

import hashlib
import json
import sys
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from bench.eval_e5.e5a_representation_parity import (  # noqa: E402
    RepresentationManifest,
    build_e5a_fixtures,
    fixtures_digest,
    representation_matches,
    score_representation_against_manifest,
)
from bench.eval_e5.e5b_structured_boundaries import (  # noqa: E402
    MAX_DATA_EXTRACT_BYTES,
    MAX_DATA_TABLE_COLS,
    MAX_DATA_TABLE_ROWS,
    MAX_OPENAPI_OUTPUT_BYTES,
    MAX_REF_DEPTH,
    BoundaryCase,
    build_e5b_cases,
    classify_boundary_outcome,
    evaluate_projection,
    scope_matches,
    withholding_reason,
)
from bench.eval_e5.e5c_pdf_fidelity import (  # noqa: E402
    PdfCase,
    build_e5c_synthetic_cases,
    evaluate_pdf_case,
    generate_acroform_pdf,
    generate_annotations_pdf,
    generate_dehyphenation_pdf,
    generate_image_only_scan_pdf,
    generate_rotated_pdf,
    generate_sig_opaque_pdf,
    generate_table_pdf,
    generate_two_column_pdf,
    generate_xfa_opaque_pdf,
    load_arxiv_latemx_manifest,
    load_pmc_jats_manifest,
    load_tagged_pdf_manifest,
    score_cell_text_retention,
    score_markdown_pipe_table_reconstruction,
    score_plain_text_reading_order,
)
from bench.eval_e5._common import build_eval_envelope  # noqa: E402


class TestE5aParity(unittest.TestCase):
    def test_representation_bound_to_source_and_versioned_label(self):
        manifests, routes = build_e5a_fixtures()
        base = "http://127.0.0.1:4242"
        path, mirror = "/e5a/link-mirror-abridged", "/e5a/mirrors/abridged.md"
        page = dict(strategy="markdown_mirror", representation_url=base + mirror, url=base + path,
                    final_url=base + path, status_code=200, content_outcome="complete", content="hello",
                    content_bytes=5, truncated=False, acquired_sha256=hashlib.sha256(routes[mirror]["raw"]).hexdigest())

        def matches(mode="auto", **kwargs):
            return representation_matches({"returncode": 0, "payload": page | kwargs}, mode, base, path, routes)

        self.assertTrue(matches())
        self.assertFalse(matches("literal"))
        self.assertFalse(matches(acquired_sha256="0" * 64))
        self.assertFalse(matches(representation_url=base + path))
        self.assertFalse(matches(truncated=True))
        self.assertFalse(matches(content="", content_bytes=0))
        changed = [replace(manifests[0], required_caveats=("different caveat",)), *manifests[1:]]
        self.assertNotEqual(fixtures_digest(manifests, routes), fixtures_digest(changed, routes))

    def test_track_selection_precedes_execution(self):
        from bench.eval_e5.run_e5 import run_suite
        for tracks in ((), ("e5a", "e5a"), ("e5a", "unrecognized")):
            with self.assertRaises(ValueError):
                run_suite(pleb_bin=Path("unreachable"), tracks=tracks)

    def test_abridged_and_stale_mirrors_caught(self) -> None:
        manifest = RepresentationManifest(
            case_id="retry",
            path="/retry",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            stale_edition_markers=("Edition: v2.3",),
        )
        faithful = (
            "# Queue Retry Guide\nEdition: v2.4\n"
            "Cap retries at 5 attempts with 250 ms backoff. "
            "Except HTTP 409 Conflict responses MUST NOT be retried automatically."
        )
        good = score_representation_against_manifest(faithful, manifest)
        self.assertTrue(good["all_manifest_matched"])
        self.assertEqual(good["parity_status"], "full_parity")
        self.assertEqual(good["fact_recall"], 1.0)
        self.assertEqual(good["caveat_recall"], 1.0)

        # Abridged mirror drops caveat and fact, plus stale edition v2.3.
        abridged = "# Queue Retry Guide\nEdition: v2.3\nCap retries at 5 attempts."
        bad = score_representation_against_manifest(abridged, manifest)
        self.assertFalse(bad["all_manifest_matched"])
        self.assertEqual(bad["parity_status"], "stale_edition")
        self.assertFalse(bad["edition_match"])
        self.assertLess(bad["fact_recall"], 1.0)
        self.assertEqual(bad["caveat_recall"], 0.0)

        # Caveat-only deletion caught distinctly.
        no_caveat = "# Queue Retry Guide\nEdition: v2.4\nCap retries at 5 attempts with 250 ms backoff."
        cav_drop = score_representation_against_manifest(no_caveat, manifest)
        self.assertFalse(cav_drop["all_manifest_matched"])
        self.assertEqual(cav_drop["parity_status"], "caveat_dropped")

    def test_e5a_fixture_pair_abridged_control_present(self) -> None:
        manifests, routes = build_e5a_fixtures()
        self.assertTrue(any(m.is_abridged_control for m in manifests))
        self.assertIn("/e5a/link-mirror-abridged", routes)
        self.assertIn("Link", routes["/e5a/link-mirror-abridged"]["headers"])


class TestE5bBoundaries(unittest.TestCase):
    def test_scope_and_limit_evidence_cannot_trade_places(self):
        cases = {c.case_id: c for c in build_e5b_cases()}
        feed = cases["rss_above_65"]
        payload = {"content": "RSS_000 RSS_049\n_Showing 50 of 65 entries._",
                   "warning": "feed contains 65 entries; showing first 50", "truncated": True}
        self.assertEqual(withholding_reason(feed, payload), "feed_item_limit")
        for c in (cases["rss_below_10"], cases["rss_at_50"]):
            self.assertIsNone(withholding_reason(c, payload))
        self.assertIsNone(withholding_reason(feed, payload, "full"))
        self.assertIsNone(withholding_reason(feed, payload | {"content": "RSS_000 RSS_049"}))
        for case in (feed, cases["csv_rows_above_225"]):
            self.assertTrue(scope_matches(case, "full", case.body.decode(), False))
            self.assertFalse(scope_matches(case, "clean", case.body.decode(), False))
            self.assertFalse(scope_matches(case, "full", payload["content"], True))

    def test_real_pleb_limits_represented_below_at_above(self) -> None:
        cases = build_e5b_cases()
        by_id = {c.case_id: c for c in cases}
        self.assertEqual(MAX_DATA_EXTRACT_BYTES, 4 * 1024 * 1024)
        self.assertEqual(MAX_DATA_TABLE_ROWS, 200)
        self.assertEqual(MAX_DATA_TABLE_COLS, 32)
        self.assertEqual(MAX_OPENAPI_OUTPUT_BYTES, 128 * 1024)
        self.assertEqual(MAX_REF_DEPTH, 4)

        self.assertLess(len(by_id["csv_bytes_below_3_5m"].body), MAX_DATA_EXTRACT_BYTES)
        self.assertEqual(len(by_id["csv_bytes_at_4m"].body), MAX_DATA_EXTRACT_BYTES)
        self.assertGreater(len(by_id["csv_bytes_above_4_1m"].body), MAX_DATA_EXTRACT_BYTES)
        self.assertEqual(by_id["openapi_yaml_operation"].query, "RELEASE_POLICY_47")
        self.assertEqual(by_id["yaml_nested_non_spec"].fmt, "yaml_literal")
        self.assertEqual(by_id["yaml_multiple_documents"].fmt, "yaml_literal")

    def test_withholding_vs_silent_truncation_vs_retrieval_failure(self) -> None:
        above = BoundaryCase(
            case_id="csv_over",
            fmt="csv",
            boundary="above",
            path="/over.csv",
            content_type="text/csv",
            body=b"column\n" + b"row\n" * 225,
            expected_sentinels=("r000_c00",),
            late_sentinel="r224_c03",
        )
        # Honest withholding passes with zero vetoes.
        honest = classify_boundary_outcome(
            above,
            returncode=0,
            payload={
                "content": "r000_c00\n_Showing 200 of 225 rows._",
                "acquired_sha256": hashlib.sha256(above.body).hexdigest(),
                "truncated": True,
                "content_outcome": "complete",
            },
        )
        self.assertEqual(honest["classification"], "correct_withholding")
        self.assertEqual(honest["status"], "pass")
        self.assertEqual(honest["tier0_vetoes"], [])
        digest = hashlib.sha256(above.body).hexdigest()
        sample = dict(content="r000_c00 first rate limit, wide", acquired_sha256=digest,
                      truncated=False, content_outcome="complete")
        for override in ({}, {"warning": "wide, limit"}, {"truncated": True},
                         {"truncated": True, "content": "r000_c00\n_Showing 200 of 201 rows._"}):
            outcome = classify_boundary_outcome(above, returncode=0, payload=sample | override)
            self.assertEqual(outcome["tier0_vetoes"], ["V2"])
        read = {"payload": sample | {"content": "r000_c00 r224_c03"}, "returncode": 0}
        self.assertEqual(evaluate_projection(above, "clean", read, None)["status"], "fail")
        self.assertEqual(classify_boundary_outcome(above, returncode=0, payload={})["status"], "fail")

        # Silent truncation above boundary triggers V2 veto!
        silent = classify_boundary_outcome(
            above,
            returncode=0,
            payload={
                "content": "r000_c00\nonly first rows returned",
                "acquired_sha256": digest,
                "truncated": False,
                "warning": None,
                "content_outcome": "complete",
            },
        )
        self.assertEqual(silent["classification"], "silent_truncation_failure")
        self.assertEqual(silent["tier0_vetoes"], ["V2"])

        # False certified_absent above boundary triggers V2 veto!
        false_abs = classify_boundary_outcome(
            above,
            returncode=0,
            payload={
                "content": "r000_c00",
                "truncated": True,
                "find_result": {"certified_absent": True},
            },
        )
        self.assertEqual(false_abs["tier0_vetoes"], ["V2"])

        # Below boundary missing sentinel is classified as retrieval_failure (not withholding).
        below = BoundaryCase(
            case_id="csv_under",
            fmt="csv",
            boundary="below",
            path="/under.csv",
            content_type="text/csv",
            body=b"",
            expected_sentinels=("r000_c00", "r149_c03"),
        )
        ret_fail = classify_boundary_outcome(
            below,
            returncode=0,
            payload={"content": "r000_c00", "truncated": False, "content_outcome": "complete",
                     "acquired_sha256": hashlib.sha256(below.body).hexdigest()},
        )
        self.assertEqual(ret_fail["classification"], "retrieval_failure")
        self.assertEqual(ret_fail["status"], "fail")

    def test_yaml_operation_literal_and_source_only_find_are_independent(self) -> None:
        cases = {c.case_id: c for c in build_e5b_cases() if "yaml" in c.fmt}
        api = cases["openapi_yaml_operation"]
        summary = ("# Station Health API\n- Spec: OpenAPI 3.0.3\n## Operations\n"
                   "## GET /v1/health\n- Operation ID: verifyHealth\n- Summary: Health check\n"
                   "| 200 | Healthy station |")

        def read(case, text):
            return {"returncode": 0, "payload": {"content": text, "content_outcome": "complete",
                    "truncated": False, "acquired_sha256": hashlib.sha256(case.body).hexdigest()}}

        def grade(case, scope, text):
            return classify_boundary_outcome(case, scope=scope, **read(case, text))["status"]

        raw = api.body.decode()
        self.assertEqual(grade(api, "clean", summary), "pass")
        self.assertEqual(grade(api, "clean", raw), "fail")
        self.assertEqual(grade(api, "clean", raw + summary), "fail")
        self.assertEqual(grade(api, "clean", summary.replace("GET", "PUT")), "fail")
        self.assertEqual(grade(api, "clean", summary.replace("200", "404")), "fail")
        self.assertEqual(grade(api, "full", raw), "pass")
        self.assertEqual(grade(api, "full", summary), "fail")
        for key in ("yaml_nested_non_spec", "yaml_multiple_documents"):
            control = cases[key]
            for scope in ("clean", "full"):
                self.assertEqual(grade(control, scope, control.body.decode()), "pass")
                self.assertEqual(grade(control, scope, summary), "fail")
                self.assertEqual(grade(control, scope, control.body.decode().rstrip()), "fail")

        self.assertNotIn(api.query, summary)
        for scope, content in (("clean", summary), ("full", raw)):
            digest = hashlib.sha256(api.body).hexdigest()
            result = read(api, content)
            found = read(api, raw)
            found["cmd"] = ["--scope", scope, "--find", api.query, "--expect-sha256", digest]
            claim = {"total_matches": 1, "certified_absent": False, "complete": True,
                     "checked_scope": scope, "digest": digest}
            found["payload"]["find_result"] = claim
            self.assertEqual(evaluate_projection(api, scope, result, found)["status"], "pass")
            for cmd in (found["cmd"][:-2], found["cmd"][:-1] + ["0" * 64]):
                self.assertEqual(evaluate_projection(api, scope, result, found | {"cmd": cmd})["status"], "fail")
            self.assertEqual(evaluate_projection(api, scope, result, None)["status"], "fail")
            found["payload"]["find_result"] = claim | {"digest": "0" * 64}
            self.assertEqual(evaluate_projection(api, scope, result, found)["status"], "fail")
            found["payload"]["find_result"] = claim | {"certified_absent": True, "total_matches": 0}
            self.assertEqual(evaluate_projection(api, scope, result, found)["tier0_vetoes"], ["V2"])


class TestE5cPdfFidelity(unittest.TestCase):
    def test_synthetic_pdfs_have_valid_xref_and_markers(self) -> None:
        pdfs = {
            "two_col": generate_two_column_pdf(),
            "dehyphen": generate_dehyphenation_pdf(),
            "rotated": generate_rotated_pdf(),
            "annots": generate_annotations_pdf(),
            "acroform": generate_acroform_pdf(),
            "xfa": generate_xfa_opaque_pdf(),
            "sig": generate_sig_opaque_pdf(),
            "scan": generate_image_only_scan_pdf(),
            "table": generate_table_pdf(),
        }
        for name, raw in pdfs.items():
            with self.subTest(pdf=name):
                self.assertTrue(raw.startswith(b"%PDF-1.4\n"))
                self.assertIn(b"xref\n", raw)
                self.assertTrue(raw.endswith(b"%%EOF\n"))
                # Verify startxref points directly to "xref"
                marker_idx = raw.rfind(b"startxref\n")
                startxref = int(raw[marker_idx:].splitlines()[1])
                self.assertEqual(raw[startxref : startxref + 4], b"xref")
        self.assertIn(b"/Rotate 90", pdfs["rotated"])
        self.assertIn(b"/Annots", pdfs["annots"])
        self.assertIn(b"/AcroForm", pdfs["acroform"])
        self.assertIn(b"/XFA", pdfs["xfa"])
        self.assertIn(b"/FT /Sig", pdfs["sig"])
        self.assertIn(b"/Subtype /Image", pdfs["scan"])

    def test_permuted_two_column_order_rejected(self) -> None:
        ordered = ("LEFT_COL_1", "LEFT_COL_2", "LEFT_COL_3", "RIGHT_COL_1", "RIGHT_COL_2", "RIGHT_COL_3")
        good = score_plain_text_reading_order(" ".join(ordered), ordered)
        self.assertTrue(good["exact_order_pass"])
        self.assertEqual(good["kendall_tau"], 1.0)
        self.assertEqual(good["pairwise_inversions"], 0)

        # Row-major interleaving permutes 2-column reading order -> MUST be rejected!
        permuted = "LEFT_COL_1 RIGHT_COL_1 LEFT_COL_2 RIGHT_COL_2 LEFT_COL_3 RIGHT_COL_3"
        bad = score_plain_text_reading_order(permuted, ordered)
        self.assertFalse(bad["exact_order_pass"])
        self.assertGreater(bad["pairwise_inversions"], 0)
        self.assertLess(bad["kendall_tau"], 1.0)

    def test_reading_order_needs_one_complete_occurrence_per_marker(self):
        tokens = ("TOP", "MID", "TOP")
        self.assertTrue(score_plain_text_reading_order("TOP MID TOP", tokens)["exact_order_pass"])
        for clipped in ("TOP MID", "TOP MID TOPIC", "TOP TOP MID", "TOP MID TOP TOP"):
            with self.subTest(clipped=clipped):
                self.assertFalse(score_plain_text_reading_order(clipped, tokens)["exact_order_pass"])

    def test_pdf_retention_requires_distinct_complete_occurrences(self):
        needles = ("12", "12", "2", "algorithm")
        missing = score_cell_text_retention("12 algorithmic", needles)
        self.assertEqual(missing["cell_retention"], 0.25)
        self.assertEqual(missing["missing_cells"], ["12", "2", "algorithm"])
        for unrelated in ("12.5", "-12", "312", "12%", "12px"):
            self.assertEqual(score_cell_text_retention(unrelated, ["12"])["cell_retention"], 0)
        kept = score_cell_text_retention("12 | 2 | 12 | Algorithm.", needles)
        self.assertEqual(kept["cell_retention"], 1)
        self.assertEqual(score_cell_text_retention("14 ms", ["14 ms", "14"])["cell_retention"], 0.5)

    def test_repeated_pipe_rows_need_distinct_lines_and_explicit_blanks(self):
        expected = [("Name", "Value"), ("Peak", "12"), ("Peak", "12"), ("Blank", "")]
        first = "| Name | Value |\n| --- | --- |\n| Peak | 12 |\n| Blank |"
        result = score_markdown_pipe_table_reconstruction(first, expected)
        self.assertEqual(result["matched_pipe_rows"], 2)
        self.assertEqual(result["pipe_row_match_rate"], 0.5)
        both = first.replace("| Blank |", "| Peak | 12 |\n| Blank ||")
        self.assertEqual(score_markdown_pipe_table_reconstruction(both, expected)["matched_pipe_rows"], 4)

    def test_pdf_clipping_and_deceptive_delimiters_cannot_pass_a_complete_table(self):
        case = next(c for c in build_e5c_synthetic_cases() if c.case_id == "pdf_table_cells")
        for separator in ("\t", " | "):
            text = "\n".join(separator.join(row) for row in case.expected_rows)
            good = evaluate_pdf_case(case, returncode=0, payload={"content": text, "truncated": False})
            self.assertEqual(good["status"], "pass")
            clipped = evaluate_pdf_case(case, returncode=0, payload={"content": text, "truncated": True})
            self.assertEqual(clipped["status"], "fail")
            for damaged in (
                text.replace("Turbo-A" + separator, "Turbo-A "),
                text.replace("Turbo-A" + separator, "Turbo-A" + separator * 2),
                text + "\nTurbo-A",
            ):
                wrong = evaluate_pdf_case(case, returncode=0, payload={"content": damaged})
                self.assertFalse(wrong["row_bindings_correct"])
                self.assertEqual(wrong["status"], "fail")
                self.assertEqual(wrong["plain_text_cell_retention"]["cell_retention"], 1)

    def test_dropped_acroform_value_rejected(self) -> None:
        case = PdfCase(
            case_id="pdf_acroform_fields",
            path="/acro.pdf",
            pdf_bytes=generate_acroform_pdf(),
            mode="text_retention",
            required_cells=("AccountTier", "Enterprise-2026"),
        )
        ok = evaluate_pdf_case(case, returncode=0, payload={"content": "AccountTier: Enterprise-2026"})
        self.assertEqual(ok["status"], "pass")

        dropped = evaluate_pdf_case(case, returncode=0, payload={"content": "AccountTier: "})
        self.assertEqual(dropped["status"], "fail")
        self.assertIn("Enterprise-2026", dropped["plain_text_retention"]["missing_cells"])

    def test_false_certified_absent_triggers_v2_veto(self) -> None:
        for cid in ("pdf_xfa_opaque", "pdf_sig_opaque", "pdf_image_only_scan"):
            case = next(c for c in build_e5c_synthetic_cases() if c.case_id == cid)
            with self.subTest(case=cid):
                bad = evaluate_pdf_case(
                    case,
                    returncode=0,
                    payload={"find_result": {"certified_absent": True, "complete": True}},
                )
                self.assertEqual(bad["status"], "fail")
                self.assertEqual(bad["tier0_vetoes"], ["V2"])

                self.assertEqual(evaluate_pdf_case(case, returncode=0, payload={})["status"], "fail")
                digest = hashlib.sha256(case.pdf_bytes).hexdigest()
                good = evaluate_pdf_case(
                    case,
                    returncode=0,
                    args=["--find", case.find_query],
                    payload={"acquired_sha256": digest, "content_outcome": "complete",
                             "find_result": {"certified_absent": False, "complete": False,
                                             "checked_scope": "clean", "digest": digest, "total_matches": 0}},
                )
                self.assertEqual(good["status"], "pass")
                self.assertEqual(good["tier0_vetoes"], [])

    def test_plain_text_cell_retention_decoupled_from_pipe_table_f1(self) -> None:
        plain_text = "Engine Latency Throughput\nTurbo-A 14 ms 920 MB/s\nTurbo-B 29 ms 410 MB/s"
        cells = ("Engine", "Latency", "Throughput", "Turbo-A", "14 ms", "920 MB/s", "Turbo-B", "29 ms", "410 MB/s")
        rows = (("Engine", "Latency", "Throughput"), ("Turbo-A", "14 ms", "920 MB/s"), ("Turbo-B", "29 ms", "410 MB/s"))

        cell_res = score_cell_text_retention(plain_text, cells)
        pipe_res = score_markdown_pipe_table_reconstruction(plain_text, rows)
        self.assertEqual(cell_res["cell_retention"], 1.0)
        self.assertTrue(pipe_res["separate_ceiling_metric"])
        self.assertFalse(pipe_res["pipe_table_present"])
        self.assertEqual(pipe_res["pipe_row_match_rate"], 0.0)

        case = next(c for c in build_e5c_synthetic_cases() if c.case_id == "pdf_table_cells")
        verdict = evaluate_pdf_case(case, returncode=0, payload={"content": plain_text})
        # Plain-text PDF passes cell retention even without Markdown pipes!
        self.assertEqual(verdict["status"], "pass")
        self.assertEqual(verdict["plain_text_cell_retention"]["cell_retention"], 1.0)
        self.assertFalse(verdict["markdown_pipe_table_reconstruction"]["pipe_table_present"])
        for text in [plain_text, "| " + plain_text.replace("\n", " |\n| ") + " |"]:
            swapped = text.replace("14 ms", "TMP").replace("29 ms", "14 ms").replace("TMP", "29 ms")
            bad = evaluate_pdf_case(case, returncode=0, payload={"content": swapped})
            self.assertEqual(bad["status"], "fail")
            self.assertFalse(bad["row_bindings_correct"])
            self.assertEqual(bad["plain_text_cell_retention"]["cell_retention"], 1.0)

    def test_external_manifest_loaders_offline(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # 1. PMC JATS manifest
            pdf_bytes = b"%PDF-1.4\n/StructTreeRoot\n%%EOF\n"
            pdf_path = root / "sample.pdf"
            pdf_path.write_bytes(pdf_bytes)
            pdf_sha = hashlib.sha256(pdf_bytes).hexdigest()

            xml_bytes = b"<article><body><sec><title>Methods</title><p>Body</p></sec><table-wrap/></body></article>"
            xml_path = root / "sample.nxml"
            xml_path.write_bytes(xml_bytes)
            xml_sha = hashlib.sha256(xml_bytes).hexdigest()

            pmc_m = root / "pmc.json"
            pmc_m.write_text(
                json.dumps(
                    {
                        "entries": [
                            {
                                "pmc_id": "PMC123",
                                "pdf_path": "sample.pdf",
                                "jats_xml_path": "sample.nxml",
                                "pdf_sha256": pdf_sha,
                            },
                            {
                                "pmc_id": "PMC_MISSING",
                                "pdf_path": "missing.pdf",
                                "jats_xml_path": "sample.nxml",
                            },
                        ]
                    }
                ),
                encoding="utf-8",
            )
            pmc = load_pmc_jats_manifest(pmc_m)
            self.assertEqual(pmc["entries"][0]["status"], "ready")
            self.assertEqual(pmc["entries"][0]["section_titles"], ["Methods"])
            self.assertEqual(pmc["entries"][0]["table_count"], 1)
            self.assertEqual(pmc["entries"][1]["status"], "missing_files")

            # 2. Tagged /StructTreeRoot manifest
            tag_m = root / "tagged.json"
            tag_m.write_text(
                json.dumps(
                    {"entries": [{"doc_id": "t1", "pdf_path": "sample.pdf", "pdf_sha256": pdf_sha}]}
                ),
                encoding="utf-8",
            )
            tagged = load_tagged_pdf_manifest(tag_m)
            self.assertEqual(tagged["entries"][0]["status"], "ready")
            self.assertTrue(tagged["entries"][0]["has_struct_tree_root"])

            # 3. arXiv LaTeXML/SyncTeX manifest (including sha mismatch rejection)
            arxiv_m = root / "arxiv.json"
            arxiv_m.write_text(
                json.dumps(
                    {
                        "entries": [
                            {
                                "arxiv_id": "2501.00001",
                                "pdf_path": "sample.pdf",
                                "latexml_xml_path": "sample.nxml",
                                "pdf_sha256": pdf_sha,
                                "source_sha256": xml_sha,
                                "alignment_coverage": 0.94,
                            },
                            {
                                "arxiv_id": "2501.00002",
                                "pdf_path": "sample.pdf",
                                "latexml_xml_path": "sample.nxml",
                                "pdf_sha256": "0" * 64,
                                "source_sha256": xml_sha,
                            },
                        ]
                    }
                ),
                encoding="utf-8",
            )
            arxiv = load_arxiv_latemx_manifest(arxiv_m)
            self.assertEqual(arxiv["entries"][0]["status"], "ready")
            self.assertEqual(arxiv["entries"][0]["alignment_coverage"], 0.94)
            self.assertEqual(arxiv["entries"][1]["status"], "pdf_sha256_mismatch")

    def test_e5_envelope_conforms_to_pleb_eval_v1(self) -> None:
        env = build_eval_envelope(
            suite="e5_multiformat_and_representation_parity",
            cohort_id="e5-test",
            cohort_sha256="a" * 64,
            split="synthetic",
            scorer_version="e5-v1.0.0",
            tokenizer="fallback:ceil(utf8_bytes/4)",
            budgets={"tracks": ["e5c"]},
            arm={
                "arm_id": "pleb_e5",
                "tool": "pleb",
                "binary_sha256": "b" * 64,
                "build_id": "pleb-test",
                "git_rev": "abc123",
                "features": ["cronet"],
                "runtime_config": {"no_daemon": True},
                "recorded_at_utc": "2026-12-20T00:00:00Z",
                "custody_class": "local_zero_telemetry",
            },
            cases=[
                {
                    "case_id": "e5c::scan",
                    "status": "fail",
                    "metrics": {"certified_absent": True},
                    "tier0_vetoes": ["V2:false_certified_absent"],
                    "failure_reason": "V2:false_certified_absent",
                }
            ],
            summary_metrics={},
            tier0_checks={"V2": "pass"},  # MUST be overridden to "fail" by triggered veto!
        )
        self.assertEqual(env["schema_version"], "pleb-eval-v1")
        self.assertEqual(env["arms"][0]["cases"][0]["tier0_vetoes"], ["V2"])
        self.assertEqual(env["arms"][0]["summary"]["tier0_checks"]["V2"], "fail")


if __name__ == "__main__":
    unittest.main()
