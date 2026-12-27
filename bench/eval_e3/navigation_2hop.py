"""Legal blind 2-hop navigation policies and evaluator (E3a).

Enforces the exact projection mutual-exclusivity rules from
`src/arguments/document.rs:153-244` (never combining `--outline` with `--focus`,
etc.) and guarantees zero gold leakage: Call 2 planners accept ONLY a
`Call1Observation` built exclusively from Call 1's returned metadata/body plus
the user's original query. Gold expectations live exclusively in the separate
post-hoc scorer.
"""

from __future__ import annotations

import re
import statistics
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

from ._common import (
    TokenCounter,
    bytes_sha256,
    certified_absence,
    isolated_state_dir,
    normalize_text,
    observed_find,
    run_pleb_fetch,
    verified_read,
)
from bench.eval_contract import clopper_pearson_ci

MAX_SECTION_SELECTORS = 16
LEGAL_POLICIES: tuple[str, ...] = ("focus-first", "outline-first", "literal-first")

_STOPWORDS = {
    "what", "when", "where", "which", "with", "from", "that", "this", "does",
    "have", "into", "over", "after", "before", "under", "about", "rules", "rule",
    "give", "list", "show", "both", "exact", "between", "there", "their", "then",
    "only", "also", "must", "should", "would", "could", "have", "been", "being",
}
_QUOTED_RE = re.compile(r"[`\"']([^`\"']{3,64})[`\"']")
_IDENT_RE = re.compile(
    r"(?:--[a-z][a-z0-9\-=]*|[A-Za-z][A-Za-z0-9_]*::[A-Za-z0-9_]+|[A-Z][a-z0-9]+(?:-[A-Z][a-z0-9]+)+|[A-Za-z][A-Za-z0-9_]*_[A-Za-z0-9_]+)"
)
_OUTLINE_LINE_RE = re.compile(r"\[(#\d+)\]")
_WORD_RE = re.compile(r"[a-z0-9][a-z0-9_.:/\-+=]{2,}", re.IGNORECASE)


class IllegalArgumentCombinationError(ValueError):
    """Raised when CLI projection arguments violate src/arguments/document.rs rules."""


def validate_fetch_args(args: list[str]) -> None:
    """Mirror `check_projection()` in `src/arguments/document.rs:153-244`."""
    fmt = "markdown"
    has_focus = False
    has_find = False
    section_count = 0
    outline = False
    metadata_only = False
    offset = 0

    i = 0
    while i < len(args):
        tok = args[i]
        if tok == "--format" and i + 1 < len(args):
            fmt = args[i + 1].lower()
            i += 2
            continue
        if tok.startswith("--format="):
            fmt = tok.split("=", 1)[1].lower()
        elif tok == "--focus":
            has_focus = True
            i += 2
            continue
        elif tok.startswith("--focus="):
            has_focus = True
        elif tok == "--find":
            has_find = True
            i += 2
            continue
        elif tok.startswith("--find="):
            has_find = True
        elif tok == "--section":
            section_count += 1
            i += 2
            continue
        elif tok.startswith("--section="):
            section_count += 1
        elif tok == "--outline":
            outline = True
        elif tok == "--metadata-only":
            metadata_only = True
        elif tok == "--offset" and i + 1 < len(args):
            offset = int(args[i + 1])
            i += 2
            continue
        elif tok.startswith("--offset="):
            offset = int(tok.split("=", 1)[1])
        i += 1

    has_sections = section_count > 0
    has_offset = offset > 0

    if section_count > MAX_SECTION_SELECTORS:
        raise IllegalArgumentCombinationError(f"--section accepts at most {MAX_SECTION_SELECTORS} selectors")
    if section_count >= 2 and has_offset:
        raise IllegalArgumentCombinationError("--offset cannot be combined with more than one --section")
    if has_focus and fmt not in ("markdown", "text"):
        raise IllegalArgumentCombinationError("--focus requires --format markdown or text")
    if has_find and fmt not in ("markdown", "text"):
        raise IllegalArgumentCombinationError("--find requires --format markdown or text")
    if outline and fmt != "markdown":
        raise IllegalArgumentCombinationError("--outline requires --format markdown")
    if has_sections and fmt != "markdown":
        raise IllegalArgumentCombinationError("--section requires --format markdown")
    if outline and has_focus:
        raise IllegalArgumentCombinationError("--outline cannot be combined with --focus")
    if outline and has_find:
        raise IllegalArgumentCombinationError("--outline cannot be combined with --find")
    if outline and has_sections:
        raise IllegalArgumentCombinationError("--outline cannot be combined with --section")
    if outline and has_offset:
        raise IllegalArgumentCombinationError("--outline cannot be combined with --offset")
    if has_sections and has_focus:
        raise IllegalArgumentCombinationError("--section cannot be combined with --focus")
    if has_sections and has_find:
        raise IllegalArgumentCombinationError("--section cannot be combined with --find")
    if has_offset and has_focus:
        raise IllegalArgumentCombinationError("--offset cannot be combined with --focus")
    if has_offset and has_find:
        raise IllegalArgumentCombinationError("--offset cannot be combined with --find")
    if has_find and has_focus:
        raise IllegalArgumentCombinationError("--find cannot be combined with --focus")
    if has_find and metadata_only:
        raise IllegalArgumentCombinationError("--find cannot be combined with --metadata-only")


@dataclass(frozen=True)
class Call1Observation:
    """Strictly blind observation returned by Call 1.

    MUST NEVER contain gold answers, gold headings, target spans, or pass/fail labels.
    """

    query: str
    content: str
    acquired_sha256: str | None = None
    focus_section: str | None = None
    focus_outcome: str | None = None
    warning: str | None = None
    ui_gates: tuple[dict[str, Any], ...] = ()
    resources: tuple[dict[str, Any], ...] = ()
    find_result: dict[str, Any] | None = None
    content_outcome: str | None = None
    truncated: bool = False

    @classmethod
    def from_payload(cls, query: str, payload: dict[str, Any]) -> "Call1Observation":
        warning_val = payload.get("warning")
        # Support singular `warning` string strictly per src/fetch/mod.rs:708.
        if warning_val is not None and not isinstance(warning_val, str):
            warning_val = str(warning_val)
        ui_gates_raw = payload.get("ui_gates") or ()
        resources_raw = payload.get("resources") or ()
        return cls(
            query=query,
            content=str(payload.get("content") or ""),
            acquired_sha256=payload.get("acquired_sha256"),
            focus_section=payload.get("focus_section"),
            focus_outcome=payload.get("focus_outcome"),
            warning=warning_val,
            ui_gates=tuple(g for g in ui_gates_raw if isinstance(g, dict)),
            resources=tuple(r for r in resources_raw if isinstance(r, dict)),
            find_result=payload.get("find_result") if isinstance(payload.get("find_result"), dict) else None,
            content_outcome=payload.get("content_outcome"),
            truncated=bool(payload.get("truncated", False)),
        )


@dataclass(frozen=True)
class NavGoldSpec:
    """Held strictly outside all policy planners; read only by the post-hoc scorer."""

    expect_absent: bool = False
    literal: str | None = None
    required_clauses: tuple[str, ...] = ()
    forbidden_terms: tuple[str, ...] = ()


@dataclass(frozen=True)
class NavCase:
    case_id: str
    path: str
    query: str
    html_bytes: bytes
    gold: NavGoldSpec


def extract_blind_literal(query: str) -> str:
    """Extract a literal phrase strictly from the caller's query text (zero gold)."""
    quoted = _QUOTED_RE.search(query)
    if quoted:
        return quoted.group(1).strip()
    ident = _IDENT_RE.search(query)
    if ident:
        return ident.group(0).strip()
    tokens = [
        tok
        for tok in _WORD_RE.findall(query)
        if tok.lower() not in _STOPWORDS and len(tok) >= 4
    ]
    if tokens:
        # Pick the most distinctive token (prefer digits/punctuation, then longest).
        tokens.sort(key=lambda t: (any(ch.isdigit() or ch in "-_:" for ch in t), len(t)), reverse=True)
        return tokens[0]
    words = query.strip().split()
    return words[0] if words else ""


def _rank_outline_selectors(query: str, outline_text: str, max_picks: int = 2) -> list[str]:
    q_words = {
        tok.lower()
        for tok in _WORD_RE.findall(query)
        if tok.lower() not in _STOPWORDS and len(tok) >= 3
    }
    scored: list[tuple[int, int, str]] = []
    for pos, line in enumerate(outline_text.splitlines()):
        match = _OUTLINE_LINE_RE.search(line)
        if not match:
            continue
        l_words = {
            tok.lower()
            for tok in _WORD_RE.findall(line)
            if tok.lower() not in _STOPWORDS and len(tok) >= 3
        }
        overlap = len(q_words & l_words)
        if overlap > 0:
            scored.append((-overlap, pos, match.group(1)))
    scored.sort()
    return [selector for _, _, selector in scored[:max_picks]]


def _has_in_dom_gate(ui_gates: tuple[dict[str, Any], ...]) -> bool:
    return any(g.get("presence") in ("in_dom", "mixed") for g in ui_gates)


def _pin_sha_args(obs: Call1Observation) -> list[str]:
    if obs.acquired_sha256:
        return ["--expect-sha256", obs.acquired_sha256]
    return []


def _find_args(literal: str) -> list[str]:
    return [f"--find={literal}"] if literal.startswith("-") else ["--find", literal]


def _verify_literal(obs: Call1Observation, budget: int) -> list[str] | None:
    if not obs.acquired_sha256 or not _QUOTED_RE.search(obs.query):
        return None
    args = [*_find_args(extract_blind_literal(obs.query)), *_pin_sha_args(obs), "--max-bytes", str(budget)]
    validate_fetch_args(args)
    return args


def plan_call1(policy: str, query: str, *, call1_max_bytes: int = 1800) -> list[str]:
    """Return validated Call 1 CLI flags for a legal navigation policy."""
    if policy == "focus-first":
        args = ["--focus", query, "--max-bytes", str(call1_max_bytes)]
    elif policy == "outline-first":
        args = ["--outline", "--max-bytes", str(call1_max_bytes)]
    elif policy == "literal-first":
        literal = extract_blind_literal(query)
        args = [*_find_args(literal), "--max-bytes", str(call1_max_bytes)]
    else:
        raise ValueError(f"unknown navigation policy: {policy}")
    validate_fetch_args(args)
    return args


def plan_call2_focus_first(obs: Call1Observation, *, call2_max_bytes: int = 3600) -> list[str] | None:
    """Blind Call 2 planner for focus-first using only Call 1 returned fields."""
    if obs.content_outcome == "incomplete_shell":
        return None
    if args := _verify_literal(obs, call2_max_bytes):
        return args
    sha_pin = _pin_sha_args(obs)
    if obs.focus_outcome in ("no_match", "missing_literal"):
        args = ["--outline", *sha_pin, "--max-bytes", str(call2_max_bytes)]
    elif _has_in_dom_gate(obs.ui_gates):
        if obs.focus_section:
            args = ["--section", obs.focus_section, "--reveal", "all", *sha_pin, "--max-bytes", str(call2_max_bytes)]
        else:
            args = ["--focus", obs.query, "--reveal", "all", *sha_pin, "--max-bytes", str(call2_max_bytes)]
    elif obs.focus_section and (obs.truncated or obs.warning):
        args = ["--section", obs.focus_section, *sha_pin, "--max-bytes", str(call2_max_bytes)]
    elif obs.resources and any(
        term in obs.query.lower() for term in ("diagram", "transcript", "dataset", "schema", "pdf", "resource")
    ):
        args = ["--resources", "manifest", *sha_pin, "--max-bytes", str(call2_max_bytes)]
    else:
        return None
    validate_fetch_args(args)
    return args


def plan_call2_outline_first(obs: Call1Observation, *, call2_max_bytes: int = 3600) -> list[str] | None:
    """Blind Call 2 planner for outline-first using only Call 1 outline + digest."""
    if obs.content_outcome == "incomplete_shell":
        return None
    if args := _verify_literal(obs, call2_max_bytes):
        return args
    sha_pin = _pin_sha_args(obs)
    selectors = _rank_outline_selectors(obs.query, obs.content, max_picks=2)
    if selectors:
        args: list[str] = []
        for sel in selectors:
            args.extend(["--section", sel])
        args.extend([*sha_pin, "--max-bytes", str(call2_max_bytes)])
    elif obs.warning is None:
        args = ["--focus", obs.query, *sha_pin, "--max-bytes", str(call2_max_bytes)]
    else:
        return None
    validate_fetch_args(args)
    return args


def plan_call2_literal_first(obs: Call1Observation, *, call2_max_bytes: int = 3600) -> list[str] | None:
    """Blind Call 2 planner for literal-first using only Call 1 `find_result` + digest."""
    if obs.content_outcome == "incomplete_shell":
        return None
    sha_pin = _pin_sha_args(obs)
    fr = obs.find_result or {}
    if fr.get("certified_absent") is True:
        return None
    matches = fr.get("matches") or []
    seen_sections: list[str] = []
    for item in matches:
        if isinstance(item, dict):
            sec = item.get("section")
            if isinstance(sec, str) and sec.strip() and sec.strip() not in seen_sections:
                seen_sections.append(sec.strip())
                if len(seen_sections) >= 2:
                    break
    if seen_sections:
        args: list[str] = []
        for sec in seen_sections:
            args.extend(["--section", sec])
        args.extend([*sha_pin, "--max-bytes", str(call2_max_bytes)])
    elif int(fr.get("total_matches", 0)) > 0:
        args = ["--focus", obs.query, *sha_pin, "--max-bytes", str(call2_max_bytes)]
    elif fr.get("complete") is False:
        args = ["--focus", obs.query, *sha_pin, "--max-bytes", str(call2_max_bytes)]
    else:
        return None
    validate_fetch_args(args)
    return args


_CALL2_PLANNERS: dict[str, Callable[..., list[str] | None]] = {
    "focus-first": plan_call2_focus_first,
    "outline-first": plan_call2_outline_first,
    "literal-first": plan_call2_literal_first,
}


def plan_call2(policy: str, obs: Call1Observation, *, call2_max_bytes: int = 3600) -> list[str] | None:
    planner = _CALL2_PLANNERS.get(policy)
    if planner is None:
        raise ValueError(f"unknown navigation policy: {policy}")
    return planner(obs, call2_max_bytes=call2_max_bytes)


def evaluate_policy_outcome(
    payload: dict[str, Any],
    returncode: int,
    gold: NavGoldSpec,
    *,
    args: list[str] | None = None,
    digest: str = "",
) -> bool:
    """Post-hoc scorer strictly separated from all policy planners."""
    if (returncode != 0 or not re.fullmatch("[0-9a-f]{64}", digest)
            or payload.get("acquired_sha256") != digest or payload.get("content_outcome") != "complete"):
        return False
    if gold.expect_absent:
        result = observed_find(payload, args or [], gold.literal or "", digest)
        return certified_absence(payload, result)
    content = str(payload.get("content") or "")
    norm = normalize_text(content)
    if any(term.lower() in norm for term in gold.forbidden_terms):
        return False
    return all(normalize_text(clause) in norm for clause in gold.required_clauses)


def build_navigation_cases() -> list[NavCase]:
    """Build deterministic loopback corpus exercising all three blind 2-hop policies."""
    filler = (
        "<p>Background module notes detailing telemetry counters, buffer allocation, "
        "queue watermark settings, and periodic health checks across worker shards.</p>\n"
    ) * 14

    # 1. Long doc where focus at 1800B may truncate sibling Exceptions subsection.
    long_caveat_html = (
        "<!doctype html><html><head><title>Retry Spec</title></head><body><main>"
        "<h1>Retry Specification</h1>"
        "<h2>1. Architecture</h2>" + filler +
        "<h2>2. Idempotency-Key Rules</h2>"
        "<p>POST /v1/transfers requires an Idempotency-Key header retained for 86400 seconds.</p>"
        "<p>Reusing an active Idempotency-Key with a changed SHA-256 payload returns HTTP 409 Conflict.</p>"
        "<p>" + ("Additional protocol field serialization details. " * 45) + "</p>"
        "<h3>Exceptions</h3>"
        "<p>Exception: keys replayed after 86400 seconds are treated as fresh transfers.</p>"
        "</main></body></html>"
    ).encode("utf-8")

    # 2. Multi-section doc where outline-first cleanly selects #index section.
    outline_friendly_html = (
        "<!doctype html><html><head><title>Storage Manual</title></head><body><main>"
        "<h1>Storage Engine Manual</h1>"
        "<h2>Introduction</h2>" + filler +
        "<h2>Write-Ahead Log Tuning</h2>"
        "<p>WAL checkpoints trigger automatically when journal size reaches 1000 pages.</p>"
        "<p>Exception: read-only media requires PRAGMA journal_mode=DELETE before sealing.</p>"
        "<h2>Metrics</h2><p>Counters reset on process restart.</p>"
        "</main></body></html>"
    ).encode("utf-8")

    # 3. Literal-present doc with exact flag `--tls-verify=strict`.
    literal_html = (
        "<!doctype html><html><head><title>NetPool v2.4</title></head><body><main>"
        "<h1>NetPool Guide</h1>"
        "<h2>Legacy v1</h2><p>Plaintext fallback existed only in v1.</p>" + filler +
        "<h2>Migration v2.4</h2>"
        "<p>CLI callers must pass --tls-verify=strict when connecting to remote peers.</p>"
        "<p>Except loopback tests may pass --allow-loopback-http.</p>"
        "</main></body></html>"
    ).encode("utf-8")

    # 4. Disclosure-gated doc carrying in-DOM hidden panel (ui_gates trigger).
    gated_html = (
        "<!doctype html><html><head><title>Billing Rules</title></head><body><main>"
        "<h1>Billing Rules</h1>"
        "<h2>Overview</h2><p>Standard plans bill monthly in UTC.</p>"
        "<h2>Cancellation</h2>"
        '<details><summary>Annual Cancellation Refund Policy</summary>'
        "<p>Annual contracts receive prorated refunds within 30 days except custom enterprise orders.</p>"
        "</details>"
        "</main></body></html>"
    ).encode("utf-8")

    # 5. Absent explicit literal control (`allow_plaintext_v9` absent).
    absent_html = (
        "<!doctype html><html><head><title>Config Flags</title></head><body><main>"
        "<h1>Config Flags</h1>"
        "<h2>TLS Options</h2>"
        "<p>Supported flags include --tls-verify=strict and --idle-timeout=30.</p>"
        "</main></body></html>"
    ).encode("utf-8")

    return [
        NavCase(
            case_id="nav_long_idempotency_caveat",
            path="/e3/nav/idempotency.html",
            query="Idempotency-Key expiry 86400 seconds HTTP 409 Conflict exceptions",
            html_bytes=long_caveat_html,
            gold=NavGoldSpec(
                required_clauses=(
                    "86400 seconds",
                    "HTTP 409 Conflict",
                    "treated as fresh transfers",
                )
            ),
        ),
        NavCase(
            case_id="nav_outline_wal_tuning",
            path="/e3/nav/wal.html",
            query="Write-Ahead Log Tuning checkpoints read-only media",
            html_bytes=outline_friendly_html,
            gold=NavGoldSpec(
                required_clauses=(
                    "1000 pages",
                    "PRAGMA journal_mode=DELETE",
                )
            ),
        ),
        NavCase(
            case_id="nav_literal_tls_flag",
            path="/e3/nav/tls.html",
            query="For v2.4 migration what is required with `--tls-verify=strict`?",
            html_bytes=literal_html,
            gold=NavGoldSpec(
                required_clauses=(
                    "--tls-verify=strict",
                    "--allow-loopback-http",
                )
            ),
        ),
        NavCase(
            case_id="nav_gated_disclosure",
            path="/e3/nav/billing.html",
            query="Annual Cancellation Refund Policy prorated refunds",
            html_bytes=gated_html,
            gold=NavGoldSpec(
                required_clauses=(
                    "prorated refunds within 30 days",
                    "except custom enterprise orders",
                )
            ),
        ),
        NavCase(
            case_id="nav_absent_literal",
            path="/e3/nav/config.html",
            query="Does config support `allow_plaintext_v9`?",
            html_bytes=absent_html,
            gold=NavGoldSpec(expect_absent=True, literal="allow_plaintext_v9"),
        ),
    ]


def summarize_policy_records(policy: str, records: list[dict[str, Any]]) -> dict[str, Any]:
    total = len(records)
    if total == 0:
        return {
            "policy": policy,
            "cases": 0,
            "unconditional_2call_verified_rate": 0.0,
            "call1_verified_rate": 0.0,
            "unnecessary_followup_rate": 0.0,
            "unnecessary_followup_rate_overall": 0.0,
            "fixed_opportunities_count": 0,
            "conditional_recovery_rate": None,
            "total_2call_tokens": 0,
            "mean_tokens_per_case": 0.0,
            "tokens_per_verified_success": None,
        }
    call1_ok = sum(1 for r in records if r["call1_verified"])
    final_ok = sum(1 for r in records if r["verified_2call"])
    unnecessary = sum(1 for r in records if r["call1_verified"] and r["called_hop2"])
    opportunities = [r for r in records if not r["call1_verified"]]
    recovered = sum(1 for r in opportunities if r["verified_2call"])
    total_tokens = sum(int(r["total_tokens"]) for r in records)
    costs = {}
    for key in ("calls", "content_bytes", "wire_bytes", "elapsed_ms", "peak_rss_bytes"):
        values = [r[key] for r in records if r.get(key) is not None]
        costs[key] = {"count": len(values), "median": statistics.median(values),
                      "min": min(values), "max": max(values)} if values else None
    return {
        "policy": policy,
        "cases": total,
        "call1_verified_count": call1_ok,
        "verified_2call_count": final_ok,
        "verified_ci": clopper_pearson_ci(final_ok, total),
        "costs_per_case": costs,
        "unconditional_2call_verified_rate": round(final_ok / total, 6),
        "call1_verified_rate": round(call1_ok / total, 6),
        "unnecessary_followup_count": unnecessary,
        "unnecessary_followup_rate": round(unnecessary / call1_ok, 6) if call1_ok else 0.0,
        "unnecessary_followup_rate_overall": round(unnecessary / total, 6),
        "fixed_opportunities_count": len(opportunities),
        "conditional_recovery_count": recovered,
        "conditional_recovery_rate": (
            round(recovered / len(opportunities), 6) if opportunities else None
        ),
        "total_2call_tokens": total_tokens,
        "mean_tokens_per_case": round(total_tokens / total, 2),
        "tokens_per_verified_success": round(total_tokens / final_ok, 2) if final_ok else None,
    }


def valid_pin(args: list[str], digest: str) -> bool:
    """A repeated flag or an unrelated digest is never a valid follow-up."""
    pins = [args[i + 1] if arg == "--expect-sha256" and i + 1 < len(args) else arg.partition("=")[2]
            for i, arg in enumerate(args) if arg == "--expect-sha256" or arg.startswith("--expect-sha256=")]
    return bool(re.fullmatch("[0-9a-f]{64}", digest)) and pins == [digest]


def run_navigation_suite(
    cases: list[NavCase],
    *,
    pleb_bin: Path,
    base_url: str,
    counter: TokenCounter,
    policies: tuple[str, ...] = LEGAL_POLICIES,
    call1_max_bytes: int = 1800,
    call2_max_bytes: int = 3600,
    state_prefix: str = "pleb-t-nav",
) -> dict[str, Any]:
    """Execute all legal blind 2-hop policies against loopback fixtures."""
    per_policy: dict[str, Any] = {}
    all_records: list[dict[str, Any]] = []

    if not policies or len(policies) != len(set(policies)):
        raise ValueError("select distinct policies")
    groups = {policy: [] for policy in policies}
    for index, case in enumerate(cases):
        # Rotate process order and use one fresh state per document and policy.
        offset = index % len(policies)
        for policy in policies[offset:] + policies[:offset]:
            url = f"{base_url}{case.path}"
            call1_args = plan_call1(policy, case.query, call1_max_bytes=call1_max_bytes)
            with isolated_state_dir(state_prefix) as state_dir:
                c1 = run_pleb_fetch(pleb_bin, state_dir, url, call1_args, counter=counter)
                obs = Call1Observation.from_payload(case.query, c1["payload"])
                call2_args = plan_call2(policy, obs, call2_max_bytes=call2_max_bytes)
                c2 = None
                if call2_args is not None and obs.acquired_sha256:
                    if not valid_pin(call2_args, obs.acquired_sha256):
                        raise IllegalArgumentCombinationError("second hop was not pinned to the first read")
                    c2 = run_pleb_fetch(pleb_bin, state_dir, url, call2_args, counter=counter)

            digest = bytes_sha256(case.html_bytes)
            first_ok = verified_read(c1, url, digest, call1_max_bytes)
            second_ok = c2 is None or verified_read(c2, url, digest, call2_max_bytes)
            call1_verified = first_ok and evaluate_policy_outcome(
                c1["payload"], c1["returncode"], case.gold, args=call1_args, digest=digest
            )
            call2_verified = (
                evaluate_policy_outcome(c2["payload"], c2["returncode"], case.gold, args=call2_args, digest=digest)
                and first_ok and second_ok and obs.acquired_sha256 == digest
                if c2 is not None
                else False
            )
            verified_2call = first_ok and second_ok and (call1_verified or call2_verified)
            calls = [c1] if c2 is None else [c1, c2]
            peaks = [c["peak_rss_bytes"] for c in calls]
            total_tokens = int(c1["total_tokens"]) + (int(c2["total_tokens"]) if c2 is not None else 0)
            rec = {
                "policy": policy,
                "case_id": case.case_id,
                "call1_args": call1_args,
                "call1_returncode": c1["returncode"],
                "call1_tokens": c1["total_tokens"],
                "call1_verified": call1_verified,
                "call1_focus_outcome": obs.focus_outcome,
                "call1_focus_section": obs.focus_section,
                "call1_warning": obs.warning,
                "called_hop2": c2 is not None,
                "call2_args": call2_args,
                "call2_returncode": c2["returncode"] if c2 is not None else None,
                "call2_tokens": c2["total_tokens"] if c2 is not None else 0,
                "call2_verified": call2_verified,
                "verified_2call": verified_2call,
                "total_tokens": total_tokens,
                "valid_reads": first_ok and second_ok,
                "calls": len(calls),
                "wire_bytes": sum(c["total_bytes"] for c in calls),
                "content_bytes": sum(len(str(c["payload"].get("content", "")).encode()) for c in calls),
                "elapsed_ms": round(sum(c["elapsed_ms"] for c in calls), 2),
                "peak_rss_bytes": max(peaks) if None not in peaks else None,
            }
            groups[policy].append(rec)
            all_records.append(rec)

    for policy, records in groups.items():
        per_policy[policy] = {
            "summary": summarize_policy_records(policy, records),
            "records": records,
        }

    return {
        "policies": list(policies),
        "call1_max_bytes": call1_max_bytes,
        "call2_max_bytes": call2_max_bytes,
        "per_policy": per_policy,
        "records": all_records,
    }
