"""Shared stdlib-only helpers for bipartite matching, text normalization, and Markdown scanning."""

from __future__ import annotations

import collections
import html as html_lib
import math
import re
from typing import Iterable, Sequence, TypeVar

T = TypeVar("T")

_FENCE_OPEN_RE = re.compile(r"^[ ]{0,3}(`{3,}|~{3,})(.*)$")
_ATX_HEADING_RE = re.compile(r"^[ ]{0,3}(#{1,6})[ \t]+(.*?)(?:[ \t]+#+[ \t]*)?$")
_SETEXT_UNDERLINE_RE = re.compile(r"^[ ]{0,3}(=+|-+)[ \t]*$")
_WS_RE = re.compile(r"\s+")
_MD_LINK_RE = re.compile(r"!?\[([^\]]*)\]\((?:<[^>]*>|[^()\s]+(?:\([^)]*\))*)(?:\s+[\"'][^\"']*[\"'])?\)")
_MD_STRONG_RE = re.compile(r"(\*\*|__)(.*?)\1")
_MD_EM_RE = re.compile(r"(?<!\*)\*(?!\*)(.*?)(?<!\*)\*(?!\*)|(?<!\w)_(?!_)(.*?)(?<!_)_(?!\w)")
_MD_CODE_RE = re.compile(r"`([^`]+)`")
_HTML_TAG_RE = re.compile(r"<[^>]+>")


def normalize_ws(text: str) -> str:
    """Collapse runs of whitespace (including NBSP) to single spaces and strip."""
    if not text:
        return ""
    return _WS_RE.sub(" ", text.replace("\u00a0", " ")).strip()


def strip_inline_markup(text: str) -> str:
    """Normalize inline HTML/Markdown emphasis, code ticks, and links to plain text."""
    if not text:
        return ""
    s = html_lib.unescape(text)
    s = re.sub(r"(?i)<br\s*/?>", " ", s)
    s = _HTML_TAG_RE.sub("", s)
    s = _MD_LINK_RE.sub(r"\1", s)
    s = _MD_CODE_RE.sub(r"\1", s)
    prev = None
    while prev != s:
        prev = s
        s = _MD_STRONG_RE.sub(r"\2", s)
    s = _MD_EM_RE.sub(lambda m: m.group(1) if m.group(1) is not None else m.group(2), s)
    # Unescape CommonMark ASCII punctuation escapes (`\_`, `\*`, `\|`, `\[`, ...).
    s = re.sub(r"\\([!\"#$%&'()*+,\-./:;<=>?@\[\\\]^_`{|}~])", r"\1", s)
    return normalize_ws(s)


def normalize_heading(text: str) -> str:
    """Normalize an HTML or Markdown heading for cross-dialect context binding."""
    s = strip_inline_markup(text)
    # Strip trailing permalink pilcrow or lone hash if rendered by static-site generators.
    s = re.sub(r"\s*[¶#]+$", "", s).strip()
    return s


def multiset_prf(gold: Iterable[T], pred: Iterable[T]) -> tuple[int, int, int, float, float, float]:
    """Compute (tp, gold_n, pred_n, precision, recall, f1) over multisets."""
    gc = collections.Counter(gold)
    pc = collections.Counter(pred)
    gold_n = sum(gc.values())
    pred_n = sum(pc.values())
    if gold_n == 0 and pred_n == 0:
        return (0, 0, 0, 1.0, 1.0, 1.0)
    if gold_n == 0 or pred_n == 0:
        return (0, gold_n, pred_n, 0.0, 0.0, 0.0)
    tp = sum((gc & pc).values())
    prec = tp / pred_n
    rec = tp / gold_n
    f1 = (2.0 * prec * rec / (prec + rec)) if (prec + rec) > 0.0 else 0.0
    return (tp, gold_n, pred_n, prec, rec, f1)


def prf_from_counts(tp: int, gold_n: int, pred_n: int) -> tuple[float, float, float]:
    """Compute (precision, recall, f1) from integer counts."""
    if gold_n == 0 and pred_n == 0:
        return (1.0, 1.0, 1.0)
    if gold_n == 0 or pred_n == 0:
        return (0.0, 0.0, 0.0)
    prec = tp / pred_n
    rec = tp / gold_n
    f1 = (2.0 * prec * rec / (prec + rec)) if (prec + rec) > 0.0 else 0.0
    return (prec, rec, f1)


def hungarian_max_weight(weights: Sequence[Sequence[float]], min_weight: float = 0.0) -> list[tuple[int, int, float]]:
    """Exact maximum-weight bipartite matching via Kuhn-Munkres (O(N^3)), stdlib-only.

    Returns matched (row_idx, col_idx, weight) pairs strictly with weight > min_weight
    (or >= min_weight when min_weight > 0? Strict > avoids matching 0-similarity noise).
    """
    n_rows = len(weights)
    if n_rows == 0:
        return []
    n_cols = len(weights[0]) if weights[0] else 0
    if n_cols == 0:
        return []

    # Pad into square matrix with zeros so unmatched items can take zero-weight dummies.
    size = max(n_rows, n_cols)
    max_w = max(0.0, *(max(row, default=0.0) for row in weights))
    # Convert maximization to minimization over non-negative costs.
    # Clamping candidate weights below min_weight to 0.0 ensures an item is never
    # paired negatively or forced to pair poorly when leaving it unmatched gives 0.
    cost = [[max_w] * size for _ in range(size)]
    for i in range(n_rows):
        for j in range(n_cols):
            w = weights[i][j]
            if w > min_weight:
                cost[i][j] = max_w - w

    # Standard 1-indexed Hungarian algorithm (Jonker-Volgenant potential updates).
    u = [0.0] * (size + 1)
    v = [0.0] * (size + 1)
    p = [0] * (size + 1)
    way = [0] * (size + 1)

    for i in range(1, size + 1):
        p[0] = i
        j0 = 0
        minv = [math.inf] * (size + 1)
        used = [False] * (size + 1)
        while True:
            used[j0] = True
            i0 = p[j0]
            delta = math.inf
            j1 = 0
            row_cost = cost[i0 - 1]
            for j in range(1, size + 1):
                if not used[j]:
                    cur = row_cost[j - 1] - u[i0] - v[j]
                    if cur < minv[j]:
                        minv[j] = cur
                        way[j] = j0
                    if minv[j] < delta:
                        delta = minv[j]
                        j1 = j
            for j in range(0, size + 1):
                if used[j]:
                    u[p[j]] += delta
                    v[j] -= delta
                else:
                    minv[j] -= delta
            j0 = j1
            if p[j0] == 0:
                break
        while True:
            j1 = way[j0]
            p[j0] = p[j1]
            j0 = j1
            if j0 == 0:
                break

    pairs: list[tuple[int, int, float]] = []
    for j in range(1, n_cols + 1):
        i = p[j]
        if 1 <= i <= n_rows:
            w = weights[i - 1][j - 1]
            if w > min_weight:
                pairs.append((i - 1, j - 1, w))
    pairs.sort()
    return pairs


def iter_markdown_lines_with_headings(md: str) -> list[tuple[int, str, str, bool]]:
    """Scan Markdown lines tracking fenced code blocks and enclosing heading.

    Returns list of (line_index, raw_line, current_heading, in_fenced_code).
    Note: fence delimiter lines themselves have in_fenced_code=True.
    """
    lines = md.splitlines()
    out: list[tuple[int, str, str, bool]] = []
    fence_char: str | None = None
    fence_len = 0
    heading = ""

    i = 0
    while i < len(lines):
        line = lines[i]
        if fence_char is not None:
            out.append((i, line, heading, True))
            stripped = line.lstrip(" ")
            indent = len(line) - len(stripped)
            if indent <= 3 and stripped.startswith(fence_char * fence_len):
                rest = stripped.lstrip(fence_char)
                if not rest.strip():
                    fence_char = None
                    fence_len = 0
            i += 1
            continue

        m = _FENCE_OPEN_RE.match(line)
        if m:
            delim, info = m.group(1), m.group(2)
            # CommonMark: backtick fence info string cannot contain backticks.
            if not (delim[0] == "`" and "`" in info):
                fence_char = delim[0]
                fence_len = len(delim)
                out.append((i, line, heading, True))
                i += 1
                continue

        hm = _ATX_HEADING_RE.match(line)
        if hm:
            heading = normalize_heading(hm.group(2))
            out.append((i, line, heading, False))
            i += 1
            continue

        if i + 1 < len(lines) and line.strip() and _SETEXT_UNDERLINE_RE.match(lines[i + 1]):
            if not line.lstrip().startswith(("|", ">", "-", "*", "+")):
                heading = normalize_heading(line)
                out.append((i, line, heading, False))
                out.append((i + 1, lines[i + 1], heading, False))
                i += 2
                continue

        out.append((i, line, heading, False))
        i += 1
    return out


def split_gfm_row(line: str) -> list[str]:
    """Split a GFM pipe-table row respecting escaped pipes and backtick code spans."""
    s = line.strip()
    if s.startswith("|"):
        s = s[1:]
    if s.endswith("|") and not s.endswith("\\|"):
        # Count trailing backslashes to ensure '|' isn't escaped.
        bs = 0
        k = len(s) - 2
        while k >= 0 and s[k] == "\\":
            bs += 1
            k -= 1
        if bs % 2 == 0:
            s = s[:-1]

    cells: list[str] = []
    buf: list[str] = []
    i = 0
    in_code = 0
    n = len(s)
    while i < n:
        ch = s[i]
        if ch == "\\" and in_code == 0 and i + 1 < n and s[i + 1] in ("|", "\\"):
            buf.append(s[i + 1])
            i += 2
            continue
        if ch == "`":
            tick_len = 1
            while i + tick_len < n and s[i + tick_len] == "`":
                tick_len += 1
            if in_code == 0:
                in_code = tick_len
            elif in_code == tick_len:
                in_code = 0
            buf.append("`" * tick_len)
            i += tick_len
            continue
        if ch == "|" and in_code == 0:
            cells.append("".join(buf))
            buf = []
            i += 1
            continue
        buf.append(ch)
        i += 1
    cells.append("".join(buf))
    return cells


def detect_is_html(doc: str) -> bool:
    """Heuristic check deciding whether a document string is HTML vs Markdown."""
    stripped = doc.lstrip()
    if not stripped:
        return False
    lower_head = stripped[:2000].lower()
    if lower_head.startswith(("<!doctype html", "<html", "<head", "<body")):
        return True
    return bool(re.search(r"<(?:table|pre|article|main|section|div|h[1-6]|p|a|img|span|ul|ol)\b[^>]*>", lower_head))


def mask_markdown_code(md: str) -> str:
    """Replace fenced code block contents and inline code spans with spaces (preserving offsets/newlines)."""
    chars = list(md)
    offset = 0
    fence_char: str | None = None
    fence_len = 0
    for line in md.splitlines(keepends=True):
        body = line.rstrip("\r\n")
        line_len = len(body)
        if fence_char is not None:
            for k in range(offset, offset + line_len):
                chars[k] = " "
            stripped = body.lstrip(" ")
            if len(body) - len(stripped) <= 3 and stripped.startswith(fence_char * fence_len):
                if not stripped.lstrip(fence_char).strip():
                    fence_char = None
                    fence_len = 0
            offset += len(line)
            continue

        m = _FENCE_OPEN_RE.match(body)
        if m:
            delim, info = m.group(1), m.group(2)
            if not (delim[0] == "`" and "`" in info):
                fence_char = delim[0]
                fence_len = len(delim)
                for k in range(offset, offset + line_len):
                    chars[k] = " "
                offset += len(line)
                continue

        # Mask inline code spans on non-fenced lines.
        i = 0
        while i < line_len:
            if body[i] == "`":
                tlen = 1
                while i + tlen < line_len and body[i + tlen] == "`":
                    tlen += 1
                close = body.find("`" * tlen, i + tlen)
                if close != -1:
                    # Make sure close isn't part of a longer run of backticks.
                    end = close + tlen
                    if end >= line_len or body[end] != "`":
                        for k in range(offset + i, offset + end):
                            chars[k] = " "
                        i = end
                        continue
                i += tlen
                continue
            i += 1
        offset += len(line)
    return "".join(chars)
