"""Dialect-invariant bipartite code-block fidelity scorer (docs/61 §5 E2b #3).

Separates five distinct signals (never conflating them):
1. **Ordered token alignment** (LCS / SequenceMatcher ratio preserving newlines,
   so statement/line reordering strictly drops below 1.0).
2. **Syntax validity** (`ast.parse` for Python, `json.loads` for JSON,
   `xml.etree.ElementTree` for XML, string/comment-aware brace/bracket/quote
   balance for JS/TS/Rust/C/Go/Java/CSS, and YAML basic structural check).
3. **Leading-indentation exact match** on indentation-sensitive languages
   (Python, YAML, Make [preserving literal tabs], Haskell, Nim, Pug, Sass, CoffeeScript).
4. **Language-tag precision / recall / F1** (with alias canonicalization).
5. **Line-number gutter-leak detection** (`| 1 |`, `1 |`, `1: `, sequential leading integers,
   and spurious pure-gutter `<pre>` blocks).
"""

from __future__ import annotations

import ast
import collections
import dataclasses
import difflib
import html as html_lib
import json
import re
import xml.etree.ElementTree as ET
from html.parser import HTMLParser
from typing import Any, Sequence

from ._match import (
    detect_is_html,
    hungarian_max_weight,
    normalize_heading,
    prf_from_counts,
)

LANG_ALIASES = {
    "py": "python",
    "python3": "python",
    "py3": "python",
    "yml": "yaml",
    "js": "javascript",
    "mjs": "javascript",
    "cjs": "javascript",
    "jsx": "javascript",
    "ts": "typescript",
    "tsx": "typescript",
    "rs": "rust",
    "sh": "shell",
    "bash": "shell",
    "zsh": "shell",
    "shell": "shell",
    "console": "shell",
    "makefile": "make",
    "gnumake": "make",
    "make": "make",
    "md": "markdown",
    "markdown": "markdown",
    "json": "json",
    "yaml": "yaml",
    "toml": "toml",
    "sql": "sql",
    "go": "go",
    "golang": "go",
    "c": "c",
    "cpp": "cpp",
    "c++": "cpp",
    "cc": "cpp",
    "java": "java",
    "css": "css",
    "xml": "xml",
    "html": "html",
    "hs": "haskell",
    "haskell": "haskell",
    "nim": "nim",
    "pug": "pug",
    "sass": "sass",
    "coffeescript": "coffeescript",
    "coffee": "coffeescript",
}

INDENT_SENSITIVE_LANGS = frozenset(
    {"python", "yaml", "make", "haskell", "nim", "pug", "sass", "coffeescript"}
)

BRACE_LANGS = frozenset({"javascript", "typescript", "rust", "go", "c", "cpp", "java", "css"})

_TOKEN_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*|\d+(?:\.\d+)?|\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'|\n|[^\sA-Za-z0-9_]")
_FENCE_OPEN_RE = re.compile(r"^[ ]{0,3}(`{3,}|~{3,})(.*)$")
_ATX_RE = re.compile(r"^[ ]{0,3}(#{1,6})[ \t]+(.*?)(?:[ \t]+#+[ \t]*)?$")
_PIPE_GUTTER_RE = re.compile(r"^\s*\|\s*(\d+)\s*\|")
_BAR_GUTTER_RE = re.compile(r"^\s*(\d+)\s*[|│]\s?")
_COLON_GUTTER_RE = re.compile(r"^\s*(\d+):\s")
_SPACE_GUTTER_RE = re.compile(r"^\s*(\d{1,5})(?:[ \t]+)(.+)$")
_PURE_NUMBER_LINE_RE = re.compile(r"^\s*(\d{1,5})\s*$")


@dataclasses.dataclass(frozen=True)
class CodeBlock:
    heading: str
    language: str  # canonicalized lowercase or ""
    code: str
    source_format: str = "html"  # "html" | "markdown"
    is_indented_fence: bool = False


def canonical_lang(raw: str | None) -> str:
    if not raw:
        return ""
    tok = raw.strip().split()[0].lower().strip(",;")
    for prefix in ("language-", "lang-", "highlight-source-", "brush:", "source-"):
        if tok.startswith(prefix):
            tok = tok[len(prefix) :]
    tok = tok.strip("{}.")
    return LANG_ALIASES.get(tok, tok)


def _strip_common_outer_indent(code: str, *, preserve_tabs: bool = False) -> str:
    """Normalize trailing whitespace and strip outer uniform indentation across non-empty lines."""
    lines = [ln.rstrip() for ln in code.replace("\r\n", "\n").replace("\r", "\n").split("\n")]
    # Trim leading and trailing completely blank lines.
    while lines and not lines[0].strip():
        lines.pop(0)
    while lines and not lines[-1].strip():
        lines.pop()
    if not lines:
        return ""
    indents: list[str] = []
    for ln in lines:
        if ln.strip():
            ws = ln[: len(ln) - len(ln.lstrip(" \t"))]
            indents.append(ws)
    if not indents:
        return "\n".join(lines)
    # Find longest common prefix of spaces/tabs (for Make, avoid stripping literal tabs
    # when a recipe line starts with `\t` alone).
    if preserve_tabs and any(ind.startswith("\t") for ind in indents):
        return "\n".join(lines)
    common = indents[0]
    for ind in indents[1:]:
        k = 0
        while k < len(common) and k < len(ind) and common[k] == ind[k]:
            k += 1
        common = common[:k]
    if common:
        return "\n".join(ln[len(common) :] if ln.startswith(common) else ln for ln in lines)
    return "\n".join(lines)


def _tokenize_ordered(code: str, *, language: str = "") -> list[str]:
    norm = _strip_common_outer_indent(code, preserve_tabs=(language == "make"))
    return _TOKEN_RE.findall(norm)


def ordered_token_alignment(gold_code: str, pred_code: str, *, language: str = "") -> float:
    """Ordered token alignment ratio (LCS-based F1 / SequenceMatcher, preserving line order)."""
    gt = _tokenize_ordered(gold_code, language=language)
    pt = _tokenize_ordered(pred_code, language=language)
    if not gt and not pt:
        return 1.0
    if not gt or not pt:
        return 0.0
    if gt == pt:
        return 1.0
    matcher = difflib.SequenceMatcher(a=gt, b=pt, autojunk=False)
    matched = sum(blk.size for blk in matcher.get_matching_blocks())
    return (2.0 * matched) / (len(gt) + len(pt))


def leading_indent_exact_match(gold_code: str, pred_code: str, *, language: str = "") -> tuple[bool, bool]:
    """Compare leading indentation vector across non-empty lines.

    Returns (exact_match, tab_space_mismatch).
    Strips only uniform outer baseline indentation (except literal leading tabs in Make).
    """
    preserve_tabs = language == "make"
    g_norm = _strip_common_outer_indent(gold_code, preserve_tabs=preserve_tabs)
    p_norm = _strip_common_outer_indent(pred_code, preserve_tabs=preserve_tabs)
    g_lines = [ln for ln in g_norm.split("\n") if ln.strip()]
    p_lines = [ln for ln in p_norm.split("\n") if ln.strip()]
    g_ind = [ln[: len(ln) - len(ln.lstrip(" \t"))] for ln in g_lines]
    p_ind = [ln[: len(ln) - len(ln.lstrip(" \t"))] for ln in p_lines]
    if g_ind == p_ind:
        return (True, False)
    # Check if difference is strictly tabs-vs-spaces expansion (4 spaces).
    g_exp = [w.replace("\t", "    ") for w in g_ind]
    p_exp = [w.replace("\t", "    ") for w in p_ind]
    tab_space_diff = (not preserve_tabs) and (g_exp == p_exp)
    return (False, tab_space_diff)


def _check_balanced_braces(code: str, *, language: str = "") -> bool:
    """String- and comment-aware delimiter balance check for brace-family languages."""
    pairs = {"{": "}", "[": "]", "(": ")"}
    closing = {v: k for k, v in pairs.items()}
    stack: list[str] = []
    i = 0
    n = len(code)
    in_str: str | None = None
    in_line_comment = False
    in_block_comment = False
    while i < n:
        ch = code[i]
        nxt = code[i + 1] if i + 1 < n else ""
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
            i += 1
            continue
        if in_block_comment:
            if ch == "*" and nxt == "/":
                in_block_comment = False
                i += 2
                continue
            i += 1
            continue
        if in_str is not None:
            if ch == "\\":
                i += 2
                continue
            if ch == in_str:
                in_str = None
            i += 1
            continue
        if ch == "/" and nxt == "/":
            if language != "css":
                in_line_comment = True
                i += 2
                continue
        if ch == "/" and nxt == "*":
            in_block_comment = True
            i += 2
            continue
        if ch in ('"', "'", "`"):
            in_str = ch
            i += 1
            continue
        if ch in pairs:
            stack.append(ch)
        elif ch in closing:
            if not stack or stack[-1] != closing[ch]:
                return False
            stack.pop()
        i += 1
    return in_str is None and not in_block_comment and not stack


def check_syntax_validity(code: str, language: str) -> bool | None:
    """Return True/False for syntax validity, or None if no checker applies."""
    lang = canonical_lang(language)
    norm = _strip_common_outer_indent(code, preserve_tabs=(lang == "make"))
    if not norm.strip():
        return False
    if lang == "python":
        try:
            ast.parse(norm)
            return True
        except SyntaxError:
            return False
    if lang == "json":
        try:
            json.loads(norm)
            return True
        except (ValueError, json.JSONDecodeError):
            return False
    if lang == "xml":
        try:
            ET.fromstring(norm)
            return True
        except ET.ParseError:
            return False
    if lang == "yaml":
        # Basic structural check: no leading tabs for indentation and balanced quotes on lines.
        for ln in norm.split("\n"):
            if ln.startswith("\t"):
                return False
        return _check_balanced_braces(norm, language="yaml")
    if lang == "make":
        # Make recipes must preserve valid content; check non-empty.
        return bool(norm.strip())
    if lang in BRACE_LANGS:
        return _check_balanced_braces(norm, language=lang)
    return None


def _is_sequential(nums: Sequence[int]) -> bool:
    if len(nums) < 2:
        return False
    if nums[0] not in (0, 1) and len(nums) < 3:
        return False
    return all(nums[i] == nums[i - 1] + 1 for i in range(1, len(nums)))


def detect_gutter_leak(code: str) -> tuple[bool, list[str]]:
    """Detect leaked line-number gutters (`| 1 |`, `1 |`, `1: `, sequential leading integers)."""
    lines = [ln for ln in code.replace("\r\n", "\n").split("\n") if ln.strip()]
    if not lines:
        return (False, [])
    reasons: list[str] = []

    # 1. Pure line-number gutter block (e.g. `<pre>1\n2\n3</pre>`).
    if len(lines) >= 2:
        pure_nums = []
        for ln in lines:
            m = _PURE_NUMBER_LINE_RE.match(ln)
            if m:
                pure_nums.append(int(m.group(1)))
        if len(pure_nums) == len(lines) and _is_sequential(pure_nums):
            reasons.append("pure_gutter_block")

    # 2. Markdown pipe gutter `| 1 | code`
    pipe_nums: list[int] = []
    for ln in lines:
        m = _PIPE_GUTTER_RE.match(ln)
        if m:
            pipe_nums.append(int(m.group(1)))
    if len(pipe_nums) >= 2 and len(pipe_nums) >= max(2, int(0.8 * len(lines))) and _is_sequential(pipe_nums):
        reasons.append("pipe_gutter")

    # 3. Single-bar gutter `1 | code` or `1 │ code`
    bar_nums: list[int] = []
    for ln in lines:
        m = _BAR_GUTTER_RE.match(ln)
        if m:
            bar_nums.append(int(m.group(1)))
    if len(bar_nums) >= 2 and len(bar_nums) >= max(2, int(0.8 * len(lines))) and _is_sequential(bar_nums):
        reasons.append("bar_gutter")

    # 4. Colon gutter `1: code` (require >= 2 sequential starting at 0/1 or >= 3 sequential)
    colon_nums: list[int] = []
    for ln in lines:
        m = _COLON_GUTTER_RE.match(ln)
        if m:
            colon_nums.append(int(m.group(1)))
    if len(colon_nums) >= 2 and len(colon_nums) >= max(2, int(0.8 * len(lines))) and _is_sequential(colon_nums):
        reasons.append("colon_gutter")

    # 5. Whitespace-separated sequential leading line numbers `1  def f():\n2      return 1`
    space_nums: list[int] = []
    for ln in lines:
        m = _SPACE_GUTTER_RE.match(ln)
        if m:
            # Guard against code lines like `1 + 2` or `200 OK` by requiring >= 2 spaces OR
            # 3+ sequential lines starting at 1.
            after = m.group(2)
            if not re.match(r"^[+\-*/%=<>]", after):
                space_nums.append(int(m.group(1)))
    if (
        len(space_nums) >= 2
        and len(space_nums) == len(lines)
        and _is_sequential(space_nums)
        and (len(space_nums) >= 3 or all(re.match(r"^\s*\d+[ \t]{2,}", ln) for ln in lines))
    ):
        reasons.append("sequential_leading_gutter")

    return (len(reasons) > 0, reasons)


def _extract_lang_from_attrs(attrs: dict[str, str]) -> str:
    for key in ("data-lang", "data-language"):
        if attrs.get(key):
            return canonical_lang(attrs[key])
    cls = attrs.get("class", "")
    for tok in cls.split():
        low = tok.lower()
        if low.startswith(("language-", "lang-", "highlight-source-", "source-")):
            return canonical_lang(low)
    return ""


class _HTMLCodeParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.blocks: list[CodeBlock] = []
        self._skip_depth = 0
        self._heading_stack: list[list[str]] = []
        self._last_heading = ""
        self._pre_depth = 0
        self._pre_lang = ""
        self._pre_heading = ""
        self._pre_parts: list[str] = []
        self._in_gutter_cell = 0
        self._in_code_inside_pre = 0

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        t = tag.lower()
        ad = {k.lower(): (v or "") for k, v in attrs}
        if t in ("script", "style", "noscript", "template"):
            self._skip_depth += 1
            return
        if self._skip_depth > 0:
            return
        if t in ("h1", "h2", "h3", "h4", "h5", "h6") and self._pre_depth == 0:
            self._heading_stack.append([])
            return
        if t == "pre":
            if self._pre_depth == 0:
                self._pre_lang = _extract_lang_from_attrs(ad)
                self._pre_heading = self._last_heading
                self._pre_parts = []
            self._pre_depth += 1
            return
        if self._pre_depth > 0:
            cls = ad.get("class", "").lower()
            # Skip explicit visual line-number gutter spans inside `<pre>` in HTML gold.
            if any(g in cls.split() for g in ("lineno", "linenos", "hljs-ln-numbers", "line-number", "gutter")):
                self._in_gutter_cell += 1
                return
            if t == "code":
                self._in_code_inside_pre += 1
                if not self._pre_lang:
                    self._pre_lang = _extract_lang_from_attrs(ad)
            if t == "br" and self._in_gutter_cell == 0:
                self._pre_parts.append("\n")

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if t in ("script", "style", "noscript", "template"):
            if self._skip_depth > 0:
                self._skip_depth -= 1
            return
        if self._skip_depth > 0:
            return
        if t in ("h1", "h2", "h3", "h4", "h5", "h6") and self._heading_stack and self._pre_depth == 0:
            txt = normalize_heading("".join(self._heading_stack.pop()))
            if txt:
                self._last_heading = txt
            return
        if self._pre_depth > 0:
            if self._in_gutter_cell > 0 and t in ("span", "td", "div"):
                self._in_gutter_cell -= 1
                return
            if t == "code" and self._in_code_inside_pre > 0:
                self._in_code_inside_pre -= 1
            if t == "pre":
                self._pre_depth -= 1
                if self._pre_depth == 0:
                    raw = "".join(self._pre_parts)
                    # Exclude pure empty `<pre>` wrappers.
                    if raw.strip():
                        self.blocks.append(
                            CodeBlock(
                                heading=self._pre_heading,
                                language=self._pre_lang,
                                code=_strip_common_outer_indent(raw, preserve_tabs=(self._pre_lang == "make")),
                                source_format="html",
                            )
                        )
                    self._pre_parts = []
                    self._pre_lang = ""

    def handle_data(self, data: str) -> None:
        if self._skip_depth > 0:
            return
        if self._heading_stack and self._pre_depth == 0:
            self._heading_stack[-1].append(data)
            return
        if self._pre_depth > 0 and self._in_gutter_cell == 0:
            self._pre_parts.append(data)


def extract_html_code_blocks(html_text: str) -> list[CodeBlock]:
    parser = _HTMLCodeParser()
    parser.feed(html_text)
    parser.close()
    return parser.blocks


def extract_markdown_code_blocks(md: str) -> list[CodeBlock]:
    """Extract fenced and indented code blocks from Markdown."""
    lines = md.replace("\r\n", "\n").replace("\r", "\n").split("\n")
    blocks: list[CodeBlock] = []
    heading = ""
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        fm = _FENCE_OPEN_RE.match(line)
        if fm:
            delim, info = fm.group(1), fm.group(2)
            if not (delim[0] == "`" and "`" in info):
                fchar = delim[0]
                flen = len(delim)
                lang = canonical_lang(info)
                body: list[str] = []
                j = i + 1
                while j < n:
                    l2 = lines[j]
                    stripped = l2.lstrip(" ")
                    if len(l2) - len(stripped) <= 3 and stripped.startswith(fchar * flen):
                        if not stripped.lstrip(fchar).strip():
                            j += 1
                            break
                    body.append(l2)
                    j += 1
                # Skip ```math / ```latex fences from code scoring (owned by formulas.py).
                if lang not in ("math", "latex", "tex"):
                    raw_code = "\n".join(body)
                    blocks.append(
                        CodeBlock(
                            heading=heading,
                            language=lang,
                            code=_strip_common_outer_indent(raw_code, preserve_tabs=(lang == "make")),
                            source_format="markdown",
                        )
                    )
                i = j
                continue

        hm = _ATX_RE.match(line)
        if hm:
            heading = normalize_heading(hm.group(2))
            i += 1
            continue

        # Indented code block (preceded by blank line or start of doc, 4 spaces or 1 tab).
        prev_blank = (i == 0) or (not lines[i - 1].strip())
        if prev_blank and (line.startswith("    ") or line.startswith("\t")) and line.strip():
            # Avoid grabbing indented list continuation unless clearly code-like.
            body_lines: list[str] = []
            j = i
            while j < n:
                lj = lines[j]
                if not lj.strip():
                    # Include blank line only if another indented line follows.
                    if j + 1 < n and (lines[j + 1].startswith("    ") or lines[j + 1].startswith("\t")):
                        body_lines.append("")
                        j += 1
                        continue
                    break
                if lj.startswith("    "):
                    body_lines.append(lj[4:])
                    j += 1
                elif lj.startswith("\t"):
                    body_lines.append(lj[1:])
                    j += 1
                else:
                    break
            raw_code = "\n".join(body_lines)
            if raw_code.strip():
                blocks.append(
                    CodeBlock(
                        heading=heading,
                        language="",
                        code=_strip_common_outer_indent(raw_code),
                        source_format="markdown",
                        is_indented_fence=True,
                    )
                )
            i = j
            continue

        i += 1
    return blocks


def extract_code_blocks(doc: str, *, fmt: str = "auto") -> list[CodeBlock]:
    if fmt == "auto":
        fmt = "html" if detect_is_html(doc) else "markdown"
    if fmt == "html":
        return extract_html_code_blocks(doc)
    if fmt == "markdown":
        return extract_markdown_code_blocks(doc)
    raise ValueError(f"unsupported code format: {fmt}")


def _code_pair_affinity(gold: CodeBlock, pred: CodeBlock) -> float:
    """Bag + ordered similarity guiding Hungarian pairing even under reordering/guttering."""
    lang = gold.language or pred.language
    ord_sim = ordered_token_alignment(gold.code, pred.code, language=lang)
    gt = collections.Counter(t for t in _tokenize_ordered(gold.code, language=lang) if t != "\n")
    pt = collections.Counter(t for t in _tokenize_ordered(pred.code, language=lang) if t != "\n")
    g_n, p_n = sum(gt.values()), sum(pt.values())
    bag_sim = (2.0 * sum((gt & pt).values()) / (g_n + p_n)) if (g_n + p_n) > 0 else 0.0
    ctx_bonus = 0.05 if (gold.heading and gold.heading == pred.heading) else 0.0
    return min(1.0, max(ord_sim, 0.70 * bag_sim + 0.25 * ord_sim + ctx_bonus))


def score_code_documents(
    gold_doc: str,
    pred_doc: str,
    *,
    gold_format: str = "auto",
    pred_format: str = "auto",
) -> dict[str, Any]:
    gold_blocks = extract_code_blocks(gold_doc, fmt=gold_format)
    pred_blocks = extract_code_blocks(pred_doc, fmt=pred_format)
    return score_code_block_lists(gold_blocks, pred_blocks)


def score_code_block_lists(
    gold_blocks: Sequence[CodeBlock],
    pred_blocks: Sequence[CodeBlock],
) -> dict[str, Any]:
    g_n = len(gold_blocks)
    p_n = len(pred_blocks)

    # Check gutter leaks on ALL predicted blocks (including spurious pure-gutter `<pre>1\n2\n3</pre>`).
    gutter_leak_blocks = 0
    gutter_details: list[dict[str, Any]] = []
    for idx, pb in enumerate(pred_blocks):
        leaked, reasons = detect_gutter_leak(pb.code)
        if leaked:
            gutter_leak_blocks += 1
            gutter_details.append({"pred_pos": idx, "reasons": reasons})

    if g_n == 0 and p_n == 0:
        return {
            "gold_block_count": 0,
            "pred_block_count": 0,
            "matched_block_count": 0,
            "unmatched_gold_blocks": 0,
            "spurious_pred_blocks": 0,
            "block_match_f1": 1.0,
            "ordered_token_alignment": 1.0,
            "syntax_valid_rate": 1.0,
            "syntax_regression_count": 0,
            "indent_sensitive_count": 0,
            "leading_indent_exact_match": 1.0,
            "tab_space_mismatch_count": 0,
            "language_tag_precision": 1.0,
            "language_tag_recall": 1.0,
            "language_tag_f1": 1.0,
            "gutter_leak_blocks": 0,
            "gutter_leak_rate": 0.0,
            "gutter_details": [],
            "pairs": [],
        }

    weights = [[_code_pair_affinity(g, p) for p in pred_blocks] for g in gold_blocks] if (g_n and p_n) else []
    matches = hungarian_max_weight(weights, min_weight=0.15) if weights else []

    ord_scores: list[float] = []
    syntax_checked = 0
    syntax_valid = 0
    syntax_regressions = 0
    indent_checked = 0
    indent_exact = 0
    tab_space_mismatches = 0
    lang_tp = lang_gold = lang_pred = 0
    pair_details: list[dict[str, Any]] = []

    matched_g = {i for i, _, _ in matches}
    matched_p = {j for _, j, _ in matches}

    for i, j, _ in matches:
        g = gold_blocks[i]
        p = pred_blocks[j]
        lang = g.language or p.language
        ord_f1 = ordered_token_alignment(g.code, p.code, language=lang)
        ord_scores.append(ord_f1)

        g_syn = check_syntax_validity(g.code, lang)
        p_syn = check_syntax_validity(p.code, lang)
        if p_syn is not None:
            syntax_checked += 1
            if p_syn:
                syntax_valid += 1
            if g_syn is True and p_syn is False:
                syntax_regressions += 1

        indent_ok: bool | None = None
        if lang in INDENT_SENSITIVE_LANGS:
            indent_checked += 1
            indent_ok, ts_diff = leading_indent_exact_match(g.code, p.code, language=lang)
            if indent_ok:
                indent_exact += 1
            if ts_diff:
                tab_space_mismatches += 1

        if g.language:
            lang_gold += 1
        if p.language:
            lang_pred += 1
        if g.language and p.language and g.language == p.language:
            lang_tp += 1

        p_leaked, p_reasons = detect_gutter_leak(p.code)
        pair_details.append(
            {
                "gold_lang": g.language,
                "pred_lang": p.language,
                "ordered_token_alignment": round(ord_f1, 6),
                "gold_syntax_valid": g_syn,
                "pred_syntax_valid": p_syn,
                "indent_exact_match": indent_ok,
                "gutter_leak": p_leaked,
                "gutter_reasons": p_reasons,
            }
        )

    # Account for unmatched gold and spurious pred blocks in denominator!
    for i, g in enumerate(gold_blocks):
        if i not in matched_g:
            if g.language:
                lang_gold += 1
            if g.language in INDENT_SENSITIVE_LANGS:
                indent_checked += 1
    for j, p in enumerate(pred_blocks):
        if j not in matched_p:
            if p.language:
                lang_pred += 1

    # Penalize unmatched gold and spurious pred blocks by dividing total matched alignment
    # across max(g_n, p_n) — or exact denominator 0.5*(g_n + p_n) so spurious extras drop score.
    denom = max(g_n, p_n)
    page_ord_align = sum(ord_scores) / denom if denom > 0 else 1.0
    _, _, match_f1 = prf_from_counts(len(matches), g_n, p_n)
    lang_prec, lang_rec, lang_f1 = prf_from_counts(lang_tp, lang_gold, lang_pred)

    return {
        "gold_block_count": g_n,
        "pred_block_count": p_n,
        "matched_block_count": len(matches),
        "unmatched_gold_blocks": g_n - len(matches),
        "spurious_pred_blocks": p_n - len(matches),
        "block_match_f1": round(match_f1, 6),
        "ordered_token_alignment": round(page_ord_align, 6),
        "syntax_valid_rate": round(syntax_valid / syntax_checked, 6) if syntax_checked else None,
        "syntax_checked_count": syntax_checked,
        "syntax_regression_count": syntax_regressions,
        "indent_sensitive_count": indent_checked,
        "leading_indent_exact_match": round(indent_exact / indent_checked, 6) if indent_checked else None,
        "tab_space_mismatch_count": tab_space_mismatches,
        "language_tag_precision": round(lang_prec, 6) if (lang_gold or lang_pred) else None,
        "language_tag_recall": round(lang_rec, 6) if (lang_gold or lang_pred) else None,
        "language_tag_f1": round(lang_f1, 6) if (lang_gold or lang_pred) else None,
        "gutter_leak_blocks": gutter_leak_blocks,
        "gutter_leak_rate": round(gutter_leak_blocks / p_n, 6) if p_n else 0.0,
        "gutter_details": gutter_details,
        "pairs": pair_details,
    }
