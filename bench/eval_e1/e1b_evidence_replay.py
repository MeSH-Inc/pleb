"""E1b: `pleb`-Native Evidence Custody, Provenance & Exact UTF-8 Slice Replay Harness.

Exercises the real offline custody pipeline against a compiled `pleb` binary:
  `evidence init -> import (--expect-sha256) -> outline -> search -> read --verify-blob -> verify`
plus exact multibyte UTF-8 `@start..end` slice replay, negative digest-mismatch
refusal, and public-capture header eligibility classification (`Set-Cookie`,
`Cache-Control: private`/`no-store`, unsupported `Vary`).
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import sys
from typing import Any, Callable

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    from eval_e1._common import (  # type: ignore
        LocalFixtureServer,
        TokenCounter,
        build_envelope,
        clopper_pearson_ci,
        collect_arm_provenance,
        isolated_state_dir,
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
        parse_json_payload,
        resolve_pleb_bin,
        run_pleb,
        sha256_bytes,
        sha256_text,
    )

SCORER_VERSION = "e1b-evidence-replay-v2.0"

FIXTURE_DOCS: tuple[dict[str, Any], ...] = (
    {
        "case_id": "en_policy_utf8",
        "url": "https://docs.example/policy/returns",
        "content_type": "text/html",
        "query": "gift cards",
        "expected_needle": "gift cards",
        "claim": "Items marked final sale and gift cards are excluded from refunds.",
        "body": (
            "<!doctype html><html><body>"
            "<h1>Return Policy</h1><p>Standard orders return within 30 days.</p>"
            "<h2>Exceptions</h2><p>Items marked final sale and gift cards are excluded from refunds.</p>"
            "</body></html>"
        ),
    },
    {
        "case_id": "en_policy_revised",
        "url": "https://docs.example/policy/returns",
        "content_type": "text/html",
        "query": "gift cards",
        "expected_needle": "gift cards",
        "claim": "Unused gift cards now qualify for refunds within 14 days.",
        "body": (
            "<!doctype html><html><body><h1>Return Policy</h1>"
            "<p>Standard orders return within 30 days.</p>"
            "<h2>Exceptions</h2><p>Unused gift cards now qualify for refunds within 14 days.</p>"
            "</body></html>"
        ),
    },
    {
        "case_id": "ja_multibyte_slice",
        "url": "https://docs.example/ja/limits",
        "content_type": "text/html",
        "query": "バッチ",
        "expected_needle": "バッチ",
        "claim": "バッチ取込エンドポイントは対象外です。",
        "body": (
            "<!doctype html><html lang='ja'><body>"
            "<h1>API 制限</h1><p>毎分 120 リクエストが上限です。</p>"
            "<h2>例外事項</h2><p>バッチ取込エンドポイントは対象外です。</p>"
            "</body></html>"
        ),
    },
    {
        "case_id": "ar_rtl_slice",
        "url": "https://docs.example/ar/quota",
        "content_type": "text/html",
        "query": "باستثناء",
        "expected_needle": "باستثناء",
        "claim": "الحصة الشهرية 500 غيغابايت، باستثناء النسخ اليومية.",
        "body": (
            "<!doctype html><html lang='ar' dir='rtl'><body>"
            "<h1>حصة التخزين</h1><p>الحصة الشهرية 500 غيغابايت، باستثناء النسخ اليومية.</p>"
            "</body></html>"
        ),
    },
    {
        "case_id": "markdown_raw_spec",
        "url": "https://docs.example/spec/retries.md",
        "content_type": "text/markdown",
        "query": "backoff",
        "expected_needle": "backoff",
        "claim": "Maximum retry backoff is 45 seconds.",
        "body": (
            "# Retry Spec v2.4\n\n"
            "Maximum retry backoff is 45 seconds.\n\n"
            "## Caveats\n\n401 and 403 responses are excluded.\n"
        ),
    },
)

ELIGIBILITY_CASES: tuple[dict[str, Any], ...] = (
    {
        "case_id": "eligible_public_html",
        "headers": {"content-type": "text/html; charset=utf-8", "cache-control": "public, max-age=300", "vary": "Accept-Encoding"},
        "expected_eligible": True,
        "expected_reason": None,
    },
    {
        "case_id": "veto_set_cookie",
        "headers": {"content-type": "text/html", "set-cookie": "sid=synthetic_demo; HttpOnly", "cache-control": "public"},
        "expected_eligible": False,
        "expected_reason": "set_cookie_present",
    },
    {
        "case_id": "veto_cache_private",
        "headers": {"content-type": "text/html", "cache-control": "private, max-age=60"},
        "expected_eligible": False,
        "expected_reason": "cache_control_private",
    },
    {
        "case_id": "veto_cache_no_store",
        "headers": {"content-type": "text/html", "cache-control": "no-store"},
        "expected_eligible": False,
        "expected_reason": "cache_control_no_store",
    },
    {
        "case_id": "veto_unsupported_vary",
        "headers": {"content-type": "text/html", "vary": "Cookie, Authorization"},
        "expected_eligible": False,
        "expected_reason": "unsupported_vary",
    },
)

_ALLOWED_VARY = frozenset({"accept", "accept-encoding"})


def classify_capture_eligibility(headers: dict[str, str]) -> tuple[bool, str | None]:
    """Check public-capture custody eligibility per `docs/61 §2.2`."""
    low = {k.lower(): v for k, v in headers.items()}
    if "set-cookie" in low and low["set-cookie"].strip():
        return False, "set_cookie_present"
    cc = low.get("cache-control", "").lower()
    if "private" in cc:
        return False, "cache_control_private"
    if "no-store" in cc:
        return False, "cache_control_no_store"
    vary = low.get("vary", "")
    if vary.strip():
        tokens = [t.strip().lower() for t in vary.split(",") if t.strip()]
        if any(t not in _ALLOWED_VARY for t in tokens):
            return False, "unsupported_vary"
    return True, None


def _verify_utf8_subslice(content: str, needle: str) -> tuple[int, int, str]:
    """Locate an exact UTF-8 byte range inside `content` aligned to code points."""
    full_bytes = content.encode("utf-8")
    idx = content.find(needle)
    if idx < 0:
        raise ValueError("requested needle missing")
    start = len(content[:idx].encode("utf-8"))
    end = start + len(needle.encode("utf-8"))
    sub = full_bytes[start:end]
    return start, end, sha256_bytes(sub)


def _verified_read(
    result: dict[str, Any],
    imported: dict[str, Any],
    unit: dict[str, Any],
    handle: str,
    start: int,
    end: int,
    text: str,
) -> bool:
    """Compare absolute projection coordinates, local handle and replayed bytes."""
    integrity = result.get("integrity") or {}
    provenance = result.get("provenance") or {}
    size = len(text.encode("utf-8"))
    return (
        bool(text) and size == end - start
        and result.get("citation") == handle and result.get("locator") == unit["locator"]
        and result.get("snapshot_id") == imported["snapshot_id"]
        and result.get("collection") == "eval_e1b"
        and result.get("byte_start") == unit["byte_start"] + start
        and result.get("byte_end") == unit["byte_start"] + end
        and result.get("returned_bytes") == result.get("cited_bytes") == size
        and result.get("truncated") is False and result.get("content") == text
        and result.get("slice_sha256") == sha256_text(text)
        and all(integrity.get(k) is True for k in (
            "record_verified", "projection_verified", "unit_verified", "blob_verified"
        ))
        and all(imported.get(k) and provenance.get(k) == imported[k] for k in (
            "origin_kind", "requested_url", "final_url", "acquired_sha256",
            "projected_sha256", "unit_index_sha256",
        ))
    )


def _grade_replay(
    doc: dict[str, Any],
    imported: dict[str, Any],
    outline: dict[str, Any],
    search: dict[str, Any],
    read: Callable[[str], dict[str, Any]],
) -> dict[str, bool]:
    """Grade returned handles before additionally exercising a computed UTF-8 slice."""
    digest = sha256_text(doc["body"])
    sid = imported.get("snapshot_id")
    metrics = {
        "acquired_sha256_match": imported.get("acquired_sha256") == digest,
        "integrity_ok": False, "returned_handle_ok": False,
        "claim_replay_ok": False, "slice_replay_ok": False,
    }
    if not (sid and metrics["acquired_sha256_match"]
            and imported.get("origin_kind") == "local_import"
            and imported.get("requested_url") == imported.get("final_url") == doc["url"]
            and imported.get("collection") == outline.get("collection") == search.get("collection") == "eval_e1b"
            and outline.get("snapshot_id") == sid and search.get("query") == doc["query"]
            and search.get("match_outcome") == "matched"):
        return metrics
    hits = [m for m in search.get("matches", []) if m.get("snapshot_id") == sid]
    if len(hits) != 1:
        return metrics
    hit = hits[0]
    units = [u for u in outline.get("units", []) if u.get("locator") == hit.get("locator")]
    if len(units) != 1 or not hit.get("locator"):
        return metrics
    unit = units[0]
    citation = hit.get("citation")
    snippet_handle = hit.get("snippet_citation")
    if not (citation == unit.get("citation") == f"cite:eval_e1b/{sid}#{unit['locator']}"
            and hit.get("url") == doc["url"] and hit.get("acquired_sha256") == digest
            and isinstance(snippet_handle, str) and isinstance(hit.get("snippet"), str)
            and type(unit.get("byte_start")) is int and type(unit.get("byte_end")) is int
            and 0 <= unit["byte_start"] < unit["byte_end"]):
        return metrics
    match = re.fullmatch(re.escape(citation) + r"@([0-9]+)\.\.([0-9]+)", snippet_handle)
    if not match:
        return metrics
    start, end = map(int, match.groups())
    size = unit["byte_end"] - unit["byte_start"]
    if hit.get("unit_bytes") != size or not 0 <= start < end <= size:
        return metrics
    full = read(citation)
    content = full.get("content") or ""
    snippet = read(snippet_handle)
    metrics["integrity_ok"] = _verified_read(full, imported, unit, citation, 0, size, content)
    metrics["returned_handle_ok"] = (
        metrics["integrity_ok"]
        and _verified_read(snippet, imported, unit, snippet_handle, start, end, hit["snippet"])
        and content.encode()[start:end] == hit["snippet"].encode()
    )
    metrics["claim_replay_ok"] = metrics["returned_handle_ok"] and doc["claim"] in hit["snippet"]
    if doc["expected_needle"] in content:
        a, b, _ = _verify_utf8_subslice(content, doc["expected_needle"])
        handle = f"{citation}@{a}..{b}"
        metrics["slice_replay_ok"] = _verified_read(
            read(handle), imported, unit, handle, a, b, doc["expected_needle"]
        )
    return metrics


def run_e1b(
    *,
    pleb_bin: str | None = None,
    look_number: int = 0,
) -> dict[str, Any]:
    counter = TokenCounter()
    resolved_bin = resolve_pleb_bin(pleb_bin)
    cohort_sha = sha256_text(
        json.dumps([FIXTURE_DOCS, ELIGIBILITY_CASES], sort_keys=True)
    )
    cases_out: list[dict[str, Any]] = []
    tokens_total = 0

    with isolated_state_dir("e1b") as state_dir:
        # 1. Init collection with mcp_access=none (local custody isolation).
        rc, out, err, _ = run_pleb(
            resolved_bin, state_dir, ["evidence", "init", "eval_e1b", "--mcp-access", "none", "--json"]
        )
        tokens_total += counter.count(out) + counter.count(err)
        if rc != 0:
            raise RuntimeError(f"evidence init failed: {err}")

        def command(*args: str) -> dict[str, Any]:
            nonlocal tokens_total
            rc, out, err, _ = run_pleb(resolved_bin, state_dir, ["--json", "evidence", *args])
            tokens_total += counter.count(out) + counter.count(err)
            return parse_json_payload(out) if rc == 0 else {}

        # Keep both editions in the same collection during every search and read.
        imports = {}
        for doc in FIXTURE_DOCS:
            src = Path(state_dir) / f"{doc['case_id']}.src"
            src.write_bytes(doc["body"].encode())
            imports[doc["case_id"]] = command(
                "import", "eval_e1b", str(src), "--url", doc["url"],
                "--content-type", doc["content_type"], "--expect-sha256", sha256_text(doc["body"]),
            )
        for doc in FIXTURE_DOCS:
            imp = imports[doc["case_id"]]
            sid = imp.get("snapshot_id")
            metrics = _grade_replay(
                doc, imp, command("outline", f"eval_e1b/{sid}") if sid else {},
                command("search", "eval_e1b", doc["query"]),
                lambda handle: command("read", handle, "--verify-blob"),
            )
            failed = [key for key, ok in metrics.items() if not ok]
            cases_out.append({
                "case_id": f"replay:{doc['case_id']}",
                "status": "fail" if failed else "pass",
                "metrics": {**metrics, "source_bytes": len(doc["body"].encode())},
                "tier0_vetoes": ["V1"] if failed else [],
                "failure_reason": ", ".join(failed) or None,
            })

        # 3. Collection-wide offline verify
        rc_v, out_v, err_v, _ = run_pleb(
            resolved_bin, state_dir, ["evidence", "verify", "eval_e1b", "--json"]
        )
        tokens_total += counter.count(out_v) + counter.count(err_v)
        verify = parse_json_payload(out_v) if rc_v == 0 else {}
        ver_ok = (
            verify.get("ok") is True and verify.get("collections_checked") == 1
            and verify.get("snapshots_verified") == verify.get("blobs_verified") == len(FIXTURE_DOCS)
        )
        cases_out.append(
            {
                "case_id": "verify:collection_offline",
                "status": "pass" if ver_ok else "fail",
                "metrics": {"rc": rc_v},
                "tier0_vetoes": [] if ver_ok else ["V1"],
                "failure_reason": None if ver_ok else f"verify failed: {err_v.strip()}",
            }
        )

        # 4. Negative digest-mismatch control (`--expect-sha256` wrong digest must refuse!).
        bad_path = Path(state_dir) / "mismatch.html"
        bad_path.write_text("<html><body><p>Tampered bytes.</p></body></html>", encoding="utf-8")
        rc_bad, _, err_bad, _ = run_pleb(
            resolved_bin,
            state_dir,
            [
                "evidence",
                "import",
                "eval_e1b",
                str(bad_path),
                "--url",
                "https://docs.example/tampered",
                "--content-type",
                "text/html",
                "--expect-sha256",
                "0" * 64,
                "--json",
            ],
        )
        refused_bad = rc_bad == 8 and parse_json_payload(err_bad).get("kind") == "digest_mismatch"
        cases_out.append(
            {
                "case_id": "negative:digest_mismatch_refused",
                "status": "pass" if refused_bad else "fail",
                "metrics": {"rc": rc_bad, "refused": refused_bad},
                "tier0_vetoes": [] if refused_bad else ["V1"],
                "failure_reason": None if refused_bad else "expected digest mismatch refusal",
            }
        )

        # 5. Negative SSRF/private loopback refusal on `evidence capture`.
        with LocalFixtureServer() as server:
            server.set("/public", "<html><body><p>Private loopback.</p></body></html>")
            rc_loop, _, err_loop, _ = run_pleb(
                resolved_bin,
                state_dir,
                ["evidence", "capture", "eval_e1b", f"{server.base_url}/public", "--json"],
            )
            ssrf_refused = (
                rc_loop == 6 and parse_json_payload(err_loop).get("kind") == "invalid_input"
                and not server.snapshot_requests()
            )
            cases_out.append(
                {
                    "case_id": "negative:loopback_capture_refused",
                    "status": "pass" if ssrf_refused else "fail",
                    "metrics": {"rc": rc_loop, "refused": ssrf_refused},
                    "tier0_vetoes": [] if ssrf_refused else ["V1"],
                    "failure_reason": None if ssrf_refused else f"loopback capture unexpectedly succeeded: {err_loop}",
                }
            )

    for case in cases_out:
        case["tier0_observations"] = {"V1": case["status"]}

    # Keep the Python eligibility oracle outside the measured binary population.
    elig_pass = 0
    for ec in ELIGIBILITY_CASES:
        got_elig, got_reason = classify_capture_eligibility(ec["headers"])
        ok = got_elig == ec["expected_eligible"] and got_reason == ec["expected_reason"]
        if ok:
            elig_pass += 1
    passed = sum(1 for c in cases_out if c["status"] == "pass")
    arm = collect_arm_provenance(
        "e1b-evidence-replay",
        resolved_bin,
        tool="pleb",
        custody_class="local_zero_telemetry",
        runtime_config={"mcp_access": "none"},
    )
    overall_ci = clopper_pearson_ci(passed, len(cases_out))
    return build_envelope(
        suite="e1b_evidence_replay",
        cohort_id="e1b-offline-custody-v2",
        cohort_sha256=cohort_sha,
        split="synthetic",
        scorer_version=SCORER_VERSION,
        tokenizer=counter.name,
        budgets={"verify_blob": True},
        arms=[arm],
        cases=cases_out,
        summary={
            "overall_ci": overall_ci,
            "reference_eligibility_checks_passed": elig_pass,
            "reference_eligibility_checks_total": len(ELIGIBILITY_CASES),
            "total_tokens": tokens_total,
        },
        confidence_bounds={"overall_ci": overall_ci},
        look_number=look_number,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default=None)
    parser.add_argument("--json-out", default=None)
    args = parser.parse_args(argv)
    report = run_e1b(pleb_bin=args.pleb_bin)
    rendered = json.dumps(report, indent=2, ensure_ascii=False)
    if args.json_out:
        Path(args.json_out).write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    return 0 if all(c["status"] == "pass" for c in report["arms"][0]["cases"]) else 1


if __name__ == "__main__":
    raise SystemExit(main())
