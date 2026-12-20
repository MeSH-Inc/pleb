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
import sys
from typing import Any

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

SCORER_VERSION = "e1b-evidence-replay-v1.0"

FIXTURE_DOCS: tuple[dict[str, Any], ...] = (
    {
        "case_id": "en_policy_utf8",
        "url": "https://docs.example/policy/returns",
        "content_type": "text/html",
        "query": "gift cards",
        "expected_needle": "gift cards",
        "body": (
            "<!doctype html><html><body>"
            "<h1>Return Policy</h1><p>Standard orders return within 30 days.</p>"
            "<h2>Exceptions</h2><p>Items marked final sale and gift cards are excluded from refunds.</p>"
            "</body></html>"
        ),
    },
    {
        "case_id": "ja_multibyte_slice",
        "url": "https://docs.example/ja/limits",
        "content_type": "text/html",
        "query": "バッチ",
        "expected_needle": "バッチ",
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
        # Fallback: first half of content on a character boundary.
        mid_char = max(1, len(content) // 2)
        prefix = content[:mid_char].encode("utf-8")
        return 0, len(prefix), sha256_bytes(prefix)
    start = len(content[:idx].encode("utf-8"))
    end = start + len(needle.encode("utf-8"))
    sub = full_bytes[start:end]
    return start, end, sha256_bytes(sub)


def run_e1b(
    *,
    pleb_bin: str | None = None,
    look_number: int = 0,
) -> dict[str, Any]:
    counter = TokenCounter()
    resolved_bin = resolve_pleb_bin(pleb_bin)
    cohort_sha = sha256_text(
        json.dumps([d["case_id"] for d in FIXTURE_DOCS] + [e["case_id"] for e in ELIGIBILITY_CASES])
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

        # 2. Import -> outline -> search -> read --verify-blob -> exact UTF-8 slice replay.
        for doc in FIXTURE_DOCS:
            raw = doc["body"].encode("utf-8")
            expected_sha = sha256_bytes(raw)
            src_path = Path(state_dir) / f"{doc['case_id']}.src"
            src_path.write_bytes(raw)
            reasons: list[str] = []

            rc, out, err, _ = run_pleb(
                resolved_bin,
                state_dir,
                [
                    "evidence",
                    "import",
                    "eval_e1b",
                    str(src_path),
                    "--url",
                    doc["url"],
                    "--content-type",
                    doc["content_type"],
                    "--expect-sha256",
                    expected_sha,
                    "--json",
                ],
            )
            tokens_total += counter.count(out) + counter.count(err)
            if rc != 0:
                cases_out.append(
                    {
                        "case_id": f"replay:{doc['case_id']}",
                        "status": "fail",
                        "metrics": {"integrity_ok": False, "slice_replay_ok": False},
                        "tier0_vetoes": ["V1"],
                        "failure_reason": f"import failed: {err.strip()}",
                    }
                )
                continue
            imp = parse_json_payload(out)
            snap_id = str(imp.get("snapshot_id", ""))
            if imp.get("acquired_sha256") != expected_sha:
                reasons.append("acquired_sha256_mismatch")
            if imp.get("origin_kind") != "local_import":
                reasons.append(f"unexpected_origin_kind:{imp.get('origin_kind')}")
            if imp.get("final_url") != doc["url"]:
                reasons.append("final_url_mismatch")

            # Outline
            rc_o, out_o, err_o, _ = run_pleb(
                resolved_bin, state_dir, ["evidence", "outline", f"eval_e1b/{snap_id}", "--json"]
            )
            tokens_total += counter.count(out_o) + counter.count(err_o)
            outline = parse_json_payload(out_o) if rc_o == 0 else {}
            if rc_o != 0 or not outline.get("units"):
                reasons.append("outline_failed_or_empty")

            # Search
            rc_s, out_s, err_s, _ = run_pleb(
                resolved_bin, state_dir, ["evidence", "search", "eval_e1b", doc["query"], "--json"]
            )
            tokens_total += counter.count(out_s) + counter.count(err_s)
            search_res = parse_json_payload(out_s) if rc_s == 0 else {}
            matches = [m for m in (search_res.get("matches") or []) if m.get("snapshot_id") == snap_id]
            if rc_s != 0 or not matches:
                reasons.append("search_did_not_find_snapshot")
                citation = str((outline.get("units") or [{}])[0].get("citation", ""))
            else:
                citation = str(matches[0]["citation"])

            # Read --verify-blob (full unit)
            rc_r, out_r, err_r, _ = run_pleb(
                resolved_bin, state_dir, ["evidence", "read", citation, "--verify-blob", "--json"]
            )
            tokens_total += counter.count(out_r) + counter.count(err_r)
            read_res = parse_json_payload(out_r) if rc_r == 0 else {}
            integrity = read_res.get("integrity") or {}
            integrity_ok = all(
                bool(integrity.get(k))
                for k in ("record_verified", "projection_verified", "unit_verified", "blob_verified")
            )
            if rc_r != 0 or not integrity_ok:
                reasons.append("verify_blob_integrity_failed")
            prov = read_res.get("provenance") or {}
            if prov.get("acquired_sha256") != expected_sha:
                reasons.append("provenance_sha_mismatch")
            content = str(read_res.get("content") or "")
            if doc["expected_needle"] not in content:
                reasons.append("needle_missing_from_replayed_unit")

            # Exact UTF-8 sub-slice replay (`@start..end`)
            slice_ok = False
            if content:
                s_start, s_end, expected_slice_sha = _verify_utf8_subslice(content, doc["expected_needle"])
                sub_cit = f"{citation}@{s_start}..{s_end}"
                rc_sub, out_sub, err_sub, _ = run_pleb(
                    resolved_bin, state_dir, ["evidence", "read", sub_cit, "--verify-blob", "--json"]
                )
                tokens_total += counter.count(out_sub) + counter.count(err_sub)
                if rc_sub == 0:
                    sub_res = parse_json_payload(out_sub)
                    sub_content = str(sub_res.get("content") or "")
                    sub_sha = sha256_bytes(sub_content.encode("utf-8"))
                    slice_ok = (
                        sub_sha == expected_slice_sha
                        and sub_res.get("slice_sha256") == expected_slice_sha
                        and all(
                            bool((sub_res.get("integrity") or {}).get(k))
                            for k in ("record_verified", "projection_verified", "unit_verified", "blob_verified")
                        )
                    )
                if not slice_ok:
                    reasons.append("utf8_subslice_replay_failed")

            cases_out.append(
                {
                    "case_id": f"replay:{doc['case_id']}",
                    "status": "pass" if not reasons else "fail",
                    "metrics": {
                        "integrity_ok": integrity_ok,
                        "slice_replay_ok": slice_ok,
                        "acquired_sha256_match": imp.get("acquired_sha256") == expected_sha,
                        "source_bytes": len(raw),
                    },
                    "tier0_vetoes": ["V1"] if reasons else [],
                    "failure_reason": "; ".join(reasons) or None,
                }
            )

        # 3. Collection-wide offline verify
        rc_v, out_v, err_v, _ = run_pleb(
            resolved_bin, state_dir, ["evidence", "verify", "eval_e1b", "--json"]
        )
        tokens_total += counter.count(out_v) + counter.count(err_v)
        ver_ok = rc_v == 0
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
        refused_bad = rc_bad != 0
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
            ssrf_refused = rc_loop != 0
            cases_out.append(
                {
                    "case_id": "negative:loopback_capture_refused",
                    "status": "pass" if ssrf_refused else "fail",
                    "metrics": {"rc": rc_loop, "refused": ssrf_refused},
                    "tier0_vetoes": [] if ssrf_refused else ["V1"],
                    "failure_reason": None if ssrf_refused else f"loopback capture unexpectedly succeeded: {err_loop}",
                }
            )

    # 6. Public-capture header eligibility classification tracker.
    elig_pass = 0
    for ec in ELIGIBILITY_CASES:
        got_elig, got_reason = classify_capture_eligibility(ec["headers"])
        ok = got_elig == ec["expected_eligible"] and got_reason == ec["expected_reason"]
        if ok:
            elig_pass += 1
        cases_out.append(
            {
                "case_id": f"eligibility:{ec['case_id']}",
                "status": "pass" if ok else "fail",
                "metrics": {"eligible": got_elig, "reason": got_reason},
                "tier0_vetoes": [] if ok else ["V1"],
                "failure_reason": None if ok else f"got ({got_elig}, {got_reason})",
            }
        )

    passed = sum(1 for c in cases_out if c["status"] == "pass")
    arm = collect_arm_provenance(
        "e1b-evidence-replay",
        resolved_bin,
        tool="pleb",
        custody_class="local_zero_telemetry",
        runtime_config={"mcp_access": "none"},
    )
    overall_ci = clopper_pearson_ci(passed, len(cases_out))
    v1_fail = any("V1" in c["tier0_vetoes"] for c in cases_out)
    return build_envelope(
        suite="e1b_evidence_replay",
        cohort_id="e1b-offline-custody-v1",
        cohort_sha256=cohort_sha,
        split="synthetic",
        scorer_version=SCORER_VERSION,
        tokenizer=counter.name,
        budgets={"verify_blob": True},
        arms=[arm],
        cases=cases_out,
        summary={
            "overall_ci": overall_ci,
            "eligibility_checks_passed": elig_pass,
            "eligibility_checks_total": len(ELIGIBILITY_CASES),
            "total_tokens": tokens_total,
        },
        tier0_checks={"V1": "fail" if v1_fail else "pass"},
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
