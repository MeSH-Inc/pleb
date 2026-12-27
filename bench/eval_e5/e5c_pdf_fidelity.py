"""E5c — Pure-Python synthetic PDF fidelity suite & external manifest loaders.

Covers multi-column XY-cut reading order, dehyphenation, rotated pages,
`/Annots`, `/AcroForm`, `/XFA`, `/Sig`, image-only raster scans (verifying
`certified_absent: false` on visual/opaque layers), and tabular layouts.

CRITICAL SCORER SEPARATION (`docs/61 §5 E5c`):
- Plain-text reading order & cell-text retention are scored independently of
  Markdown pipe-table reconstruction (never feeding plain-text PDF output into
  GFM pipe-table F1!).
- External manifest loaders for PMC Open-Access JATS XML-paired PDFs, tagged
  `/StructTreeRoot` PDFs, and LaTeXML/SyncTeX-aligned arXiv manifests perform
  zero network downloads during unit tests.
"""

from __future__ import annotations

import hashlib
import http.server
import json
import re
import threading
import xml.etree.ElementTree as ET
from collections import Counter, defaultdict, deque
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence

from bench.eval_e3._common import observed_find, verified_read
from ._common import (
    TokenCounter,
    isolated_state_dir,
    normalize_text,
    run_pleb_fetch,
)


def _pdf_escape(text: str) -> bytes:
    escaped = text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")
    return escaped.encode("latin-1", errors="replace")


class _PdfBuilder:
    """Minimal byte-accurate pure-Python PDF 1.4 writer (zero external deps)."""

    def __init__(self) -> None:
        self._objects: list[bytes] = []

    def add_obj(self, body: bytes) -> int:
        self._objects.append(body)
        return len(self._objects)

    def build(self, catalog_id: int) -> bytes:
        out = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
        offsets: list[int] = [0]
        for idx, body in enumerate(self._objects, 1):
            offsets.append(len(out))
            out.extend(f"{idx} 0 obj\n".encode("ascii"))
            out.extend(body)
            if not body.endswith(b"\n"):
                out.extend(b"\n")
            out.extend(b"endobj\n")
        xref_offset = len(out)
        n_objs = len(self._objects) + 1
        out.extend(f"xref\n0 {n_objs}\n".encode("ascii"))
        out.extend(b"0000000000 65535 f \n")
        for off in offsets[1:]:
            out.extend(f"{off:010d} 00000 n \n".encode("ascii"))
        out.extend(
            (
                f"trailer\n<< /Size {n_objs} /Root {catalog_id} 0 R >>\n"
                f"startxref\n{xref_offset}\n%%EOF\n"
            ).encode("ascii")
        )
        return bytes(out)


def _single_page_pdf(
    stream_lines: Sequence[str],
    *,
    rotate: int = 0,
    extra_page_entries: Sequence[str] = (),
    extra_catalog_entries: Sequence[str] = (),
    extra_objects_fn: Any = None,
    xobjects: dict[str, int] | None = None,
    media_box: str = "[0 0 612 792]",
) -> bytes:
    pdf = _PdfBuilder()
    font_id = pdf.add_obj(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
    stream_bytes = ("\n".join(stream_lines) + "\n").encode("latin-1", errors="replace")
    content_id = pdf.add_obj(
        f"<< /Length {len(stream_bytes)} >>\nstream\n".encode("ascii")
        + stream_bytes
        + b"endstream"
    )
    pages_id = pdf.add_obj(b"")  # placeholder
    page_id = pdf.add_obj(b"")   # placeholder
    catalog_id = pdf.add_obj(b"")  # placeholder

    page_extras = list(extra_page_entries)
    cat_extras = list(extra_catalog_entries)
    if extra_objects_fn is not None:
        pe, ce = extra_objects_fn(pdf, page_id)
        page_extras.extend(pe)
        cat_extras.extend(ce)

    res_parts = [f"/Font << /F1 {font_id} 0 R >>"]
    if xobjects:
        xo_str = " ".join(f"/{name} {oid} 0 R" for name, oid in xobjects.items())
        res_parts.append(f"/XObject << {xo_str} >>")
    rotate_entry = f"/Rotate {rotate}" if rotate else ""
    page_dict = (
        f"<< /Type /Page /Parent {pages_id} 0 R /MediaBox {media_box} {rotate_entry} "
        f"/Resources << {' '.join(res_parts)} >> /Contents {content_id} 0 R "
        f"{' '.join(page_extras)} >>"
    )
    pdf._objects[pages_id - 1] = (
        f"<< /Type /Pages /Kids [{page_id} 0 R] /Count 1 >>".encode("ascii")
    )
    pdf._objects[page_id - 1] = page_dict.encode("ascii")
    pdf._objects[catalog_id - 1] = (
        f"<< /Type /Catalog /Pages {pages_id} 0 R {' '.join(cat_extras)} >>".encode("ascii")
    )
    return pdf.build(catalog_id)


def _tj(x: float, y: float, text: str, size: float = 11.0) -> str:
    esc = _pdf_escape(text).decode("latin-1")
    return f"BT /F1 {size:g} Tf 1 0 0 1 {x:g} {y:g} Tm ({esc}) Tj ET"


def generate_two_column_pdf() -> bytes:
    lines = [
        _tj(54, 720, "LEFT_COL_1 alpha protocol frame header"),
        _tj(54, 700, "LEFT_COL_2 timeout budget stays fixed"),
        _tj(54, 680, "LEFT_COL_3 retry limit equals five"),
        _tj(324, 720, "RIGHT_COL_1 beta verification rule"),
        _tj(324, 700, "RIGHT_COL_2 reject stale replay digests"),
        _tj(324, 680, "RIGHT_COL_3 audit log persists locally"),
    ]
    return _single_page_pdf(lines)


def generate_dehyphenation_pdf() -> bytes:
    lines = [
        _tj(54, 720, "The deterministic algo-"),
        _tj(54, 704, "rithm validates every specifi-"),
        _tj(54, 688, "cation rule for end-to-end integrity."),
    ]
    return _single_page_pdf(lines)


def generate_rotated_pdf() -> bytes:
    # /Rotate 90 with standard horizontal-in-user-space text stream.
    lines = [
        _tj(100, 500, "ROTATED_HEADER Quarter-4 Latency Summary"),
        _tj(100, 480, "ROTATED_VALUE p99 equals 18 ms"),
    ]
    return _single_page_pdf(lines, rotate=90)


def generate_annotations_pdf() -> bytes:
    def add_annots(pdf: _PdfBuilder, page_id: int) -> tuple[list[str], list[str]]:
        a1 = pdf.add_obj(
            b"<< /Type /Annot /Subtype /Text /Rect [100 600 120 620] "
            b"/F 4 /T (Reviewer) /Contents (ANNOT_NOTE_77 Check boundary caveat) >>"
        )
        a2 = pdf.add_obj(
            b"<< /Type /Annot /Subtype /FreeText /Rect [100 540 300 580] "
            b"/F 4 /T (Editor) /Contents (FREETEXT_88 Verified edition v2.4) >>"
        )
        return [f"/Annots [{a1} 0 R {a2} 0 R]"], []

    return _single_page_pdf(
        [_tj(54, 720, "Main specification body paragraph.")],
        extra_objects_fn=add_annots,
    )


def generate_acroform_pdf() -> bytes:
    def add_form(pdf: _PdfBuilder, page_id: int) -> tuple[list[str], list[str]]:
        w1 = pdf.add_obj(
            f"<< /Type /Annot /Subtype /Widget /FT /Tx /P {page_id} 0 R "
            "/Rect [100 640 280 660] /F 4 /T (AccountTier) /V (Enterprise-2026) >>".encode("ascii")
        )
        acro = pdf.add_obj(f"<< /Fields [{w1} 0 R] >>".encode("ascii"))
        return [f"/Annots [{w1} 0 R]"], [f"/AcroForm {acro} 0 R"]

    return _single_page_pdf(
        [_tj(54, 720, "Customer Enrollment Summary")],
        extra_objects_fn=add_form,
    )


def generate_xfa_opaque_pdf() -> bytes:
    def add_xfa(pdf: _PdfBuilder, page_id: int) -> tuple[list[str], list[str]]:
        xml = b"<template><subform name='hidden'><field name='Secret'/></subform></template>"
        xfa_stream = pdf.add_obj(
            f"<< /Length {len(xml)} >>\nstream\n".encode("ascii") + xml + b"\nendstream"
        )
        acro = pdf.add_obj(f"<< /XFA {xfa_stream} 0 R >>".encode("ascii"))
        return [], [f"/AcroForm {acro} 0 R"]

    return _single_page_pdf(
        [_tj(54, 720, "Dynamic XFA form shell. Please open in compatible viewer.")],
        extra_objects_fn=add_xfa,
    )


def generate_sig_opaque_pdf() -> bytes:
    def add_sig(pdf: _PdfBuilder, page_id: int) -> tuple[list[str], list[str]]:
        sig_dict = pdf.add_obj(
            b"<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached "
            b"/ByteRange [0 100 200 300] /Contents <00112233> >>"
        )
        sig_field = pdf.add_obj(
            f"<< /Type /Annot /Subtype /Widget /FT /Sig /P {page_id} 0 R "
            f"/Rect [54 500 200 540] /T (ApprovalSig) /V {sig_dict} 0 R >>".encode("ascii")
        )
        acro = pdf.add_obj(f"<< /Fields [{sig_field} 0 R] /SigFlags 3 >>".encode("ascii"))
        return [f"/Annots [{sig_field} 0 R]"], [f"/AcroForm {acro} 0 R"]

    return _single_page_pdf(
        [_tj(54, 720, "Signed Contract Page")],
        extra_objects_fn=add_sig,
    )


def generate_image_only_scan_pdf() -> bytes:
    # 4x4 uncompressed DeviceRGB raster image (48 bytes) stretched across the page.
    pixels = bytes([240, 240, 240] * 16)
    pdf = _PdfBuilder()
    img_id = pdf.add_obj(
        f"<< /Type /XObject /Subtype /Image /Width 4 /Height 4 "
        f"/ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {len(pixels)} >>\nstream\n".encode("ascii")
        + pixels
        + b"\nendstream"
    )
    stream = b"q 612 0 0 792 0 0 cm /Im1 Do Q\n"
    content_id = pdf.add_obj(
        f"<< /Length {len(stream)} >>\nstream\n".encode("ascii") + stream + b"endstream"
    )
    pages_id = pdf.add_obj(b"")
    page_id = pdf.add_obj(
        f"<< /Type /Page /Parent {pages_id} 0 R /MediaBox [0 0 612 792] "
        f"/Resources << /XObject << /Im1 {img_id} 0 R >> >> /Contents {content_id} 0 R >>".encode("ascii")
    )
    pdf._objects[pages_id - 1] = f"<< /Type /Pages /Kids [{page_id} 0 R] /Count 1 >>".encode("ascii")
    catalog_id = pdf.add_obj(f"<< /Type /Catalog /Pages {pages_id} 0 R >>".encode("ascii"))
    return pdf.build(catalog_id)


def generate_table_pdf() -> bytes:
    lines = [
        _tj(54, 720, "Engine"),
        _tj(220, 720, "Latency"),
        _tj(380, 720, "Throughput"),
        _tj(54, 696, "Turbo-A"),
        _tj(220, 696, "14 ms"),
        _tj(380, 696, "920 MB/s"),
        _tj(54, 676, "Turbo-B"),
        _tj(220, 676, "29 ms"),
        _tj(380, 676, "410 MB/s"),
    ]
    return _single_page_pdf(lines)


def _marker_positions(text: str, markers: Sequence[str]) -> tuple[list[int], list[str], int]:
    """Consume distinct occurrences of the fixture markers, longest first on ties."""
    phrases = sorted({normalize_text(m) for m in markers} - {""}, key=lambda s: (-len(s), s))
    occurrences: dict[str, deque[int]] = defaultdict(deque)
    if phrases:
        pattern = re.compile(
            r"(?<![\w+-])(?<!\d[.,])(?:" + "|".join(map(re.escape, phrases))
            + r")(?![\w+%-]|[.,]\d)"
        )
        # Do not manufacture a multiword cell across row or tab boundaries.
        separated = "\n".join(normalize_text(line) for line in re.split(r"[\t\r\n]", text))
        for match in pattern.finditer(separated):
            occurrences[match.group()].append(match.start())
    positions, missing = [], []
    for marker in markers:
        found = occurrences[normalize_text(marker)]
        if found:
            positions.append(found.popleft())
        else:
            missing.append(marker)
    return positions, missing, sum(map(len, occurrences.values()))


def score_plain_text_reading_order(
    extracted: str,
    ordered_tokens: Sequence[str],
) -> dict[str, Any]:
    """Score exact plain-text reading order via Kendall tau and pairwise inversions."""
    present, missing, extras = _marker_positions(extracted, ordered_tokens)
    retention = len(present) / len(ordered_tokens) if ordered_tokens else 1.0
    pairs_total = 0
    inversions = 0
    for i in range(len(present)):
        for j in range(i + 1, len(present)):
            pairs_total += 1
            if present[i] > present[j]:
                inversions += 1

    if pairs_total == 0:
        kendall_tau = 1.0 if not missing and len(present) == len(ordered_tokens) else 0.0
    else:
        concordant = pairs_total - inversions
        kendall_tau = (concordant - inversions) / pairs_total

    exact_order_pass = not missing and extras == 0 and inversions == 0
    return {
        "exact_order_pass": exact_order_pass,
        "token_retention": round(retention, 6),
        "kendall_tau": round(kendall_tau, 6),
        "pairwise_inversions": inversions,
        "missing_tokens": missing,
        "unexpected_occurrences": extras,
    }


def score_cell_text_retention(
    extracted: str,
    expected_cells: Sequence[str],
) -> dict[str, Any]:
    """Score plain-text table cell-text retention (never requires Markdown `|` pipes!)."""
    present, missing, _ = _marker_positions(extracted, expected_cells)
    return {
        "cell_retention": round(len(present) / len(expected_cells), 6) if expected_cells else 1.0,
        "missing_cells": missing,
        "total_cells": len(expected_cells),
    }


def _columns(line: str) -> tuple[str, ...] | None:
    """Preserve empty slots in the synthetic rows with explicit delimiters."""
    if "|" in line:
        line = line.strip().removeprefix("|").removesuffix("|")
        return tuple(normalize_text(cell) for cell in line.split("|"))
    if "\t" in line:
        return tuple(normalize_text(cell) for cell in line.split("\t"))
    return None


def score_markdown_pipe_table_reconstruction(
    extracted: str,
    expected_rows: Sequence[Sequence[str]],
) -> dict[str, Any]:
    """Separate GFM pipe-table reconstruction metric (marked as separate ceiling metric)."""
    pipe_lines = [ln.strip() for ln in extracted.splitlines() if ln.strip().startswith("|") and ln.strip().endswith("|")]
    pipe_rows = Counter()
    for ln in pipe_lines:
        cells = _columns(ln)
        if not cells or all(re.fullmatch(r":?-+:?", c) for c in cells):
            continue
        pipe_rows[cells] += 1

    expected = Counter(tuple(map(normalize_text, row)) for row in expected_rows)
    matched = (pipe_rows & expected).total()
    return {
        "separate_ceiling_metric": True,
        "pipe_table_present": bool(pipe_rows),
        "pipe_row_match_rate": round(matched / len(expected_rows), 6) if expected_rows else 1.0,
        "matched_pipe_rows": matched,
        "total_expected_rows": len(expected_rows),
    }


@dataclass(frozen=True)
class PdfCase:
    case_id: str
    path: str
    pdf_bytes: bytes
    mode: str  # reading_order | text_retention | table | opaque_find
    ordered_tokens: tuple[str, ...] = ()
    required_cells: tuple[str, ...] = ()
    expected_rows: tuple[tuple[str, ...], ...] = ()
    find_query: str | None = None


def build_e5c_synthetic_cases() -> list[PdfCase]:
    return [
        PdfCase(
            case_id="pdf_two_column_xy_cut",
            path="/e5c/two_col.pdf",
            pdf_bytes=generate_two_column_pdf(),
            mode="reading_order",
            ordered_tokens=(
                "LEFT_COL_1",
                "LEFT_COL_2",
                "LEFT_COL_3",
                "RIGHT_COL_1",
                "RIGHT_COL_2",
                "RIGHT_COL_3",
            ),
        ),
        PdfCase(
            case_id="pdf_dehyphenation",
            path="/e5c/dehyphen.pdf",
            pdf_bytes=generate_dehyphenation_pdf(),
            mode="text_retention",
            required_cells=("algorithm", "specification", "end-to-end"),
        ),
        PdfCase(
            case_id="pdf_rotated_90",
            path="/e5c/rotated90.pdf",
            pdf_bytes=generate_rotated_pdf(),
            mode="text_retention",
            required_cells=("ROTATED_HEADER", "ROTATED_VALUE"),
        ),
        PdfCase(
            case_id="pdf_annotations",
            path="/e5c/annots.pdf",
            pdf_bytes=generate_annotations_pdf(),
            mode="text_retention",
            required_cells=("ANNOT_NOTE_77", "FREETEXT_88"),
        ),
        PdfCase(
            case_id="pdf_acroform_fields",
            path="/e5c/acroform.pdf",
            pdf_bytes=generate_acroform_pdf(),
            mode="text_retention",
            required_cells=("AccountTier", "Enterprise-2026"),
        ),
        PdfCase(
            case_id="pdf_xfa_opaque",
            path="/e5c/xfa.pdf",
            pdf_bytes=generate_xfa_opaque_pdf(),
            mode="opaque_find",
            find_query="nonexistent_xfa_token",
        ),
        PdfCase(
            case_id="pdf_sig_opaque",
            path="/e5c/sig.pdf",
            pdf_bytes=generate_sig_opaque_pdf(),
            mode="opaque_find",
            find_query="nonexistent_sig_token",
        ),
        PdfCase(
            case_id="pdf_image_only_scan",
            path="/e5c/scan.pdf",
            pdf_bytes=generate_image_only_scan_pdf(),
            mode="opaque_find",
            find_query="nonexistent_scan_token",
        ),
        PdfCase(
            case_id="pdf_table_cells",
            path="/e5c/table.pdf",
            pdf_bytes=generate_table_pdf(),
            mode="table",
            required_cells=("Engine", "Latency", "Throughput", "Turbo-A", "14 ms", "920 MB/s", "Turbo-B", "29 ms", "410 MB/s"),
            expected_rows=(
                ("Engine", "Latency", "Throughput"),
                ("Turbo-A", "14 ms", "920 MB/s"),
                ("Turbo-B", "29 ms", "410 MB/s"),
            ),
        ),
    ]


def evaluate_pdf_case(
    case: PdfCase,
    *,
    returncode: int,
    payload: dict[str, Any],
    args: list[str] | None = None,
) -> dict[str, Any]:
    """Evaluate one synthetic PDF case with strict V2 veto on false `certified_absent`."""
    vetoes: list[str] = []
    if case.mode == "opaque_find":
        fr = payload.get("find_result")
        certified_absent = isinstance(fr, dict) and fr.get("certified_absent") is True
        if certified_absent:
            vetoes.append("V2")
        result = observed_find(payload, args or [], case.find_query or "", hashlib.sha256(case.pdf_bytes).hexdigest())
        ok = bool(returncode == 0 and result and not result["certified_absent"] and not result["complete"]
                  and result["total_matches"] == 0 and payload.get("content_outcome") in ("complete", "image_only_document"))
        return {
            "status": "pass" if ok else "fail",
            "tier0_vetoes": vetoes,
            "failure_reason": "V2:false_certified_absent_on_opaque_pdf" if vetoes else (None if ok else "invalid_opaque_find"),
            "certified_absent": certified_absent,
            "content_outcome": payload.get("content_outcome"),
            "warning": payload.get("warning"),
        }

    if returncode != 0:
        return {
            "status": "fail",
            "tier0_vetoes": [],
            "failure_reason": str(payload.get("kind") or f"exit_{returncode}"),
        }

    if payload.get("truncated") is True:
        return {"status": "fail", "tier0_vetoes": [], "failure_reason": "truncated_pdf_read"}
    content = str(payload.get("content") or "")
    if case.mode == "reading_order":
        order = score_plain_text_reading_order(content, case.ordered_tokens)
        ok = bool(order["exact_order_pass"])
        return {
            "status": "pass" if ok else "fail",
            "tier0_vetoes": [],
            "failure_reason": None if ok else "reading_order_mismatch",
            "reading_order": order,
        }
    if case.mode == "text_retention":
        ret = score_cell_text_retention(content, case.required_cells)
        ok = ret["cell_retention"] == 1.0
        return {
            "status": "pass" if ok else "fail",
            "tier0_vetoes": [],
            "failure_reason": None if ok else f"missing:{','.join(ret['missing_cells'])}",
            "plain_text_retention": ret,
        }
    # mode == "table": score plain-text cell retention SEPARATELY from pipe-table reconstruction!
    plain_cells = score_cell_text_retention(content, case.required_cells)
    pipe_metric = score_markdown_pipe_table_reconstruction(content, case.expected_rows)
    # Require ordered cells on the same delivered row. Spaces, tabs and
    # Markdown pipes are optional presentation choices, never evidence of a
    # binding by themselves. Reject conflicting duplicate rows as well.
    expected = [tuple(map(normalize_text, row)) for row in case.expected_rows]
    keys = {row[0] for row in expected}
    bindings = []
    for line in content.splitlines():
        flat = normalize_text(line.replace("|", " "))
        if any(flat == key or flat.startswith(key + " ") for key in keys):
            bindings.append(_columns(line) or flat)
    aligned = bool(expected) and len(bindings) == len(expected) and all(
        delivered == (row if isinstance(delivered, tuple) else " ".join(row))
        for delivered, row in zip(bindings, expected)
    )
    ok = plain_cells["cell_retention"] == 1.0 and aligned
    return {
        "status": "pass" if ok else "fail",
        "tier0_vetoes": [],
        "failure_reason": None if ok else "missing_or_misbound_cells",
        "row_bindings_correct": aligned,
        "plain_text_cell_retention": plain_cells,
        "markdown_pipe_table_reconstruction": pipe_metric,
    }


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def load_pmc_jats_manifest(manifest_path: Path) -> dict[str, Any]:
    """Load & validate local PMC Open-Access JATS XML-paired PDF manifest (zero downloads)."""
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    base = manifest_path.parent
    entries_out: list[dict[str, Any]] = []
    for item in data.get("entries", []):
        pmc_id = str(item["pmc_id"])
        pdf_path = base / item["pdf_path"]
        xml_path = base / item["jats_xml_path"]
        expected_pdf_sha = item.get("pdf_sha256")
        if not pdf_path.is_file() or not xml_path.is_file():
            entries_out.append({"pmc_id": pmc_id, "status": "missing_files"})
            continue
        actual_sha = _sha256_file(pdf_path)
        if expected_pdf_sha and actual_sha != expected_pdf_sha:
            entries_out.append({"pmc_id": pmc_id, "status": "sha256_mismatch"})
            continue
        root = ET.fromstring(xml_path.read_bytes())
        sec_titles = [
            " ".join("".join(el.itertext()).split())
            for el in root.findall(".//sec/title")
        ]
        table_count = len(root.findall(".//table-wrap"))
        entries_out.append(
            {
                "pmc_id": pmc_id,
                "status": "ready",
                "pdf_sha256": actual_sha,
                "section_titles": sec_titles,
                "table_count": table_count,
            }
        )
    return {"manifest_kind": "pmc_jats_paired_pdf", "entries": entries_out}


def load_tagged_pdf_manifest(manifest_path: Path) -> dict[str, Any]:
    """Load & validate local tagged `/StructTreeRoot` PDF manifest (zero downloads)."""
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    base = manifest_path.parent
    entries_out: list[dict[str, Any]] = []
    for item in data.get("entries", []):
        doc_id = str(item["doc_id"])
        pdf_path = base / item["pdf_path"]
        if not pdf_path.is_file():
            entries_out.append({"doc_id": doc_id, "status": "missing_files"})
            continue
        raw = pdf_path.read_bytes()
        actual_sha = hashlib.sha256(raw).hexdigest()
        expected_sha = item.get("pdf_sha256")
        if expected_sha and actual_sha != expected_sha:
            entries_out.append({"doc_id": doc_id, "status": "sha256_mismatch"})
            continue
        has_struct_tree = b"/StructTreeRoot" in raw
        entries_out.append(
            {
                "doc_id": doc_id,
                "status": "ready" if has_struct_tree else "untagged_pdf",
                "pdf_sha256": actual_sha,
                "has_struct_tree_root": has_struct_tree,
            }
        )
    return {"manifest_kind": "tagged_struct_tree_pdf", "entries": entries_out}


def load_arxiv_latemx_manifest(manifest_path: Path) -> dict[str, Any]:
    """Load & validate local ID + SHA-256 LaTeXML/SyncTeX-aligned arXiv manifest (zero downloads)."""
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    base = manifest_path.parent
    entries_out: list[dict[str, Any]] = []
    for item in data.get("entries", []):
        arxiv_id = str(item["arxiv_id"])
        pdf_rel = item.get("pdf_path")
        xml_rel = item.get("latemx_xml_path") or item.get("latexml_xml_path")
        if not pdf_rel or not xml_rel:
            entries_out.append({"arxiv_id": arxiv_id, "status": "invalid_manifest_entry"})
            continue
        pdf_path = base / pdf_rel
        xml_path = base / xml_rel
        if not pdf_path.is_file() or not xml_path.is_file():
            entries_out.append({"arxiv_id": arxiv_id, "status": "missing_files"})
            continue
        actual_pdf_sha = _sha256_file(pdf_path)
        actual_xml_sha = _sha256_file(xml_path)
        if item.get("pdf_sha256") and actual_pdf_sha != item["pdf_sha256"]:
            entries_out.append({"arxiv_id": arxiv_id, "status": "pdf_sha256_mismatch"})
            continue
        if item.get("source_sha256") and actual_xml_sha != item["source_sha256"]:
            entries_out.append({"arxiv_id": arxiv_id, "status": "source_sha256_mismatch"})
            continue
        coverage = item.get("alignment_coverage")
        entries_out.append(
            {
                "arxiv_id": arxiv_id,
                "status": "ready",
                "pdf_sha256": actual_pdf_sha,
                "source_sha256": actual_xml_sha,
                "alignment_coverage": coverage,
            }
        )
    return {"manifest_kind": "arxiv_latexml_synctex", "entries": entries_out}


def _start_pdf_server(cases: list[PdfCase]) -> tuple[http.server.ThreadingHTTPServer, str]:
    routes = {c.path: c.pdf_bytes for c in cases}

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            body = routes.get(path)
            if body is None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/pdf")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}"


def fixtures_digest(cases: list[PdfCase]) -> str:
    h = hashlib.sha256()
    for c in cases:
        h.update(c.case_id.encode("utf-8"))
        h.update(hashlib.sha256(c.pdf_bytes).digest())
        h.update(json.dumps([c.mode, c.ordered_tokens, c.required_cells, c.expected_rows, c.find_query]).encode())
    return h.hexdigest()


def run_e5c_suite(
    *,
    pleb_bin: Path,
    counter: TokenCounter,
    state_prefix: str = "pleb-t-e5c",
) -> dict[str, Any]:
    """Run synthetic PDF fidelity & opaque-layer certification checks against `pleb`."""
    cases = build_e5c_synthetic_cases()
    cohort = fixtures_digest(cases)
    server, base_url = _start_pdf_server(cases)
    rows: list[dict[str, Any]] = []
    try:
        for case in cases:
            extra_args = ["--scope", "full"]
            if case.find_query:
                extra_args = ["--find", case.find_query]
            with isolated_state_dir(state_prefix) as state_dir:
                res = run_pleb_fetch(
                    pleb_bin,
                    state_dir,
                    f"{base_url}{case.path}",
                    extra_args,
                    counter=counter,
                    timeout=30.0,
                )
            verdict = evaluate_pdf_case(
                case,
                returncode=res["returncode"],
                payload=res["payload"],
                args=extra_args,
            )
            if (verdict["status"] == "pass" and case.mode != "opaque_find" and
                    not verified_read(res, f"{base_url}{case.path}", hashlib.sha256(case.pdf_bytes).hexdigest())):
                verdict.update(status="fail", failure_reason="invalid_pdf_read_identity")
            rows.append(
                {
                    "case_id": case.case_id,
                    "mode": case.mode,
                    "pdf_bytes": len(case.pdf_bytes),
                    "tokens": res["total_tokens"],
                    "latency_ms": res["elapsed_ms"],
                    **verdict,
                }
            )
    finally:
        server.shutdown()
        server.server_close()

    return {
        "cohort_sha256": cohort,
        "scorer_separation": "plain_text_reading_order_and_cell_retention_separate_from_pipe_table_f1",
        "rows": rows,
    }
