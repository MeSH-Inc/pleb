"""Offline W7 row study with paired values, declaration swaps and origin controls.

Run with python3 -m bench.structural.relationship_study --pleb-bin PATH --out FILE.
Add --dev-panel-out FILE to compare the existing E2 developer panel separately.
Only synthetic inputs are used. The source-assisted repetition control renders
HTML spans into a copy of delivered Markdown. It is a hypothetical delivery
format, not evidence that an agent can recover those spans from Markdown.
"""
from __future__ import annotations

import argparse
from collections import defaultdict
from dataclasses import asdict, dataclass
import json
from pathlib import Path
import re
import statistics
import subprocess
from time import perf_counter_ns

from bench import eval_contract as ec
from bench.eval_contract import run_child
from bench.structural._match import strip_inline_markup
from bench.structural.dev_docs_panel import PanelPage, build_panel, panel_sha256
from bench.structural.tables import _expand_grid, extract_tables

ARMS = ("markdown", "fill-down", "source-repeated", "structure-text", "structure")
VERSION = "w7-relationships-v3"


@dataclass(frozen=True)
class Case:
    case_id: str
    family: str
    origin: str
    intervention: str
    source: str
    labels: tuple[str, str, str]
    answer: tuple[str, str, str]


def panel() -> list[Case]:
    """The answer order is group, first named quantity, second named quantity."""
    cases = []
    for family, heading, labels, group, prior, values in (
        ("limits", "Plan limits", ("Zone", "QPS", "Burst"), "EU", ("7", "13"), ("17", "83")),
        ("transfer", "東京 配送", ("倉庫", "通常", "急行"), "北 🚲", ("32", "15"), ("54", "21")),
    ):
        first, second = values
        # Each intervention preserves every token in the quantities. A header
        # swap additionally preserves their exact locations in the projection.
        for origin, attr, continuation, expected in (
            ("inherited", ' rowspan="2"', "", group),
            ("blank", "", '<td headers="g"></td>', ""),
            ("repeated", "", f'<td headers="g">{group}</td>', group),
        ):
            for change, physical, refs, logical in (
                ("base", (first, second), ("a", "b"), (first, second)),
                ("values", (second, first), ("a", "b"), (second, first)),
                ("headers", (first, second), ("b", "a"), (second, first)),
            ):
                head = "".join(f'<th id="{key}" scope="col">{label}</th>'
                               for key, label in zip("gab", labels))
                cells = "".join(f'<td headers="{key}">{v}</td>'
                                for key, v in zip(refs, physical))
                table = (
                    f"<table><thead><tr>{head}</tr></thead><tbody>"
                    f'<tr><td headers="g"{attr}>{group}</td>'
                    f'<td headers="a">{prior[0]}</td><td headers="b">{prior[1]}</td></tr>'
                    f"<tr>{continuation}{cells}</tr></tbody></table>"
                )
                if family == "transfer":
                    table = f'<section lang="ja"><div class="matrix">{table}</div></section>'
                source = f"<main><h1>{heading}</h1>{table}</main>"
                cases.append(Case(f"{family}-{origin}-{change}", family, origin,
                                  change, source, labels, (expected, *logical)))
    return cases


@dataclass(frozen=True)
class Reply:
    payload: dict
    wire_bytes: int
    elapsed_us: int
    error: str | None = None
    peak_rss_bytes: int | None = None
    streams: tuple[bytes, bytes] | None = None


def extract_command(binary: Path, source: str, limit: int, selector: str | None, url: str | None,
                    find: str | None, *, as_json: bool) -> list[str]:
    command = [str(binary), *(["--json"] if as_json else []), "extract", "-", "--content-type", "text/html",
               "--scope", "clean", "--max-bytes", str(limit)]
    if url:
        command.extend(["--url", url])
    if find:
        command.extend(["--find", find, "--expect-sha256", ec.sha256_bytes(source.encode())])
    if selector:
        command.extend(["--structure", selector])
    return command


def invoke(binary: Path, state: Path, source: str, limit: int, selector: str | None = None,
           *, url: str | None = None, find: str | None = None,
           keep_streams: bool = False) -> Reply:
    command = extract_command(binary, source, limit, selector, url, find, as_json=True)
    start = perf_counter_ns()
    try:
        proc, rss = run_child(command, state=state, data=source.encode(), env=ec.pleb_env(state))
    except subprocess.TimeoutExpired:
        return Reply({}, 0, (perf_counter_ns() - start) // 1000, "timeout")
    elapsed = (perf_counter_ns() - start) // 1000
    size = len(proc.stdout) + len(proc.stderr)
    if proc.returncode:
        return Reply({}, size, elapsed, f"cli_exit_{proc.returncode}", rss)
    try:
        payload = json.loads(proc.stdout)
        if not isinstance(payload, dict):
            raise ValueError
    except ValueError:
        return Reply({}, size, elapsed, "invalid_json", rss)
    return Reply(payload, size, elapsed, peak_rss_bytes=rss,
                 streams=(proc.stdout, proc.stderr) if keep_streams else None)


def render_repeated(source: str, markdown: str) -> str:
    """Retain the original heading and surrounding text. Replace one simple grid."""
    tables = extract_tables(source, fmt="html")
    lines = markdown.splitlines(keepends=True)
    pipes = [i for i, line in enumerate(lines) if line.startswith("|")]
    if len(tables) != 1 or len(pipes) != 4 or pipes != list(range(pipes[0], pipes[0] + 4)):
        raise ValueError("unsupported_repetition_surface")
    grid = _expand_grid(tables[0], fill_covered=True)
    if len(grid) != 3 or any(len(row) != 3 for row in grid):
        raise ValueError("unsupported_repetition_grid")
    # Never repair an unrelated omission or swap from the source.
    delivered = extract_tables(markdown, fmt="markdown")
    if len(delivered) != 1 or _expand_grid(delivered[0], fill_covered=False) not in (
        _expand_grid(tables[0], fill_covered=False), grid
    ):
        raise ValueError("unrelated_projection_change")
    for i, row in zip((pipes[0], pipes[2], pipes[3]), grid):
        newline = "\n" if lines[i].endswith("\n") else ""
        lines[i] = "| " + " | ".join(row) + " |" + newline
    return "".join(lines)


def read_markdown(text: str, labels: tuple[str, ...], *, fill_down: bool) -> tuple[str, ...]:
    tables = extract_tables(text, fmt="markdown")
    if len(tables) != 1 or tables[0].n_rows != 3 or tables[0].n_cols != 3:
        raise ValueError("missing_complete_table")
    grid = _expand_grid(tables[0], fill_covered=False)
    if tuple(grid[0]) != labels:
        raise ValueError("wrong_labels")
    answer = list(grid[2])
    if fill_down and not answer[0]:
        answer[0] = grid[1][0]
    return tuple(answer)


def require(condition: bool, error: str) -> None:
    if not condition:
        raise ValueError(error)


def quote_coordinates(raw: bytes, table: dict) -> dict[tuple[int, int], tuple[int, int]]:
    """Locate physical slots independently in the fixtures' canonical GFM tables.

    These developer cases use one line per row, single-space padding and
    optional bold row headers. Reject unrecognized layouts instead of searching
    the whole table for a matching string, which would alias repeated values.
    """
    start, end = table["byte_start"], table["byte_end"]
    require(type(start) is type(end) is int and 0 <= start < end <= len(raw), "bad_table_extent")
    lines = raw[start:end].split(b"\n")
    require(len(lines) == table["rows"] + 1, "bad_table_rows")
    result = {}
    for i, line in enumerate(lines):
        bars = [m.start() for m in re.finditer(rb"(?<!\\)\|", line)]
        require(len(bars) == table["columns"] + 1 and bars[0] == 0 and bars[-1] == len(line) - 1,
                "bad_table_columns")
        for column, (left, right) in enumerate(zip(bars, bars[1:]), 1):
            require(line[left + 1:right].startswith(b" ") and line[left + 1:right].endswith(b" ")
                    and right - left >= 3, "bad_cell_padding")
            a, b = left + 2, right - 1
            if i == 1:
                require(line[a:b] == b"---", "bad_table_separator")
                continue
            if b - a > 4 and line[a:b].startswith(b"**") and line[a:b].endswith(b"**"):
                a, b = a + 2, b - 2
            result[(i or 1, column)] = start + a, start + b
        start += len(line) + 1
    return result


def check_coordinate(cell: dict, coordinates: dict, raw: bytes) -> None:
    require(all(type(cell[k]) is int for k in (
        "index", "row", "column", "row_span", "column_span", "byte_start", "byte_end"))
        and type(cell["inherited"]) is bool, "bad_cell_type")
    a, b = cell["byte_start"], cell["byte_end"]
    require(coordinates.get((cell["row"], cell["column"])) == (a, b), "wrong_quote_location")
    require(raw[a:b] == cell["text"].encode(), "quote_mismatch")


def delivery_bytes(view: dict) -> int:
    return len(json.dumps(view, ensure_ascii=False, separators=(",", ":")).encode())


def body_issue(payload: dict, limit: int) -> str | None:
    text = payload.get("content")
    if not isinstance(text, str) or payload.get("content_bytes") != len(text.encode()):
        return "inconsistent_content_bytes"
    if payload["content_bytes"] > limit:
        return "api_body_over_limit"
    return None


def read_rendered(text: str, labels: tuple[str, ...]) -> tuple[tuple[str, ...], str, list[tuple]]:
    """Read only the public rendered text. No source, JSON view or answer key."""
    lines = text.splitlines()
    require(len(lines) == 5 and lines[1] == "Row 3", "incomplete_rendered_row")
    table = re.fullmatch(r"Table 1 · HTML · 3 rows × 3 columns · bytes (\d+)\.\.(\d+)", lines[0])
    require(table is not None, "wrong_rendered_table")
    quotes = [tuple(map(int, table.groups()))]
    result = {}
    origin = "repeated"
    for column, line in enumerate(lines[2:], 1):
        match = re.fullmatch(r"(.+?) = (.+?)( \[inherited\])? \((\d+)\.\.(\d+)\)", line)
        require(match is not None, "invalid_rendered_cell")
        label, value, inherited, start, end = match.groups()
        require(label in labels and label not in result, "ambiguous_rendered_label")
        require((column == 1) == (label == labels[0]), "wrong_rendered_group")
        if value == "[empty]":
            require(column == 1 and inherited is None, "invalid_rendered_empty")
            value, origin = "", "blank"
        elif inherited:
            require(column == 1, "invalid_rendered_span")
            origin = "inherited"
        result[label] = value
        quotes.append((2 if inherited else 3, column, int(start), int(end), value))
    return tuple(result[label] for label in labels), origin, quotes


def check_rendered_quotes(quotes: list[tuple], projection: str) -> None:
    """Verify the returned references after the answer has been formed."""
    raw = projection.encode()
    start, end = quotes[0]
    positions = quote_coordinates(raw, {"byte_start": start, "byte_end": end, "rows": 3, "columns": 3})
    for row, column, a, b, value in quotes[1:]:
        require(positions[(row, column)] == (a, b), "wrong_quote_location")
        require(raw[a:b] == value.encode(), "quote_mismatch")


def read_structure(view: dict, source: str, projection: str,
                   labels: tuple[str, ...]) -> tuple[tuple[str, ...], str]:
    """Interpret only delivered cells and references. The paired Markdown
    and acquired bytes are used exclusively for checking quotes and digests.
    """
    raw = projection.encode()
    require(view["acquired_sha256"] == ec.sha256_bytes(source.encode()), "acquisition_mismatch")
    require(view["projected_sha256"] == ec.sha256_bytes(raw), "projection_mismatch")
    require(bool(re.fullmatch("[0-9a-f]{64}", view["structure_sha256"])), "missing_index_digest")
    require(view["scope"] == "clean" and bool(view["extractor_version"]), "missing_recipe")
    require(view["status"] == "available" and view["selector"] == "1:3", "wrong_selector")
    table, = view["tables"]
    require(table["table"] == 1 and table["origin"] == "html_table" and table["partial"] is False
            and table["rows"] == 3 and table["columns"] == 3, "wrong_table")
    row = view["row"]
    require(row["table"] == 1 and row["row"] == 3, "wrong_row")
    cells, context = row["cells"], row["context"]
    require(len(cells) == len(context) == 3, "incomplete_context")
    indices = set()
    positions = quote_coordinates(raw, table)
    for cell in cells + context:
        index = cell["index"]
        require(type(index) is int and index > 0 and index not in indices, "duplicate_index")
        indices.add(index)
        check_coordinate(cell, positions, raw)
    header_columns = {}
    for header in context:
        require(header["row"] == 1 and header["role"] == "column_header"
                and header["column"] == header["index"], "wrong_header")
        header_columns[header["index"]] = header["column"]
    require(set(header_columns.values()) == {1, 2, 3}, "unresolved_header")
    for header in context:
        require(header["text"] == labels[header["column"] - 1], "wrong_labels")
    by_header = {}
    for column, cell in enumerate(cells, start=1):
        inherited = column == 1 and cell["row"] == 2
        require(cell["role"] == "data" and cell["column"] == column
                and cell["row"] == (2 if inherited else 3)
                and cell["row_span"] == (2 if inherited else 1)
                and cell["column_span"] == 1 and cell["inherited"] is inherited,
                "invalid_geometry")
        indices = (4, 7, 8) if cells[0]["inherited"] else (7, 8, 9)
        require(cell["index"] == indices[column - 1], "wrong_origin_index")
        require(cell.get("declared_headers") is True and len(cell["headers"]) == 1,
                "not_declared")
        ref = cell["headers"][0]
        require(type(ref) is int and ref in header_columns and ref not in by_header, "unresolved_header")
        by_header[ref] = cell["text"]
    origin = "inherited" if cells[0]["inherited"] else ("repeated" if cells[0]["text"] else "blank")
    return tuple(by_header[i] for i in (1, 2, 3)), origin


def score(case: Case, arm: str, markdown: Reply, selected: Reply, limit: int) -> dict:
    reply = selected if arm in {"structure", "structure-text"} else markdown
    metrics = {
        "source_bytes": len(case.source.encode()), "cli_wire_bytes": reply.wire_bytes,
        "cli_wall_us": reply.elapsed_us, "delivery_bytes": None,
        "cli_peak_rss_bytes": reply.peak_rss_bytes,
        "answered": False, "value_correct": False, "origin_correct": None,
        "relationship_correct": False,
    }
    started = perf_counter_ns()

    def finish(status: str, reason: str | None = None) -> dict:
        metrics["reader_and_check_us"] = (perf_counter_ns() - started) // 1000
        return ec.make_case(case.case_id, status, metrics=metrics, failure_reason=reason,
                            family_id=case.family, stratum=case.intervention)

    if reply.error:
        return finish("unknown", reply.error)
    if issue := body_issue(reply.payload, limit):
        return finish("fail", issue)
    if reply.payload.get("acquired_sha256") != ec.sha256_bytes(case.source.encode()):
        return finish("fail", "acquisition_mismatch")
    if arm in {"structure-text", "markdown", "fill-down"}:
        metrics["delivery_bytes"] = len(reply.payload["content"].encode())
    if arm == "structure-text":
        text = reply.payload["content"]
        if not text or text.startswith("Structure unavailable or incomplete ("):
            if any(" = " in line or line.startswith("Row ") for line in text.splitlines()):
                return finish("fail", "partial_rendered_row")
            return finish("unknown", "no_rendered_row")
        if reply.payload.get("truncated") is not False:
            return finish("fail", "partial_rendered_row")
    if arm == "structure":
        view = reply.payload.get("structure")
        if not isinstance(view, dict):
            return finish("fail", "missing_structure")
        metrics["delivery_bytes"] = delivery_bytes(view)
        if view.get("status") in {"limited", "partial", "none", "unarchived", "out_of_range"}:
            if view.get("row") is not None and view["status"] != "partial":
                return finish("fail", "row_under_unavailable_status")
            return finish("unknown", view["status"])
        if view.get("status") != "available" or reply.payload.get("truncated") is not False:
            return finish("fail", "invalid_available_reply")
        if metrics["delivery_bytes"] > limit:
            return finish("unknown", "delivery_limit")
    if markdown.error:
        return finish("unknown", "missing_reference_observation")
    if markdown.payload.get("truncated") is not False:
        return finish("unknown", "missing_complete_projection")
    if issue := body_issue(markdown.payload, limit):
        return finish("fail", issue)
    projection = markdown.payload["content"]
    if markdown.payload.get("acquired_sha256") != reply.payload["acquired_sha256"]:
        return finish("fail", "acquisition_mismatch")
    try:
        if arm == "structure":
            answer, origin = read_structure(view, case.source, projection, case.labels)
            metrics["origin_correct"] = origin == case.origin
            metrics["index_sha256"] = view["structure_sha256"]
            metrics["projection_sha256"] = view["projected_sha256"]
        elif arm == "structure-text":
            answer, origin, quotes = read_rendered(text, case.labels)
            check_rendered_quotes(quotes, projection)
            metrics["origin_correct"] = origin == case.origin
        else:
            text = render_repeated(case.source, projection) if arm == "source-repeated" else projection
            metrics["delivery_bytes"] = len(text.encode())
            if metrics["delivery_bytes"] > limit:
                return finish("unknown", "delivery_limit")
            answer = read_markdown(text, case.labels, fill_down=arm == "fill-down")
    except (IndexError, KeyError, TypeError, AttributeError):
        return finish("fail", "malformed_reply")
    except ValueError as exc:
        return finish("fail", str(exc))
    metrics["answered"] = True
    metrics["value_correct"] = answer == case.answer
    metrics["relationship_correct"] = metrics["value_correct"] and metrics["origin_correct"] is True
    if not metrics["value_correct"]:
        return finish("fail", "wrong_header_bound_answer")
    if metrics["origin_correct"] is False:
        return finish("fail", "wrong_source_origin")
    return finish("pass")


def check_index_identity(rows: list[dict], cases: list[Case]) -> None:
    """An unchanged projection and index cannot deliver two different relationships."""
    grouped = defaultdict(list)
    for case, row in zip(cases, rows, strict=True):
        metrics = row["metrics"]
        if metrics.get("index_sha256"):
            grouped[metrics["projection_sha256"], metrics["index_sha256"]].append((case, row))
    for group in grouped.values():
        if len({(case.answer, case.origin) for case, _ in group}) > 1:
            for _, row in group:
                row["status"] = "fail"
                row["failure_reason"] = "indistinguishable_relationship_indexes"
                row["metrics"]["relationship_correct"] = False


def summarize(rows: list[dict], cases: list[Case]) -> dict:
    metrics = [r["metrics"] for r in rows]
    withheld = {"delivery_limit", "limited", "partial", "none", "unarchived", "out_of_range",
                "missing_complete_projection", "no_rendered_row"}
    unknown = [r for r in rows if r["status"] == "unknown"]
    abstained = sum(r["failure_reason"] in withheld for r in unknown)
    summary = {metric: sum(m[metric] is True for m in metrics)
               for metric in ("answered", "value_correct", "origin_correct", "relationship_correct")}
    summary.update({
        "eligible": len(cases),
        "abstained": abstained,
        "unavailable": len(unknown) - abstained,
        "invalid_unanswered": sum(r["status"] == "fail" and not r["metrics"]["answered"] for r in rows),
        "coverage": summary["answered"] / len(cases),
        "value_accuracy_all": summary["value_correct"] / len(cases),
        "origin_observed": sum(m["origin_correct"] is not None for m in metrics),
        "accuracy_when_answered": (summary["value_correct"] / summary["answered"]
                                   if summary["answered"] else None),
    })
    for key in ("cli_wire_bytes", "delivery_bytes", "cli_wall_us", "reader_and_check_us",
                "cli_peak_rss_bytes"):
        measured = [m[key] for m in metrics if m[key] is not None]
        summary[f"median_{key}"] = statistics.median(measured) if measured else None
        summary[f"range_{key}"] = [min(measured), max(measured)] if measured else None
    pairs = defaultdict(dict)
    for case, result in zip(cases, metrics, strict=True):
        pairs[(case.family, case.origin)][case.intervention] = result["value_correct"]
    summary["eligible_pairs_per_intervention"] = len(pairs)
    for change in ("values", "headers"):
        summary[f"{change}_pairs_both_correct"] = sum(
            group["base"] and group[change] for group in pairs.values())
    groups = defaultdict(list)
    for case, result in zip(cases, metrics, strict=True):
        groups[case.family].append(result["value_correct"])
    rates = [sum(group) / len(group) for group in groups.values()]
    summary["family_accuracy_range"] = [min(rates), max(rates)]
    return summary


def evaluate(binary: Path, limit: int = 8192) -> dict:
    if limit < 1:
        raise ValueError("max-bytes must be positive")
    cases = panel()
    rows = {arm: [] for arm in ARMS}
    collisions = defaultdict(dict)
    with ec.isolated_state_dir() as state:
        for i, case in enumerate(cases):
            # Alternate execution order. The two projection controls share
            # exactly the same recorded Markdown response and extraction cost.
            replies = {flag: invoke(binary, state, case.source, limit, "1:3" if flag else None)
                       for flag in ((False, True) if i % 2 == 0 else (True, False))}
            markdown, selected = replies[False], replies[True]
            if not markdown.error and not markdown.payload.get("truncated"):
                text = markdown.payload.get("content")
                if isinstance(text, str):
                    key = (case.family, case.intervention)
                    collisions[key][case.origin] = ec.sha256_bytes(text.encode())
            for arm in ARMS:
                rows[arm].append(score(case, arm, markdown, selected, limit))
    check_index_identity(rows["structure"], cases)
    provenance = ec.collect_binary_provenance(binary, repo_dir=Path(__file__).parents[2])
    arms = []
    for arm, records in rows.items():
        arms.append(ec.make_arm(
            arm_id=arm, **provenance, custody_class="local_zero_telemetry", cases=records,
            runtime_config={"scope": "clean", "selector": "1:3" if arm in {"structure", "structure-text"} else None,
                            "source_assisted_rendering": arm == "source-repeated"},
            summary_metrics=summarize(records, cases),
        ))
    paired = [p for p in collisions.values() if "inherited" in p and "blank" in p]
    return ec.make_envelope(
        suite="e2_w7_relationships", cohort_id="w7-relationships-v1", scorer_version=VERSION,
        cohort_sha256=ec.sha256_json([asdict(case) for case in cases]),
        tokenizer="none_bytes_only", split="synthetic", arms=arms, budgets={"max_bytes": limit},
        expected_case_ids=[case.case_id for case in cases],
        metadata={
            "redacted": True, "observed_inherited_blank_pairs": len(paired),
            "identical_markdown_pairs": sum(p["inherited"] == p["blank"] for p in paired),
            "scope": "Synthetic explicit-header HTML. No human or model reader was measured.",
            "timing": "Alternate CLI order, one observation per case including startup. Reader time includes checks.",
            "memory": "Per-CLI wait4 peak RSS on Linux and macOS. Shared for derived Markdown controls.",
            "uncertainty": "Two synthetic families. Observed ranges only, no population estimate.",
            "delivery": "Each reader must fit max_bytes of UTF-8 Markdown, rendered text or compact structure JSON. "
                        "The CLI caps rendered text separately. Full CLI wire includes stdout and stderr.",
            "rendered_reader": "Reads only the text body from the same structured call. "
                               "The evaluator checks quoted offsets against the paired projection afterwards.",
            "control": "Source repetition is an alternate rendering. It shares the Markdown CLI call.",
        },
    )


def raw_row(table, row: int) -> list[tuple]:
    """Expected source origins, including inherited cells once per requested row."""
    return [(c.row + 1, c.col + 1, c.rowspan, c.colspan, c.row + 1 < row, c.text)
            for c in table.raw_cells if c.row < row <= c.row + c.rowspan]


def check_panel_row(view: dict, inventory: dict, table: int, row: int, expected: list[tuple],
                    projection: bytes) -> bool:
    """Exact quote bytes plus normalized inline text and source rectangle geometry."""
    try:
        if (view["status"] != "available" or view["selector"] != f"{table}:{row}"
                or view["row"]["table"] != table or view["row"]["row"] != row
                or view["tables"] != [inventory["tables"][table - 1]]
                or any(view[key] != inventory[key] for key in (
                    "acquired_sha256", "projected_sha256", "structure_sha256", "scope", "extractor_version"))):
            return False
        summary = inventory["tables"][table - 1]
        observed = []
        positions = quote_coordinates(projection, summary)
        indices = set()
        for cell in view["row"]["cells"]:
            check_coordinate(cell, positions, projection)
            if cell["index"] <= 0 or cell["index"] in indices:
                return False
            indices.add(cell["index"])
            observed.append((cell["row"], cell["column"], cell["row_span"], cell["column_span"],
                             cell["inherited"], strip_inline_markup(cell["text"])))
        return observed == expected
    except (AttributeError, IndexError, KeyError, TypeError, ValueError):
        return False


def panel_case(binary: Path, state: Path, page: PanelPage, limit: int) -> dict:
    """Ask for every source row even if the returned inventory undercounts."""
    def read(selector=None):
        return invoke(binary, state, page.html, limit, selector, url=page.url)

    source = extract_tables(page.html, fmt="html")
    plain, inventory = read(), read("tables")
    text = plain.payload.get("content") or ""
    projection = text.encode()
    compact = extract_tables(text, fmt="markdown")
    digest = ec.sha256_bytes(page.html.encode())
    index = inventory.payload.get("structure") or {}
    reference_ok = (plain.error is None and plain.payload.get("truncated") is False
                    and body_issue(plain.payload, limit) is None
                    and plain.payload.get("acquired_sha256") == digest and bool(source))
    # A missing table or a silently shifted table ordinal must fail inventory.
    try:
        inventory_ok = bool(reference_ok and not inventory.error and index["status"] == "available"
            and inventory.payload.get("acquired_sha256") == digest
            and inventory.payload.get("truncated") is False and not body_issue(inventory.payload, limit)
            and delivery_bytes(index) <= limit
            and index["acquired_sha256"] == digest and index["scope"] == "clean"
            and index["projected_sha256"] == ec.sha256_bytes(projection)
            and re.fullmatch("[0-9a-f]{64}", index["structure_sha256"])
            and [(t["table"], t["rows"], t["columns"], t["origin"], t["partial"]) for t in index["tables"]]
            == [(i, t.n_rows, t.n_cols, "html_table", False) for i, t in enumerate(source, 1)])
    except (AttributeError, KeyError, TypeError):
        inventory_ok = False
    rows, supplied, correct, compact_correct = 0, 0, 0, 0
    row_cost = 0
    for i, table in enumerate(source, 1):
        for row in range(1, table.n_rows + 1):
            expected = raw_row(table, row)
            rows += 1
            reply = read(f"{i}:{row}")
            row_cost += reply.wire_bytes
            view = reply.payload.get("structure")
            if isinstance(view, dict) and view.get("status") == "available":
                supplied += 1
                correct += int(inventory_ok and not reply.error and reply.payload.get("acquired_sha256") == digest
                               and reply.payload.get("truncated") is False and not body_issue(reply.payload, limit)
                               and delivery_bytes(view) <= limit
                               and check_panel_row(view, index, i, row, expected, projection))
            if reference_ok and len(compact) == len(source):
                compact_correct += int(raw_row(compact[i - 1], row) == expected)
    status = "pass" if inventory_ok and rows and correct == rows else "fail"
    return ec.make_case(
        page.case_id, status, family_id=page.family_id,
        failure_reason=None if status == "pass" else "incomplete_or_mismatched_panel_rows",
        metrics={"inventory_ok": inventory_ok, "rows": rows, "available": supplied,
                 "correct": correct, "compact_geometry_correct": compact_correct,
                 "compact_wire_bytes": plain.wire_bytes, "inventory_wire_bytes": inventory.wire_bytes,
                 "all_rows_wire_bytes": row_cost},
    )


def evaluate_dev_panel(binary: Path, limit: int) -> dict:
    pages = build_panel(split="dev")
    with ec.isolated_state_dir() as state:
        records = [panel_case(binary, state, page, limit) for page in pages]
    metrics = [r["metrics"] for r in records]
    totals = {k: sum(m[k] for m in metrics) for k in (
        "inventory_ok", "rows", "available", "correct", "compact_geometry_correct")}
    for key in ("compact_wire_bytes", "inventory_wire_bytes", "all_rows_wire_bytes"):
        totals[f"median_{key}"] = statistics.median(m[key] for m in metrics)
    arm = ec.make_arm(
        arm_id="structure-table-reads", **ec.collect_binary_provenance(binary, repo_dir=Path(__file__).parents[2]),
        custody_class="local_zero_telemetry", cases=records,
        runtime_config={"scope": "clean", "format": "markdown"}, summary_metrics=totals,
    )
    return ec.make_envelope(
        suite="e2_w7_dev_panel_rows", cohort_id="e2-developer-table-reads-v1",
        cohort_sha256=panel_sha256(pages), scorer_version="w7-dev-rows-v2",
        tokenizer="none_bytes_only", split="dev", arms=[arm], budgets={"max_bytes_per_call": limit},
        expected_case_ids=[p.case_id for p in pages],
        metadata={
            "redacted": True,
            "scope": "Only table origins, dimensions and normalized cell values. Structure also requires byte quotes and digests.",
            "budget": "Each inventory and selected row must fit the byte budget individually as compact JSON. "
                      "Available counts API rows before the reader limit. Total wire costs span multiple calls.",
            "distinction": "This does not replace the compact Markdown document score in run_e2.",
            "cost": "One compact call, one inventory call and one call per source row, counted separately.",
        },
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--max-bytes", type=int, default=8192)
    parser.add_argument("--dev-panel-out", type=Path, help="Separate E2 dev table read report")
    args = parser.parse_args()
    if args.dev_panel_out and args.dev_panel_out.resolve() == args.out.resolve():
        parser.error("provide distinct report paths")
    report = evaluate(args.pleb_bin.resolve(), args.max_bytes)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.dev_panel_out:
        dev = evaluate_dev_panel(args.pleb_bin.resolve(), args.max_bytes)
        args.dev_panel_out.write_text(json.dumps(dev, indent=2) + "\n", encoding="utf-8")
        print("E2 dev table reads", dev["arms"][0]["summary"]["metrics"])
    for arm in report["arms"]:
        m = arm["summary"]["metrics"]
        print(f'{arm["arm_id"]}: answered {m["answered"]}/{m["eligible"]}, '
              f'correct {m["value_correct"]}, relationships {m["relationship_correct"]}, '
              f'median delivered bytes {m["median_delivery_bytes"]}')


if __name__ == "__main__":
    main()
