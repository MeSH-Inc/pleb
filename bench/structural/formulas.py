"""Lexical + normalized-AST math equivalence scorer (docs/61 §5 E2b #4).

Does NOT rely on KaTeX parse validity alone (KaTeX silently parses `\\\\approx` as
line break `\\\\` + literal text `approx`!). Implements:
(a) Explicit lexical detector for double-escaped TeX macros (`\\\\(frac|approx|sum|...)`,
    or any even run >= 2 of backslashes immediately before a known macro name, while
    allowing valid `\\\\ ` row breaks and odd-count `\\\\\\alpha` = `\\\\` + `\\alpha`).
(b) Lightweight normalized TeX token/tree AST structural F1 with standard MathJax/AMS
    macro whitelisting (unknown macros tracked in `unsupported_macros`). Unparseable
    candidates and double-escaped defects remain in the denominator as `0.0`!
(c) Separate false-trigger tracking for currency pairs (`$400 ... $900`) and literal
    bracket pairs (`[note]`, `[citation 1]`).
"""

from __future__ import annotations

import collections
import dataclasses
import re
from html.parser import HTMLParser
from typing import Any, Sequence

from ._match import (
    detect_is_html,
    hungarian_max_weight,
    mask_markdown_code,
    multiset_prf,
    normalize_ws,
)

# Standard MathJax / AMS / LaTeX math macro whitelist.
AMS_MACRO_WHITELIST = frozenset(
    {
        # Structure / fractions / roots / binomials
        "frac", "dfrac", "tfrac", "cfrac", "sqrt", "binom", "dbinom", "tbinom", "over",
        # Big operators
        "sum", "prod", "coprod", "int", "iint", "iiint", "oint", "lim", "limsup", "liminf",
        "bigcup", "bigcap", "bigoplus", "bigotimes", "max", "min", "sup", "inf", "arg",
        "argmax", "argmin", "det", "dim", "ker", "deg", "gcd", "exp", "log", "ln", "lg",
        "sin", "cos", "tan", "cot", "sec", "csc", "arcsin", "arccos", "arctan",
        "sinh", "cosh", "tanh", "Pr", "mod", "bmod", "pmod",
        # Greek letters
        "alpha", "beta", "gamma", "delta", "epsilon", "varepsilon", "zeta", "eta", "theta",
        "vartheta", "iota", "kappa", "lambda", "mu", "nu", "xi", "pi", "varpi", "rho",
        "varrho", "sigma", "varsigma", "tau", "upsilon", "phi", "varphi", "chi", "psi", "omega",
        "Gamma", "Delta", "Theta", "Lambda", "Xi", "Pi", "Sigma", "Upsilon", "Phi", "Psi", "Omega",
        # Relations & operators
        "approx", "sim", "simeq", "cong", "equiv", "propto", "neq", "ne", "leq", "le", "geq", "ge",
        "ll", "gg", "prec", "succ", "preceq", "succeq", "subset", "subseteq", "supset", "supseteq",
        "in", "notin", "ni", "cup", "cap", "setminus", "emptyset", "varnothing",
        "cdot", "cdots", "ldots", "dots", "vdots", "ddots", "times", "div", "pm", "mp",
        "oplus", "otimes", "circ", "bullet", "star", "ast", "perp", "parallel", "mid",
        "forall", "exists", "nexists", "neg", "lnot", "land", "lor", "implies", "iff",
        "nabla", "partial", "infty", "aleph", "hbar", "ell", "Re", "Im", "wp",
        # Arrows
        "to", "rightarrow", "leftarrow", "leftrightarrow", "Rightarrow", "Leftarrow",
        "Leftrightarrow", "mapsto", "longmapsto", "longrightarrow", "longleftarrow",
        "uparrow", "downarrow", "nearrow", "searrow",
        # Fonts / text / accents / delimiters / sizing
        "mathrm", "mathbf", "mathit", "mathsf", "mathtt", "mathbb", "mathcal", "mathfrak",
        "boldsymbol", "bm", "text", "textbf", "textit", "textrm", "operatorname",
        "hat", "widehat", "bar", "overline", "underline", "tilde", "widetilde", "vec",
        "dot", "ddot", "check", "breve", "acute", "grave",
        "left", "right", "big", "Big", "bigg", "Bigg", "langle", "rangle", "lfloor", "rfloor",
        "lceil", "rceil", "lVert", "rVert", "lvert", "rvert",
        # Environments / layout / spacing
        "begin", "end", "quad", "qquad", "thinspace", "enspace", "space", "displaystyle",
        "textstyle", "scriptstyle", "nonumber", "notag", "label", "tag", "color",
        "matrix", "pmatrix", "bmatrix", "vmatrix", "Vmatrix", "Bmatrix", "cases", "align",
        "aligned", "equation", "gather", "gathered", "array", "split", "quad", "qquad",
        "ldots", "cdots", "dots",
    }
)

# Macro canonicalization for dialect-equivalent AST comparison.
MACRO_CANON = {
    "dfrac": "frac",
    "tfrac": "frac",
    "cfrac": "frac",
    "dbinom": "binom",
    "tbinom": "binom",
    "le": "leq",
    "ge": "geq",
    "ne": "neq",
    "to": "rightarrow",
    "dots": "ldots",
    "lnot": "neg",
    "varepsilon": "epsilon",
    "varphi": "phi",
    "vartheta": "theta",
    "textrm": "text",
    "mathrm": "text",
}

# Fixed-arity macros where missing arguments mean a broken AST.
MACRO_ARITY = {
    "frac": 2,
    "binom": 2,
    "sqrt": 1,  # optional [...] handled explicitly
    "hat": 1,
    "widehat": 1,
    "bar": 1,
    "overline": 1,
    "underline": 1,
    "tilde": 1,
    "widetilde": 1,
    "vec": 1,
    "dot": 1,
    "ddot": 1,
    "mathbf": 1,
    "mathit": 1,
    "mathbb": 1,
    "mathcal": 1,
    "mathfrak": 1,
    "mathsf": 1,
    "mathtt": 1,
    "boldsymbol": 1,
    "bm": 1,
    "text": 1,
    "textbf": 1,
    "textit": 1,
    "operatorname": 1,
}

# Pure visual spacing / sizing commands stripped during AST normalization.
IGNORED_MACROS = frozenset(
    {
        "left", "right", "big", "Big", "bigg", "Bigg", "quad", "qquad",
        "thinspace", "enspace", "space", "displaystyle", "textstyle", "scriptstyle",
        "nonumber", "notag", ",", ";", ":", "!", " ",
    }
)

# Environments allowed inside `\begin{...}...\end{...}`.
ALLOWED_ENVS = frozenset(
    {
        "matrix", "pmatrix", "bmatrix", "vmatrix", "Vmatrix", "Bmatrix",
        "cases", "align", "align*", "aligned", "equation", "equation*",
        "gather", "gather*", "gathered", "array", "split", "smallmatrix",
    }
)

_DOUBLE_BS_RUN_RE = re.compile(r"(\\+)([A-Za-z]+)")
_CURRENCY_PAIR_RE = re.compile(
    r"\$\s?\d{1,3}(?:,\d{3})*(?:\.\d+)?(?:\s*(?:k|m|b|million|billion|thousand|usd|eur|gbp))?"
    r"[^$\n]{1,60}?"
    r"\$\s?\d{1,3}(?:,\d{3})*(?:\.\d+)?",
    re.IGNORECASE,
)
_CURRENCY_SINGLE_RE = re.compile(
    r"^\s*\d{1,3}(?:,\d{3})*(?:\.\d+)?\s*(?:k|m|b|million|billion|thousand|usd|eur|gbp|per|to|and|or|–|-|/)\s*"
    r"(?:\$?\s*\d{1,3}(?:,\d{3})*(?:\.\d+)?)?",
    re.IGNORECASE,
)
_LITERAL_BRACKET_RE = re.compile(r"(?<!\\)\[([A-Za-z][A-Za-z0-9 ,.:;/'\"§#-]{0,40})\]")
_DISPLAY_DOLLAR_RE = re.compile(r"\$\$(.+?)\$\$", re.DOTALL)
_DISPLAY_BRACKET_RE = re.compile(r"\\\[(.+?)\\\]", re.DOTALL)
_INLINE_PAREN_RE = re.compile(r"\\\((.+?)\\\)", re.DOTALL)
_INLINE_DOLLAR_RE = re.compile(r"(?<![\\$])\$(?!\s|\$)([^\n$]+?)(?<!\s|\$)\$(?!\d)")
_FENCE_MATH_RE = re.compile(r"^[ ]{0,3}(`{3,}|~{3,})[ \t]*(?:math|latex|tex)[ \t]*\n(.*?)\n[ ]{0,3}\1[ \t]*$", re.MULTILINE | re.DOTALL | re.IGNORECASE)


@dataclasses.dataclass(frozen=True)
class MathExpr:
    raw: str
    display: bool = False
    explicit_markup: bool = True  # True for <annotation>, math/tex script, $$, \[, \(, ```math


@dataclasses.dataclass(frozen=True)
class _Tok:
    kind: str  # MACRO, LBRACE, RBRACE, LBRACK, RBRACK, SUP, SUB, ROW_BREAK, AMP, IDENT, NUM, OP, CHAR_SPACE
    val: str


def detect_double_backslash_macros(tex: str) -> list[str]:
    """Detect even-length backslash runs (>= 2) immediately before a known TeX/AMS macro.

    Examples:
    - `\\approx` (2 backslashes) -> FLAGGED (`["\\approx"]` / `["approx"]`)
    - `\\\\frac` (4 backslashes) -> FLAGGED
    - `\\approx` (1 backslash) -> clean
    - `a \\\\ b` (followed by space) -> clean
    - `a \\\\\\alpha` (3 backslashes = `\\\\` + `\\alpha`) -> clean
    """
    hits: list[str] = []
    for m in _DOUBLE_BS_RUN_RE.finditer(tex):
        slashes, name = m.group(1), m.group(2)
        if len(slashes) >= 2 and len(slashes) % 2 == 0:
            if name in AMS_MACRO_WHITELIST or name in MACRO_CANON or name in MACRO_ARITY:
                hits.append(f"{slashes}{name}")
    return hits


def _is_currency_like(content: str) -> bool:
    """Detect whether a candidate math expression is actually a currency range/pair."""
    s = content.strip()
    if not s:
        return False
    # If it contains genuine TeX macros or `=`/`^`/`_` math structure, not pure currency.
    if re.search(r"\\[A-Za-z]+|[=^_{}]", s):
        return False
    if "$" in s and re.search(r"\d", s):
        return True
    if _CURRENCY_SINGLE_RE.match(s) and re.search(r"\b(?:to|and|or|per|usd|eur|gbp|million|billion|thousand)\b|[–-]", s, re.I):
        return True
    return False


def _is_literal_bracket_false_trigger(content: str, *, explicit_markup: bool) -> bool:
    """Detect literal prose brackets like `[note]` or `[citation 1]` mistaken as math."""
    s = content.strip()
    if not s:
        return False
    if explicit_markup:
        return False
    if re.search(r"\\[A-Za-z]+|[=^_{}+\-*/<>]", s):
        return False
    return bool(re.match(r"^[A-Za-z][A-Za-z0-9 ,.:;/'\"§#-]{0,40}$", s))


def _tokenize_tex(tex: str) -> tuple[list[_Tok], str | None]:
    tokens: list[_Tok] = []
    i = 0
    n = len(tex)
    while i < n:
        ch = tex[i]
        if ch.isspace():
            i += 1
            continue
        if ch == "\\":
            if i + 1 >= n:
                return ([], "trailing_backslash")
            nxt = tex[i + 1]
            if nxt == "\\":
                tokens.append(_Tok("ROW_BREAK", "\\\\"))
                i += 2
                continue
            if nxt.isalpha():
                j = i + 1
                while j < n and tex[j].isalpha():
                    j += 1
                tokens.append(_Tok("MACRO", tex[i + 1 : j]))
                i = j
                continue
            # Single-character escaped control symbol (`\{`, `\}`, `\,`, `\;`, `\:`, `\!`, `\%`, etc.)
            if nxt in (",", ";", ":", "!", " "):
                i += 2
                continue
            if nxt in ("{", "}", "%", "$", "&", "_", "#", "[", "]"):
                tokens.append(_Tok("OP", "\\" + nxt))
                i += 2
                continue
            tokens.append(_Tok("MACRO", nxt))
            i += 2
            continue
        if ch == "{":
            tokens.append(_Tok("LBRACE", "{"))
        elif ch == "}":
            tokens.append(_Tok("RBRACE", "}"))
        elif ch == "[":
            tokens.append(_Tok("LBRACK", "["))
        elif ch == "]":
            tokens.append(_Tok("RBRACK", "]"))
        elif ch == "^":
            tokens.append(_Tok("SUP", "^"))
        elif ch == "_":
            tokens.append(_Tok("SUB", "_"))
        elif ch == "&":
            tokens.append(_Tok("AMP", "&"))
        elif ch.isdigit():
            j = i
            while j < n and (tex[j].isdigit() or (tex[j] == "." and j + 1 < n and tex[j + 1].isdigit())):
                j += 1
            tokens.append(_Tok("NUM", tex[i:j]))
            i = j
            continue
        elif ch.isalpha():
            tokens.append(_Tok("IDENT", ch))
        else:
            tokens.append(_Tok("OP", ch))
        i += 1
    return (tokens, None)


@dataclasses.dataclass(frozen=True)
class _Node:
    kind: str
    val: str = ""
    children: tuple["_Node", ...] = ()


class _TexParseError(Exception):
    pass


class _TexParser:
    def __init__(self, tokens: list[_Tok]) -> None:
        self.tokens = tokens
        self.pos = 0
        self.unsupported_macros: list[str] = []

    def peek(self) -> _Tok | None:
        return self.tokens[self.pos] if self.pos < len(self.tokens) else None

    def pop(self) -> _Tok:
        if self.pos >= len(self.tokens):
            raise _TexParseError("unexpected_eof")
        tok = self.tokens[self.pos]
        self.pos += 1
        return tok

    def parse_seq(self, *, stop_at_rbrace: bool = False, stop_env: str | None = None) -> _Node:
        items: list[_Node] = []
        while self.pos < len(self.tokens):
            tok = self.peek()
            assert tok is not None
            if stop_at_rbrace and tok.kind == "RBRACE":
                self.pop()
                return _collapse_seq(items)
            if tok.kind == "RBRACE":
                raise _TexParseError("unmatched_rbrace")
            if tok.kind == "MACRO" and tok.val == "end":
                if stop_env is None:
                    raise _TexParseError("unexpected_end")
                self.pop()
                env_name = self._parse_env_name()
                if env_name != stop_env:
                    raise _TexParseError(f"mismatched_end:{stop_env}!={env_name}")
                return _collapse_seq(items)
            atom = self.parse_atom_with_scripts()
            if atom is not None:
                items.append(atom)
        if stop_at_rbrace:
            raise _TexParseError("unclosed_lbrace")
        if stop_env is not None:
            raise _TexParseError(f"unclosed_env:{stop_env}")
        return _collapse_seq(items)

    def _parse_env_name(self) -> str:
        tok = self.pop()
        if tok.kind != "LBRACE":
            raise _TexParseError("expected_env_lbrace")
        parts: list[str] = []
        while True:
            t2 = self.pop()
            if t2.kind == "RBRACE":
                break
            parts.append(t2.val)
        return "".join(parts).strip()

    def _parse_required_arg(self) -> _Node:
        tok = self.peek()
        if tok is None:
            raise _TexParseError("missing_required_arg")
        if tok.kind == "LBRACE":
            self.pop()
            return self.parse_seq(stop_at_rbrace=True)
        return self.parse_base_atom()

    def parse_atom_with_scripts(self) -> _Node | None:
        base = self.parse_base_atom()
        if base is None:
            return None
        sup_node: _Node | None = None
        sub_node: _Node | None = None
        while self.pos < len(self.tokens):
            tok = self.peek()
            assert tok is not None
            if tok.kind == "SUP":
                self.pop()
                if sup_node is not None:
                    raise _TexParseError("double_superscript")
                sup_node = self._parse_required_arg()
            elif tok.kind == "SUB":
                self.pop()
                if sub_node is not None:
                    raise _TexParseError("double_subscript")
                sub_node = self._parse_required_arg()
            else:
                break
        if sup_node is None and sub_node is None:
            return base
        # Canonical child ordering: (base, sub_or_empty, sup_or_empty) so `x^2_i` == `x_i^2`!
        return _Node(
            "SCRIPT",
            "",
            (
                base,
                sub_node if sub_node is not None else _Node("EMPTY"),
                sup_node if sup_node is not None else _Node("EMPTY"),
            ),
        )

    def parse_base_atom(self) -> _Node | None:
        tok = self.pop()
        if tok.kind == "LBRACE":
            return self.parse_seq(stop_at_rbrace=True)
        if tok.kind == "RBRACE":
            raise _TexParseError("unmatched_rbrace")
        if tok.kind == "SUP" or tok.kind == "SUB":
            # Bare script attached to empty base is invalid unless preceded by an atom.
            raise _TexParseError("orphan_script")
        if tok.kind == "MACRO":
            raw_name = tok.val
            if raw_name in IGNORED_MACROS:
                return None
            if raw_name == "begin":
                env_name = self._parse_env_name()
                if env_name not in ALLOWED_ENVS:
                    self.unsupported_macros.append(f"env:{env_name}")
                body = self.parse_seq(stop_env=env_name)
                return _Node("ENV", env_name.rstrip("*"), (body,))
            if raw_name == "end":
                raise _TexParseError("unexpected_end")
            if raw_name not in AMS_MACRO_WHITELIST and raw_name not in MACRO_CANON:
                self.unsupported_macros.append(f"\\{raw_name}")
            name = MACRO_CANON.get(raw_name, raw_name)
            if name == "sqrt":
                # Optional degree `[n]`
                opt_args: list[_Node] = []
                if self.peek() is not None and self.peek().kind == "LBRACK":  # type: ignore[union-attr]
                    self.pop()
                    deg_items: list[_Node] = []
                    while True:
                        nxt = self.peek()
                        if nxt is None:
                            raise _TexParseError("unclosed_sqrt_bracket")
                        if nxt.kind == "RBRACK":
                            self.pop()
                            break
                        a = self.parse_atom_with_scripts()
                        if a is not None:
                            deg_items.append(a)
                    opt_args.append(_collapse_seq(deg_items))
                radicand = self._parse_required_arg()
                return _Node("CMD", "sqrt", tuple(opt_args + [radicand]))
            arity = MACRO_ARITY.get(name, 0)
            if arity > 0:
                args = tuple(self._parse_required_arg() for _ in range(arity))
                if name == "text":
                    # Flatten literal text inside \text{...}/\mathrm{...} to a single TEXT atom.
                    return _Node("TEXT", _flatten_text(args[0]))
                return _Node("CMD", name, args)
            return _Node("MACRO", name)
        if tok.kind in ("NUM", "IDENT", "OP", "LBRACK", "RBRACK", "ROW_BREAK", "AMP"):
            return _Node(tok.kind, tok.val)
        raise _TexParseError(f"unexpected_token:{tok.kind}")


def _collapse_seq(items: list[_Node]) -> _Node:
    if not items:
        return _Node("EMPTY")
    if len(items) == 1:
        return items[0]
    return _Node("SEQ", "", tuple(items))


def _flatten_text(node: _Node) -> str:
    if node.kind in ("IDENT", "NUM", "OP", "TEXT"):
        return node.val
    if node.kind == "SEQ":
        return "".join(_flatten_text(c) for c in node.children)
    if node.kind == "MACRO":
        return f"\\{node.val}"
    return node.val


def parse_normalized_tex(tex: str) -> tuple[_Node | None, dict[str, Any]]:
    """Lexically validate and parse a TeX formula into a normalized AST."""
    double_bs = detect_double_backslash_macros(tex)
    meta: dict[str, Any] = {
        "double_backslash_macros": double_bs,
        "unsupported_macros": [],
        "error": None,
        "valid": False,
    }
    if double_bs:
        meta["error"] = "double_backslash_macro"
        return (None, meta)
    if not tex.strip():
        meta["error"] = "empty"
        return (None, meta)
    tokens, tok_err = _tokenize_tex(tex)
    if tok_err is not None:
        meta["error"] = tok_err
        return (None, meta)
    parser = _TexParser(tokens)
    try:
        ast_node = parser.parse_seq()
    except _TexParseError as exc:
        meta["error"] = str(exc)
        meta["unsupported_macros"] = sorted(set(parser.unsupported_macros))
        return (None, meta)
    if ast_node.kind == "EMPTY":
        meta["error"] = "empty_ast"
        return (None, meta)
    meta["unsupported_macros"] = sorted(set(parser.unsupported_macros))
    meta["valid"] = True
    return (ast_node, meta)


def _ast_edge_signatures(node: _Node, parent_ctx: str = "ROOT") -> list[tuple[str, str, str, int]]:
    """Emit ordered parent-role-indexed AST signatures preserving argument order."""
    sigs: list[tuple[str, str, str, int]] = [(parent_ctx, node.kind, node.val, len(node.children))]
    for idx, child in enumerate(node.children):
        if node.kind == "SEQ":
            # Include position relative to neighbor tokens so `a - b` != `b - a`!
            prev_sig = f"{node.children[idx - 1].kind}:{node.children[idx - 1].val}" if idx > 0 else "BOS"
            role = f"SEQ[{idx}|{prev_sig}]"
        elif node.kind == "SCRIPT":
            role = ("BASE", "SUB", "SUP")[idx]
        elif node.kind == "CMD":
            role = f"{node.val}[arg{idx}]"
        elif node.kind == "ENV":
            role = f"ENV[{node.val}]"
        else:
            role = f"{node.kind}[{idx}]"
        sigs.extend(_ast_edge_signatures(child, role))
    return sigs


def ast_structural_f1(gold_ast: _Node, pred_ast: _Node) -> float:
    """Compute structural AST F1 (1.0 iff normalized AST trees match)."""
    if gold_ast == pred_ast:
        return 1.0
    _, _, _, _, _, f1 = multiset_prf(_ast_edge_signatures(gold_ast), _ast_edge_signatures(pred_ast))
    return f1


class _HTMLMathParser(HTMLParser):
    """Extract MathML `<annotation encoding="application/x-tex">`, `<script type="math/tex">`, and data-tex."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.exprs: list[MathExpr] = []
        self._skip_depth = 0
        self._in_annotation = False
        self._annotation_display = False
        self._annotation_parts: list[str] = []
        self._in_math_script = False
        self._script_display = False
        self._script_parts: list[str] = []
        self._math_depth = 0
        self._katex_visual_depth = 0
        self._prose_parts: list[str] = []
        self._has_katex_annotation_in_math = False

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        t = tag.lower()
        ad = {k.lower(): (v or "") for k, v in attrs}
        if t in ("pre", "code", "style", "noscript", "template"):
            self._skip_depth += 1
            return
        if t == "script":
            stype = ad.get("type", "").lower()
            if stype.startswith("math/tex"):
                self._in_math_script = True
                self._script_display = "display" in stype
                self._script_parts = []
            else:
                self._skip_depth += 1
            return
        if self._skip_depth > 0:
            return
        cls_tokens = set(ad.get("class", "").lower().split())
        if self._katex_visual_depth > 0:
            if t == "span":
                self._katex_visual_depth += 1
            return
        if t == "span" and ("katex-html" in cls_tokens or "mjx-assistive-mathml" in cls_tokens):
            self._katex_visual_depth = 1
            return
        if ad.get("data-tex") or ad.get("data-latex"):
            tex = (ad.get("data-tex") or ad.get("data-latex") or "").strip()
            if tex:
                cls = ad.get("class", "").lower()
                self.exprs.append(MathExpr(raw=tex, display=("display" in cls), explicit_markup=True))
                return
        if t == "math":
            self._math_depth += 1
            self._has_katex_annotation_in_math = False
            self._annotation_display = ad.get("display", "").lower() == "block"
            return
        if t == "annotation":
            enc = ad.get("encoding", "").lower()
            if "tex" in enc or "latex" in enc:
                self._in_annotation = True
                self._annotation_parts = []
                self._has_katex_annotation_in_math = True

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if t == "script" and self._in_math_script:
            tex = "".join(self._script_parts).strip()
            self._in_math_script = False
            if tex:
                self.exprs.append(MathExpr(raw=tex, display=self._script_display, explicit_markup=True))
            return
        if t in ("pre", "code", "style", "script", "noscript", "template"):
            if self._skip_depth > 0:
                self._skip_depth -= 1
            return
        if self._skip_depth > 0:
            return
        if self._katex_visual_depth > 0:
            if t == "span":
                self._katex_visual_depth -= 1
            return
        if t == "annotation" and self._in_annotation:
            self._in_annotation = False
            tex = "".join(self._annotation_parts).strip()
            if tex:
                self.exprs.append(MathExpr(raw=tex, display=self._annotation_display, explicit_markup=True))
            return
        if t == "math" and self._math_depth > 0:
            self._math_depth -= 1
            return
        if t in ("p", "div", "li", "h1", "h2", "h3", "h4", "h5", "h6", "td", "th"):
            self._prose_parts.append("\n")

    def handle_data(self, data: str) -> None:
        if self._in_math_script:
            self._script_parts.append(data)
            return
        if self._skip_depth > 0:
            return
        if self._in_annotation:
            self._annotation_parts.append(data)
            return
        if self._katex_visual_depth > 0:
            return
        if self._math_depth == 0:
            self._prose_parts.append(data)

    def prose_text(self) -> str:
        return "".join(self._prose_parts)


def _extract_tex_from_prose(text: str) -> tuple[list[MathExpr], list[str], list[str]]:
    """Extract raw TeX delimiters from prose while tracking currency & bracket non-math triggers."""
    exprs: list[MathExpr] = []
    currency_triggers: list[str] = []
    bracket_triggers: list[str] = []

    work = text
    # Display `$$...$$`
    def _take_display_dollar(m: re.Match[str]) -> str:
        body = m.group(1).strip()
        if _is_currency_like(body):
            currency_triggers.append(m.group(0))
        elif body:
            exprs.append(MathExpr(raw=body, display=True, explicit_markup=True))
        return " " * len(m.group(0))

    work = _DISPLAY_DOLLAR_RE.sub(_take_display_dollar, work)

    # Display `\[...\]`
    def _take_display_bracket(m: re.Match[str]) -> str:
        body = m.group(1).strip()
        if body:
            exprs.append(MathExpr(raw=body, display=True, explicit_markup=True))
        return " " * len(m.group(0))

    work = _DISPLAY_BRACKET_RE.sub(_take_display_bracket, work)

    # Inline `\(...\)`
    def _take_inline_paren(m: re.Match[str]) -> str:
        body = m.group(1).strip()
        if body:
            exprs.append(MathExpr(raw=body, display=False, explicit_markup=True))
        return " " * len(m.group(0))

    work = _INLINE_PAREN_RE.sub(_take_inline_paren, work)

    # Currency pairs in remaining prose (tracked as non-math false-trigger guards, NOT formulas!)
    for cm in _CURRENCY_PAIR_RE.finditer(work):
        currency_triggers.append(normalize_ws(cm.group(0)))

    # Mask currency spans before inline `$...$` extraction so `$400 ... $900` is NOT treated as math!
    masked_work = _CURRENCY_PAIR_RE.sub(lambda m: " " * len(m.group(0)), work)
    for im in _INLINE_DOLLAR_RE.finditer(masked_work):
        body = im.group(1).strip()
        if _is_currency_like(body):
            currency_triggers.append(normalize_ws(im.group(0)))
        elif body:
            exprs.append(MathExpr(raw=body, display=False, explicit_markup=False))

    # Track literal bracket pairs `[note]` (non-math triggers; ignored unless mis-extracted).
    for bm in _LITERAL_BRACKET_RE.finditer(masked_work):
        bracket_triggers.append(bm.group(0))

    return (exprs, currency_triggers, bracket_triggers)


def extract_math(doc: str, *, fmt: str = "auto") -> tuple[list[MathExpr], list[str], list[str]]:
    """Extract (formulas, currency_prose_spans, literal_bracket_prose_spans) from HTML or Markdown."""
    if fmt == "auto":
        fmt = "html" if detect_is_html(doc) else "markdown"
    if fmt == "html":
        parser = _HTMLMathParser()
        parser.feed(doc)
        parser.close()
        prose_exprs, cur, brk = _extract_tex_from_prose(parser.prose_text())
        return (parser.exprs + prose_exprs, cur, brk)
    if fmt == "markdown":
        exprs: list[MathExpr] = []
        # Extract ```math / ```latex / ```tex fenced blocks first.
        def _take_fence(m: re.Match[str]) -> str:
            body = m.group(2).strip()
            if body:
                exprs.append(MathExpr(raw=body, display=True, explicit_markup=True))
            return "\n"

        without_math_fences = _FENCE_MATH_RE.sub(_take_fence, doc)
        masked = mask_markdown_code(without_math_fences)
        prose_exprs, cur, brk = _extract_tex_from_prose(masked)
        return (exprs + prose_exprs, cur, brk)
    raise ValueError(f"unsupported math format: {fmt}")


def score_formula_lists(
    gold_formulas: Sequence[str | MathExpr],
    pred_formulas: Sequence[str | MathExpr],
    *,
    prose_currency_spans: Sequence[str] = (),
    prose_bracket_spans: Sequence[str] = (),
) -> dict[str, Any]:
    """Score candidate formulas against gold formulas (keeping unparseable candidates as 0.0!)."""
    g_list = [f if isinstance(f, MathExpr) else MathExpr(raw=f, explicit_markup=True) for f in gold_formulas]
    p_list = [f if isinstance(f, MathExpr) else MathExpr(raw=f, explicit_markup=True) for f in pred_formulas]

    g_parsed = [parse_normalized_tex(g.raw) for g in g_list]
    p_parsed = [parse_normalized_tex(p.raw) for p in p_list]

    # Classify false triggers inside candidate formulas (currency & literal bracket pairs).
    currency_false_triggers: list[str] = []
    bracket_false_triggers: list[str] = []
    for p in p_list:
        raw_s = p.raw.strip()
        if _is_currency_like(raw_s):
            currency_false_triggers.append(p.raw)
        elif re.match(r"^\[[A-Za-z][A-Za-z0-9 ,.:;/'\"§#-]{0,40}\]$", raw_s):
            bracket_false_triggers.append(p.raw)
        elif _is_literal_bracket_false_trigger(raw_s, explicit_markup=False):
            # Bare prose inside a formula list (e.g. `note` extracted from `[note]`).
            for brk in prose_bracket_spans:
                if brk.strip("[]").strip().lower() == raw_s.lower():
                    bracket_false_triggers.append(p.raw)
                    break

    double_bs_count = sum(1 for _, m in p_parsed if m["double_backslash_macros"])
    double_bs_hits = [hit for _, m in p_parsed for hit in m["double_backslash_macros"]]
    parse_fail_count = sum(1 for node, _ in p_parsed if node is None)
    unsupported = sorted({u for _, m in p_parsed for u in m["unsupported_macros"]})

    g_n = len(g_list)
    p_n = len(p_list)
    if g_n == 0 and p_n == 0:
        return {
            "gold_formula_count": 0,
            "pred_formula_count": 0,
            "matched_formula_count": 0,
            "ast_structural_f1": 1.0,
            "exact_ast_match_rate": 1.0,
            "double_backslash_count": 0,
            "double_backslash_hits": [],
            "parse_failure_count": 0,
            "unsupported_macros": [],
            "currency_false_trigger_count": 0,
            "bracket_false_trigger_count": 0,
            "currency_false_triggers": [],
            "bracket_false_triggers": [],
            "prose_currency_span_count": len(prose_currency_spans),
            "prose_bracket_span_count": len(prose_bracket_spans),
            "pairs": [],
        }

    # Build bipartite similarity matrix: unparseable candidates (including double-backslash defects)
    # strictly score 0.0 and remain in the denominator!
    weights: list[list[float]] = []
    for g_node, _ in g_parsed:
        row: list[float] = []
        for p_node, p_meta in p_parsed:
            if g_node is None or p_node is None or p_meta["double_backslash_macros"]:
                row.append(0.0)
            else:
                row.append(ast_structural_f1(g_node, p_node))
        weights.append(row)

    matches = hungarian_max_weight(weights, min_weight=0.0) if (g_n and p_n) else []
    exact_matches = sum(1 for _, _, w in matches if w >= 1.0 - 1e-9)
    sum_scores = sum(w for _, _, w in matches)
    # F1-style symmetric denominator keeping ALL unmatched gold and ALL unparseable/false-trigger
    # candidates in the denominator as 0.0!
    denom_f1 = (2.0 * sum_scores) / (g_n + p_n) if (g_n + p_n) > 0 else 1.0
    exact_rate = (2.0 * exact_matches) / (g_n + p_n) if (g_n + p_n) > 0 else 1.0

    pair_details = [
        {
            "gold": g_list[i].raw,
            "pred": p_list[j].raw,
            "ast_f1": round(w, 6),
            "exact": w >= 1.0 - 1e-9,
        }
        for i, j, w in matches
    ]

    return {
        "gold_formula_count": g_n,
        "pred_formula_count": p_n,
        "matched_formula_count": len(matches),
        "ast_structural_f1": round(denom_f1, 6),
        "exact_ast_match_rate": round(exact_rate, 6),
        "double_backslash_count": double_bs_count,
        "double_backslash_hits": double_bs_hits,
        "parse_failure_count": parse_fail_count,
        "unsupported_macros": unsupported,
        "currency_false_trigger_count": len(currency_false_triggers),
        "bracket_false_trigger_count": len(bracket_false_triggers),
        "currency_false_triggers": currency_false_triggers,
        "bracket_false_triggers": bracket_false_triggers,
        "prose_currency_span_count": len(prose_currency_spans),
        "prose_bracket_span_count": len(prose_bracket_spans),
        "pairs": pair_details,
    }


def score_math_documents(
    gold_doc: str,
    pred_doc: str,
    *,
    gold_format: str = "auto",
    pred_format: str = "auto",
) -> dict[str, Any]:
    """Extract and score math formulas across two documents (HTML or Markdown)."""
    g_exprs, g_cur, g_brk = extract_math(gold_doc, fmt=gold_format)
    p_exprs, _, _ = extract_math(pred_doc, fmt=pred_format)
    return score_formula_lists(
        g_exprs,
        p_exprs,
        prose_currency_spans=g_cur,
        prose_bracket_spans=g_brk,
    )
