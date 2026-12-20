"""Dialect-invariant bipartite multi-table binding scorer (docs/61 §5 E2a #1).

Scores ALL tables on a page (HTML `<table>` and GFM pipe tables) without embedding
`table_idx` in matching or cell keys. Preserves:
- enclosing heading / caption context,
- column and row header paths,
- row multiplicity (via multiset Counters),
- explicit empty-cell positions (never dropped!),
- unmatched gold tables and spurious extra/layout tables,
- BOTH raw-grid cell F1 AND span-expanded F1 (comparing HTML `rowspan`/`colspan`
  expansion explicitly against GFM fill-down vs empty-carry representations).
"""

from __future__ import annotations

import collections
import dataclasses
import html as html_lib
import re
from html.parser import HTMLParser
from typing import Any, Sequence

from ._match import (
    detect_is_html,
    hungarian_max_weight,
    iter_markdown_lines_with_headings,
    multiset_prf,
    normalize_heading,
    prf_from_counts,
    split_gfm_row,
    strip_inline_markup,
)

_SEP_CELL_RE = re.compile(r"^:?-{1,}:?$")
_BOLD_CAPTION_RE = re.compile(r"^(?:\*\*|__)(.+?)(?:\*\*|__)$")


@dataclasses.dataclass(frozen=True)
class RawCell:
    row: int
    col: int
    text: str
    is_header: bool = False
    rowspan: int = 1
    colspan: int = 1
    scope: str = ""  # "", "row", "col", "rowgroup", "colgroup"


@dataclasses.dataclass(frozen=True)
class Table:
    """Dialect-neutral representation of a single HTML or GFM table."""

    heading: str
    caption: str
    raw_cells: tuple[RawCell, ...]
    n_rows: int
    n_cols: int
    header_row_count: int
    has_explicit_row_headers: bool = False
    source_format: str = "html"  # "html" | "markdown"

    @property
    def context(self) -> str:
        """Canonical context label binding caption or enclosing heading."""
        return normalize_heading(self.caption or self.heading)

    @property
    def has_spans(self) -> bool:
        return any(c.rowspan > 1 or c.colspan > 1 for c in self.raw_cells)


def _expand_grid(table: Table, *, fill_covered: bool) -> list[list[str]]:
    """Expand table cells onto an (n_rows x n_cols) grid.

    fill_covered=True expands `rowspan`/`colspan` text into every covered slot
    (span-expanded view). fill_covered=False places text at its origin slot and
    records explicit "" in covered slots (empty-carry comparison view).
    """
    if table.n_rows == 0 or table.n_cols == 0:
        return []
    grid: list[list[str | None]] = [[None] * table.n_cols for _ in range(table.n_rows)]
    for cell in table.raw_cells:
        r0 = cell.row
        c0 = cell.col
        rs = max(1, cell.rowspan)
        cs = max(1, cell.colspan)
        for dr in range(rs):
            r = r0 + dr
            if r >= table.n_rows:
                break
            for dc in range(cs):
                c = c0 + dc
                if c >= table.n_cols:
                    break
                if grid[r][c] is None:
                    grid[r][c] = cell.text if (fill_covered or (dr == 0 and dc == 0)) else ""
    return [["" if v is None else v for v in row] for row in grid]


def _col_header_paths(table: Table, grid: list[list[str]]) -> list[tuple[str, ...]]:
    """Build hierarchical column header tuple for each column."""
    if table.n_cols == 0:
        return []
    hr = min(table.header_row_count, len(grid))
    paths: list[tuple[str, ...]] = []
    for c in range(table.n_cols):
        parts: list[str] = []
        for r in range(hr):
            val = grid[r][c]
            if not parts or val != parts[-1]:
                if val:
                    parts.append(val)
        paths.append(tuple(parts) if parts else ("",))
    return paths


def _row_header_key(grid: list[list[str]], r: int, has_explicit_row_headers: bool) -> str:
    """Dialect-invariant row header key (column 0 when table has >= 2 cols or explicit row th)."""
    if not grid or r >= len(grid) or not grid[r]:
        return ""
    if has_explicit_row_headers or len(grid[r]) >= 2:
        return grid[r][0]
    return ""


def _table_cell_signatures(
    table: Table,
    *,
    mode: str,
    include_context: bool = True,
) -> collections.Counter[tuple[Any, ...]]:
    """Compute multiset of bound cell signatures for one table.

    mode:
      - "raw_grid": authored cells at their origin slot; covered span slots are
        NOT filled with duplicated text (distinguishes raw HTML spans from GFM fill-down).
      - "span_expanded": `rowspan`/`colspan` expanded into all covered slots
        (matches GFM fill-down at 1.000).
      - "empty_carry": covered span slots become explicit "" (matches GFM empty-carry at 1.000).

    Never includes `table_idx` in any key!
    """
    ctx = table.context if include_context else ""
    if mode == "span_expanded":
        grid = _expand_grid(table, fill_covered=True)
        col_paths = _col_header_paths(table, grid)
        sigs: collections.Counter[tuple[Any, ...]] = collections.Counter()
        # Header cells (preserve header identity and explicit empty header positions)
        for r in range(min(table.header_row_count, len(grid))):
            for c in range(table.n_cols):
                sigs[(ctx, "hdr", r, c, col_paths[c], grid[r][c])] += 1
        # Data rows (preserve row multiplicity via Counter, row/col header paths, and explicit empty cells)
        for r in range(table.header_row_count, len(grid)):
            row_key = _row_header_key(grid, r, table.has_explicit_row_headers)
            for c in range(table.n_cols):
                sigs[(ctx, "cell", row_key, col_paths[c], c, grid[r][c])] += 1
        return sigs

    if mode == "empty_carry":
        grid = _expand_grid(table, fill_covered=False)
        exp_grid = _expand_grid(table, fill_covered=True)
        col_paths = _col_header_paths(table, exp_grid)
        sigs = collections.Counter()
        for r in range(min(table.header_row_count, len(grid))):
            for c in range(table.n_cols):
                sigs[(ctx, "hdr", r, c, col_paths[c], grid[r][c])] += 1
        for r in range(table.header_row_count, len(grid)):
            row_key = _row_header_key(grid, r, table.has_explicit_row_headers)
            for c in range(table.n_cols):
                sigs[(ctx, "cell", row_key, col_paths[c], c, grid[r][c])] += 1
        return sigs

    if mode == "raw_grid":
        # Raw authored grid: spans keep their origin + explicit (rowspan, colspan)
        # when > 1, and column header paths come from expanded headers so cells
        # remain bound to their semantic column header.
        exp_grid = _expand_grid(table, fill_covered=True)
        col_paths = _col_header_paths(table, exp_grid)
        raw_by_rc: dict[tuple[int, int], RawCell] = {(c.row, c.col): c for c in table.raw_cells}
        sigs = collections.Counter()
        for r in range(table.n_rows):
            is_hdr_row = r < table.header_row_count
            row_key = "" if is_hdr_row else _row_header_key(exp_grid, r, table.has_explicit_row_headers)
            for c in range(table.n_cols):
                cell = raw_by_rc.get((r, c))
                if cell is None:
                    # Slot covered by an active rowspan/colspan from another authored cell.
                    continue
                if is_hdr_row:
                    sigs[(ctx, "hdr", r, c, col_paths[c], cell.text)] += 1
                else:
                    sigs[(ctx, "cell", row_key, col_paths[c], c, cell.text)] += 1
        return sigs

    raise ValueError(f"unknown table signature mode: {mode}")


def _table_bag_tokens(table: Table) -> collections.Counter[str]:
    """Loose token bag used only to guide Hungarian table pairing (not for scoring)."""
    bag: collections.Counter[str] = collections.Counter()
    if table.context:
        bag[f"__ctx__:{table.context.lower()}"] += 2
    for cell in table.raw_cells:
        if cell.text:
            bag[cell.text] += 1
        else:
            bag["__empty__"] += 1
    return bag


def _pair_similarity(gold: Table, pred: Table) -> float:
    """Compute [0, 1] pairing affinity between two tables (prefers exact structural matches)."""
    _, _, _, _, _, exp_f1 = multiset_prf(
        _table_cell_signatures(gold, mode="span_expanded").elements(),
        _table_cell_signatures(pred, mode="span_expanded").elements(),
    )
    if exp_f1 == 1.0:
        return 1.0
    _, _, _, _, _, noctx_f1 = multiset_prf(
        _table_cell_signatures(gold, mode="span_expanded", include_context=False).elements(),
        _table_cell_signatures(pred, mode="span_expanded", include_context=False).elements(),
    )
    _, _, _, _, _, bag_f1 = multiset_prf(_table_bag_tokens(gold).elements(), _table_bag_tokens(pred).elements())
    # Weighted affinity favors matching the semantically corresponding table even after
    # cell/header/context mutations so the scorer diagnoses the defect cleanly.
    return max(exp_f1, 0.70 * noctx_f1 + 0.30 * bag_f1)


class _HTMLTableParser(HTMLParser):
    """Stack-based HTML table extractor supporting nested tables, captions, headings, and spans."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.tables: list[Table] = []
        self._heading_stack: list[list[str]] = []
        self._last_heading = ""
        self._skip_depth = 0
        self._table_stack: list[dict[str, Any]] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        t = tag.lower()
        ad = {k.lower(): (v or "") for k, v in attrs}
        if t in ("script", "style", "noscript", "template"):
            self._skip_depth += 1
            return
        if self._skip_depth > 0:
            return
        if t in ("h1", "h2", "h3", "h4", "h5", "h6") and not self._table_stack:
            self._heading_stack.append([])
            return
        if t == "table":
            self._table_stack.append(
                {
                    "heading": self._last_heading,
                    "caption_parts": [],
                    "in_caption": False,
                    "aria_label": ad.get("aria-label", "").strip(),
                    "section": "tbody",  # thead | tbody | tfoot
                    "rows": [],
                    "current_row": None,
                    "current_cell": None,
                }
            )
            return
        if not self._table_stack:
            return
        top = self._table_stack[-1]
        if t == "caption" and top["current_cell"] is None:
            top["in_caption"] = True
        elif t in ("thead", "tbody", "tfoot") and top["current_cell"] is None:
            top["section"] = t
        elif t == "tr" and top["current_cell"] is None:
            top["current_row"] = {"section": top["section"], "cells": []}
        elif t in ("th", "td") and top["current_row"] is not None and top["current_cell"] is None:
            rowspan = _parse_span(ad.get("rowspan", "1"), default=1)
            colspan = _parse_span(ad.get("colspan", "1"), default=1)
            top["current_cell"] = {
                "is_header": t == "th",
                "rowspan": rowspan,
                "colspan": colspan,
                "scope": ad.get("scope", "").strip().lower(),
                "parts": [],
            }
        elif t == "br":
            if top["current_cell"] is not None:
                top["current_cell"]["parts"].append(" ")
            elif top["in_caption"]:
                top["caption_parts"].append(" ")

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if t in ("script", "style", "noscript", "template"):
            if self._skip_depth > 0:
                self._skip_depth -= 1
            return
        if self._skip_depth > 0:
            return
        if t in ("h1", "h2", "h3", "h4", "h5", "h6") and self._heading_stack and not self._table_stack:
            text = normalize_heading("".join(self._heading_stack.pop()))
            if text:
                self._last_heading = text
            return
        if not self._table_stack:
            return
        top = self._table_stack[-1]
        if t == "caption" and top["in_caption"]:
            top["in_caption"] = False
        elif t in ("th", "td") and top["current_cell"] is not None:
            cell = top["current_cell"]
            top["current_cell"] = None
            cell["text"] = strip_inline_markup("".join(cell["parts"]))
            del cell["parts"]
            top["current_row"]["cells"].append(cell)
        elif t == "tr" and top["current_row"] is not None:
            if top["current_cell"] is not None:
                # Auto-close unclosed cell
                cell = top["current_cell"]
                top["current_cell"] = None
                cell["text"] = strip_inline_markup("".join(cell["parts"]))
                del cell["parts"]
                top["current_row"]["cells"].append(cell)
            top["rows"].append(top["current_row"])
            top["current_row"] = None
        elif t in ("thead", "tbody", "tfoot") and top["current_cell"] is None:
            top["section"] = "tbody"
        elif t == "table":
            if top["current_row"] is not None:
                top["rows"].append(top["current_row"])
            self._table_stack.pop()
            built = _build_html_table(top)
            if built is not None:
                self.tables.append(built)

    def handle_data(self, data: str) -> None:
        if self._skip_depth > 0:
            return
        if self._heading_stack and not self._table_stack:
            self._heading_stack[-1].append(data)
            return
        if not self._table_stack:
            return
        top = self._table_stack[-1]
        if top["in_caption"]:
            top["caption_parts"].append(data)
        elif top["current_cell"] is not None:
            top["current_cell"]["parts"].append(data)


def _parse_span(raw: str, default: int = 1) -> int:
    m = re.match(r"\s*(\d+)", raw or "")
    if not m:
        return default
    val = int(m.group(1))
    # HTML spec: rowspan=0 means "span to end of row group"; cap safely here.
    if val == 0:
        return default
    return min(val, 256)


def _build_html_table(raw: dict[str, Any]) -> Table | None:
    rows = [r for r in raw["rows"] if r["cells"]]
    if not rows:
        return None
    # Sort thead rows before tbody, tbody before tfoot (HTML table model order)
    # while keeping relative order within each row group.
    section_rank = {"thead": 0, "tbody": 1, "tfoot": 2}
    rows.sort(key=lambda r: section_rank.get(r["section"], 1))

    occupied: set[tuple[int, int]] = set()
    placed: list[RawCell] = []
    max_col = 0
    for r_idx, row in enumerate(rows):
        c_idx = 0
        for cell in row["cells"]:
            while (r_idx, c_idx) in occupied:
                c_idx += 1
            rs = max(1, min(cell["rowspan"], len(rows) - r_idx))
            cs = max(1, cell["colspan"])
            for dr in range(rs):
                for dc in range(cs):
                    occupied.add((r_idx + dr, c_idx + dc))
            placed.append(
                RawCell(
                    row=r_idx,
                    col=c_idx,
                    text=cell["text"],
                    is_header=bool(cell["is_header"]),
                    rowspan=rs,
                    colspan=cs,
                    scope=cell["scope"],
                )
            )
            c_idx += cs
            if c_idx > max_col:
                max_col = c_idx

    n_rows = len(rows)
    n_cols = max_col

    thead_count = sum(1 for r in rows if r["section"] == "thead")
    if thead_count > 0:
        header_row_count = thead_count
    else:
        # Infer leading all-<th> rows (excluding rows that look like a single row-header + td data).
        header_row_count = 0
        for r in rows:
            if r["cells"] and all(c["is_header"] and c["scope"] != "row" for c in r["cells"]):
                header_row_count += 1
            else:
                break
        # Dialect-invariant alignment with GFM (which always has a header row):
        # if there is no explicit thead/th-row and >= 2 rows, treat row 0 as header row.
        if header_row_count == 0 and n_rows >= 1:
            header_row_count = 1

    has_explicit_row_headers = any(
        (c.row >= header_row_count and c.col == 0 and (c.is_header or c.scope == "row")) for c in placed
    )
    caption = strip_inline_markup("".join(raw["caption_parts"])) or normalize_heading(raw["aria_label"])
    return Table(
        heading=raw["heading"],
        caption=caption,
        raw_cells=tuple(placed),
        n_rows=n_rows,
        n_cols=n_cols,
        header_row_count=header_row_count,
        has_explicit_row_headers=has_explicit_row_headers,
        source_format="html",
    )


def _is_gfm_separator_line(line: str) -> bool:
    if "|" not in line and "-" not in line:
        return False
    cells = split_gfm_row(line)
    if not cells:
        return False
    # Single-cell table must have a pipe on the line to distinguish from setext `---`.
    if len(cells) == 1 and "|" not in line:
        return False
    return all(bool(_SEP_CELL_RE.match(c.strip())) for c in cells)


def extract_markdown_tables(md: str) -> list[Table]:
    """Extract all GFM pipe tables from Markdown, skipping fenced code blocks."""
    scanned = iter_markdown_lines_with_headings(md)
    tables: list[Table] = []
    i = 0
    n = len(scanned)
    while i < n:
        _, line, heading, in_code = scanned[i]
        if in_code or "|" not in line:
            i += 1
            continue
        if i + 1 >= n:
            break
        _, next_line, _, next_in_code = scanned[i + 1]
        if next_in_code or not _is_gfm_separator_line(next_line):
            i += 1
            continue

        header_cells = split_gfm_row(line)
        sep_cells = split_gfm_row(next_line)
        if len(header_cells) != len(sep_cells) or len(header_cells) == 0:
            i += 1
            continue

        # Check for optional caption line immediately above header (bold `**cap**` or standalone
        # short plain-text caption line, skipping 0 or 1 blank line).
        caption = ""
        for back in (1, 2):
            if i - back >= 0:
                _, prev_line, _, prev_in_code = scanned[i - back]
                if prev_in_code:
                    break
                ps = prev_line.strip()
                if not ps:
                    continue
                bm = _BOLD_CAPTION_RE.match(ps)
                if bm:
                    caption = strip_inline_markup(bm.group(1))
                elif (
                    not ps.startswith(("#", ">", "-", "*", "+", "|", "!", "`"))
                    and len(ps) <= 100
                    and not ps.endswith((".", "?", "!", ";", ":"))
                ):
                    caption = strip_inline_markup(ps)
                break

        raw_rows: list[list[str]] = [header_cells]
        j = i + 2
        while j < n:
            _, rline, _, rin_code = scanned[j]
            if rin_code or not rline.strip() or "|" not in rline:
                break
            row_cells = split_gfm_row(rline)
            if len(row_cells) < len(header_cells):
                # Pad short rows with explicit empty cells per GFM spec.
                row_cells = row_cells + [""] * (len(header_cells) - len(row_cells))
            elif len(row_cells) > len(header_cells):
                # GFM truncates excess cells beyond header column count; keep max width
                # only if explicitly populated to avoid losing data silently on malformed tables.
                pass
            raw_rows.append(row_cells)
            j += 1

        n_cols = max(len(r) for r in raw_rows)
        placed: list[RawCell] = []
        for r_idx, row in enumerate(raw_rows):
            for c_idx in range(n_cols):
                val = strip_inline_markup(row[c_idx]) if c_idx < len(row) else ""
                placed.append(
                    RawCell(
                        row=r_idx,
                        col=c_idx,
                        text=val,
                        is_header=(r_idx == 0),
                    )
                )
        tables.append(
            Table(
                heading=heading,
                caption=caption,
                raw_cells=tuple(placed),
                n_rows=len(raw_rows),
                n_cols=n_cols,
                header_row_count=1,
                has_explicit_row_headers=False,
                source_format="markdown",
            )
        )
        i = j
    return tables


def extract_html_tables(html_text: str) -> list[Table]:
    """Extract all HTML `<table>` elements (including nested tables)."""
    parser = _HTMLTableParser()
    parser.feed(html_lib.unescape(html_text) if False else html_text)
    parser.close()
    # Close any unclosed table gracefully.
    while parser._table_stack:
        top = parser._table_stack.pop()
        if top["current_row"] is not None:
            top["rows"].append(top["current_row"])
        built = _build_html_table(top)
        if built is not None:
            parser.tables.append(built)
    return parser.tables


def extract_tables(doc: str, *, fmt: str = "auto") -> list[Table]:
    """Extract tables from HTML or Markdown document."""
    if fmt == "auto":
        fmt = "html" if detect_is_html(doc) else "markdown"
    if fmt == "html":
        return extract_html_tables(doc)
    if fmt == "markdown":
        return extract_markdown_tables(doc)
    raise ValueError(f"unsupported table format: {fmt}")


def _score_tables(gold_tables: Sequence[Table], pred_tables: Sequence[Table]) -> dict[str, Any]:
    g_n = len(gold_tables)
    p_n = len(pred_tables)
    if g_n == 0 and p_n == 0:
        return {
            "gold_table_count": 0,
            "pred_table_count": 0,
            "matched_table_count": 0,
            "unmatched_gold_tables": 0,
            "spurious_pred_tables": 0,
            "table_match_f1": 1.0,
            "raw_grid_precision": 1.0,
            "raw_grid_recall": 1.0,
            "raw_grid_f1": 1.0,
            "span_expanded_precision": 1.0,
            "span_expanded_recall": 1.0,
            "span_expanded_f1": 1.0,
            "empty_carry_f1": 1.0,
            "context_binding_f1": 1.0,
            "has_gold_spans": False,
            "gfm_span_style": "none",
            "pairs": [],
        }

    weights = [[_pair_similarity(g, p) for p in pred_tables] for g in gold_tables] if (g_n and p_n) else []
    matches = hungarian_max_weight(weights, min_weight=0.05) if weights else []
    matched_g = {i for i, _, _ in matches}
    matched_p = {j for _, j, _ in matches}

    raw_tp = raw_gn = raw_pn = 0
    exp_tp = exp_gn = exp_pn = 0
    carry_tp = carry_gn = carry_pn = 0
    ctx_hits = 0
    pair_details: list[dict[str, Any]] = []

    for i, j, aff in matches:
        g = gold_tables[i]
        p = pred_tables[j]
        r_tp, r_g, r_p, _, _, r_f1 = multiset_prf(
            _table_cell_signatures(g, mode="raw_grid").elements(),
            _table_cell_signatures(p, mode="raw_grid").elements(),
        )
        e_tp, e_g, e_p, _, _, e_f1 = multiset_prf(
            _table_cell_signatures(g, mode="span_expanded").elements(),
            _table_cell_signatures(p, mode="span_expanded").elements(),
        )
        c_tp, c_g, c_p, _, _, c_f1 = multiset_prf(
            _table_cell_signatures(g, mode="empty_carry").elements(),
            _table_cell_signatures(p, mode="empty_carry").elements(),
        )
        raw_tp += r_tp
        raw_gn += r_g
        raw_pn += r_p
        exp_tp += e_tp
        exp_gn += e_g
        exp_pn += e_p
        carry_tp += c_tp
        carry_gn += c_g
        carry_pn += c_p
        ctx_match = g.context == p.context
        if ctx_match:
            ctx_hits += 1
        pair_details.append(
            {
                "gold_context": g.context,
                "pred_context": p.context,
                "context_match": ctx_match,
                "affinity": round(aff, 6),
                "raw_grid_f1": round(r_f1, 6),
                "span_expanded_f1": round(e_f1, 6),
                "empty_carry_f1": round(c_f1, 6),
                "gold_has_spans": g.has_spans,
            }
        )

    for i, g in enumerate(gold_tables):
        if i not in matched_g:
            raw_gn += sum(_table_cell_signatures(g, mode="raw_grid").values())
            exp_gn += sum(_table_cell_signatures(g, mode="span_expanded").values())
            carry_gn += sum(_table_cell_signatures(g, mode="empty_carry").values())

    for j, p in enumerate(pred_tables):
        if j not in matched_p:
            raw_pn += sum(_table_cell_signatures(p, mode="raw_grid").values())
            exp_pn += sum(_table_cell_signatures(p, mode="span_expanded").values())
            carry_pn += sum(_table_cell_signatures(p, mode="empty_carry").values())

    raw_prec, raw_rec, raw_f1 = prf_from_counts(raw_tp, raw_gn, raw_pn)
    exp_prec, exp_rec, exp_f1 = prf_from_counts(exp_tp, exp_gn, exp_pn)
    _, _, carry_f1 = prf_from_counts(carry_tp, carry_gn, carry_pn)
    _, _, match_f1 = prf_from_counts(len(matches), g_n, p_n)
    _, _, ctx_f1 = prf_from_counts(ctx_hits, g_n, p_n)

    has_gold_spans = any(g.has_spans for g in gold_tables)
    if has_gold_spans and any(p.source_format == "markdown" for p in pred_tables):
        if exp_f1 > carry_f1 + 1e-9:
            span_style = "fill_down"
        elif carry_f1 > exp_f1 + 1e-9:
            span_style = "empty_carry"
        else:
            span_style = "ambiguous"
    else:
        span_style = "none"

    return {
        "gold_table_count": g_n,
        "pred_table_count": p_n,
        "matched_table_count": len(matches),
        "unmatched_gold_tables": g_n - len(matches),
        "spurious_pred_tables": p_n - len(matches),
        "table_match_f1": round(match_f1, 6),
        "raw_grid_precision": round(raw_prec, 6),
        "raw_grid_recall": round(raw_rec, 6),
        "raw_grid_f1": round(raw_f1, 6),
        "span_expanded_precision": round(exp_prec, 6),
        "span_expanded_recall": round(exp_rec, 6),
        "span_expanded_f1": round(exp_f1, 6),
        "empty_carry_f1": round(carry_f1, 6),
        "context_binding_f1": round(ctx_f1, 6),
        "has_gold_spans": has_gold_spans,
        "gfm_span_style": span_style,
        "pairs": pair_details,
    }


def score_table_documents(
    gold_doc: str,
    pred_doc: str,
    *,
    gold_format: str = "auto",
    pred_format: str = "auto",
) -> dict[str, Any]:
    """Extract and score all tables across two documents (HTML or Markdown)."""
    gold_tables = extract_tables(gold_doc, fmt=gold_format)
    pred_tables = extract_tables(pred_doc, fmt=pred_format)
    return _score_tables(gold_tables, pred_tables)


def score_table_lists(gold_tables: Sequence[Table], pred_tables: Sequence[Table]) -> dict[str, Any]:
    """Score pre-constructed Table objects directly."""
    return _score_tables(gold_tables, pred_tables)
