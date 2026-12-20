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
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
import hashlib
import itertools
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from typing import Any, Iterator
import urllib.parse

SCHEMA_VERSION = "pleb-eval-v1"
SCORER_VERSION = "e7-diff-stability-v1.0"
_SEQ = itertools.count(1)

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


@contextmanager
def _isolated_state_dir(prefix: str = "e7") -> Iterator[str]:
    path = Path("/tmp") / f"pleb-t-{prefix}-{os.getpid()}-{next(_SEQ)}-{os.urandom(3).hex()}"
    path.mkdir(mode=0o700, parents=False, exist_ok=False)
    os.chmod(path, 0o700)
    try:
        yield str(path)
    finally:
        shutil.rmtree(path, ignore_errors=True)


def _pleb_env() -> dict[str, str]:
    env = dict(os.environ)
    for k in ("PLEB_HOME", "PLEB_PROXY", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "PLEB_CDP_URL"):
        env.pop(k, None)
    env["PLEB_NO_HOME_CEF"] = "1"
    env["NO_COLOR"] = "1"
    return env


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
        "schema_version": SCHEMA_VERSION,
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
) -> tuple[bool, str | None]:
    """Validate `pleb evidence diff --reextract` output, rejecting empty diffs on real edits."""
    if left_projected_bytes <= 0 or right_projected_bytes <= 0:
        return False, "empty_projection_detected"
    if diff_payload.get("comparison_mode") != "reextracted":
        return False, f"unexpected_comparison_mode:{diff_payload.get('comparison_mode')}"
    if diff_payload.get("skipped") or diff_payload.get("incomplete"):
        return False, "skipped_or_incomplete_diff_state"
    changed = list(diff_payload.get("changed_units") or [])
    added = list(diff_payload.get("added_units") or [])
    removed = list(diff_payload.get("removed_units") or [])
    has_hunks = bool(changed or added or removed)
    if expect_changed and not has_hunks:
        return False, "empty_diff_on_real_edit_sensitivity_control"
    if not expect_changed and has_hunks:
        return False, f"false_churn_on_unchanged_body:changed={len(changed)},added={len(added)},removed={len(removed)}"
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
        env=_pleb_env(),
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


def _try_import_eval_contract() -> Any | None:
    bench_dir = str(Path(__file__).resolve().parents[1])
    if bench_dir not in sys.path:
        sys.path.insert(0, bench_dir)
    try:
        import eval_contract  # type: ignore

        return eval_contract
    except Exception:
        return None


def run_diff_stability(
    *,
    pleb_bin: str | None = None,
    baseline_bin: str | None = None,
) -> dict[str, Any]:
    resolved = _resolve_bin(pleb_bin)
    bin_sha = _sha256_bytes(Path(resolved).read_bytes())
    base_resolved = _resolve_bin(baseline_bin) if baseline_bin else resolved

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
    cohort_sha = _sha256_bytes((base_html + chrome_churn_html + real_edit_html).encode("utf-8"))
    cases: list[dict[str, Any]] = []

    with _isolated_state_dir("e7d") as state_dir:
        _run_cmd(resolved, state_dir, ["evidence", "init", "e7diff", "--mcp-access", "none", "--json"])
        p_base = Path(state_dir) / "base.html"
        p_churn = Path(state_dir) / "churn.html"
        p_edit = Path(state_dir) / "edit.html"
        p_base.write_text(base_html, encoding="utf-8")
        p_churn.write_text(chrome_churn_html, encoding="utf-8")
        p_edit.write_text(real_edit_html, encoding="utf-8")

        _, imp_base, _ = _run_cmd(
            base_resolved,
            state_dir,
            ["evidence", "import", "e7diff", str(p_base), "--url", "https://docs.example/limits", "--content-type", "text/html", "--json"],
        )
        _, imp_churn, _ = _run_cmd(
            resolved,
            state_dir,
            ["evidence", "import", "e7diff", str(p_churn), "--url", "https://docs.example/limits-churn", "--content-type", "text/html", "--json"],
        )
        _, imp_edit, _ = _run_cmd(
            resolved,
            state_dir,
            ["evidence", "import", "e7diff", str(p_edit), "--url", "https://docs.example/limits-edit", "--content-type", "text/html", "--json"],
        )

        # 1. Identical snapshot reextract self-consistency (zero false churn).
        id_base = str(imp_base["snapshot_id"])
        id_churn = str(imp_churn["snapshot_id"])
        id_edit = str(imp_edit["snapshot_id"])

        rc1, diff_same, err1 = _run_cmd(
            resolved, state_dir, ["evidence", "diff", f"e7diff/{id_base}", f"e7diff/{id_base}", "--reextract", "--json"]
        )
        ok1, rsn1 = (
            evaluate_diff_result(
                diff_payload=diff_same,
                expect_changed=False,
                left_projected_bytes=int(imp_base.get("projected_bytes", 0)),
                right_projected_bytes=int(imp_base.get("projected_bytes", 0)),
            )
            if rc1 == 0
            else (False, f"diff_rc={rc1}:{err1}")
        )
        cases.append(
            {
                "case_id": "reextract_identical_zero_churn",
                "status": "pass" if ok1 else "fail",
                "stratum": "stability",
                "metrics": {
                    "changed_units": len(diff_same.get("changed_units") or []),
                    "extractor_version_changed": bool(diff_same.get("extractor_version_changed", False)),
                    "comparison_mode": diff_same.get("comparison_mode"),
                },
                "tier0_vetoes": [],
                "failure_reason": rsn1,
            }
        )

        # 2. Chrome-churn stability (changed header/nav/footer, identical body prose).
        rc2, diff_churn, err2 = _run_cmd(
            resolved, state_dir, ["evidence", "diff", f"e7diff/{id_base}", f"e7diff/{id_churn}", "--reextract", "--json"]
        )
        ok2, rsn2 = (
            evaluate_diff_result(
                diff_payload=diff_churn,
                expect_changed=False,
                left_projected_bytes=int(imp_base.get("projected_bytes", 0)),
                right_projected_bytes=int(imp_churn.get("projected_bytes", 0)),
            )
            if rc2 == 0
            else (False, f"diff_rc={rc2}:{err2}")
        )
        cases.append(
            {
                "case_id": "reextract_chrome_churn_zero_diff",
                "status": "pass" if ok2 else "fail",
                "stratum": "chrome_churn",
                "metrics": {
                    "changed_units": len(diff_churn.get("changed_units") or []),
                    "comparison_mode": diff_churn.get("comparison_mode"),
                },
                "tier0_vetoes": [],
                "failure_reason": rsn2,
            }
        )

        # 3. Mandatory real-edit sensitivity control (4 MiB -> 8 MiB MUST yield diff hunks!).
        rc3, diff_edit, err3 = _run_cmd(
            resolved, state_dir, ["evidence", "diff", f"e7diff/{id_base}", f"e7diff/{id_edit}", "--reextract", "--json"]
        )
        ok3, rsn3 = (
            evaluate_diff_result(
                diff_payload=diff_edit,
                expect_changed=True,
                left_projected_bytes=int(imp_base.get("projected_bytes", 0)),
                right_projected_bytes=int(imp_edit.get("projected_bytes", 0)),
            )
            if rc3 == 0
            else (False, f"diff_rc={rc3}:{err3}")
        )
        cases.append(
            {
                "case_id": "reextract_real_edit_sensitivity",
                "status": "pass" if ok3 else "fail",
                "stratum": "sensitivity",
                "metrics": {
                    "changed_units": len(diff_edit.get("changed_units") or []),
                    "comparison_mode": diff_edit.get("comparison_mode"),
                },
                "tier0_vetoes": [],
                "failure_reason": rsn3,
            }
        )

    counts = {"pass": 0, "fail": 0, "unknown": 0, "inapplicable": 0}
    for c in cases:
        counts[c["status"]] += 1
    counts["total"] = len(cases)
    arm = {
        "arm_id": "e7_diff_stability",
        "tool": "pleb",
        "binary_sha256": bin_sha,
        "build_id": SCORER_VERSION,
        "git_rev": "workspace",
        "features": [],
        "runtime_config": {"baseline_bin_set": bool(baseline_bin)},
        "recorded_at_utc": _fmt_utc(_utc_now_dt()),
        "custody_class": "local_zero_telemetry",
        "cases": cases,
        "summary": {
            "counts": counts,
            "metrics": {
                "real_edit_sensitivity_passed": ok3,
                "false_churn_count": len(diff_same.get("changed_units") or []) + len(diff_churn.get("changed_units") or []),
            },
            "tier0_checks": {"V1": "inapplicable", "V2": "inapplicable", "V3": "inapplicable", "V4": "inapplicable"},
            "confidence_bounds": {},
        },
    }
    ec = _try_import_eval_contract()
    if ec is not None:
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
            cohort_status="active",
            validate=True,
        )
    return {
        "schema_version": SCHEMA_VERSION,
        "run": {
            "suite": "e7_diff_stability",
            "cohort_id": "e7-diff-reextract-v1",
            "cohort_sha256": cohort_sha,
            "split": "synthetic",
            "scorer_version": SCORER_VERSION,
            "tokenizer": "none",
            "budgets": {"reextract": True},
            "look_number": 0,
            "cohort_created_utc": _fmt_utc(_utc_now_dt()),
            "cohort_status": "active",
            "aggregate_only": False,
            "is_durable_cohort": False,
            "expected_case_ids": [c["case_id"] for c in cases],
        },
        "arms": [arm],
        "metadata": {"redacted": True},
    }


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
