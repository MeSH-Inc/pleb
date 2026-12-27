"""E7b: Cross-Version `pleb evidence diff --reextract` Upgrade-Churn Scorer & 30-Day Capture Clock.

Implements `docs/61 §5 E7`:
- Runs `pleb evidence diff --reextract` on pinned snapshots, paired with
  mandatory real-edit sensitivity controls so empty diffs / empty projections FAIL!
- Initializes a durable 30-day live-capture manifest/clock respecting Wave 0
  custody rules (rejecting ephemeral `/tmp`/`TMPDIR`, raw forbidden headers,
  unsupported `Vary`, and real presigned URL query tokens).
- Adjudicates raw-body DOM diffs between Day 0 and Day N (treating
  `Last-Modified` / sitemap `lastmod` strictly as weak cues).
"""
from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from typing import Any
import urllib.parse

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import eval_contract as ec

SCORER_VERSION = "e7-diff-stability-v2.0"

_ALLOWED_VARY = frozenset({"accept", "accept-encoding"})
_PRESIGNED_KEYS = frozenset(
    {"x-amz-signature", "x-amz-security-token", "x-amz-credential", "googleaccessid", "signature", "sig", "sv", "se"}
)
_SYNTHETIC_PREFIXES = ("SYNTHETIC", "FAKE", "TEST_", "EXAMPLE", "MOCK", "REDACTED")
_EPHEMERAL_PREFIXES = ("/tmp", "/private/tmp", "/var/folders", "/private/var/folders")


def _utc_now_dt() -> datetime:
    return datetime.now(timezone.utc)


def _fmt_utc(dt: datetime) -> str:
    return dt.strftime("%Y-%m-%dT%H:%M:%SZ")


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _resolve_bin(explicit: str | None) -> str:
    if explicit:
        found = shutil.which(explicit) or (str(Path(explicit).resolve()) if Path(explicit).exists() else None)
        if not found:
            raise FileNotFoundError(f"pleb binary not found: {explicit}")
        return found
    found = shutil.which("pleb")
    if not found:
        raise FileNotFoundError("pleb binary not found on PATH; pass --pleb-bin")
    return found


def _is_ephemeral_storage(path: str | Path) -> bool:
    raw = str(path)
    resolved = str(Path(path).resolve(strict=False))
    tmpdir = os.environ.get("TMPDIR", "")
    for cand in (raw, resolved):
        if any(cand == p or cand.startswith(p + "/") for p in _EPHEMERAL_PREFIXES):
            return True
        if tmpdir and (cand == tmpdir.rstrip("/") or cand.startswith(tmpdir.rstrip("/") + "/")):
            return True
    return False


def validate_capture_entry_custody(entry: dict[str, Any]) -> None:
    """Enforce Wave 0 custody rules on a live-capture manifest entry."""
    url = str(entry.get("url") or "")
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise ValueError(f"invalid capture URL: {url!r}")
    for key, vals in urllib.parse.parse_qs(parsed.query, keep_blank_values=True).items():
        if key.lower() in _PRESIGNED_KEYS:
            for v in vals:
                if not any(v.upper().startswith(p) for p in _SYNTHETIC_PREFIXES):
                    raise ValueError(f"non-synthetic presigned query parameter {key!r} forbidden in manifest")
    hdrs = {str(k).lower(): str(v) for k, v in (entry.get("response_headers") or {}).items()}
    for forbidden in ("set-cookie", "cookie", "authorization"):
        if forbidden in hdrs:
            raise ValueError(f"forbidden raw header {forbidden!r} in capture manifest")
    cc = hdrs.get("cache-control", "").lower()
    if "private" in cc or "no-store" in cc:
        raise ValueError(f"ineligible Cache-Control header in capture manifest: {cc!r}")
    vary = hdrs.get("vary", "")
    if vary.strip():
        tokens = [t.strip().lower() for t in vary.split(",") if t.strip()]
        if any(t not in _ALLOWED_VARY for t in tokens):
            raise ValueError(f"unsupported Vary token in capture manifest: {vary!r}")


def init_capture_manifest(
    *,
    cohort_id: str,
    storage_root: str | Path,
    entries: list[dict[str, Any]],
    start_utc: datetime | None = None,
    is_durable: bool = True,
) -> dict[str, Any]:
    """Initialize a 30-day live-capture manifest/clock respecting Wave 0 custody rules."""
    if is_durable and _is_ephemeral_storage(storage_root):
        raise ValueError(
            f"ephemeral storage path {storage_root!r} forbidden for durable 30-day cohort; "
            "use /Volumes/rabbitx10/build/pleb-eval/ or non-temp durable storage"
        )
    if not entries:
        raise ValueError("capture manifest requires at least one entry")
    for e in entries:
        validate_capture_entry_custody(e)
    t0 = start_utc or _utc_now_dt()
    cohort_sha = hashlib.sha256(
        json.dumps([{"url": e["url"], "id": e["case_id"]} for e in entries], sort_keys=True).encode("utf-8")
    ).hexdigest()
    return {
        "schema_version": ec.SCHEMA_VERSION,
        "manifest_kind": "e7_30day_live_capture_clock",
        "cohort_id": cohort_id,
        "cohort_sha256": cohort_sha,
        "storage_root": str(storage_root),
        "is_durable_cohort": is_durable,
        "started_at_utc": _fmt_utc(t0),
        "checkpoints": [
            {"day": d, "due_utc": _fmt_utc(t0 + timedelta(days=d)), "completed": False}
            for d in (0, 7, 14, 30)
        ],
        "entries": [
            {
                "case_id": e["case_id"],
                "url": e["url"],
                "family_id": e.get("family_id", e["case_id"]),
                "robots_allowed": bool(e.get("robots_allowed", True)),
            }
            for e in entries
        ],
    }


def evaluate_diff_result(
    *,
    diff_payload: dict[str, Any],
    expect_changed: bool,
    left_projected_bytes: int,
    right_projected_bytes: int,
    left_citation: str = "",
    right_citation: str = "",
) -> tuple[bool, str | None]:
    """Validate `pleb evidence diff --reextract` output, rejecting empty diffs on real edits."""
    if not all(type(n) is int and n > 0 for n in (left_projected_bytes, right_projected_bytes)):
        return False, "empty_projection_detected"
    if diff_payload.get("comparison_mode") != "reextracted":
        return False, "unexpected_comparison_mode"
    if diff_payload.get("skipped") or diff_payload.get("incomplete"):
        return False, "skipped_or_incomplete_diff_state"
    changed = diff_payload.get("changed_units")
    added = diff_payload.get("added_units")
    removed = diff_payload.get("removed_units")
    has_hunks = bool(changed or added or removed)
    if expect_changed and not has_hunks:
        return False, "empty_diff_on_real_edit_sensitivity_control"
    if not expect_changed and has_hunks:
        return False, "false_churn_on_unchanged_body"
    if (diff_payload.get("truncated") is not False or not isinstance(changed, list)
            or added != [] or removed != [] or diff_payload.get("ambiguous_units") != []):
        return False, "missing_or_incomplete_diff_observation"
    if (not left_citation or not right_citation
            or diff_payload.get("left_citation") != left_citation
            or diff_payload.get("right_citation") != right_citation
            or diff_payload.get("source_bytes_changed") is not (left_citation != right_citation)):
        return False, "wrong_source_pair"
    if (diff_payload.get("projected_text_changed") is not expect_changed
            or diff_payload.get("passage_changed") is not expect_changed
            or type(diff_payload.get("unchanged_unit_count")) is not int
            or diff_payload["unchanged_unit_count"] != int(not expect_changed)):
        return False, "inconsistent_projection_change"
    if not expect_changed:
        return True, None
    if len(changed) != 1 or not isinstance(changed[0], dict):
        return False, "unexpected_change_inventory"
    hunk = changed[0]
    for side, ref in (("left", left_citation), ("right", right_citation)):
        unit = hunk.get(side)
        if (not isinstance(unit, dict) or unit.get("citation") != ref.removesuffix("#doc") + "#sec:0"
                or unit.get("heading") != "Service Limits" or unit.get("locator") != "sec:0"):
            return False, "wrong_change_unit"
    text = hunk.get("line_diff")
    if (not isinstance(text, str) or hunk.get("line_diff_truncated") is not False
            or hunk.get("line_diff_window_bytes") != len(text.encode())
            or hunk.get("line_diff_total_bytes") != len(text.encode())):
        return False, "missing_or_truncated_line_diff"
    lines = [s for s in text.splitlines() if s.startswith(("+", "-"))]
    if lines != [
        "-Maximum payload size is 4 MiB. Exceptions: streaming uploads are exempt.",
        "+Maximum payload size is 8 MiB. Exceptions: streaming uploads are exempt.",
    ]:
        return False, "wrong_edit_or_dropped_exception"
    return True, None


def adjudicate_live_diff(
    day0_body: str,
    dayn_body: str,
    *,
    last_modified_changed: bool = False,
    sitemap_lastmod_changed: bool = False,
) -> dict[str, Any]:
    """Adjudicate 30-day drift via raw-body text diff (headers are weak cues only)."""
    strip_re = re.compile(r"<(?:script|style)[^>]*>.*?</(?:script|style)>|<[^>]+>", re.IGNORECASE | re.DOTALL)
    norm_0 = re.sub(r"\s+", " ", strip_re.sub(" ", day0_body)).strip()
    norm_n = re.sub(r"\s+", " ", strip_re.sub(" ", dayn_body)).strip()
    body_changed = norm_0 != norm_n
    return {
        "body_changed": body_changed,
        "header_weak_cue_changed": bool(last_modified_changed or sitemap_lastmod_changed),
        "silent_content_drift": body_changed and not (last_modified_changed or sitemap_lastmod_changed),
        "header_only_churn": (not body_changed) and (last_modified_changed or sitemap_lastmod_changed),
    }


def _run_cmd(binary: str, state_dir: str, args: list[str]) -> tuple[int, dict[str, Any], str]:
    proc = subprocess.run(
        [binary, "--state-dir", state_dir, *args],
        capture_output=True,
        text=True,
        env=ec.pleb_env(Path(state_dir)),
        timeout=25,
    )
    data: dict[str, Any] = {}
    if proc.stdout.strip():
        try:
            obj = json.loads(proc.stdout)
            if isinstance(obj, dict):
                data = obj
        except json.JSONDecodeError:
            pass
    return proc.returncode, data, proc.stderr.strip()


def reextract_inputs() -> tuple[str, str, str]:
    base_html = (
        "<!doctype html><html><body><header><nav>Menu v1 | Search</nav></header>"
        "<main><h1>Service Limits</h1><p>Maximum payload size is 4 MiB. "
        "Exceptions: streaming uploads are exempt.</p></main>"
        "<footer><p>Copyright 2026</p></footer></body></html>"
    )
    chrome_churn_html = (
        "<!doctype html><html><body><header><nav>Menu v2 | Home | Search | Promo</nav>"
        "<div class='banner'>New dashboard theme!</div></header>"
        "<main><h1>Service Limits</h1><p>Maximum payload size is 4 MiB. "
        "Exceptions: streaming uploads are exempt.</p></main>"
        "<aside role='complementary'><p>Sidebar promo</p></aside>"
        "<footer><p>Copyright 2026 Example Corp | Privacy</p></footer></body></html>"
    )
    real_edit_html = (
        "<!doctype html><html><body><header><nav>Menu v1 | Search</nav></header>"
        "<main><h1>Service Limits</h1><p>Maximum payload size is 8 MiB. "
        "Exceptions: streaming uploads are exempt.</p></main>"
        "<footer><p>Copyright 2026</p></footer></body></html>"
    )
    return base_html, chrome_churn_html, real_edit_html


def run_diff_stability(
    *,
    pleb_bin: str | None = None,
    baseline_bin: str | None = None,
) -> dict[str, Any]:
    resolved = _resolve_bin(pleb_bin)
    base_resolved = _resolve_bin(baseline_bin) if baseline_bin else resolved

    base_html, chrome_churn_html, real_edit_html = reextract_inputs()
    cohort_sha = _sha256_bytes((base_html + chrome_churn_html + real_edit_html).encode("utf-8"))
    cases: list[dict[str, Any]] = []

    with ec.isolated_state_dir() as state:
        state_dir = str(state)
        code, _, _ = _run_cmd(resolved, state_dir, ["evidence", "init", "e7diff", "--mcp-access", "none", "--json"])
        if code != 0:
            raise ec.ContractError("diff collection initialization failed")
        imports = {}
        for suffix, content, binary in (("", base_html, base_resolved), ("-churn", chrome_churn_html, resolved),
                                        ("-edit", real_edit_html, resolved)):
            url = f"https://docs.example/limits{suffix}"
            path = state / f"limits{suffix}.html"
            path.write_bytes(content.encode())
            code, record, _ = _run_cmd(binary, state_dir, [
                "evidence", "import", "e7diff", str(path), "--url", url, "--content-type", "text/html", "--json",
            ])
            snapshot = record.get("snapshot_id")
            if (code or not isinstance(snapshot, str) or not snapshot
                    or record.get("citation") != f"cite:e7diff/{snapshot}#doc"
                    or record.get("final_url") != url or record.get("content_outcome") != "complete"
                    or record.get("acquired_sha256") != _sha256_bytes(content.encode())):
                raise ec.ContractError("source import or identity check failed")
            imports[suffix] = record
        if len({v["citation"] for v in imports.values()}) != len(imports):
            raise ec.ContractError("distinct sources collapsed into one snapshot")

        left = imports[""]
        for suffix, label, stratum in (("", "identical_zero_churn", "stability"),
                                       ("-churn", "chrome_churn_zero_diff", "chrome_churn"),
                                       ("-edit", "real_edit_sensitivity", "sensitivity")):
            right = imports[suffix]
            code, diff, _ = _run_cmd(resolved, state_dir, [
                "evidence", "diff", "e7diff/" + left["snapshot_id"], "e7diff/" + right["snapshot_id"],
                "--reextract", "--json",
            ])
            ok, reason = evaluate_diff_result(
                diff_payload=diff, expect_changed=suffix == "-edit",
                left_projected_bytes=left.get("projected_bytes"), right_projected_bytes=right.get("projected_bytes"),
                left_citation=left["citation"], right_citation=right["citation"],
            ) if code == 0 else (False, f"diff_rc={code}")
            cases.append(ec.make_case(
                f"reextract_{label}", "pass" if ok else "fail", stratum=stratum, failure_reason=reason,
                metrics={
                    "changed_units": len(diff["changed_units"]) if isinstance(diff.get("changed_units"), list) else None,
                    "extractor_version_changed": diff.get("extractor_version_changed"),
                    "comparison_mode": diff.get("comparison_mode"),
                },
            ))

    provenance = ec.collect_binary_provenance(resolved, repo_dir=Path(__file__).parents[2])
    arm = ec.make_arm(
        arm_id="e7_diff_stability", **provenance,
        runtime_config={"baseline_sha256": ec.sha256_file(base_resolved)},
        custody_class="local_zero_telemetry", cases=cases,
        summary_metrics={
            "real_edit_sensitivity_passed": cases[2]["status"] == "pass",
            "false_churn_count": (sum(c["metrics"]["changed_units"] for c in cases[:2])
                                  if all(c["metrics"]["changed_units"] is not None for c in cases[:2]) else None),
        },
    )
    return ec.make_envelope(
        suite="e7_diff_stability",
        cohort_id="e7-diff-reextract-v1",
        cohort_sha256=cohort_sha,
        split="synthetic",
        scorer_version=SCORER_VERSION,
        tokenizer="none",
        arms=[arm],
        budgets={"reextract": True},
        expected_case_ids=[c["case_id"] for c in cases],
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default=None)
    parser.add_argument("--baseline-bin", default=None)
    parser.add_argument("--json-out", default=None)
    parser.add_argument("--init-manifest", default=None, help="Write a 30-day capture manifest template")
    parser.add_argument("--storage-root", default="/Volumes/rabbitx10/build/pleb-eval/e7-live")
    args = parser.parse_args(argv)

    if args.init_manifest:
        manifest = init_capture_manifest(
            cohort_id="e7-30day-clock",
            storage_root=args.storage_root,
            entries=[
                {"case_id": "sample_docs", "url": "https://example.org/docs", "robots_allowed": True},
            ],
        )
        Path(args.init_manifest).write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        return 0

    report = run_diff_stability(pleb_bin=args.pleb_bin, baseline_bin=args.baseline_bin)
    rendered = json.dumps(report, indent=2, ensure_ascii=False)
    if args.json_out:
        Path(args.json_out).write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    return 0 if all(c["status"] == "pass" for c in report["arms"][0]["cases"]) else 1


if __name__ == "__main__":
    raise SystemExit(main())
