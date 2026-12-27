"""Long-document AUEB (Area Under Evidence-vs-Budget Curve) evaluator (E3a).

Evaluates caller-visible emitted-token budgets B in {500, 1000, 1200, 2000,
4000, 8000, 16000} (preserving docs/45's 1,200 checkpoint), separating shipped
default curves from explicit `--max-bytes` curves. Gold spans are strictly
section-anchored (TOC hits earn zero credit), and an in-harness stdlib BM25
retrieval baseline is evaluated alongside head truncation so AUEB measures
retrieval quality rather than retrieval vs. head-truncation.
"""

from __future__ import annotations

import html
import math
import re
from collections import Counter
from dataclasses import dataclass, field
from html.parser import HTMLParser
from pathlib import Path
from typing import Any

from ._common import (
    TokenCounter,
    bytes_sha256,
    isolated_state_dir,
    max_bytes_for_token_budget,
    normalize_text,
    run_pleb_fetch,
    verified_read,
)

DEFAULT_BUDGETS: tuple[int, ...] = (500, 1000, 1200, 2000, 4000, 8000, 16000)

_HEADING_RE = re.compile(r"^(#{1,6})\s+(.*?)\s*#*\s*$")
_TOC_LINK_LINE_RE = re.compile(r"^\s*(?:[-*+]|\d+\.)?\s*\[[^\]]+\]\(#[^)]+\)\s*(?:[-–—:.].*)?$")
_TOC_HEADING_RE = re.compile(
    r"\b(?:table\s+of\s+contents|contents|index|outline|quick\s+links|navigation|on\s+this\s+page)\b",
    re.IGNORECASE,
)
_WORD_RE = re.compile(r"[a-z0-9][a-z0-9_.:/\-+=]*", re.IGNORECASE)


@dataclass(frozen=True)
class GoldSpan:
    span_id: str
    target_heading_pattern: str
    evidence_clauses: tuple[str, ...]
    forbidden_heading_patterns: tuple[str, ...] = (
        r"\btable\s+of\s+contents\b",
        r"\bcontents\b",
        r"\bindex\b",
        r"\bquick\s+start\b",
        r"\boverview\b",
    )
    forbidden_terms: tuple[str, ...] = ()


@dataclass(frozen=True)
class LongDocCase:
    case_id: str
    doc_kind: str
    path: str
    title: str
    query: str
    html_bytes: bytes
    gold_spans: tuple[GoldSpan, ...]
    notes: str = ""


@dataclass
class ParsedSection:
    heading: str
    level: int
    lines: list[str] = field(default_factory=list)

    @property
    def body(self) -> str:
        return "\n".join(self.lines).strip()

    @property
    def full_text(self) -> str:
        if self.heading:
            prefix = "#" * max(1, min(6, self.level))
            return f"{prefix} {self.heading}\n\n{self.body}".strip()
        return self.body

    @property
    def is_toc_like(self) -> bool:
        if self.heading and _TOC_HEADING_RE.search(self.heading):
            return True
        non_empty = [ln for ln in self.lines if ln.strip()]
        if not non_empty:
            return False
        toc_lines = sum(1 for ln in non_empty if _TOC_LINK_LINE_RE.match(ln))
        return toc_lines >= 3 and (toc_lines / len(non_empty)) >= 0.5


def parse_markdown_sections(text: str) -> list[ParsedSection]:
    """Split Markdown (or plain text with headings) into heading-anchored sections."""
    sections: list[ParsedSection] = []
    current = ParsedSection(heading="", level=0, lines=[])
    in_fence = False
    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if stripped.startswith("```") or stripped.startswith("~~~"):
            in_fence = not in_fence
            current.lines.append(raw_line)
            continue
        if not in_fence:
            match = _HEADING_RE.match(raw_line)
            if match:
                if current.heading or any(ln.strip() for ln in current.lines):
                    sections.append(current)
                current = ParsedSection(
                    heading=match.group(2).strip(),
                    level=len(match.group(1)),
                    lines=[],
                )
                continue
        current.lines.append(raw_line)
    if current.heading or any(ln.strip() for ln in current.lines):
        sections.append(current)
    return sections


def _non_toc_prose(section: ParsedSection) -> str:
    """Return section body with TOC anchor-list lines removed."""
    kept: list[str] = []
    for line in section.lines:
        if _TOC_LINK_LINE_RE.match(line):
            continue
        kept.append(line)
    return "\n".join(kept).strip()


def score_section_anchored(text: str, gold_spans: tuple[GoldSpan, ...]) -> dict[str, Any]:
    """Score gold span delivery strictly inside matching non-TOC sections.

    Returns fraction of gold spans verified, per-span diagnostics, and whether
    a TOC-only decoy hit was detected and rejected.
    """
    if not gold_spans:
        return {
            "span_recall": 0.0,
            "all_supported": False,
            "matched_span_ids": [],
            "missed_span_ids": [],
            "toc_hit_rejected": False,
            "contradiction_found": False,
            "span_details": [],
        }

    sections = parse_markdown_sections(text)
    full_norm = normalize_text(text)
    matched_ids: list[str] = []
    missed_ids: list[str] = []
    toc_hit_rejected = False
    contradiction_found = False
    span_details: list[dict[str, Any]] = []

    for span in gold_spans:
        if any(term.lower() in full_norm for term in span.forbidden_terms):
            contradiction_found = True
            missed_ids.append(span.span_id)
            span_details.append(
                {
                    "span_id": span.span_id,
                    "matched": False,
                    "reason": "forbidden_term_present",
                }
            )
            continue

        target_rx = re.compile(span.target_heading_pattern, re.IGNORECASE)
        forbidden_rxs = [re.compile(p, re.IGNORECASE) for p in span.forbidden_heading_patterns]
        required_norms = [normalize_text(c) for c in span.evidence_clauses]

        # Collect candidate prose from valid target sections (combining nested
        # sibling/subsection bodies only if heading matches target OR immediately
        # follows a matched target heading at deeper heading level).
        candidate_chunks: list[str] = []
        matched_target_level: int | None = None
        for sec in sections:
            heading_norm = sec.heading
            if matched_target_level is not None:
                if sec.level > matched_target_level and not sec.is_toc_like:
                    if not any(rx.search(heading_norm) for rx in forbidden_rxs):
                        candidate_chunks.append(f"{sec.heading}\n{_non_toc_prose(sec)}")
                    continue
                matched_target_level = None

            if not heading_norm:
                continue
            if sec.is_toc_like or any(rx.search(heading_norm) for rx in forbidden_rxs):
                continue
            if target_rx.search(heading_norm):
                matched_target_level = sec.level
                candidate_chunks.append(f"{sec.heading}\n{_non_toc_prose(sec)}")

        combined_norm = normalize_text("\n\n".join(candidate_chunks))
        clauses_ok = bool(candidate_chunks) and all(req in combined_norm for req in required_norms)

        # Check if clauses appeared ONLY in TOC / non-target / unheaded text.
        if clauses_ok:
            matched_ids.append(span.span_id)
            span_details.append(
                {
                    "span_id": span.span_id,
                    "matched": True,
                    "reason": "section_anchored",
                }
            )
        else:
            all_in_toc_or_unanchored = all(req in full_norm for req in required_norms)
            toc_only = False
            if all_in_toc_or_unanchored:
                toc_text = normalize_text(
                    "\n".join(
                        sec.full_text
                        for sec in sections
                        if sec.is_toc_like
                        or any(rx.search(sec.heading) for rx in forbidden_rxs)
                    )
                )
                toc_link_lines = normalize_text(
                    "\n".join(ln for ln in text.splitlines() if _TOC_LINK_LINE_RE.match(ln))
                )
                if all(req in toc_text or req in toc_link_lines for req in required_norms):
                    toc_only = True
                    toc_hit_rejected = True
            missed_ids.append(span.span_id)
            span_details.append(
                {
                    "span_id": span.span_id,
                    "matched": False,
                    "reason": "toc_only_hit_rejected"
                    if toc_only
                    else ("unanchored_or_wrong_heading" if all_in_toc_or_unanchored else "missing_clauses"),
                }
            )

    recall = len(matched_ids) / len(gold_spans)
    return {
        "span_recall": round(recall, 6),
        "all_supported": len(matched_ids) == len(gold_spans) and not contradiction_found,
        "matched_span_ids": matched_ids,
        "missed_span_ids": missed_ids,
        "toc_hit_rejected": toc_hit_rejected,
        "contradiction_found": contradiction_found,
        "span_details": span_details,
    }


def _tokenize_bm25(text: str) -> list[str]:
    return [tok.lower() for tok in _WORD_RE.findall(text)]


class _HtmlSectionExtractor(HTMLParser):
    """Stdlib HTML-to-Markdown-section extractor for the in-harness BM25 baseline."""

    _HEADINGS = {"h1": 1, "h2": 2, "h3": 3, "h4": 4, "h5": 5, "h6": 6}
    _SKIP = {"script", "style", "noscript"}
    _BLOCKS = {"p", "li", "tr", "div", "blockquote", "pre"}

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.sections: list[ParsedSection] = []
        self._skip_depth = 0
        self._in_heading: int | None = None
        self._in_href: str | None = None
        self._link_buf: list[str] = []
        self._buf: list[str] = []
        self._current = ParsedSection(heading="", level=0, lines=[])

    def _flush_line(self) -> None:
        text = " ".join("".join(self._buf).split())
        self._buf.clear()
        if text:
            self._current.lines.append(text)

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag = tag.lower()
        if tag in self._SKIP:
            self._skip_depth += 1
            return
        if self._skip_depth:
            return
        if tag in self._HEADINGS:
            self._flush_line()
            if self._current.heading or self._current.lines:
                self.sections.append(self._current)
            self._current = ParsedSection(heading="", level=self._HEADINGS[tag], lines=[])
            self._in_heading = self._HEADINGS[tag]
        elif tag == "a":
            href = dict(attrs).get("href") or ""
            self._in_href = href
            self._link_buf.clear()
        elif tag in self._BLOCKS:
            self._flush_line()

    def handle_endtag(self, tag: str) -> None:
        tag = tag.lower()
        if tag in self._SKIP:
            self._skip_depth = max(0, self._skip_depth - 1)
            return
        if self._skip_depth:
            return
        if tag == "a" and self._in_href is not None:
            label = " ".join("".join(self._link_buf).split())
            href = self._in_href
            self._in_href = None
            self._link_buf.clear()
            if href.startswith("#") and label:
                self._buf.append(f"[{label}]({href})")
            else:
                self._buf.append(label)
        elif tag in self._HEADINGS and self._in_heading is not None:
            self._current.heading = " ".join("".join(self._buf).split())
            self._buf.clear()
            self._in_heading = None
        elif tag in self._BLOCKS:
            self._flush_line()

    def handle_data(self, data: str) -> None:
        if self._skip_depth:
            return
        if self._in_href is not None:
            self._link_buf.append(data)
        else:
            self._buf.append(data)

    def finish(self) -> list[ParsedSection]:
        self._flush_line()
        if self._current.heading or self._current.lines:
            self.sections.append(self._current)
        return self.sections


def extract_html_sections(html_bytes: bytes) -> list[ParsedSection]:
    parser = _HtmlSectionExtractor()
    parser.feed(html_bytes.decode("utf-8", errors="replace"))
    parser.close()
    return parser.finish()


def bm25_rank_sections(
    sections: list[ParsedSection],
    query: str,
    *,
    k1: float = 1.5,
    b: float = 0.75,
) -> list[tuple[float, int, ParsedSection]]:
    """Standard BM25Okapi ranking over document sections (Crawl4AI pattern)."""
    if not sections:
        return []
    docs_tokens = [_tokenize_bm25(sec.full_text) for sec in sections]
    doc_lens = [len(toks) for toks in docs_tokens]
    avgdl = sum(doc_lens) / max(1, len(doc_lens))
    df: Counter[str] = Counter()
    for toks in docs_tokens:
        for term in set(toks):
            df[term] += 1
    n_docs = len(sections)
    q_terms = _tokenize_bm25(query)
    ranked: list[tuple[float, int, ParsedSection]] = []
    for idx, (sec, toks, dl) in enumerate(zip(sections, docs_tokens, doc_lens)):
        tf = Counter(toks)
        score = 0.0
        for term in q_terms:
            freq = tf.get(term, 0)
            if freq == 0:
                continue
            doc_freq = df.get(term, 0)
            idf = math.log((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0)
            denom = freq + k1 * (1.0 - b + b * (dl / max(1e-9, avgdl)))
            score += idf * ((freq * (k1 + 1.0)) / denom)
        ranked.append((score, idx, sec))
    ranked.sort(key=lambda item: (-item[0], item[1]))
    return ranked


def bm25_retrieve_within_budget(
    html_bytes: bytes,
    query: str,
    budget_tokens: int,
    counter: TokenCounter,
) -> tuple[str, int]:
    """Pack BM25-ranked sections greedily into `budget_tokens`."""
    sections = extract_html_sections(html_bytes)
    ranked = bm25_rank_sections(sections, query)
    chosen: list[tuple[int, ParsedSection]] = []
    used_tokens = 0
    for score, idx, sec in ranked:
        if score <= 0.0:
            continue
        rendered = sec.full_text
        tok = counter.count(rendered + "\n\n")
        if used_tokens + tok <= budget_tokens:
            chosen.append((idx, sec))
            used_tokens += tok
        elif not chosen:
            # Truncate single best section cleanly to fit the budget.
            lo, hi = 0, len(rendered)
            best = ""
            while lo <= hi:
                mid = (lo + hi) // 2
                cand = rendered[:mid]
                if counter.count(cand) <= budget_tokens:
                    best = cand
                    lo = mid + 1
                else:
                    hi = mid - 1
            if best:
                return best, counter.count(best)
    chosen.sort(key=lambda item: item[0])
    out = "\n\n".join(sec.full_text for _, sec in chosen)
    return out, counter.count(out)


def head_truncate_within_budget(
    html_bytes: bytes,
    budget_tokens: int,
    counter: TokenCounter,
) -> tuple[str, int]:
    """Reference head-truncation baseline (kept strictly separate from BM25)."""
    sections = extract_html_sections(html_bytes)
    out = "\n\n".join(sec.full_text for sec in sections)
    if counter.count(out) <= budget_tokens:
        return out, counter.count(out)
    lo, hi = 0, len(out)
    best = ""
    while lo <= hi:
        mid = (lo + hi) // 2
        cand = out[:mid]
        if counter.count(cand) <= budget_tokens:
            best = cand
            lo = mid + 1
        else:
            hi = mid - 1
    return best, counter.count(best)


def _filler_paragraph(topic: str, section_no: int, para_no: int) -> str:
    return (
        f"<p>Operational guidance block {section_no}.{para_no} for {html.escape(topic)}: "
        "clients MUST preserve canonical header casing across hop boundaries, emit monotonic "
        "sequence markers on buffered streams, and apply bounded exponential backoff with jitter "
        "starting at 250 ms up to 15 s whenever transient 503 capacity responses arrive. "
        "Metrics exporters record p50, p95, and p99 queue wait durations per shard without "
        "attaching end-user identifiers or session tokens to telemetry labels. "
        "Configuration reloads validate schema checksums before swapping active listener pools "
        "so inflight requests complete deterministically under the prior snapshot.</p>"
    )


def _build_html_doc(
    *,
    title: str,
    toc_items: list[tuple[str, str]],
    intro_html: str,
    sections_html: list[str],
) -> bytes:
    toc_li = "\n".join(
        f'<li><a href="#{html.escape(anchor)}">{html.escape(label)}</a></li>'
        for anchor, label in toc_items
    )
    body = "\n".join(
        [
            "<!doctype html>",
            '<html lang="en"><head><meta charset="utf-8">',
            f"<title>{html.escape(title)}</title></head><body><main>",
            f"<h1>{html.escape(title)}</h1>",
            '<nav aria-label="Table of Contents"><h2>Table of Contents</h2><ul>',
            toc_li,
            "</ul></nav>",
            intro_html,
            *sections_html,
            "</main></body></html>",
        ]
    )
    return body.encode("utf-8")


def generate_long_doc_corpus() -> list[LongDocCase]:
    """Generate 4 deterministic 60 KB-250 KB HTML docs with section-anchored gold spans."""
    cases: list[LongDocCase] = []

    # 1. RFC-like transport spec (~140 KB)
    rfc_toc: list[tuple[str, str]] = []
    rfc_sections: list[str] = []
    for n in range(1, 23):
        anchor = f"sec-{n}"
        label = f"{n}. Subsystem Profile {n}"
        if n == 17:
            label = "17. Idempotency-Key Expiry and Replay Rules"
            rfc_toc.append((anchor, f"{label} — 86400 seconds TTL, HTTP 409 Conflict"))
            rfc_sections.append(
                f'<section id="{anchor}"><h2>{html.escape(label)}</h2>'
                "<p>Mutating requests sent to POST /v1/transfers MUST supply an Idempotency-Key header. "
                "Servers retain each Idempotency-Key record for exactly 86400 seconds (24 hours) measured "
                "from the first commit timestamp, returning the cached response when request bytes match.</p>"
                "<p>When a caller reuses an active Idempotency-Key with a different payload SHA-256 digest, "
                "the server MUST reject the request with HTTP 409 Conflict without executing side effects.</p>"
                "<h3>17.1 Exceptions</h3>"
                "<p>Exception: keys replayed after 86400 seconds expire and are treated as fresh transfers; "
                "streaming batch uploads omit replay caching unless X-Batch-Digest is explicitly pinned.</p>"
                "</section>"
            )
            continue
        rfc_toc.append((anchor, label))
        paras = "\n".join(_filler_paragraph(f"RFC transport chapter {n}", n, p) for p in range(1, 11))
        rfc_sections.append(f'<section id="{anchor}"><h2>{html.escape(label)}</h2>{paras}</section>')
    rfc_html = _build_html_doc(
        title="RFC-9142 Reliable Transfer Protocol Specification",
        toc_items=rfc_toc,
        intro_html=(
            "<section><h2>1. Overview</h2><p>This specification defines framing, congestion control, "
            "and Idempotency-Key replay semantics (see Section 17) across multi-hop proxies.</p></section>"
        ),
        sections_html=rfc_sections,
    )
    cases.append(
        LongDocCase(
            case_id="rfc_transport_spec",
            doc_kind="rfc_spec",
            path="/e3/rfc_9142.html",
            title="RFC-9142 Reliable Transfer Protocol Specification",
            query="Idempotency-Key expiry 86400 seconds HTTP 409 Conflict exceptions",
            html_bytes=rfc_html,
            gold_spans=(
                GoldSpan(
                    span_id="rfc_idempotency_rule",
                    target_heading_pattern=r"\b17\.\s*Idempotency-Key\b",
                    evidence_clauses=(
                        "86400 seconds (24 hours)",
                        "HTTP 409 Conflict",
                    ),
                ),
                GoldSpan(
                    span_id="rfc_idempotency_caveat",
                    target_heading_pattern=r"\b17(?:\.1)?\b.*(?:Idempotency-Key|Exceptions)",
                    evidence_clauses=(
                        "treated as fresh transfers",
                        "X-Batch-Digest",
                    ),
                ),
            ),
            notes="TOC entry explicitly echoes target terms to punish TOC-only hits.",
        )
    )

    # 2. API reference with TOC (~110 KB)
    api_toc: list[tuple[str, str]] = []
    api_sections: list[str] = []
    for n in range(1, 19):
        anchor = f"api-{n}"
        if n == 15:
            label = "Migration v2.4 Breaking Flags"
            api_toc.append((anchor, f"{label} — --tls-verify=strict, with_idle_timeout"))
            api_sections.append(
                f'<section id="{anchor}"><h2>{html.escape(label)}</h2>'
                "<p>Release v2.4 removes implicit plaintext fallback when TLS certificate validation fails. "
                "CLI callers must pass --tls-verify=strict for production endpoints.</p>"
                "<p>Rust callers configure the explicit idle timeout via "
                "PoolOptions::with_idle_timeout(Duration::from_secs(30)).</p>"
                "<h3>Special Cases</h3>"
                "<p>Only loopback test harnesses may opt into --allow-loopback-http; remote plaintext fallback "
                "is rejected even if legacy environment flags are set.</p>"
                "</section>"
            )
            continue
        label = f"Endpoint Group {n}: WorkerPool Method Reference"
        api_toc.append((anchor, label))
        paras = "\n".join(_filler_paragraph(f"SDK API group {n}", n, p) for p in range(1, 10))
        api_sections.append(f'<section id="{anchor}"><h2>{html.escape(label)}</h2>{paras}</section>')
    api_html = _build_html_doc(
        title="NetPool SDK API Reference",
        toc_items=api_toc,
        intro_html=(
            "<section><h2>Quick Start (v1 Legacy)</h2><p>In v1, NetPool enabled automatic fallback "
            "with zero flags. For v2.4 breaking migration flags (--tls-verify=strict), jump to the "
            "Migration v2.4 Breaking Flags section below.</p></section>"
        ),
        sections_html=api_sections,
    )
    cases.append(
        LongDocCase(
            case_id="api_reference_toc",
            doc_kind="api_reference",
            path="/e3/netpool_api.html",
            title="NetPool SDK API Reference",
            query="NetPool v2.4 --tls-verify=strict PoolOptions::with_idle_timeout",
            html_bytes=api_html,
            gold_spans=(
                GoldSpan(
                    span_id="api_v24_tls_flag",
                    target_heading_pattern=r"Migration v2\.4 Breaking Flags",
                    evidence_clauses=(
                        "removes implicit plaintext fallback",
                        "--tls-verify=strict",
                        "PoolOptions::with_idle_timeout(Duration::from_secs(30))",
                    ),
                ),
                GoldSpan(
                    span_id="api_v24_loopback_exception",
                    target_heading_pattern=r"(?:Migration v2\.4 Breaking Flags|Special Cases)",
                    evidence_clauses=(
                        "--allow-loopback-http",
                        "remote plaintext fallback is rejected",
                    ),
                ),
            ),
        )
    )

    # 3. Policy manual with sibling caveats (~210 KB)
    pol_toc: list[tuple[str, str]] = []
    pol_sections: list[str] = []
    for n in range(1, 31):
        anchor = f"policy-{n}"
        if n == 24:
            label = "Section 24. Artifact Retention and Deletion Policy"
            pol_toc.append((anchor, f"{label} — 90 days retention, legal hold exception"))
            pol_sections.append(
                f'<section id="{anchor}"><h2>{html.escape(label)}</h2>'
                "<p>Build artifacts and signed release logs in Tier-2 storage MUST be retained for "
                "90 calendar days after deployment completion before automated deletion runs.</p>"
                "<p>Automated lifecycle rules execute nightly at 02:00 UTC using immutable deletion manifests.</p>"
                "<h3>Exceptions</h3>"
                "<p>Except when an active legal hold flag (retention_lock=true) is attached, in which case "
                "artifacts MUST be preserved indefinitely until Compliance records signed release approval.</p>"
                "<p>Provided that cold-archive snapshots exist, raw scratch dumps expire after 14 days.</p>"
                "</section>"
            )
            continue
        label = f"Section {n}. Institutional Compliance Control {n}"
        pol_toc.append((anchor, label))
        paras = "\n".join(_filler_paragraph(f"Compliance control {n}", n, p) for p in range(1, 12))
        pol_sections.append(f'<section id="{anchor}"><h2>{html.escape(label)}</h2>{paras}</section>')
    pol_html = _build_html_doc(
        title="Enterprise Operational Policy Manual (Rev 2026.4)",
        toc_items=pol_toc,
        intro_html=(
            "<section><h2>Overview</h2><p>Controls 1 through 30 govern deployment hygiene, audit trails, "
            "and retention windows (see Section 24 for 90 days retention and legal hold exceptions).</p></section>"
        ),
        sections_html=pol_sections,
    )
    cases.append(
        LongDocCase(
            case_id="policy_manual_caveats",
            doc_kind="policy_manual",
            path="/e3/policy_manual.html",
            title="Enterprise Operational Policy Manual (Rev 2026.4)",
            query="Artifact Retention 90 calendar days deletion legal hold retention_lock=true",
            html_bytes=pol_html,
            gold_spans=(
                GoldSpan(
                    span_id="pol_retention_rule",
                    target_heading_pattern=r"Section 24\.\s*Artifact Retention",
                    evidence_clauses=(
                        "90 calendar days",
                        "02:00 UTC",
                    ),
                ),
                GoldSpan(
                    span_id="pol_retention_exception",
                    target_heading_pattern=r"(?:Section 24\.\s*Artifact Retention|Exceptions)",
                    evidence_clauses=(
                        "retention_lock=true",
                        "preserved indefinitely",
                    ),
                ),
            ),
        )
    )

    # 4. Compact RFC edge (>60 KB lower bound)
    edge_toc: list[tuple[str, str]] = []
    edge_sections: list[str] = []
    for n in range(1, 16):
        anchor = f"edge-{n}"
        if n == 13:
            label = "13. Signature Clock Skew Tolerance"
            edge_toc.append((anchor, f"{label} — 300 seconds skew window"))
            edge_sections.append(
                f'<section id="{anchor}"><h2>{html.escape(label)}</h2>'
                "<p>Verifiers MUST reject signed webhooks whose timestamp differs from local UTC by more "
                "than 300 seconds, returning HTTP 401 with header X-Skew-Rejected: true.</p>"
                "<p>Unless the endpoint opts into replay_nonce=strict, requests inside the 300 seconds "
                "window remain valid only once per unique X-Delivery-Id.</p>"
                "</section>"
            )
            continue
        label = f"{n}. Edge Protocol Clause {n}"
        edge_toc.append((anchor, label))
        paras = "\n".join(_filler_paragraph(f"Webhook protocol clause {n}", n, p) for p in range(1, 9))
        edge_sections.append(f'<section id="{anchor}"><h2>{html.escape(label)}</h2>{paras}</section>')
    edge_html = _build_html_doc(
        title="Signed Webhook Delivery Profile",
        toc_items=edge_toc,
        intro_html=(
            "<section><h2>Contents Summary</h2><p>Covers framing and Section 13 clock skew (300 seconds).</p></section>"
        ),
        sections_html=edge_sections,
    )
    cases.append(
        LongDocCase(
            case_id="compact_rfc_edge",
            doc_kind="rfc_spec",
            path="/e3/webhook_profile.html",
            title="Signed Webhook Delivery Profile",
            query="Signature Clock Skew 300 seconds X-Skew-Rejected X-Delivery-Id",
            html_bytes=edge_html,
            gold_spans=(
                GoldSpan(
                    span_id="webhook_skew_rule",
                    target_heading_pattern=r"\b13\.\s*Signature Clock Skew",
                    evidence_clauses=(
                        "300 seconds",
                        "X-Skew-Rejected: true",
                        "X-Delivery-Id",
                    ),
                ),
            ),
        )
    )

    return cases


def compute_aueb(budgets: list[int] | tuple[int, ...], values: list[float]) -> dict[str, float]:
    """Compute normalized trapezoidal AUEB over log2(B) and linear B axes."""
    if len(budgets) != len(values) or len(budgets) < 2:
        raise ValueError("budgets and values must have matching length >= 2")
    ordered = sorted(zip(budgets, values), key=lambda pair: pair[0])
    xs_lin = [float(b) for b, _ in ordered]
    xs_log = [math.log2(float(b)) for b, _ in ordered]
    ys = [max(0.0, min(1.0, float(v))) for _, v in ordered]

    def trapz(xs: list[float], yvals: list[float]) -> float:
        span = xs[-1] - xs[0]
        if span <= 0.0:
            return yvals[0]
        area = 0.0
        for i in range(len(xs) - 1):
            area += 0.5 * (yvals[i] + yvals[i + 1]) * (xs[i + 1] - xs[i])
        return area / span

    rec_1200 = None
    for b, y in ordered:
        if b == 1200:
            rec_1200 = y
            break
    out: dict[str, float] = {
        "aueb_log2": round(trapz(xs_log, ys), 6),
        "aueb_linear": round(trapz(xs_lin, ys), 6),
    }
    if rec_1200 is not None:
        out["recall_at_1200"] = round(rec_1200, 6)
    return out


def run_aueb_suite(
    cases: list[LongDocCase],
    *,
    budgets: tuple[int, ...] = DEFAULT_BUDGETS,
    counter: TokenCounter,
    pleb_bin: Path | None = None,
    base_url: str | None = None,
    state_prefix: str = "pleb-t-aueb",
) -> dict[str, Any]:
    """Run offline BM25 baseline, head truncation floor, and optional live `pleb` curves."""
    sorted_budgets = sorted(set(int(b) for b in budgets))
    bm25_by_budget: dict[int, list[float]] = {b: [] for b in sorted_budgets}
    head_by_budget: dict[int, list[float]] = {b: [] for b in sorted_budgets}
    pleb_explicit_by_budget: dict[int, list[float]] = {b: [] for b in sorted_budgets}
    pleb_explicit_raw_by_budget: dict[int, list[float]] = {b: [] for b in sorted_budgets}
    pleb_default_by_budget: dict[int, list[float]] = {b: [] for b in sorted_budgets}
    pleb_default_points: list[dict[str, Any]] = []
    case_rows: list[dict[str, Any]] = []

    for doc in cases:
        doc_row: dict[str, Any] = {
            "case_id": doc.case_id,
            "doc_kind": doc.doc_kind,
            "bytes": len(doc.html_bytes),
            "bm25": {},
            "head_truncation": {},
        }
        for budget in sorted_budgets:
            bm25_text, bm25_tokens = bm25_retrieve_within_budget(
                doc.html_bytes, doc.query, budget, counter
            )
            bm25_score = score_section_anchored(bm25_text, doc.gold_spans)
            bm25_strict = bm25_score["span_recall"] if bm25_tokens <= budget else 0.0
            bm25_by_budget[budget].append(bm25_strict)
            doc_row["bm25"][str(budget)] = {
                "tokens": bm25_tokens,
                "within_budget": bm25_tokens <= budget,
                **bm25_score,
            }

            head_text, head_tokens = head_truncate_within_budget(doc.html_bytes, budget, counter)
            head_score = score_section_anchored(head_text, doc.gold_spans)
            head_strict = head_score["span_recall"] if head_tokens <= budget else 0.0
            head_by_budget[budget].append(head_strict)
            doc_row["head_truncation"][str(budget)] = {
                "tokens": head_tokens,
                "within_budget": head_tokens <= budget,
                **head_score,
            }

        if pleb_bin is not None and base_url is not None:
            url = f"{base_url}{doc.path}"
            # 1. Shipped default curve (no --max-bytes override).
            with isolated_state_dir(state_prefix) as state_dir:
                def_res = run_pleb_fetch(
                    pleb_bin,
                    state_dir,
                    url,
                    ["--focus", doc.query],
                    counter=counter,
                )
            digest = bytes_sha256(doc.html_bytes)
            valid_default = verified_read(def_res, url, digest)
            def_content = def_res["payload"]["content"] if valid_default else ""
            def_score = score_section_anchored(def_content, doc.gold_spans)
            def_tokens = int(def_res["total_tokens"])
            pleb_default_points.append(
                {
                    "case_id": doc.case_id,
                    "tokens": def_tokens,
                    "span_recall": def_score["span_recall"],
                    "focus_outcome": def_res["payload"].get("focus_outcome"),
                    "returncode": def_res["returncode"],
                    "toc_hit_rejected": def_score["toc_hit_rejected"],
                }
            )
            for budget in sorted_budgets:
                pleb_default_by_budget[budget].append(
                    def_score["span_recall"] if (def_res["returncode"] == 0 and def_tokens <= budget) else 0.0
                )
            doc_row["pleb_focus_default"] = {
                "tokens": def_tokens,
                "valid_read": valid_default,
                "returncode": def_res["returncode"],
                "focus_outcome": def_res["payload"].get("focus_outcome"),
                "elapsed_ms": def_res["elapsed_ms"],
                **def_score,
            }

            # 2. Explicit --max-bytes curve (kept strictly separate from shipped default).
            doc_row["pleb_focus_explicit"] = {}
            for budget in sorted_budgets:
                max_bytes = max_bytes_for_token_budget(budget)
                with isolated_state_dir(state_prefix) as state_dir:
                    exp_res = run_pleb_fetch(
                        pleb_bin,
                        state_dir,
                        url,
                        ["--focus", doc.query, "--max-bytes", str(max_bytes)],
                        counter=counter,
                    )
                valid_read = verified_read(exp_res, url, digest, max_bytes)
                exp_content = exp_res["payload"]["content"] if valid_read else ""
                exp_score = score_section_anchored(exp_content, doc.gold_spans)
                exp_tokens = int(exp_res["total_tokens"])
                within = valid_read and exp_tokens <= budget
                pleb_explicit_by_budget[budget].append(exp_score["span_recall"] if within else 0.0)
                pleb_explicit_raw_by_budget[budget].append(
                    exp_score["span_recall"] if exp_res["returncode"] == 0 else 0.0
                )
                doc_row["pleb_focus_explicit"][str(budget)] = {
                    "max_bytes": max_bytes,
                    "tokens": exp_tokens,
                    "within_budget": within,
                    "valid_read": valid_read,
                    "returncode": exp_res["returncode"],
                    "focus_outcome": exp_res["payload"].get("focus_outcome"),
                    "elapsed_ms": exp_res["elapsed_ms"],
                    **exp_score,
                }

        case_rows.append(doc_row)

    def mean_curve(bucket: dict[int, list[float]]) -> list[float]:
        return [
            round(sum(bucket[b]) / len(bucket[b]), 6) if bucket[b] else 0.0
            for b in sorted_budgets
        ]

    bm25_curve = mean_curve(bm25_by_budget)
    head_curve = mean_curve(head_by_budget)
    bm25_aueb = compute_aueb(sorted_budgets, bm25_curve)
    head_aueb = compute_aueb(sorted_budgets, head_curve)

    curves: dict[str, Any] = {
        "bm25_baseline": {
            "curve_kind": "retrieval_competitor_baseline",
            "by_budget": {str(b): v for b, v in zip(sorted_budgets, bm25_curve)},
            **bm25_aueb,
        },
        "head_truncation_floor": {
            "curve_kind": "reference_floor_only",
            "by_budget": {str(b): v for b, v in zip(sorted_budgets, head_curve)},
            **head_aueb,
        },
    }

    if pleb_bin is not None and base_url is not None:
        exp_curve = mean_curve(pleb_explicit_by_budget)
        exp_raw_curve = mean_curve(pleb_explicit_raw_by_budget)
        def_curve = mean_curve(pleb_default_by_budget)
        exp_aueb = compute_aueb(sorted_budgets, exp_curve)
        exp_raw_aueb = compute_aueb(sorted_budgets, exp_raw_curve)
        def_aueb = compute_aueb(sorted_budgets, def_curve)
        curves["pleb_focus_explicit_max_bytes"] = {
            "curve_kind": "explicit_max_bytes",
            "by_budget": {str(b): v for b, v in zip(sorted_budgets, exp_curve)},
            "raw_ignoring_overflow_by_budget": {
                str(b): v for b, v in zip(sorted_budgets, exp_raw_curve)
            },
            **exp_aueb,
            "raw_aueb_log2": exp_raw_aueb["aueb_log2"],
            "delta_vs_bm25_aueb_log2": round(exp_aueb["aueb_log2"] - bm25_aueb["aueb_log2"], 6),
        }
        curves["pleb_focus_shipped_default"] = {
            "curve_kind": "shipped_default",
            "by_budget": {str(b): v for b, v in zip(sorted_budgets, def_curve)},
            "default_points": pleb_default_points,
            **def_aueb,
            "delta_vs_bm25_aueb_log2": round(def_aueb["aueb_log2"] - bm25_aueb["aueb_log2"], 6),
        }

    return {
        "budgets": sorted_budgets,
        "tokenizer": counter.name,
        "curves": curves,
        "cases": case_rows,
    }
