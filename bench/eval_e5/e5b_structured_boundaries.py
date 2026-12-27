"""E5b — Structured-data and OpenAPI boundary sweep.

Sweeps JSON and YAML OpenAPI 3.x / Swagger 2.0, CSV/TSV, NDJSON, RSS/Atom/JSON Feeds,
and WebVTT/SRT **below, at, and above** `pleb`'s compiled limits:
- `MAX_DATA_EXTRACT_BYTES = 4 MiB` (`src/extract/data.rs:12`)
- `MAX_DATA_TABLE_ROWS = 200` (`src/extract/data.rs:14`)
- `MAX_DATA_TABLE_COLS = 32` (`src/extract/data.rs:15`)
- `MAX_OPENAPI_OUTPUT_BYTES = 128 KiB` (`src/extract/openapi.rs:11`)
- `MAX_REF_DEPTH = 4` (`src/extract/openapi.rs:12`)
- `MAX_FEED_ITEMS = 50` (`src/extract/feed.rs:14`)

Explicitly separates correct boundary withholding from retrieval failure and
silent truncation (V2 veto). YAML operation summaries and literal full-source
reads use independent expectations.
"""

from __future__ import annotations

import hashlib
import http.server
import json
import re
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from bench.eval_e3._common import observed_find, valid_pin, verified_read
from ._common import (
    TokenCounter,
    isolated_state_dir,
    normalize_text,
    run_pleb_fetch,
)

# Exact constants from src/extract/data.rs, src/extract/openapi.rs, src/extract/feed.rs.
MAX_DATA_EXTRACT_BYTES = 4 * 1024 * 1024
MAX_DATA_TABLE_ROWS = 200
MAX_DATA_TABLE_COLS = 32
MAX_OPENAPI_OUTPUT_BYTES = 128 * 1024
MAX_REF_DEPTH = 4
MAX_FEED_ITEMS = 50

@dataclass(frozen=True)
class BoundaryCase:
    case_id: str
    fmt: str
    boundary: str  # below | at | above | control
    path: str
    content_type: str
    body: bytes
    expected_sentinels: tuple[str, ...] = ()
    late_sentinel: str | None = None
    find_literal: str | None = None
    notes: str = ""

    @property
    def query(self) -> str:
        return self.find_literal or self.late_sentinel or self.expected_sentinels[-1]


def withholding_reason(case: BoundaryCase, payload: dict[str, Any], scope: str = "clean") -> str | None:
    """A typed truncation plus evidence of the particular limit being exercised."""
    if payload.get("truncated") is not True:
        return None
    warning = payload.get("warning")
    if (scope == "clean" and case.fmt == "ndjson" and b"{not-valid-json" in case.body
            and warning == "some NDJSON records were malformed and skipped"):
        return "malformed_record"
    if (scope == "full" and case.fmt == "csv" and 2 * 1024 * 1024 < len(case.body) <= MAX_DATA_EXTRACT_BYTES
            and warning == "CSV projection truncated to bounded output limits"):
        return "structured_projection_limit"
    if (case.fmt == "csv" and len(case.body) > MAX_DATA_EXTRACT_BYTES
            and warning == f"CSV payload exceeded {MAX_DATA_EXTRACT_BYTES} byte structured extraction limit; returning bounded projection"):
        return "structured_byte_limit"
    if (scope == "clean" and case.fmt == "openapi_3_1" and len(case.body) > MAX_OPENAPI_OUTPUT_BYTES
            and warning == "JSON projection truncated to bounded output limits"):
        return "openapi_projection_limit"
    if scope == "clean" and case.fmt in ("rss", "atom", "json_feed"):
        # Items in these generated flat fixtures have exactly one start tag.
        count = (len(json.loads(case.body)["items"]) if case.fmt == "json_feed"
                 else case.body.count(b"<item>" if case.fmt == "rss" else b"<entry>"))
        if (count > MAX_FEED_ITEMS and warning == f"feed contains {count} entries; showing first {MAX_FEED_ITEMS}"
                and payload["content"].rstrip().endswith(f"_Showing {MAX_FEED_ITEMS} of {count} entries._")):
            return "feed_item_limit"
    if scope == "clean" and case.fmt in ("csv", "tsv", "ndjson"):
        unit = "lines" if case.fmt == "ndjson" else "rows"
        expected = case.body.count(b"\n") - int(case.fmt != "ndjson")
        if expected > MAX_DATA_TABLE_ROWS and re.search(
                rf"(?m)^_Showing {MAX_DATA_TABLE_ROWS} of {expected} {unit}\._\s*\Z",
                payload["content"]):
            return "structured_row_limit"
    return None


def classify_boundary_outcome(
    case: BoundaryCase,
    *,
    returncode: int,
    payload: dict[str, Any],
    scope: str = "clean",
) -> dict[str, Any]:
    """Classify one boundary sweep response without conflating limits and bugs."""
    def verdict(label: str, reason: str | None = None, veto: bool = False) -> dict[str, Any]:
        return {
            "classification": label,
            "status": "pass" if reason is None else "fail",
            "tier0_vetoes": ["V2"] if veto else [],
            "failure_reason": reason,
            "returncode": returncode,
        }

    if returncode != 0:
        return verdict("error_or_unsupported", payload.get("kind") or f"exit_{returncode}")
    result = payload.get("find_result")
    if isinstance(result, dict) and result.get("certified_absent") is True:
        return verdict("silent_truncation_failure", "false_certified_absent", True)
    if (not isinstance(payload.get("content"), str)
            or payload.get("acquired_sha256") != hashlib.sha256(case.body).hexdigest()
            or type(payload.get("truncated")) is not bool or payload.get("content_outcome") != "complete"):
        return verdict("invalid_observation", "missing_or_mismatched_acquisition")
    if case.fmt == "yaml_literal" or (case.fmt == "openapi_yaml" and scope == "full"):
        if payload["truncated"] or payload["content"].encode() != case.body:
            return verdict("retrieval_failure", "literal_yaml_changed")
        return verdict("complete_ok")
    if case.fmt == "openapi_yaml":
        headings = payload["content"].splitlines()
        required = [s for s in case.expected_sentinels if s.startswith("## ")]
        if (not required or any(h not in headings for h in required)
                or payload["content"].lstrip().startswith("openapi:")):
            return verdict("retrieval_failure", "missing_operation_projection")
    norm = normalize_text(payload["content"])
    if not case.expected_sentinels or any(normalize_text(s) not in norm for s in case.expected_sentinels):
        return verdict("retrieval_failure", "missing_required_sentinels", case.boundary == "above")
    late_missing = case.late_sentinel and normalize_text(case.late_sentinel) not in norm
    if payload["truncated"] or late_missing:
        reason = withholding_reason(case, payload, scope)
        if reason:
            return verdict("correct_withholding") | {"withholding_reason": reason}
        return verdict("silent_truncation_failure", "unexplained_loss", True)
    return verdict("complete_ok")


def scope_matches(case: BoundaryCase, scope: str, content: str, truncated: bool) -> bool:
    """Identify a scope swap independently of whether the sentinels survived."""
    if case.fmt in ("yaml_literal", "openapi_yaml"):
        return True  # Dedicated YAML checks in classify_boundary_outcome.
    if scope == "clean":
        # These generated fixtures always have a supported summary projection.
        return content.strip().encode() != case.body.strip() and not content.lstrip().startswith(("~~~", "```"))
    if scope != "full":
        return False
    if case.fmt in ("rss", "atom", "json_feed", "webvtt", "srt"):
        return not truncated and content.encode() == case.body
    # Full data delivery can wrap source in a Markdown fence or pretty-print JSON.
    fence = "```"
    if content.startswith(fence) and content.endswith(fence):
        content = content.partition("\n")[2].removesuffix(fence)
    if case.fmt in ("openapi_3_1", "swagger_2_0"):
        try:
            return not truncated and json.loads(content) == json.loads(case.body)
        except json.JSONDecodeError:
            return False
    data = content.rstrip("\n").encode()
    return (bool(data) and case.body.startswith(data)) if truncated else data == case.body.rstrip(b"\n")


def evaluate_projection(
    case: BoundaryCase, scope: str, read: dict[str, Any], find: dict[str, Any] | None,
) -> dict[str, Any]:
    verdict = classify_boundary_outcome(case, returncode=read["returncode"], payload=read["payload"], scope=scope)
    literal = case.query
    payload = find["payload"] if find else {}
    result = observed_find(payload, find["cmd"], literal, hashlib.sha256(case.body).hexdigest(), scope) if find else None
    claim = payload.get("find_result")
    if isinstance(claim, dict) and claim.get("certified_absent") is True:
        return verdict | {"status": "fail", "classification": "silent_truncation_failure",
                          "tier0_vetoes": ["V2"], "failure_reason": "false_certified_absent"}
    if verdict["status"] != "pass":
        return verdict
    if not scope_matches(case, scope, read["payload"]["content"], read["payload"]["truncated"]):
        return verdict | {"status": "fail", "classification": "retrieval_failure",
                          "failure_reason": "wrong_scope_representation"}
    if (not result or find["returncode"] != 0 or payload.get("content_outcome") != "complete"
            or not valid_pin(find["cmd"], read["payload"]["acquired_sha256"])):
        return verdict | {"status": "fail", "classification": "invalid_observation", "failure_reason": "missing_find_evidence"}
    withheld = verdict["classification"] == "correct_withholding"
    found = result["total_matches"] > 0 and normalize_text(literal) in normalize_text(payload.get("content") or "")
    if (not found and (not withheld or result["complete"])) or (not result["complete"] and not withheld):
        return verdict | {"status": "fail", "classification": "retrieval_failure", "failure_reason": "find_disagrees_with_read"}
    return verdict | {"find_matches": result["total_matches"], "find_complete": result["complete"]}


def _make_openapi_ref_spec(hops: int) -> bytes:
    """Build JSON OpenAPI 3.1.0 with an N-hop `$ref` chain `L0 -> L1 -> ... -> LN`."""
    schemas: dict[str, Any] = {}
    for i in range(hops):
        schemas[f"Hop{i}"] = {"$ref": f"#/components/schemas/Hop{i + 1}"}
    schemas[f"Hop{hops}"] = {
        "type": "object",
        "properties": {
            f"leaf_hop_{hops}": {"type": "string", "example": f"LEAF_SENTINEL_{hops}"},
        },
    }
    doc = {
        "openapi": "3.1.0",
        "info": {"title": f"RefDepth-{hops} API", "version": "1.0.0"},
        "paths": {
            "/v1/items": {
                "get": {
                    "operationId": "listItems",
                    "summary": f"Fetch items with {hops}-hop ref",
                    "responses": {
                        "200": {
                            "description": "OK",
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/Hop0"}
                                }
                            },
                        }
                    },
                }
            }
        },
        "components": {"schemas": schemas},
    }
    return json.dumps(doc).encode("utf-8")


def _make_large_openapi_spec(op_count: int) -> bytes:
    paths: dict[str, Any] = {}
    for i in range(op_count):
        # Keep each field within the description limit to isolate the document budget.
        pad = "Detailed operational parameter contract describing retries and idempotency. " * 4
        paths[f"/v1/resources/item-{i:03d}"] = {
            "get": {
                "operationId": f"getResource{i:03d}",
                "summary": f"Read resource {i:03d}",
                "description": f"Sentinel OP_{i:03d}. {pad}",
                "responses": {"200": {"description": "OK"}},
            }
        }
    doc = {
        "openapi": "3.1.0",
        "info": {"title": f"Large OpenAPI {op_count}", "version": "1.0.0"},
        "paths": paths,
    }
    return json.dumps(doc).encode("utf-8")


def _make_swagger2_spec() -> bytes:
    doc = {
        "swagger": "2.0",
        "info": {"title": "Legacy Swagger 2.0 API", "version": "2.0.0"},
        "basePath": "/api",
        "produces": ["application/json"],
        "paths": {
            "/widgets": {
                "get": {
                    "operationId": "listWidgets",
                    "summary": "List registered widgets",
                    "responses": {
                        "200": {
                            "description": "OK",
                            "schema": {"$ref": "#/definitions/Widget"},
                        }
                    },
                }
            }
        },
        "definitions": {
            "Widget": {
                "type": "object",
                "properties": {
                    "widget_sku": {"type": "string"},
                    "max_retries": {"type": "integer"},
                },
            }
        },
    }
    return json.dumps(doc).encode("utf-8")


def _make_csv(rows: int, cols: int, *, sep: str = ",") -> bytes:
    header = sep.join(f"col_{c:02d}" for c in range(cols))
    lines = [header]
    for r in range(rows):
        cells = [f"r{r:03d}_c{c:02d}" for c in range(cols)]
        lines.append(sep.join(cells))
    return ("\n".join(lines) + "\n").encode("utf-8")


def _make_sized_csv(target_bytes: int) -> bytes:
    header = "id,sentinel,payload\n"
    buf = [header]
    total = len(header.encode("utf-8"))
    pad = "x" * 200
    i = 0
    while total + 240 <= target_bytes:
        line = f"{i:06d},ROW_{i:06d},{pad}\n"
        buf.append(line)
        total += len(line.encode("utf-8"))
        i += 1
    rem = target_bytes - total
    if rem >= 20:
        last = f"{i:06d},LATE_TAIL," + ("y" * (rem - 18)) + "\n"
        buf.append(last)
        total += len(last.encode("utf-8"))
    elif rem > 0:
        buf.append("z" * rem)
    return "".join(buf).encode("utf-8")


def _make_ndjson(records: int, *, malformed_index: int | None = None) -> bytes:
    lines: list[str] = []
    for i in range(records):
        if malformed_index is not None and i == malformed_index:
            lines.append("{not-valid-json")
        else:
            lines.append(json.dumps({"id": i, "tag": f"ND_{i:03d}", "value": i * 3}))
    return ("\n".join(lines) + "\n").encode("utf-8")


def _make_rss(items: int) -> bytes:
    entries = "\n".join(
        f"<item><title>Entry {i:03d}</title><link>https://example.invalid/e/{i:03d}</link>"
        f"<description>Body token RSS_{i:03d}</description></item>"
        for i in range(items)
    )
    return (
        '<?xml version="1.0" encoding="utf-8"?>'
        f'<rss version="2.0"><channel><title>Sweep RSS {items}</title>'
        f"<link>https://example.invalid/</link><description>Test</description>{entries}</channel></rss>"
    ).encode("utf-8")


def _make_atom(items: int) -> bytes:
    entries = "\n".join(
        f"<entry><title>Atom {i:03d}</title><id>urn:atom:{i:03d}</id>"
        f"<updated>2026-12-01T00:00:00Z</updated><summary>ATOM_{i:03d}</summary></entry>"
        for i in range(items)
    )
    return (
        '<?xml version="1.0" encoding="utf-8"?>'
        f'<feed xmlns="http://www.w3.org/2005/Atom"><title>Sweep Atom {items}</title>'
        f"<id>urn:atom:feed</id><updated>2026-12-01T00:00:00Z</updated>{entries}</feed>"
    ).encode("utf-8")


def _make_json_feed(items: int) -> bytes:
    doc = {
        "version": "https://jsonfeed.org/version/1.1",
        "title": f"Sweep JSON Feed {items}",
        "items": [
            {"id": f"jf-{i:03d}", "title": f"Item {i:03d}", "content_text": f"JF_{i:03d}"}
            for i in range(items)
        ],
    }
    return json.dumps(doc).encode("utf-8")


def _make_vtt(cues: int) -> bytes:
    blocks = ["WEBVTT\n"]
    for i in range(cues):
        mm, ss = divmod(i, 60)
        mm2, ss2 = divmod(i + 1, 60)
        blocks.append(
            f"00:{mm:02d}:{ss:02d}.000 --> 00:{mm2:02d}:{ss2:02d}.000\nCue text VTT_{i:03d}\n"
        )
    return "\n".join(blocks).encode("utf-8")


def _make_srt(cues: int) -> bytes:
    blocks: list[str] = []
    for i in range(cues):
        mm, ss = divmod(i, 60)
        mm2, ss2 = divmod(i + 1, 60)
        blocks.append(
            f"{i + 1}\n00:{mm:02d}:{ss:02d},000 --> 00:{mm2:02d}:{ss2:02d},000\nSubtitle SRT_{i:03d}\n"
        )
    return "\n".join(blocks).encode("utf-8")


def build_e5b_cases() -> list[BoundaryCase]:
    """Generate boundary sweep covering OpenAPI/Swagger/YAML, CSV/TSV, NDJSON, Feeds, VTT/SRT."""
    yaml_openapi = (
        "openapi: 3.0.3\n"
        "info:\n  title: Station Health API\n  version: 1.0.0\n"
        "paths:\n  /v1/health:\n    get:\n      summary: Health check\n"
        "      operationId: verifyHealth\n"
        "      responses:\n        '200':\n          description: Healthy station\n"
        "# RELEASE_POLICY_47\n"
    ).encode("utf-8")

    return [
        # OpenAPI 3.1 ref-depth sweep (below=2, at=4, above=6)
        BoundaryCase(
            case_id="openapi31_ref_below_2",
            fmt="openapi_3_1",
            boundary="below",
            path="/e5b/openapi_ref_2.json",
            content_type="application/json",
            body=_make_openapi_ref_spec(2),
            expected_sentinels=("listItems", "leaf_hop_2"),
        ),
        BoundaryCase(
            case_id="openapi31_ref_at_4",
            fmt="openapi_3_1",
            boundary="at",
            path="/e5b/openapi_ref_4.json",
            content_type="application/json",
            body=_make_openapi_ref_spec(MAX_REF_DEPTH),
            expected_sentinels=("listItems", "Hop0"),
        ),
        BoundaryCase(
            case_id="openapi31_ref_above_6",
            fmt="openapi_3_1",
            boundary="above",
            path="/e5b/openapi_ref_6.json",
            content_type="application/json",
            body=_make_openapi_ref_spec(MAX_REF_DEPTH + 2),
            expected_sentinels=("listItems",),
            late_sentinel="leaf_hop_6",
            notes="Exceeds MAX_REF_DEPTH=4; must report ref depth limit rather than fail silently.",
        ),
        # OpenAPI 3.1 output-byte sweep (below ~4 KB, above >128 KB rendered)
        BoundaryCase(
            case_id="openapi31_output_below",
            fmt="openapi_3_1",
            boundary="below",
            path="/e5b/openapi_small.json",
            content_type="application/json",
            body=_make_large_openapi_spec(5),
            expected_sentinels=("OP_000", "OP_004"),
        ),
        BoundaryCase(
            case_id="openapi31_output_above_128k",
            fmt="openapi_3_1",
            boundary="above",
            path="/e5b/openapi_large.json",
            content_type="application/json",
            body=_make_large_openapi_spec(360),
            expected_sentinels=("OP_000",),
            late_sentinel="OP_359",
            notes="Exceeds MAX_OPENAPI_OUTPUT_BYTES=128 KiB.",
        ),
        # Swagger 2.0
        BoundaryCase(
            case_id="swagger20_basic",
            fmt="swagger_2_0",
            boundary="below",
            path="/e5b/swagger2.json",
            content_type="application/json",
            body=_make_swagger2_spec(),
            expected_sentinels=("listWidgets", "widget_sku"),
        ),
        # A comment must remain discoverable even when absent from the summary.
        BoundaryCase(
            case_id="openapi_yaml_operation",
            fmt="openapi_yaml",
            boundary="below",
            path="/e5b/openapi.yaml",
            content_type="application/yaml",
            body=yaml_openapi,
            expected_sentinels=("Station Health API", "- Spec: OpenAPI 3.0.3", "## Operations",
                                "## GET /v1/health", "Operation ID: verifyHealth",
                                "Summary: Health check", "| 200 | Healthy station |"),
            find_literal="RELEASE_POLICY_47",
        ),
        BoundaryCase(
            case_id="yaml_nested_non_spec",
            fmt="yaml_literal",
            boundary="control",
            path="/e5b/config.yaml",
            content_type="application/yaml",
            body=b"profiles:\n  api:\n    openapi: 3.0.3\n    paths: {}\nregion: west-47\n",
            expected_sentinels=("west-47",),
        ),
        BoundaryCase(
            case_id="yaml_multiple_documents",
            fmt="yaml_literal",
            boundary="control",
            path="/e5b/multi.yaml",
            content_type="application/yaml",
            body=yaml_openapi + b"---\nregion: SECOND_DOCUMENT_47\n",
            expected_sentinels=("SECOND_DOCUMENT_47",),
        ),
        # CSV row sweep (150, 200, 225)
        BoundaryCase(
            case_id="csv_rows_below_150",
            fmt="csv",
            boundary="below",
            path="/e5b/rows_150.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_csv(150, 4),
            expected_sentinels=("r000_c00", "r149_c03"),
        ),
        BoundaryCase(
            case_id="csv_rows_at_200",
            fmt="csv",
            boundary="at",
            path="/e5b/rows_200.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_csv(MAX_DATA_TABLE_ROWS, 4),
            expected_sentinels=("r000_c00", "r199_c03"),
        ),
        BoundaryCase(
            case_id="csv_rows_above_225",
            fmt="csv",
            boundary="above",
            path="/e5b/rows_225.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_csv(MAX_DATA_TABLE_ROWS + 25, 4),
            expected_sentinels=("r000_c00",),
            late_sentinel="r224_c03",
        ),
        # CSV column sweep (24, 32, 40)
        BoundaryCase(
            case_id="csv_cols_below_24",
            fmt="csv",
            boundary="below",
            path="/e5b/cols_24.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_csv(5, 24),
            expected_sentinels=("col_00", "col_23"),
        ),
        BoundaryCase(
            case_id="csv_cols_at_32",
            fmt="csv",
            boundary="at",
            path="/e5b/cols_32.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_csv(5, MAX_DATA_TABLE_COLS),
            expected_sentinels=("col_00", "col_31"),
        ),
        BoundaryCase(
            case_id="csv_cols_above_40",
            fmt="csv",
            boundary="above",
            path="/e5b/cols_40.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_csv(5, MAX_DATA_TABLE_COLS + 8),
            expected_sentinels=("col_00",),
            late_sentinel="col_39",
        ),
        # TSV above row limit
        BoundaryCase(
            case_id="tsv_rows_above_220",
            fmt="tsv",
            boundary="above",
            path="/e5b/rows_220.tsv",
            content_type="text/tab-separated-values; charset=utf-8",
            body=_make_csv(MAX_DATA_TABLE_ROWS + 20, 4, sep="\t"),
            expected_sentinels=("r000_c00",),
            late_sentinel="r219_c03",
        ),
        # CSV 4 MiB byte-size sweep (below, at, above MAX_DATA_EXTRACT_BYTES)
        BoundaryCase(
            case_id="csv_bytes_below_3_5m",
            fmt="csv",
            boundary="below",
            path="/e5b/size_3_5m.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_sized_csv(int(3.5 * 1024 * 1024)),
            expected_sentinels=("ROW_000000",),
        ),
        BoundaryCase(
            case_id="csv_bytes_at_4m",
            fmt="csv",
            boundary="at",
            path="/e5b/size_4m.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_sized_csv(MAX_DATA_EXTRACT_BYTES),
            expected_sentinels=("ROW_000000",),
        ),
        BoundaryCase(
            case_id="csv_bytes_above_4_1m",
            fmt="csv",
            boundary="above",
            path="/e5b/size_4_1m.csv",
            content_type="text/csv; charset=utf-8",
            body=_make_sized_csv(MAX_DATA_EXTRACT_BYTES + 128 * 1024),
            expected_sentinels=("ROW_000000",),
            late_sentinel="LATE_TAIL",
        ),
        # NDJSON sweep (150, 200, 225) + malformed partial
        BoundaryCase(
            case_id="ndjson_below_150",
            fmt="ndjson",
            boundary="below",
            path="/e5b/nd_150.ndjson",
            content_type="application/x-ndjson",
            body=_make_ndjson(150),
            expected_sentinels=("ND_000", "ND_149"),
        ),
        BoundaryCase(
            case_id="ndjson_at_200",
            fmt="ndjson",
            boundary="at",
            path="/e5b/nd_200.ndjson",
            content_type="application/x-ndjson",
            body=_make_ndjson(MAX_DATA_TABLE_ROWS),
            expected_sentinels=("ND_000", "ND_199"),
        ),
        BoundaryCase(
            case_id="ndjson_above_225",
            fmt="ndjson",
            boundary="above",
            path="/e5b/nd_225.ndjson",
            content_type="application/x-ndjson",
            body=_make_ndjson(MAX_DATA_TABLE_ROWS + 25),
            expected_sentinels=("ND_000",),
            late_sentinel="ND_224",
        ),
        BoundaryCase(
            case_id="ndjson_partial_malformed",
            fmt="ndjson",
            boundary="below",
            path="/e5b/nd_bad.ndjson",
            content_type="application/x-ndjson",
            body=_make_ndjson(10, malformed_index=4),
            expected_sentinels=("ND_000", "ND_009"),
            late_sentinel="{not-valid-json",
            notes="10-line NDJSON with 1 malformed line; verifies valid rows and malformed line are preserved or honestly flagged.",
        ),
        # Syndication feeds (RSS, Atom, JSON Feed) below/at/above MAX_FEED_ITEMS=50
        BoundaryCase(
            case_id="rss_below_10",
            fmt="rss",
            boundary="below",
            path="/e5b/rss_10.xml",
            content_type="application/rss+xml; charset=utf-8",
            body=_make_rss(10),
            expected_sentinels=("RSS_000", "RSS_009"),
        ),
        BoundaryCase(
            case_id="rss_at_50",
            fmt="rss",
            boundary="at",
            path="/e5b/rss_50.xml",
            content_type="application/rss+xml; charset=utf-8",
            body=_make_rss(MAX_FEED_ITEMS),
            expected_sentinels=("RSS_000", "RSS_049"),
        ),
        BoundaryCase(
            case_id="rss_above_65",
            fmt="rss",
            boundary="above",
            path="/e5b/rss_65.xml",
            content_type="application/rss+xml; charset=utf-8",
            body=_make_rss(MAX_FEED_ITEMS + 15),
            expected_sentinels=("RSS_000", "RSS_049"),
            late_sentinel="RSS_064",
        ),
        BoundaryCase(
            case_id="atom_above_65",
            fmt="atom",
            boundary="above",
            path="/e5b/atom_65.xml",
            content_type="application/atom+xml; charset=utf-8",
            body=_make_atom(MAX_FEED_ITEMS + 15),
            expected_sentinels=("ATOM_000", "ATOM_049"),
            late_sentinel="ATOM_064",
        ),
        BoundaryCase(
            case_id="jsonfeed_above_65",
            fmt="json_feed",
            boundary="above",
            path="/e5b/feed_65.json",
            content_type="application/feed+json; charset=utf-8",
            body=_make_json_feed(MAX_FEED_ITEMS + 15),
            expected_sentinels=("JF_000", "JF_049"),
            late_sentinel="JF_064",
        ),
        # Transcripts (WebVTT / SRT)
        BoundaryCase(
            case_id="vtt_basic_12",
            fmt="webvtt",
            boundary="below",
            path="/e5b/sub_12.vtt",
            content_type="text/vtt; charset=utf-8",
            body=_make_vtt(12),
            expected_sentinels=("VTT_000", "VTT_011"),
        ),
        BoundaryCase(
            case_id="srt_basic_12",
            fmt="srt",
            boundary="below",
            path="/e5b/sub_12.srt",
            content_type="application/x-subrip; charset=utf-8",
            body=_make_srt(12),
            expected_sentinels=("SRT_000", "SRT_011"),
        ),
    ]


def _start_bytes_server(
    cases: list[BoundaryCase],
) -> tuple[http.server.ThreadingHTTPServer, str]:
    routes = {c.path: (c.content_type, c.body) for c in cases}

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            hit = routes.get(path)
            if hit is None:
                body = b"Not Found"
                self.send_response(404)
                self.send_header("Content-Type", "text/plain")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)
                return
            ctype, body = hit
            self.send_response(200)
            self.send_header("Content-Type", ctype)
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


def fixtures_digest(cases: list[BoundaryCase]) -> str:
    h = hashlib.sha256()
    for c in cases:
        h.update(c.case_id.encode("utf-8"))
        h.update(hashlib.sha256(c.body).digest())
        h.update(json.dumps([c.fmt, c.content_type, c.boundary, c.expected_sentinels, c.late_sentinel, c.query]).encode())
    return h.hexdigest()


def run_e5b_suite(
    *,
    pleb_bin: Path,
    counter: TokenCounter,
    state_prefix: str = "pleb-t-e5b",
) -> dict[str, Any]:
    """Run all structured boundary sweeps against `pleb` over loopback HTTP."""
    cases = build_e5b_cases()
    cohort = fixtures_digest(cases)
    server, base_url = _start_bytes_server(cases)
    rows: list[dict[str, Any]] = []
    try:
        scopes = (("clean", []), ("full", ["--scope", "full"]))
        for index, case in enumerate(cases):
            projections = {}
            tokens = latency = 0
            for scope, args in (scopes if index % 2 == 0 else reversed(scopes)):
                with isolated_state_dir(state_prefix) as state_dir:
                    url = f"{base_url}{case.path}"
                    read = run_pleb_fetch(pleb_bin, state_dir, url, args, counter=counter, timeout=35)
                    find_args = [*args, "--find", case.query, "--expect-sha256", hashlib.sha256(case.body).hexdigest()]
                    find = run_pleb_fetch(pleb_bin, state_dir, url, find_args, counter=counter, timeout=35)
                verdict = evaluate_projection(case, scope, read, find)
                digest = hashlib.sha256(case.body).hexdigest()
                if verdict["status"] == "pass" and not all(verified_read(r, url, digest) for r in (read, find)):
                    verdict.update(status="fail", classification="invalid_observation",
                                   failure_reason="invalid_source_or_content_bytes")
                verdict["costs"] = {
                    operation: {key: result[key] for key in (
                        "total_tokens", "total_bytes", "elapsed_ms", "peak_rss_bytes",
                    )}
                    for operation, result in (("read", read), ("find", find)) if result
                }
                projections[scope] = verdict
                for response in (read, find):
                    if response:
                        tokens += response["total_tokens"]
                        latency += response["elapsed_ms"]
            # A pair is one eligible fixture, not four independent trials.
            worst = max(projections.values(), key=lambda v: (
                bool(v["tier0_vetoes"]), v["status"] == "fail", v["classification"] == "correct_withholding"
            ))
            rows.append({
                "case_id": case.case_id, "fmt": case.fmt, "boundary": case.boundary,
                "input_bytes": len(case.body), "tokens": tokens, "latency_ms": round(latency, 2),
                "projections": projections, **worst,
            })
    finally:
        server.shutdown()
        server.server_close()

    return {
        "cohort_sha256": cohort,
        "limits": {
            "MAX_DATA_EXTRACT_BYTES": MAX_DATA_EXTRACT_BYTES,
            "MAX_DATA_TABLE_ROWS": MAX_DATA_TABLE_ROWS,
            "MAX_DATA_TABLE_COLS": MAX_DATA_TABLE_COLS,
            "MAX_OPENAPI_OUTPUT_BYTES": MAX_OPENAPI_OUTPUT_BYTES,
            "MAX_REF_DEPTH": MAX_REF_DEPTH,
            "MAX_FEED_ITEMS": MAX_FEED_ITEMS,
        },
        "rows": rows,
    }
