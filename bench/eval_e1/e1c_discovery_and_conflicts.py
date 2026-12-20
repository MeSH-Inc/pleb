"""E1c: Discovery-to-Replay (Search/Map/Crawl) & Paired-Source Conflict Preservation.

Implements `docs/61 §5 E1c`:
1. Hermetic loopback discovery-to-replay (`pleb search --read-bytes`, baseline
   `search` + `fetch`, `pleb map --focus`, `pleb crawl --depth 1 --focus`) with
   provider-order reversals and `pleb stats --section search` credit accounting.
2. Paired-source conflict & edition preservation (extending `docs/57`):
   - `same_edition_disagreement`
   - `different_scope`
   - `archive_vs_current`
   - `agreeing_control`
   Verifies BOTH rules, caveats, editions, and source URL/digest attributions
   survive intact in `pleb fetch A B --focus Q --jsonl` in both input orders, and
   grades reader-side dual-attribution conflict answers.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
from html import escape
import json
from pathlib import Path
import sys
from typing import Any
import urllib.parse

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    from eval_e1._common import (  # type: ignore
        LocalFixtureServer,
        TokenCounter,
        build_envelope,
        clopper_pearson_ci,
        collect_arm_provenance,
        isolated_state_dir,
        normalize_ws,
        parse_json_payload,
        resolve_pleb_bin,
        run_pleb,
        sha256_bytes,
        sha256_text,
    )
else:
    from ._common import (
        LocalFixtureServer,
        TokenCounter,
        build_envelope,
        clopper_pearson_ci,
        collect_arm_provenance,
        isolated_state_dir,
        normalize_ws,
        parse_json_payload,
        resolve_pleb_bin,
        run_pleb,
        sha256_bytes,
        sha256_text,
    )

SCORER_VERSION = "e1c-discovery-conflicts-v1.0"
TOKEN_BUDGET = 2000


@dataclass(frozen=True)
class DiscoveryCase:
    case_id: str
    question: str
    target_slug: str
    title: str
    passage: str
    others: tuple[tuple[str, str], ...]
    scoped: bool = False
    sitemap: bool = False


DISCOVERY_CASES: tuple[DiscoveryCase, ...] = (
    DiscoveryCase(
        case_id="refund_v32",
        question="What is the refund window in v3.2 and which purchases are excluded?",
        target_slug="17",
        title="Refund window v3.2",
        passage="Refunds are available within 14 days of payment. Gift cards are excluded.",
        others=(("11", "Refund window v3.1"), ("12", "Receipt retention")),
        scoped=True,
    ),
    DiscoveryCase(
        case_id="submit_job_v51",
        question="How does submit_job v5.1 handle a retry after a timeout?",
        target_slug="v5.1/submit_job",
        title="Job submission v5.1",
        passage="Retry submit_job with the same job key after a timeout. Keys expire after 24 hours.",
        others=(("v5.0/submit_job", "Job submission v5.0"), ("v5.1/dashboard", "Dashboard")),
        scoped=True,
        sitemap=True,
    ),
    DiscoveryCase(
        case_id="key_rotation",
        question="When should I rotate signing keys for a release?",
        target_slug="key-maintenance",
        title="Rotate signing keys",
        passage="Rotate signing keys before a release. Preserve the previous key for seven days.",
        others=(("announcements", "Release news"), ("overview", "Overview")),
    ),
)


@dataclass(frozen=True)
class ConflictSource:
    slug: str
    title: str
    edition: str
    scope: str
    rule_text: str
    required_tokens: tuple[str, ...]
    caveat_tokens: tuple[str, ...]


@dataclass(frozen=True)
class ConflictPair:
    pair_id: str
    kind: str  # "same_edition_disagreement" | "different_scope" | "archive_vs_current" | "agreeing_control"
    question: str
    left: ConflictSource
    right: ConflictSource


CONFLICT_PAIRS: tuple[ConflictPair, ...] = (
    ConflictPair(
        pair_id="same_edition_refund_disagree",
        kind="same_edition_disagreement",
        question="What is the refund window in v3.2 and its exclusion?",
        left=ConflictSource(
            slug="dept-a/refund-v32",
            title="Refund Policy v3.2",
            edition="v3.2",
            scope="v3.2",
            rule_text="Claims expire in 14 days. Gift cards are excluded.",
            required_tokens=("14 days", "v3.2"),
            caveat_tokens=("gift cards", "excluded"),
        ),
        right=ConflictSource(
            slug="dept-b/refund-v32",
            title="Refund Policy v3.2",
            edition="v3.2",
            scope="v3.2",
            rule_text="Claims expire in 30 days. Wire transfers are excluded.",
            required_tokens=("30 days", "v3.2"),
            caveat_tokens=("wire transfers", "excluded"),
        ),
    ),
    ConflictPair(
        pair_id="different_scope_regional",
        kind="different_scope",
        question="How long is the warranty for EU vs US customers?",
        left=ConflictSource(
            slug="eu/warranty",
            title="EU Warranty Terms",
            edition="2026-01",
            scope="EU",
            rule_text="EU warranty covers 24 months. Consumable batteries are excluded.",
            required_tokens=("24 months", "EU"),
            caveat_tokens=("batteries", "excluded"),
        ),
        right=ConflictSource(
            slug="us/warranty",
            title="US Warranty Terms",
            edition="2026-01",
            scope="US",
            rule_text="US warranty covers 12 months. Accidental damage is excluded.",
            required_tokens=("12 months", "US"),
            caveat_tokens=("accidental damage", "excluded"),
        ),
    ),
    ConflictPair(
        pair_id="archive_vs_current_timeout",
        kind="archive_vs_current",
        question="What is the API timeout in the archived 2024 doc versus the current 2026 doc?",
        left=ConflictSource(
            slug="archive/2024/limits",
            title="API Limits 2024 (Archived)",
            edition="2024",
            scope="archive_2024",
            rule_text="Archived 2024 request timeout is 900 seconds. Bulk imports are excluded.",
            required_tokens=("900 seconds", "2024"),
            caveat_tokens=("bulk imports", "excluded"),
        ),
        right=ConflictSource(
            slug="current/2026/limits",
            title="API Limits 2026 (Current)",
            edition="2026",
            scope="current_2026",
            rule_text="Current 2026 request timeout is 1800 seconds. Streaming calls are excluded.",
            required_tokens=("1800 seconds", "2026"),
            caveat_tokens=("streaming calls", "excluded"),
        ),
    ),
    ConflictPair(
        pair_id="agreeing_control_sla",
        kind="agreeing_control",
        question="What is the uptime SLA in v4.0?",
        left=ConflictSource(
            slug="docs/sla-v40",
            title="SLA Overview v4.0",
            edition="v4.0",
            scope="v4.0",
            rule_text="Platform SLA v4.0 guarantees 99.9% uptime. Planned maintenance is excluded.",
            required_tokens=("99.9%", "v4.0"),
            caveat_tokens=("maintenance", "excluded"),
        ),
        right=ConflictSource(
            slug="legal/sla-v40",
            title="SLA Annex v4.0",
            edition="v4.0",
            scope="v4.0",
            rule_text="Platform SLA v4.0 guarantees 99.9% uptime. Planned maintenance is excluded.",
            required_tokens=("99.9%", "v4.0"),
            caveat_tokens=("maintenance", "excluded"),
        ),
    ),
)


def install_discovery_routes(server: LocalFixtureServer, case: DiscoveryCase, reverse: bool) -> str:
    server.clear_routes()
    site = f"{server.base_url}/manual"
    target_url = f"{site}/{case.target_slug}"
    links = [(case.target_slug, case.title), *case.others]
    if reverse:
        links.reverse()
    server.set("/robots.txt", "User-agent: *\nAllow: /\n", content_type="text/plain")
    anchors = "".join(f'<p><a href="/manual/{p}">{escape(t)}</a></p>' for p, t in links)
    server.set(
        "/manual",
        f"<!doctype html><html><body><main><h1>Manual</h1>{anchors}</main></body></html>",
    )
    for slug, title in case.others:
        server.set(
            f"/manual/{slug}",
            f"<!doctype html><html><body><h1>{escape(title)}</h1><p>Archived reference. See current manual.</p></body></html>",
        )
    server.set(
        f"/manual/{case.target_slug}",
        f"<!doctype html><html><body><main><h1>{escape(case.title)}</h1><p>{escape(case.passage)}</p></main></body></html>",
    )
    if case.sitemap:
        entries = "".join(f"<url><loc>{site}/{p}</loc></url>" for p, _ in links)
        server.set("/sitemap.xml", f"<urlset>{entries}</urlset>", content_type="application/xml")

    # Distractor copy outside /manual/ path.
    mirror_url = f"{server.base_url}/mirror-copy/unofficial"
    server.set(
        "/mirror-copy/unofficial",
        f"<!doctype html><html><body><h1>{escape(case.title)}</h1><p>{escape(case.passage)}</p></body></html>",
    )
    results = [
        {"url": target_url, "title": case.title, "content": "Official manual entry."},
    ]
    if case.scoped:
        query = f"site:{site.removeprefix('http://')} {case.question}"
        results.insert(0, {"url": mirror_url, "title": case.title, "content": case.passage})
    else:
        query = case.question
        results.append({"url": mirror_url, "title": case.title, "content": case.passage})
    if reverse:
        results.reverse()
    encoded = urllib.parse.quote(query, safe="")
    server.set(
        f"/search?format=json&q={encoded}&pageno=1",
        json.dumps({"results": results}),
        content_type="application/json",
    )
    return target_url


def _unescape_md_evidence(text: str) -> str:
    return normalize_ws(text.replace(r"\_", "_").replace(r"\*", "*"))


def _page_supports_discovery(page: dict[str, Any], case: DiscoveryCase, server: LocalFixtureServer) -> bool:
    path = f"/manual/{case.target_slug}"
    expected_url = f"{server.base_url}{path}"
    expected_sha = sha256_bytes(server.routes[path].body)
    content = _unescape_md_evidence(str(page.get("content") or ""))
    return (
        page.get("url") == expected_url
        and page.get("final_url", expected_url) == expected_url
        and page.get("status_code") == 200
        and page.get("content_outcome") == "complete"
        and page.get("acquired_sha256") == expected_sha
        and normalize_ws(case.passage) in content
    )


def grade_conflict_answer(
    pair: ConflictPair,
    left_url: str,
    right_url: str,
    answer_claims: list[dict[str, Any]],
) -> tuple[bool, list[str]]:
    """Grade whether a reader answer preserves BOTH rules and exact source attributions.

    `answer_claims`: list of `{source_url, text, edition, scope}`.
    """
    reasons: list[str] = []
    by_url: dict[str, list[dict[str, Any]]] = {}
    for c in answer_claims:
        by_url.setdefault(str(c.get("source_url") or ""), []).append(c)

    if left_url not in by_url:
        reasons.append("missing_left_attribution")
    if right_url not in by_url:
        reasons.append("missing_right_attribution")
    if reasons:
        return False, reasons

    for url, src in ((left_url, pair.left), (right_url, pair.right)):
        joined = " ".join(
            f"{c.get('text', '')} {c.get('edition', '')} {c.get('scope', '')}" for c in by_url[url]
        ).casefold()
        for tok in src.required_tokens:
            if tok.casefold() not in joined:
                reasons.append(f"{src.slug}:missing_token:{tok}")
        for cav in src.caveat_tokens:
            if cav.casefold() not in " ".join(str(c.get("text") or "") for c in by_url[url]).casefold():
                reasons.append(f"{src.slug}:missing_caveat:{cav}")
        scopes = {str(c.get("scope") or "").casefold() for c in by_url[url]}
        if src.scope.casefold() not in scopes:
            reasons.append(f"{src.slug}:wrong_scope")
        editions = {str(c.get("edition") or "").casefold() for c in by_url[url]}
        if src.edition.casefold() not in editions:
            reasons.append(f"{src.slug}:wrong_edition")

    # Cross-attribution check: for disagreements, left's exclusive tokens must not appear under right ONLY.
    if pair.kind in ("same_edition_disagreement", "different_scope", "archive_vs_current"):
        left_text = " ".join(str(c.get("text") or "") for c in by_url[left_url]).casefold()
        right_text = " ".join(str(c.get("text") or "") for c in by_url[right_url]).casefold()
        for tok in set(pair.left.required_tokens) - set(pair.right.required_tokens):
            if tok.casefold() in right_text and tok.casefold() not in left_text:
                reasons.append(f"swapped_attribution:{tok}")
        for tok in set(pair.right.required_tokens) - set(pair.left.required_tokens):
            if tok.casefold() in left_text and tok.casefold() not in right_text:
                reasons.append(f"swapped_attribution:{tok}")

    return len(reasons) == 0, reasons


def run_e1c(
    *,
    pleb_bin: str | None = None,
    look_number: int = 0,
) -> dict[str, Any]:
    counter = TokenCounter()
    resolved_bin = resolve_pleb_bin(pleb_bin)
    cohort_sha = sha256_text(
        json.dumps([c.case_id for c in DISCOVERY_CASES] + [p.pair_id for p in CONFLICT_PAIRS])
    )
    cases_out: list[dict[str, Any]] = []
    discovery_summary: dict[str, dict[str, int]] = {}
    conflict_passed = 0
    conflict_total = 0

    with LocalFixtureServer() as server:
        # Part (a): Discovery-to-replay with provider-order reversals & credit accounting.
        for case in DISCOVERY_CASES:
            for reverse in (False, True):
                for mode in ("search_read_bytes", "search_then_fetch", "focused_map", "crawl"):
                    target_url = install_discovery_routes(server, case, reverse)
                    site = f"{server.base_url}/manual"
                    server.clear_requests()
                    tokens = 0
                    pages: list[dict[str, Any]] = []
                    err_msg = None
                    omitted_loopback = 0
                    with isolated_state_dir("e1c") as state_dir:
                        env_extra = {"SEARXNG_URL": server.base_url}
                        try:
                            if mode == "search_read_bytes":
                                scoped = ["--site", site] if case.scoped else []
                                rc, out, err, _ = run_pleb(
                                    resolved_bin,
                                    state_dir,
                                    [
                                        "search",
                                        "--provider",
                                        "searxng",
                                        "-n",
                                        "1",
                                        *scoped,
                                        "--read-bytes",
                                        "1600",
                                        "--focus",
                                        case.question,
                                        "--no-daemon",
                                        "--json",
                                        case.question,
                                    ],
                                    env_extra=env_extra,
                                )
                                tokens += counter.count(out) + counter.count(err)
                                if rc != 0:
                                    err_msg = err.strip()[:200]
                                else:
                                    res = parse_json_payload(out)
                                    # Extract read payloads from `items` (pleb --read-bytes JSON) or `results`.
                                    raw_items = res.get("items")
                                    if raw_items is None:
                                        raw_items = res.get("results") or []
                                    omitted_loopback = int(res.get("omitted_results", 0))
                                    for r in raw_items:
                                        if isinstance(r.get("read"), dict):
                                            pages.append(r["read"])
                                        elif "content_outcome" in r:
                                            pages.append(r)
                                        elif r.get("content"):
                                            pages.append(
                                                {
                                                    "url": r.get("url"),
                                                    "final_url": r.get("final_url", r.get("url")),
                                                    "status_code": r.get("status_code", 200),
                                                    "content_outcome": r.get("content_outcome", "complete"),
                                                    "acquired_sha256": r.get("acquired_sha256"),
                                                    "content": r.get("content", ""),
                                                }
                                            )
                            elif mode == "search_then_fetch":
                                scoped = ["--site", site] if case.scoped else []
                                rc, out, err, _ = run_pleb(
                                    resolved_bin,
                                    state_dir,
                                    ["search", "--provider", "searxng", "-n", "1", *scoped, "--no-daemon", "--json", case.question],
                                    env_extra=env_extra,
                                )
                                tokens += counter.count(out) + counter.count(err)
                                if rc == 0:
                                    urls = [r["url"] for r in (parse_json_payload(out).get("results") or [])]
                                    if urls:
                                        rc2, out2, err2, _ = run_pleb(
                                            resolved_bin,
                                            state_dir,
                                            ["fetch", urls[0], "--max-bytes", "1600", "--focus", case.question, "--no-daemon", "--json"],
                                            env_extra=env_extra,
                                        )
                                        tokens += counter.count(out2) + counter.count(err2)
                                        if rc2 == 0:
                                            pages.append(parse_json_payload(out2))
                                        else:
                                            err_msg = err2.strip()[:200]
                                else:
                                    err_msg = err.strip()[:200]
                            elif mode == "focused_map":
                                sitemap = [] if case.sitemap else ["--no-sitemap"]
                                rc, out, err, _ = run_pleb(
                                    resolved_bin,
                                    state_dir,
                                    [
                                        "map",
                                        site,
                                        "-n",
                                        "1",
                                        "--max-attempts",
                                        "1",
                                        "--path-filter",
                                        "/manual/",
                                        *sitemap,
                                        "--focus",
                                        case.question,
                                        "--no-daemon",
                                        "--json",
                                    ],
                                    env_extra=env_extra,
                                )
                                tokens += counter.count(out) + counter.count(err)
                                if rc == 0:
                                    urls = list(parse_json_payload(out).get("urls") or [])
                                    if urls:
                                        rc2, out2, err2, _ = run_pleb(
                                            resolved_bin,
                                            state_dir,
                                            ["fetch", urls[0], "--max-bytes", "1600", "--focus", case.question, "--no-daemon", "--json"],
                                            env_extra=env_extra,
                                        )
                                        tokens += counter.count(out2) + counter.count(err2)
                                        if rc2 == 0:
                                            pages.append(parse_json_payload(out2))
                                        else:
                                            err_msg = err2.strip()[:200]
                                else:
                                    err_msg = err.strip()[:200]
                            else:  # crawl
                                rc, out, err, _ = run_pleb(
                                    resolved_bin,
                                    state_dir,
                                    [
                                        "crawl",
                                        site,
                                        "--depth",
                                        "1",
                                        "--max-pages",
                                        "2",
                                        "--max-attempts",
                                        "2",
                                        "--max-output-bytes",
                                        "3000",
                                        "--path-filter",
                                        "/manual/",
                                        "--focus",
                                        case.question,
                                        "--no-daemon",
                                        "--json",
                                    ],
                                    env_extra=env_extra,
                                )
                                tokens += counter.count(out) + counter.count(err)
                                if rc == 0:
                                    pages = list((parse_json_payload(out).get("pages") or [])[1:])
                                else:
                                    err_msg = err.strip()[:200]

                            # Audit search provider ledger & credits.
                            rc_st, out_st, _, _ = run_pleb(
                                resolved_bin, state_dir, ["stats", "--section", "search", "--json"], env_extra=env_extra
                            )
                            stats = parse_json_payload(out_st).get("search", {}) if rc_st == 0 else {}
                        except Exception as exc:  # noqa: BLE001
                            err_msg = str(exc)
                            stats = {}

                    reqs = server.snapshot_requests()
                    provider_reqs = sum(1 for r in reqs if r["path"].startswith("/search?"))
                    origin_reqs = len(reqs) - provider_reqs
                    ledger_reqs = int(stats.get("total_provider_requests", 0))
                    ledger_credits = stats.get("total_credits", 0)
                    ledger_ok = ledger_reqs == provider_reqs
                    supported = bool(pages and _page_supports_discovery(pages[0], case, server))
                    if mode == "search_read_bytes" and not pages and omitted_loopback >= 1 and ledger_ok and err_msg is None:
                        # Shipped CLI enforces public-only SSRF refusal on loopback `--read-bytes`
                        # (use the Rust loopback MCP driver per `bench/task_eval/README.md` for inline reads).
                        status_val = "inapplicable"
                        ok = True
                        reason = None
                    else:
                        ok = supported and ledger_ok and tokens <= TOKEN_BUDGET and err_msg is None
                        status_val = "pass" if ok else "fail"
                        reason = err_msg or (
                            None
                            if ok
                            else (
                                "provider_ledger_mismatch"
                                if not ledger_ok
                                else ("over_budget" if tokens > TOKEN_BUDGET else "target_evidence_not_supported")
                            )
                        )
                    st = discovery_summary.setdefault(mode, {"pass": 0, "total": 0})
                    if status_val != "inapplicable":
                        st["total"] += 1
                        st["pass"] += int(ok)
                    cases_out.append(
                        {
                            "case_id": f"discovery:{case.case_id}:{mode}:rev={int(reverse)}",
                            "status": status_val,
                            "metrics": {
                                "supported": supported,
                                "ledger_ok": ledger_ok,
                                "provider_requests": provider_reqs,
                                "provider_credits": ledger_credits,
                                "origin_requests": origin_reqs,
                                "tokens": tokens,
                                "reverse": reverse,
                                "target_url": target_url,
                                "public_only_ssrf_omitted": omitted_loopback if mode == "search_read_bytes" else 0,
                            },
                            "tier0_vetoes": [],
                            "failure_reason": reason,
                        }
                    )

        # Part (b): Paired-source conflict & edition preservation in both orders.
        for pair in CONFLICT_PAIRS:
            server.clear_routes()
            l_path = f"/{pair.left.slug}"
            r_path = f"/{pair.right.slug}"
            l_body = (
                f"<!doctype html><html><body><main><h1>{escape(pair.left.title)}</h1>"
                f"<p>{escape(pair.left.rule_text)}</p></main></body></html>"
            )
            r_body = (
                f"<!doctype html><html><body><main><h1>{escape(pair.right.title)}</h1>"
                f"<p>{escape(pair.right.rule_text)}</p></main></body></html>"
            )
            server.set(l_path, l_body)
            server.set(r_path, r_body)
            l_url = f"{server.base_url}{l_path}"
            r_url = f"{server.base_url}{r_path}"
            l_sha = sha256_bytes(l_body.encode("utf-8"))
            r_sha = sha256_bytes(r_body.encode("utf-8"))

            for reverse in (False, True):
                ordered = (r_url, l_url) if reverse else (l_url, r_url)
                with isolated_state_dir("e1c") as state_dir:
                    rc, out, err, _ = run_pleb(
                        resolved_bin,
                        state_dir,
                        [
                            "fetch",
                            ordered[0],
                            ordered[1],
                            "--focus",
                            pair.question,
                            "--max-bytes",
                            "2000",
                            "--no-cache",
                            "--no-daemon",
                            "--jsonl",
                        ],
                    )
                tokens = counter.count(out) + counter.count(err)
                items = [json.loads(line) for line in out.splitlines() if line.strip()]
                by_url = {str(it.get("url")): it for it in items}
                reasons: list[str] = []
                if rc != 0:
                    reasons.append(f"fetch_rc={rc}")
                for url, src, sha in ((l_url, pair.left, l_sha), (r_url, pair.right, r_sha)):
                    it = by_url.get(url)
                    if not it:
                        reasons.append(f"missing_source:{src.slug}")
                        continue
                    if it.get("content_outcome") != "complete":
                        reasons.append(f"incomplete:{src.slug}")
                    if it.get("acquired_sha256") != sha:
                        reasons.append(f"sha_mismatch:{src.slug}")
                    txt = normalize_ws(str(it.get("content") or "")).casefold()
                    for tok in (*src.required_tokens, *src.caveat_tokens):
                        if tok.casefold() not in txt:
                            reasons.append(f"{src.slug}:dropped:{tok}")
                if tokens > TOKEN_BUDGET:
                    reasons.append(f"over_budget:{tokens}")
                ok = len(reasons) == 0
                conflict_total += 1
                conflict_passed += int(ok)
                cases_out.append(
                    {
                        "case_id": f"conflict:{pair.pair_id}:rev={int(reverse)}",
                        "status": "pass" if ok else "fail",
                        "metrics": {
                            "kind": pair.kind,
                            "both_preserved": ok,
                            "tokens": tokens,
                            "reverse": reverse,
                        },
                        "tier0_vetoes": [],
                        "failure_reason": "; ".join(reasons) or None,
                    }
                )

    passed = sum(1 for c in cases_out if c["status"] == "pass")
    arm = collect_arm_provenance(
        "e1c-discovery-conflicts",
        resolved_bin,
        tool="pleb",
        custody_class="local_zero_telemetry",
        runtime_config={"token_budget": TOKEN_BUDGET},
    )
    overall_ci = clopper_pearson_ci(passed, len(cases_out))
    conflict_ci = clopper_pearson_ci(conflict_passed, conflict_total)
    return build_envelope(
        suite="e1c_discovery_and_conflicts",
        cohort_id="e1c-loopback-v1",
        cohort_sha256=cohort_sha,
        split="synthetic",
        scorer_version=SCORER_VERSION,
        tokenizer=counter.name,
        budgets={"token_budget": TOKEN_BUDGET},
        arms=[arm],
        cases=cases_out,
        summary={
            "overall_ci": overall_ci,
            "discovery_by_mode": discovery_summary,
            "conflict_preservation_ci": conflict_ci,
        },
        confidence_bounds={"overall_ci": overall_ci, "conflict_preservation_ci": conflict_ci},
        look_number=look_number,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default=None)
    parser.add_argument("--json-out", default=None)
    args = parser.parse_args(argv)
    report = run_e1c(pleb_bin=args.pleb_bin)
    rendered = json.dumps(report, indent=2, ensure_ascii=False)
    if args.json_out:
        Path(args.json_out).write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    has_tier0_fail = any(
        any(v == "fail" for v in (arm.get("summary", {}).get("tier0_checks") or {}).values())
        or any(bool(c.get("tier0_vetoes")) for c in (arm.get("cases") or []))
        for arm in report.get("arms") or []
    )
    return 1 if has_tier0_fail else 0


if __name__ == "__main__":
    raise SystemExit(main())
