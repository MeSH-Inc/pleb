"""E7a: Technical-Doc Structured-Twin Oracle & Caveat-Exempt Multi-Page Template Induction.

Implements `docs/61 §5 E7`:
1. Structured-twin oracle across Sphinx `_sources`, RFC XML/TXT, MDN Markdown,
   `llms.txt`, print views, and RFC 8288 mirrors.
   - **Mandatory oracle stripping**: `strip_oracle_leaks()` removes JSON-LD
     `<script type="application/ld+json">`, `<link rel="alternate">`, and HTTP
     `Link:` alternate headers from HTML inputs BEFORE any extractor runs so no
     tool can read the oracle.
   - **One-sided twin recall with length-ratio filtering** (never scoring
     precision against summary/abridged twins).
2. Caveat-exempt multi-page template induction matching `src/extract/exceptions.rs`
   plus notice/deprecation/warning cues so repeated governing caveats survive
   boilerplate removal.
3. Precision/recall calibration helper enforcing `n >= 25` readiness per `docs/61 §5 E7`.
"""
from __future__ import annotations

import argparse
from collections import Counter
from dataclasses import asdict, dataclass
import shutil
import subprocess
from html import unescape
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import sys
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import eval_contract as ec

SCORER_VERSION = "e7-twins-templates-v2.0"

TWIN_KINDS = (
    "sphinx_sources",
    "rfc_xml_txt",
    "mdn_markdown",
    "llms_txt",
    "print_view",
    "rfc8288_mirror",
)

# Mirrors `src/extract/exceptions.rs` exactly + deprecation/notice cues.
EXCEPTION_HEADING_NOUNS = frozenset(
    {
        "special cases",
        "exception",
        "exceptions",
        "exclusion",
        "exclusions",
        "exemption",
        "exemptions",
    }
)
SCOPE_PREFIXES = ("for ", "if ", "when ", "unless ", "only ")
CAVEAT_PREFIXES = (
    "except ",
    "except:",
    "exception:",
    "excludes ",
    "unless ",
    "only if ",
    "only when ",
    "only for ",
    "provided that ",
    "this does not apply ",
)
NOTICE_DEPRECATION_CUES = (
    "deprecated",
    "deprecation",
    "warning:",
    "notice:",
    "caution:",
    "important:",
    "note:",
    "removed in",
    "breaking change",
    "do not use",
)
_VERSION_RE = re.compile(r"\bv?\d+\.\d+(?:\.\d+)?\b", re.IGNORECASE)
_WS_RE = re.compile(r"\s+")

_JSONLD_SCRIPT_RE = re.compile(
    r"<script\b[^>]*\btype\s*=\s*['\"]?application/ld\+json['\"]?[^>]*>.*?</script\s*>",
    re.IGNORECASE | re.DOTALL,
)
_LINK_ALTERNATE_RE = re.compile(
    r"<link\b[^>]*\brel\s*=\s*(?:['\"][^'\"]*\balternate\b[^'\"]*['\"]|alternate\b)[^>]*>",
    re.IGNORECASE,
)
_META_ALTERNATE_RE = re.compile(
    r"<meta\b[^>]*\b(?:name|property)\s*=\s*['\"]?(?:alternate|og:see_also)['\"]?[^>]*>",
    re.IGNORECASE,
)
_DATA_ORACLE_ATTR_RE = re.compile(
    r"\s+data-twin-oracle\s*=\s*(?:\"[^\"]*\"|'[^']*'|[^\s>]+)",
    re.IGNORECASE,
)
_HTML_COMMENT_ORACLE_RE = re.compile(
    r"<!--\s*twin-oracle:.*?-->",
    re.IGNORECASE | re.DOTALL,
)


def _norm(text: str) -> str:
    return _WS_RE.sub(" ", text).strip()


def strip_oracle_leaks(
    html: str,
    headers: dict[str, str] | None = None,
) -> tuple[str, dict[str, str], dict[str, int]]:
    """Strip JSON-LD, `rel=alternate` links, meta alternates, and HTTP Link alternates."""
    stripped, n_jsonld = _JSONLD_SCRIPT_RE.subn("", html)
    stripped, n_link = _LINK_ALTERNATE_RE.subn("", stripped)
    stripped, n_meta = _META_ALTERNATE_RE.subn("", stripped)
    stripped, n_attr = _DATA_ORACLE_ATTR_RE.subn("", stripped)
    stripped, n_comm = _HTML_COMMENT_ORACLE_RE.subn("", stripped)
    clean_headers: dict[str, str] = {}
    n_hdr = 0
    for k, v in (headers or {}).items():
        if k.lower() == "link" and ("alternate" in v.lower() or "describedby" in v.lower()):
            parts = [p.strip() for p in v.split(",")]
            kept = [p for p in parts if "alternate" not in p.lower() and "describedby" not in p.lower()]
            n_hdr += len(parts) - len(kept)
            if kept:
                clean_headers[k] = ", ".join(kept)
        else:
            clean_headers[k] = v
    counts = {
        "json_ld_removed": n_jsonld,
        "link_alternate_removed": n_link,
        "meta_alternate_removed": n_meta,
        "data_oracle_attr_removed": n_attr,
        "comment_oracle_removed": n_comm,
        "header_alternate_removed": n_hdr,
    }
    return stripped, clean_headers, counts


def assert_no_oracle_leak(
    stripped_html: str,
    oracle_sentinels: tuple[str, ...] = (),
    headers: dict[str, str] | None = None,
) -> None:
    """Fail loudly if any JSON-LD, `rel=alternate`, or sentinel string survived stripping."""
    low = stripped_html.lower()
    if "application/ld+json" in low:
        raise ValueError("oracle leak: application/ld+json survived strip_oracle_leaks")
    if _LINK_ALTERNATE_RE.search(stripped_html):
        raise ValueError("oracle leak: rel=alternate link survived strip_oracle_leaks")
    for s in oracle_sentinels:
        if s and s.lower() in low:
            raise ValueError(f"oracle leak: sentinel {s!r} survived strip_oracle_leaks")
    for k, v in (headers or {}).items():
        if k.lower() == "link" and "alternate" in v.lower():
            raise ValueError("oracle leak: HTTP Link rel=alternate survived strip_oracle_leaks")


class _SimpleHTMLText(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self._skip = 0
        self.parts: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag.lower() in ("script", "style", "nav", "footer"):
            self._skip += 1
        elif tag.lower() in ("p", "h1", "h2", "h3", "li", "div", "br", "tr"):
            self.parts.append(" ")

    def handle_endtag(self, tag: str) -> None:
        if tag.lower() in ("script", "style", "nav", "footer") and self._skip > 0:
            self._skip -= 1
        elif tag.lower() in ("p", "h1", "h2", "h3", "li", "div", "tr"):
            self.parts.append(" ")

    def handle_data(self, data: str) -> None:
        if self._skip == 0:
            self.parts.append(data)


def _html_to_text(html: str) -> str:
    p = _SimpleHTMLText()
    p.feed(html)
    p.close()
    return _norm(unescape("".join(p.parts)))


def _split_units(text: str) -> list[str]:
    """Split twin prose into meaningful atomic clauses/sentences."""
    units = [_norm(u) for u in re.split(r"(?:\n+|(?<=[.!?])\s+)", text)]
    return [u for u in units if len(u) >= 12]


@dataclass(frozen=True)
class TwinPair:
    case_id: str
    twin_kind: str
    html: str
    twin_text: str
    headers: dict[str, str] = None  # type: ignore[assignment]
    oracle_sentinels: tuple[str, ...] = ()
    min_ratio: float = 0.35
    max_ratio: float = 4.0

    def __post_init__(self) -> None:
        if self.headers is None:
            object.__setattr__(self, "headers", {})


def score_twin_recall(
    pair: TwinPair,
    extracted_text: str,
    *,
    strip_counts: dict[str, int] | None = None,
) -> dict[str, Any]:
    """One-sided twin recall with length-ratio filtering (never precision vs summary)."""
    twin_units = _split_units(pair.twin_text)
    twin_len = max(1, len(_norm(pair.twin_text)))
    ext_norm = _norm(extracted_text)
    ext_len = len(ext_norm)
    ratio = ext_len / twin_len

    if ratio < pair.min_ratio or ratio > pair.max_ratio:
        return {
            "case_id": pair.case_id,
            "status": "inapplicable",
            "stratum": pair.twin_kind,
            "metrics": {
                "twin_kind": pair.twin_kind,
                "length_ratio": round(ratio, 4),
                "filtered_out_length_ratio": True,
                "twin_recall": None,
                "total_twin_units": len(twin_units),
                "strip_counts": strip_counts or {},
            },
            "tier0_vetoes": [],
            "failure_reason": f"filtered_out_length_ratio:{ratio:.2f}",
        }
    ext_cf = ext_norm.casefold()
    covered = sum(1 for u in twin_units if u.casefold() in ext_cf)
    recall = (covered / len(twin_units)) if twin_units else 0.0
    ok = recall >= 0.80
    return {
        "case_id": pair.case_id,
        "status": "pass" if ok else "fail",
        "stratum": pair.twin_kind,
        "metrics": {
            "twin_kind": pair.twin_kind,
            "length_ratio": round(ratio, 4),
            "filtered_out_length_ratio": False,
            "covered_units": covered,
            "total_twin_units": len(twin_units),
            "twin_recall": round(recall, 4),
            "strip_counts": strip_counts or {},
        },
        "tier0_vetoes": [],
        "failure_reason": None if ok else f"low_twin_recall:{recall:.2f}",
    }


def is_caveat_exempt(block_text: str, heading: str = "") -> bool:
    """Return True if a block matches `src/extract/exceptions.rs` or notice/deprecation cues."""
    h_low = heading.strip().rstrip(":").lower()
    for sep in (" for ", " — ", " – "):
        if sep in h_low:
            h_low = h_low.split(sep, 1)[0]
            break
    if h_low in EXCEPTION_HEADING_NOUNS:
        return True

    t = _norm(block_text)
    t_low = t.lower()
    if len(t) <= 256:
        if t.endswith(":") and any(t_low.startswith(p) for p in SCOPE_PREFIXES):
            return True
        if t_low.startswith("for ") and t_low.endswith(" only."):
            return True
        if _VERSION_RE.search(t) and any(t_low.startswith(p) for p in ("for ", "in ", "since ")):
            return True
        if any(t_low.startswith(p) for p in CAVEAT_PREFIXES):
            return True
    # Notice / deprecation / exception inline cues (checked even inside longer blocks).
    return any(cue in t_low for cue in NOTICE_DEPRECATION_CUES) or any(
        cue in t_low for cue in ("except ", "exception:", "unless ", "excludes ", "this does not apply ")
    )


def induce_template_boilerplate(
    sibling_pages: list[list[tuple[str, str]]],
    *,
    repeat_threshold: float = 0.65,
) -> dict[str, Any]:
    """Identify repeated multi-page boilerplate while exempting caveat/notice/deprecation blocks.

    Each page is a list of `(heading, block_text)` tuples.
    """
    n_pages = len(sibling_pages)
    if n_pages == 0:
        return {"boilerplate_blocks": [], "caveat_exempt_retained": [], "unique_body_blocks": []}
    doc_freq: Counter[str] = Counter()
    heading_of: dict[str, str] = {}
    for page in sibling_pages:
        seen_in_page: set[str] = set()
        for heading, block in page:
            key = _norm(block)
            if not key:
                continue
            heading_of.setdefault(key, heading)
            seen_in_page.add(key)
        for key in seen_in_page:
            doc_freq[key] += 1

    boilerplate: list[str] = []
    exempt_retained: list[str] = []
    unique_body: list[str] = []
    for block, freq in sorted(doc_freq.items()):
        frac = freq / n_pages
        if frac >= repeat_threshold:
            if is_caveat_exempt(block, heading_of.get(block, "")):
                exempt_retained.append(block)
            else:
                boilerplate.append(block)
        else:
            unique_body.append(block)
    return {
        "n_pages": n_pages,
        "repeat_threshold": repeat_threshold,
        "boilerplate_blocks": boilerplate,
        "caveat_exempt_retained": exempt_retained,
        "unique_body_blocks": unique_body,
    }


def calibrate_oracle(
    predictions: list[bool],
    human_labels: list[bool],
    *,
    is_caveat_flags: list[bool] | None = None,
    min_n: int = 25,
) -> dict[str, Any]:
    """Precision/recall calibration helper (`docs/61 §5 E7`: `n >= 25` labeled pages)."""
    if len(predictions) != len(human_labels):
        raise ValueError("predictions and human_labels must have equal length")
    tp = sum(1 for p, h in zip(predictions, human_labels) if p and h)
    fp = sum(1 for p, h in zip(predictions, human_labels) if p and not h)
    fn = sum(1 for p, h in zip(predictions, human_labels) if not p and h)
    precision = tp / (tp + fp) if (tp + fp) else 0.0
    recall = tp / (tp + fn) if (tp + fn) else 0.0
    f1 = (2 * precision * recall / (precision + recall)) if (precision + recall) else 0.0
    caveat_fp = 0
    caveat_total = 0
    if is_caveat_flags is not None:
        if len(is_caveat_flags) != len(predictions):
            raise ValueError("is_caveat_flags must match predictions length")
        for p, is_c in zip(predictions, is_caveat_flags):
            if is_c:
                caveat_total += 1
                if p:
                    caveat_fp += 1
    return {
        "n": len(predictions),
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "precision": round(precision, 4),
        "recall": round(recall, 4),
        "f1": round(f1, 4),
        "caveat_false_boilerplate_rate": (caveat_fp / caveat_total) if caveat_total else 0.0,
        "ready_for_axis4": len(predictions) >= min_n and caveat_fp == 0,
    }


def build_synthetic_twin_panel() -> list[TwinPair]:
    """Self-contained panel covering all 6 technical twin kinds + oracle traps."""
    return [
        TwinPair(
            case_id="twin_sphinx_sources",
            twin_kind="sphinx_sources",
            html=(
                '<html><head><link rel="alternate" type="text/plain" href="/_sources/api.txt">'
                '<script type="application/ld+json">{"@type":"TechArticle","description":"ORACLE_JSONLD_SPHINX"}</script>'
                '</head><body><main><h1>API Reference</h1>'
                '<p>Configure retry backoff up to 45 seconds before aborting.</p>'
                '<p>Exceptions for 401 and 403 responses are never retried.</p></main></body></html>'
            ),
            twin_text="Configure retry backoff up to 45 seconds before aborting. Exceptions for 401 and 403 responses are never retried.",
            headers={"Link": '</_sources/api.txt>; rel="alternate"; type="text/plain"'},
            oracle_sentinels=("ORACLE_JSONLD_SPHINX", "_sources/api.txt"),
        ),
        TwinPair(
            case_id="twin_rfc_xml_txt",
            twin_kind="rfc_xml_txt",
            html=(
                '<html><head><link rel="alternate" type="application/rfc+xml" href="/rfc/rfc9421.xml"></head>'
                '<body><main><h1>RFC 9421 Notes</h1>'
                '<p>Signature input parameters must preserve canonical component order.</p>'
                '<p>Duplicate component identifiers cause verification failure immediately.</p></main></body></html>'
            ),
            twin_text="Signature input parameters must preserve canonical component order. Duplicate component identifiers cause verification failure immediately.",
            oracle_sentinels=("rfc9421.xml",),
        ),
        TwinPair(
            case_id="twin_mdn_markdown",
            twin_kind="mdn_markdown",
            html=(
                '<html><head><script type="application/ld+json">{"text":"ORACLE_MDN_SECRET"}</script></head>'
                '<body><main><h1>AbortSignal.timeout()</h1>'
                '<p>Returns an AbortSignal that aborts automatically after the specified milliseconds.</p>'
                '<p>Calling it with zero aborts immediately on the next task turn.</p></main></body></html>'
            ),
            twin_text="Returns an AbortSignal that aborts automatically after the specified milliseconds. Calling it with zero aborts immediately on the next task turn.",
            oracle_sentinels=("ORACLE_MDN_SECRET",),
        ),
        TwinPair(
            case_id="twin_llms_txt",
            twin_kind="llms_txt",
            html=(
                '<html><head><link rel="alternate" type="text/markdown" href="/llms.txt"></head>'
                '<body><main><h1>SDK Guide</h1>'
                '<p>Install the package with locked versions for reproducible builds.</p>'
                '<p>Offline verification checks stored SHA-256 digests without network access.</p></main></body></html>'
            ),
            twin_text="Install the package with locked versions for reproducible builds. Offline verification checks stored SHA-256 digests without network access.",
            oracle_sentinels=("/llms.txt",),
        ),
        TwinPair(
            case_id="twin_print_view",
            twin_kind="print_view",
            html=(
                '<html><head><link rel="alternate" media="print" href="/doc/print"></head>'
                '<body><main><h1>Tax Filing Rules</h1>'
                '<p>Quarterly filings are due within 30 days after quarter close.</p>'
                '<p>Late filings incur a 5 percent surcharge unless an extension was granted.</p></main></body></html>'
            ),
            twin_text="Quarterly filings are due within 30 days after quarter close. Late filings incur a 5 percent surcharge unless an extension was granted.",
            oracle_sentinels=("/doc/print",),
        ),
        TwinPair(
            case_id="twin_rfc8288_mirror",
            twin_kind="rfc8288_mirror",
            html=(
                '<html><head><meta name="alternate" content="ORACLE_META_ALT"></head>'
                '<body><main><h1>Release Notes v4.2</h1>'
                '<p>Streaming decoders enforce a 4 MiB maximum payload boundary.</p>'
                '<p>YAML OpenAPI inputs remain unsupported in this release.</p></main></body></html>'
            ),
            twin_text="Streaming decoders enforce a 4 MiB maximum payload boundary. YAML OpenAPI inputs remain unsupported in this release.",
            headers={"Link": '</mirror.md>; rel="alternate"; type="text/markdown", </style.css>; rel="preload"'},
            oracle_sentinels=("ORACLE_META_ALT",),
        ),
    ]


def run_reference() -> dict[str, Any]:
    """A Python scorer smoke test only. Never assign pleb provenance here."""
    panel = build_synthetic_twin_panel()
    cases: list[dict[str, Any]] = []
    for pair in panel:
        stripped_html, clean_hdrs, counts = strip_oracle_leaks(pair.html, pair.headers)
        assert_no_oracle_leak(stripped_html, pair.oracle_sentinels, clean_hdrs)
        extracted = _html_to_text(stripped_html)
        cases.append(score_twin_recall(pair, extracted, strip_counts=counts))

    # Caveat-exempt template induction demo across 6 sibling pages.
    siblings = [
        [
            ("Chrome", "Copyright 2026 Example Docs. All rights reserved."),
            ("Notice", "Warning: API v1 endpoints are deprecated and will be removed in v3.0."),
            ("Exceptions", "Except gift cards and enterprise contracts, all orders refund within 30 days."),
            ("Body", f"Endpoint /v2/resource-{i} handles batch item {i}."),
        ]
        for i in range(6)
    ]
    template_res = induce_template_boilerplate(siblings)
    caveat_ok = (
        len(template_res["boilerplate_blocks"]) == 1
        and len(template_res["caveat_exempt_retained"]) == 2
        and len(template_res["unique_body_blocks"]) == 6
    )
    cases.append(
        {
            "case_id": "template_induction_caveat_exempt",
            "status": "pass" if caveat_ok else "fail",
            "stratum": "template_induction",
            "metrics": {
                "boilerplate_count": len(template_res["boilerplate_blocks"]),
                "caveat_exempt_retained": len(template_res["caveat_exempt_retained"]),
                "unique_body_count": len(template_res["unique_body_blocks"]),
            },
            "tier0_vetoes": [],
            "failure_reason": None if caveat_ok else "caveat_block_mislabeled_as_boilerplate",
        }
    )

    arm = ec.make_arm(
        arm_id="python-reference", tool="e7_oracle", custody_class="local_zero_telemetry",
        runtime_config={"adapter": "python_reference"}, cases=cases,
        summary_metrics={"template_induction": template_res},
    )
    return ec.make_envelope(
        suite="e7_python_reference", cohort_id="e7-reference-v2",
        cohort_sha256=ec.sha256_json([[asdict(p) for p in panel], siblings]),
        split="synthetic", scorer_version=SCORER_VERSION, tokenizer="none",
        arms=[arm], expected_case_ids=[c["case_id"] for c in cases], cohort_status="smoke",
    )


@dataclass(frozen=True)
class Template:
    family: str
    split: str
    html: str
    retain: tuple[str, ...]
    suppress: tuple[str, ...]


# The repeated rule and repeated site chrome appear on all siblings. The
# changing fact checks that a generic shared sentence cannot pass on its own.
TEMPLATES = (
    Template("handbook", "dev",
             "<nav>Browse all departments</nav><main><h1>Shipping zones</h1>"
             "<p>Zone {i} closes at {hour} UTC.</p><p>Gift cards are excluded.</p></main>"
             "<footer>Staff directory</footer>",
             ("Zone {i} closes at {hour} UTC.", "Gift cards are excluded."),
             ("Browse all departments", "Staff directory")),
    Template("reference", "dev",
             "<header><nav>Switch package</nav></header><article><h2>Retries</h2>"
             "<p>Operation {i} waits {hour} seconds.</p><aside role='note'>"
             "Never retry cancelled jobs.</aside></article><footer>Get release alerts</footer>",
             ("Operation {i} waits {hour} seconds.", "Never retry cancelled jobs."),
             ("Switch package", "Get release alerts")),
    Template("bulletin", "holdout",
             "<div role='navigation'>Choose a district</div><section role='main'>"
             "<h2>Access changes</h2><ul><li>Route {i} opens at {hour} UTC.</li>"
             "<li>Weekend service is suspended.</li></ul></section>"
             "<div role='contentinfo'>Regional contacts</div>",
             ("Route {i} opens at {hour} UTC.", "Weekend service is suspended."),
             ("Choose a district", "Regional contacts")),
    Template("catalogue", "holdout",
             "<nav><a href='/offers'>Browse other offers</a></nav>"
             "<main><article><h1>Membership {i}</h1><dl><dt>Allowance</dt>"
             "<dd>Plan {i} permits {hour} guests.</dd></dl><section><h2>Exceptions</h2>"
             "<p>Minors require supervision.</p></section></article></main>"
             "<footer><a href='/help'>Member login</a></footer>",
             ("Plan {i} permits {hour} guests.", "Minors require supervision."),
             ("Browse other offers", "Member login")),
)


def template_cases(split: str) -> list[tuple[str, Template]]:
    selected = []
    for template in TEMPLATES:
        if template.split != split:
            continue
        for i in range(1, 4):
            fmt = {"i": i, "hour": 10+i}
            item = Template(
                template.family, split, "<html><body>" + template.html.format(**fmt) + "</body></html>",
                tuple(s.format(**fmt) for s in template.retain), template.suppress,
            )
            if any(fact not in item.html for fact in (*item.retain, *item.suppress)):
                raise ValueError("label absent from source")
            selected.append((f"{template.family}-{i}", item))
    return selected


def grade_template(case_id: str, item: Template, text: str, error: str | None = None) -> dict[str, Any]:
    output = _norm(text)
    retention = sum(fact in output for fact in item.retain) / len(item.retain)
    suppression = sum(fact not in output for fact in item.suppress) / len(item.suppress)
    if error or not output:
        retention = suppression = 0.0
    ok = retention == suppression == 1
    return ec.make_case(
        case_id, "pass" if ok else "fail", family_id=item.family, stratum="template",
        metrics={"template_retention": retention, "template_suppression": suppression},
        failure_reason=None if ok else error or "retention_or_suppression_mismatch",
    )


def _extract(binary: Path, state: Path, source: str) -> tuple[str, str | None]:
    try:
        proc = subprocess.run(
            [str(binary), "--json", "extract", "-", "--url", "https://docs.example/guide",
             "--scope", "clean"], input=source.encode(), env=ec.pleb_env(state),
            capture_output=True, timeout=15, check=True,
        )
        payload = json.loads(proc.stdout)
        if (isinstance(payload, dict) and payload.get("acquired_sha256") == ec.sha256_bytes(source.encode())
                and payload.get("content_outcome") == "complete" and payload.get("truncated") is False
                and isinstance(payload.get("content"), str) and payload["content"].strip()):
            return payload["content"], None
        return "", "empty_incomplete_or_unbound_result"
    except (OSError, ValueError, subprocess.SubprocessError):
        return "", "extractor_failure"


def run_twins_and_templates(pleb_bin: str, split: str = "dev") -> dict[str, Any]:
    if split not in ("dev", "holdout"):
        raise ValueError("expected a synthetic dev or holdout panel")
    binary = Path(pleb_bin).resolve(strict=True)
    all_twins = build_synthetic_twin_panel()
    twins = all_twins[:3] if split == "dev" else all_twins[3:]
    templates = template_cases(split)
    cases = []
    with ec.isolated_state_dir() as state:
        for pair in twins:
            source, headers, counts = strip_oracle_leaks(pair.html, pair.headers)
            assert_no_oracle_leak(source, pair.oracle_sentinels, headers)
            text, error = _extract(binary, state, source)
            case = score_twin_recall(pair, text, strip_counts=counts)
            case["family_id"] = pair.twin_kind
            if error:
                case.update(status="fail", failure_reason=error)
                case["metrics"].update(twin_recall=0.0, filtered_out_length_ratio=False)
            cases.append(case)
        for case_id, item in templates:
            text, error = _extract(binary, state, item.html)
            cases.append(grade_template(case_id, item, text, error))

    def mean(key: str) -> float | None:
        values = [c["metrics"][key] for c in cases if c["metrics"].get(key) is not None]
        return sum(values) / len(values) if values else None

    aggregate = split == "holdout"
    arm = ec.make_arm(
        arm_id=f"pleb-twins-{split}", **ec.collect_binary_provenance(binary, repo_dir=Path(__file__).parents[2]),
        custody_class="local_zero_telemetry", runtime_config={"scope": "clean"},
        cases=[] if aggregate else cases,
        counts_override=ec.compute_arm_summary(cases)["counts"] if aggregate else None,
        summary_metrics={
            "twin_recall": mean("twin_recall"), "template_retention": mean("template_retention"),
            "template_suppression": mean("template_suppression"),
            "twin_eligible": sum(c["metrics"].get("twin_recall") is not None for c in cases),
            "twin_total": len(twins), "template_total": len(templates),
        },
    )
    cohort = [[asdict(p) for p in twins], [(name, asdict(row)) for name, row in templates]]
    return ec.make_envelope(
        suite="e7_twins_and_templates", cohort_id=f"e7-synthetic-{split}-v2",
        cohort_sha256=ec.sha256_json(cohort), scorer_version=SCORER_VERSION,
        split=split, tokenizer="none", arms=[arm], budgets={"min_ratio": 0.35, "max_ratio": 4.0},
        expected_case_ids=None if aggregate else [c["case_id"] for c in cases],
        aggregate_only=aggregate,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json-out", default=None)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--pleb-bin")
    source.add_argument("--reference-only", action="store_true")
    parser.add_argument("--split", choices=("dev", "holdout"), default="dev")
    args = parser.parse_args(argv)
    if args.reference_only:
        report = run_reference()
    else:
        binary = args.pleb_bin or shutil.which("pleb")
        if not binary:
            parser.error("provide --pleb-bin or explicitly select --reference-only")
        report = run_twins_and_templates(binary, args.split)
    rendered = json.dumps(report, indent=2, ensure_ascii=False)
    if args.json_out:
        Path(args.json_out).write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    return int(bool(report["arms"][0]["summary"]["counts"]["fail"]))


if __name__ == "__main__":
    raise SystemExit(main())
