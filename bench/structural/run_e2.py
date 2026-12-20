#!/usr/bin/env python3
"""E2 Structural-Binding evaluation CLI emitting `pleb-eval-v1` JSON (docs/61 §5 E2).

Runs `pleb extract` (and optional comparison baselines) against the hermetic
40-page developer-docs panel (or strictly `dev`-only WebMainBench JSONL rows via
`--wmb-dev-only`) and writes a `pleb-eval-v1` JSON report matching `bench/eval_contract.py`.

Strict safety invariants:
- Never touches `~/.pleb` (refuses it; defaults `--state-dir` to `/tmp/pleb-t-e2`).
- Sets `PLEB_NO_HOME_CEF=1` on every `pleb` subprocess invocation.
- `--wmb-dev-only` strictly refuses any split other than `dev` and skips every row
  where `int(sha256(track_id)[:8], 16) % 5 != 0` without storing or emitting sealed IDs.
"""

from __future__ import annotations

import sys
from pathlib import Path

# Avoid shadowing stdlib `math` with `bench/structural/math.py` when run as a script.
if __package__ in (None, ""):
    _script_dir = str(Path(__file__).resolve().parent)
    sys.path = [p for p in sys.path if (p and str(Path(p).resolve()) != _script_dir)]
    _repo_root = str(Path(__file__).resolve().parent.parent.parent)
    if _repo_root not in sys.path:
        sys.path.insert(0, _repo_root)

import argparse
import datetime as dt
import hashlib
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import tempfile
from typing import Any, Callable, Sequence

from bench.structural.code import score_code_documents
from bench.structural.dev_docs_panel import PanelPage, build_panel, panel_sha256, panel_stats
from bench.structural.links import score_link_documents, verify_presigned_custody
from bench.structural.math import score_math_documents
from bench.structural.tables import score_table_documents

SCHEMA_VERSION = "pleb-eval-v1"
SCORER_VERSION = "e2-structural-v1.0.0"
_BUILD_ID_RE = re.compile(r"(?:build[_ -]?id[:=]\s*|\bbuild\s+)([0-9a-fA-F]{8,64})\b")


def _utc_now() -> str:
    return dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 16), b""):
            h.update(chunk)
    return h.hexdigest()


def _git_rev() -> str:
    try:
        proc = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        if proc.returncode == 0:
            return proc.stdout.strip()
    except OSError:
        pass
    return "unknown"


def _clopper_pearson_ci(k: int, n: int, alpha: float = 0.05) -> dict[str, Any]:
    """Exact two-sided Clopper-Pearson binomial CI (delegates to eval_contract when available)."""
    try:
        from bench import eval_contract  # type: ignore[attr-defined]

        ci = eval_contract.clopper_pearson_ci(k, n, alpha=alpha)
        if isinstance(ci, dict):
            return ci
    except ImportError:
        pass

    if n <= 0:
        return {"k": k, "n": n, "alpha": alpha, "lower": 0.0, "upper": 1.0}
    if k < 0 or k > n:
        raise ValueError(f"invalid binomial counts: k={k}, n={n}")

    def _betacf(a: float, b: float, x: float) -> float:
        max_iter = 200
        eps = 3.0e-12
        fpmin = 1.0e-30
        qab = a + b
        qap = a + 1.0
        qam = a - 1.0
        c = 1.0
        d = 1.0 - qab * x / qap
        if abs(d) < fpmin:
            d = fpmin
        d = 1.0 / d
        h = d
        for m in range(1, max_iter + 1):
            m2 = 2 * m
            aa = m * (b - m) * x / ((qam + m2) * (a + m2))
            d = 1.0 + aa * d
            if abs(d) < fpmin:
                d = fpmin
            c = 1.0 + aa / c
            if abs(c) < fpmin:
                c = fpmin
            d = 1.0 / d
            h *= d * c
            aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2))
            d = 1.0 + aa * d
            if abs(d) < fpmin:
                d = fpmin
            c = 1.0 + aa / c
            if abs(c) < fpmin:
                c = fpmin
            d = 1.0 / d
            delta = d * c
            h *= delta
            if abs(delta - 1.0) < eps:
                break
        return h

    def _betai(a: float, b: float, x: float) -> float:
        """Regularized incomplete beta function I_x(a, b) = P(Binomial(a+b-1, x) >= a)."""
        if x <= 0.0:
            return 0.0
        if x >= 1.0:
            return 1.0
        log_bt = (
            math.lgamma(a + b)
            - math.lgamma(a)
            - math.lgamma(b)
            + a * math.log(x)
            + b * math.log1p(-x)
        )
        bt = math.exp(log_bt)
        if x < (a + 1.0) / (a + b + 2.0):
            return min(1.0, max(0.0, bt * _betacf(a, b, x) / a))
        return min(1.0, max(0.0, 1.0 - bt * _betacf(b, a, 1.0 - x) / b))

    if k == 0:
        lo = 0.0
    else:
        a, b = 0.0, 1.0
        target = alpha / 2.0
        for _ in range(80):
            mid = 0.5 * (a + b)
            if _betai(k, n - k + 1, mid) < target:
                a = mid
            else:
                b = mid
        lo = 0.5 * (a + b)

    if k == n:
        hi = 1.0
    else:
        a, b = 0.0, 1.0
        target = 1.0 - alpha / 2.0
        for _ in range(80):
            mid = 0.5 * (a + b)
            if _betai(k + 1, n - k, mid) < target:
                a = mid
            else:
                b = mid
        hi = 0.5 * (a + b)

    return {"k": k, "n": n, "alpha": alpha, "lower": round(lo, 6), "upper": round(hi, 6)}


def _is_wmb_dev_bucket(track_id: str) -> bool:
    """True iff `sha256(track_id)[:8] % 5 == 0` (`docs/36 §3` dev split)."""
    return (int(hashlib.sha256(track_id.encode("utf-8")).hexdigest()[:8], 16) % 5) == 0


def load_wmb_dev_only(path: Path, *, split: str = "dev", limit: int | None = None) -> list[PanelPage]:
    """Strictly dev-only WebMainBench JSONL loader (`bucket == 0` ONLY).

    Refuses any split argument other than `"dev"` and discards non-dev rows immediately
    without storing, returning, or logging their IDs or content.
    """
    if split != "dev":
        raise ValueError(
            f"--wmb-dev-only strictly refuses split={split!r}; only 'dev' (bucket == 0) is permitted (docs/36 §3)"
        )
    pages: list[PanelPage] = []
    with path.open("r", encoding="utf-8") as fh:
        for line in fh:
            if not line.strip():
                continue
            row = json.loads(line)
            track_id = str(row.get("track_id") or row.get("id") or "")
            if not track_id or not _is_wmb_dev_bucket(track_id):
                # Never inspect, keep, or log holdout/vault rows.
                continue
            html = row.get("html") or ""
            url = row.get("url") or "https://example.org/wmb-dev"
            pages.append(
                PanelPage(
                    case_id=f"wmb-dev-{track_id}",
                    family_id=f"wmb-{track_id}",
                    split="dev",
                    language=str((row.get("meta") or {}).get("language") or "unknown"),
                    script_group="wmb",
                    direction="ltr",
                    url=url,
                    base_href="",
                    html=html,
                    stratum=str((row.get("meta") or {}).get("level") or "dev"),
                    has_spans=False,
                    has_presigned=False,
                    has_tracking=False,
                    has_math=bool((row.get("meta") or {}).get("equation")),
                    has_currency_trap=False,
                )
            )
            if limit is not None and len(pages) >= limit:
                break
    return pages


def _check_safe_state_dir(state_dir: Path) -> Path:
    resolved = state_dir.expanduser().resolve()
    home_pleb = (Path.home() / ".pleb").resolve()
    if resolved == home_pleb or home_pleb in resolved.parents:
        raise ValueError(f"refusing to use ~/.pleb state dir: {resolved}")
    resolved.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(resolved, 0o700)
    except OSError:
        pass
    return resolved


def _collect_pleb_provenance(pleb_bin: Path, scope: str, state_dir: Path) -> dict[str, Any]:
    sha = _sha256_file(pleb_bin)
    build_id: str | None = None
    version_text = ""
    env = dict(os.environ, PLEB_NO_HOME_CEF="1")
    try:
        proc = subprocess.run(
            [str(pleb_bin), "--version"],
            capture_output=True,
            text=True,
            timeout=10,
            env=env,
            check=False,
        )
        version_text = (proc.stdout + "\n" + proc.stderr).strip()
        m = _BUILD_ID_RE.search(version_text)
        if m:
            build_id = m.group(1)
    except OSError:
        pass
    return {
        "binary_sha256": sha,
        "build_id": build_id,
        "git_rev": _git_rev(),
        "features": ["cronet"],
        "runtime_config": {
            "scope": scope,
            "format": "markdown",
            "version_output": version_text[:160],
            "state_dir_class": "isolated_tmp",
            "no_home_cef": True,
            "state_dir": str(state_dir),
        },
        "custody_class": "local_zero_telemetry",
    }


def _run_pleb_extract(pleb_bin: Path, state_dir: Path, scope: str, page: PanelPage) -> tuple[str, int]:
    cmd = [
        str(pleb_bin),
        "extract",
        "-",
        "--url",
        page.url,
        "--scope",
        scope,
        "--format",
        "markdown",
        "-q",
        "--state-dir",
        str(state_dir),
    ]
    env = dict(os.environ, PLEB_NO_HOME_CEF="1")
    try:
        proc = subprocess.run(
            cmd,
            input=page.html.encode("utf-8"),
            capture_output=True,
            timeout=60,
            env=env,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return ("", 124)
    if proc.returncode != 0:
        return ("", proc.returncode)
    return (proc.stdout.decode("utf-8", "replace"), 0)


def _plain_text_baseline(html: str) -> str:
    """Deliberately minimal tag-stripping baseline for comparison (loses structure)."""
    text = re.sub(r"(?is)<(script|style).*?</\1>", " ", html)
    text = re.sub(r"<[^>]+>", " ", text)
    return re.sub(r"\s+", " ", text).strip()


def _score_page(page: PanelPage, pred_doc: str, *, pred_format: str) -> dict[str, Any]:
    t = score_table_documents(page.html, pred_doc, gold_format="html", pred_format=pred_format)
    l = score_link_documents(page.html, pred_doc, base_url=page.url, gold_format="html", pred_format=pred_format)
    c = score_code_documents(page.html, pred_doc, gold_format="html", pred_format=pred_format)
    m = score_math_documents(page.html, pred_doc, gold_format="html", pred_format=pred_format)
    return {"tables": t, "links": l, "code": c, "math": m}


def _opt_mean(values: Sequence[float | None]) -> float | None:
    clean = [v for v in values if v is not None]
    if not clean:
        return None
    return round(statistics.fmean(clean), 6)


def _evaluate_arm(
    *,
    arm_id: str,
    tool: str,
    provenance: dict[str, Any],
    pages: Sequence[PanelPage],
    extractor: Callable[[PanelPage], tuple[str, int]],
    pred_format: str,
) -> dict[str, Any]:
    cases: list[dict[str, Any]] = []
    tbl_raw, tbl_exp, tbl_carry, tbl_match, tbl_ctx = [], [], [], [], []
    lnk_exact, lnk_nt, lnk_rel, lnk_frag, lnk_ps, img_f1, img_any_f1, ss_f1 = [], [], [], [], [], [], [], []
    trk_rates: list[float | None] = []
    cod_ord, cod_syn, cod_ind, cod_lang, cod_gut = [], [], [], [], []
    mth_ast, mth_exact, mth_dbl, mth_pf, mth_cur, mth_brk = [], [], [], [], [], []
    custody_fails = 0
    gutter_leak_total = 0
    double_bs_total = 0
    syntax_reg_total = 0
    pass_count = fail_count = 0

    for page in pages:
        pred, rc = extractor(page)
        if rc != 0:
            fail_count += 1
            cases.append(
                {
                    "case_id": page.case_id,
                    "status": "fail",
                    "metrics": {"exit_code": rc},
                    "tier0_vetoes": [],
                    "failure_reason": f"extractor_exit_{rc}",
                    "stratum": page.stratum,
                    "family_id": page.family_id,
                }
            )
            continue

        scores = _score_page(page, pred, pred_format=pred_format)
        t, l, c, m = scores["tables"], scores["links"], scores["code"], scores["math"]

        vetoes: list[str] = []
        if not l["presigned_custody_ok"]:
            custody_fails += 1
            vetoes.append("V1")

        tbl_raw.append(t["raw_grid_f1"])
        tbl_exp.append(t["span_expanded_f1"])
        tbl_carry.append(t["empty_carry_f1"])
        tbl_match.append(t["table_match_f1"])
        tbl_ctx.append(t["context_binding_f1"])

        lnk_exact.append(l["exact_href_f1"])
        lnk_nt.append(l["tracking_hygiene"]["canonical_non_tracking_f1"])
        trk_rates.append(l["tracking_hygiene"]["tracking_stripped_rate"])
        lnk_rel.append(l["relative_resolution_accuracy"])
        if l["fragment_gold_count"] > 0:
            lnk_frag.append(l["fragment_preservation_f1"])
        if l["presigned_gold_count"] > 0 or l["presigned_pred_count"] > 0:
            lnk_ps.append(l["presigned_integrity_f1"])
        if l["images"]["gold_image_count"] > 0 or l["images"]["pred_image_count"] > 0:
            img_f1.append(l["images"]["image_f1"])
            img_any_f1.append(l["images"]["image_src_or_srcset_f1"])
        if l["images"]["gold_srcset_candidate_count"] > 0 or l["images"]["pred_srcset_candidate_count"] > 0:
            ss_f1.append(l["images"]["srcset_resolution_f1"])

        cod_ord.append(c["ordered_token_alignment"])
        cod_syn.append(c["syntax_valid_rate"])
        cod_ind.append(c["leading_indent_exact_match"])
        cod_lang.append(c["language_tag_f1"])
        cod_gut.append(c["gutter_leak_rate"])
        gutter_leak_total += c["gutter_leak_blocks"]
        syntax_reg_total += c["syntax_regression_count"]

        if m["gold_formula_count"] > 0 or m["pred_formula_count"] > 0:
            mth_ast.append(m["ast_structural_f1"])
            mth_exact.append(m["exact_ast_match_rate"])
        mth_dbl.append(m["double_backslash_count"])
        mth_pf.append(m["parse_failure_count"])
        mth_cur.append(m["currency_false_trigger_count"])
        mth_brk.append(m["bracket_false_trigger_count"])
        double_bs_total += m["double_backslash_count"]

        # Strict case pass requires clean structural fidelity & zero lexical/gutter defects.
        case_ok = (
            not vetoes
            and t["span_expanded_f1"] >= 0.999
            and l["exact_href_f1"] >= 0.999
            and c["ordered_token_alignment"] >= 0.999
            and c["gutter_leak_blocks"] == 0
            and m["double_backslash_count"] == 0
            and m["currency_false_trigger_count"] == 0
            and m["bracket_false_trigger_count"] == 0
            and (m["gold_formula_count"] == 0 or m["ast_structural_f1"] >= 0.999)
        )
        status = "pass" if case_ok else "fail"
        if case_ok:
            pass_count += 1
        else:
            fail_count += 1

        reason: str | None = None
        if not case_ok:
            parts = []
            if vetoes:
                parts.append("presigned_custody")
            if t["span_expanded_f1"] < 0.999:
                parts.append(f"table_exp={t['span_expanded_f1']:.3f}")
            if l["exact_href_f1"] < 0.999:
                parts.append(f"href={l['exact_href_f1']:.3f}")
            if c["ordered_token_alignment"] < 0.999:
                parts.append(f"code_ord={c['ordered_token_alignment']:.3f}")
            if c["gutter_leak_blocks"] > 0:
                parts.append(f"gutter={c['gutter_leak_blocks']}")
            if m["double_backslash_count"] > 0:
                parts.append(f"double_bs={m['double_backslash_count']}")
            if m["gold_formula_count"] > 0 and m["ast_structural_f1"] < 0.999:
                parts.append(f"math_ast={m['ast_structural_f1']:.3f}")
            reason = ",".join(parts)

        # Keep case.metrics strictly finite JSON numbers (eval_contract rule).
        case_metrics: dict[str, float | int] = {
            "table_raw_grid_f1": float(t["raw_grid_f1"]),
            "table_span_expanded_f1": float(t["span_expanded_f1"]),
            "table_empty_carry_f1": float(t["empty_carry_f1"]),
            "table_match_f1": float(t["table_match_f1"]),
            "link_exact_href_f1": float(l["exact_href_f1"]),
            "link_canonical_no_tracking_f1": float(l["tracking_hygiene"]["canonical_non_tracking_f1"]),
            "link_relative_acc": float(l["relative_resolution_accuracy"]),
            "code_ordered_alignment": float(c["ordered_token_alignment"]),
            "code_gutter_leak_blocks": int(c["gutter_leak_blocks"]),
            "math_ast_structural_f1": float(m["ast_structural_f1"]),
            "math_double_backslash_count": int(m["double_backslash_count"]),
            "math_currency_false_triggers": int(m["currency_false_trigger_count"]),
            "math_bracket_false_triggers": int(m["bracket_false_trigger_count"]),
        }
        cases.append(
            {
                "case_id": page.case_id,
                "status": status,
                "metrics": case_metrics,
                "tier0_vetoes": vetoes,
                "failure_reason": reason,
                "stratum": page.stratum,
                "family_id": page.family_id,
            }
        )

    total = len(cases)
    summary_metrics: dict[str, Any] = {
        "table_raw_grid_f1": _opt_mean(tbl_raw),
        "table_span_expanded_f1": _opt_mean(tbl_exp),
        "table_empty_carry_f1": _opt_mean(tbl_carry),
        "table_match_f1": _opt_mean(tbl_match),
        "table_context_binding_f1": _opt_mean(tbl_ctx),
        "link_exact_href_f1": _opt_mean(lnk_exact),
        "link_relative_resolution_accuracy": _opt_mean(lnk_rel),
        "link_fragment_preservation_f1": _opt_mean(lnk_frag),
        "link_presigned_integrity_f1": _opt_mean(lnk_ps),
        "tracking_hygiene_stripped_rate_preference": _opt_mean(trk_rates),
        "link_canonical_no_tracking_f1_preference": _opt_mean(lnk_nt),
        "image_f1": _opt_mean(img_f1),
        "image_src_or_srcset_f1": _opt_mean(img_any_f1),
        "srcset_resolution_f1": _opt_mean(ss_f1),
        "code_ordered_token_alignment": _opt_mean(cod_ord),
        "code_syntax_valid_rate": _opt_mean(cod_syn),
        "code_syntax_regression_count": syntax_reg_total,
        "code_leading_indent_exact_match": _opt_mean(cod_ind),
        "code_language_tag_f1": _opt_mean(cod_lang),
        "code_gutter_leak_blocks": gutter_leak_total,
        "code_gutter_leak_rate": _opt_mean(cod_gut),
        "math_ast_structural_f1": _opt_mean(mth_ast),
        "math_exact_ast_match_rate": _opt_mean(mth_exact),
        "math_double_backslash_count": double_bs_total,
        "math_parse_failure_count": sum(mth_pf),
        "math_currency_false_trigger_count": sum(mth_cur),
        "math_bracket_false_trigger_count": sum(mth_brk),
    }

    tier0_checks = {
        "V1": "fail" if custody_fails > 0 else "pass",
        "V2": "inapplicable",
        "V3": "inapplicable",
        "V4": "pass",
    }

    return {
        "arm_id": arm_id,
        "tool": tool,
        "binary_sha256": provenance.get("binary_sha256"),
        "build_id": provenance.get("build_id"),
        "git_rev": provenance.get("git_rev", "unknown"),
        "features": list(provenance.get("features", [])),
        "runtime_config": dict(provenance.get("runtime_config", {})),
        "recorded_at_utc": _utc_now(),
        "custody_class": provenance.get("custody_class", "local_zero_telemetry"),
        "cases": cases,
        "summary": {
            "counts": {
                "pass": pass_count,
                "fail": fail_count,
                "unknown": 0,
                "inapplicable": 0,
                "total": total,
            },
            "metrics": summary_metrics,
            "tier0_checks": tier0_checks,
            "confidence_bounds": {
                "case_pass_rate_95ci": _clopper_pearson_ci(pass_count, total),
                "custody_failure_95ci": _clopper_pearson_ci(custody_fails, total),
            },
        },
    }


def _try_validate_with_contract(envelope: dict[str, Any]) -> None:
    """Validate against bench/eval_contract.py when present on main."""
    try:
        from bench import eval_contract  # type: ignore[attr-defined]
    except ImportError:
        return
    eval_contract.assert_valid_envelope(envelope)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pleb-bin", help="Path to pleb binary (defaults to pleb on PATH)")
    parser.add_argument("--state-dir", default="/tmp/pleb-t-e2", help="Isolated state dir (never ~/.pleb)")
    parser.add_argument("--split", choices=["dev", "holdout", "all"], default="dev", help="Panel split")
    parser.add_argument("--scope", choices=["clean", "article", "full"], default="clean")
    parser.add_argument("--limit", type=int, help="Optional page limit for smoke checks")
    parser.add_argument(
        "--baselines",
        default="html_identity",
        help="Comma-separated optional baselines (html_identity,plain_text,trafilatura)",
    )
    parser.add_argument("--wmb-dev-only", help="Optional WebMainBench JSONL path (strictly dev bucket==0 only)")
    parser.add_argument("--out", required=True, help="Output JSON path (or '-' for stdout)")
    args = parser.parse_args(argv)

    if args.wmb_dev_only:
        if args.split != "dev":
            parser.error(
                f"--wmb-dev-only strictly refuses --split {args.split!r}; only --split dev is allowed (docs/36 §3)"
            )
        pages = load_wmb_dev_only(Path(args.wmb_dev_only), split=args.split, limit=args.limit)
        cohort_id = f"wmb-dev-only-{Path(args.wmb_dev_only).stem}"
        env_split = "dev"
        stats_meta: dict[str, Any] = {"source": "wmb_dev_only", "total_pages": len(pages)}
    else:
        pages = build_panel(split=args.split)
        if args.limit is not None:
            pages = pages[: args.limit]
        cohort_id = f"dev-docs-panel-e2-{args.split}"
        env_split = "synthetic" if args.split == "all" else args.split
        stats_meta = panel_stats(pages)

    if not pages:
        parser.error("no pages selected")

    # Verify zero non-synthetic presigned URLs across the cohort before running.
    for p in pages:
        ok, viols = verify_presigned_custody(
            re.findall(r'https?://[^\s"\'<>]+', p.html)
        )
        if not ok:
            raise ValueError(f"cohort custody violation in {p.case_id}: {viols}")

    pleb_path_str = args.pleb_bin or shutil.which("pleb")
    if not pleb_path_str:
        parser.error("pleb binary not found; pass --pleb-bin PATH")
    pleb_bin = Path(pleb_path_str).resolve()
    if not pleb_bin.is_file():
        parser.error(f"pleb binary does not exist: {pleb_bin}")

    state_dir = _check_safe_state_dir(Path(args.state_dir))
    with tempfile.TemporaryDirectory(prefix="e2-", dir=str(state_dir)) as run_state:
        run_state_path = Path(run_state)
        pleb_prov = _collect_pleb_provenance(pleb_bin, args.scope, run_state_path)
        arms: list[dict[str, Any]] = [
            _evaluate_arm(
                arm_id=f"pleb-{args.scope}-md",
                tool="pleb",
                provenance=pleb_prov,
                pages=pages,
                extractor=lambda pg: _run_pleb_extract(pleb_bin, run_state_path, args.scope, pg),
                pred_format="markdown",
            )
        ]

        baselines = [b.strip() for b in args.baselines.split(",") if b.strip()]
        git_rev = pleb_prov["git_rev"]
        for bname in baselines:
            if bname == "html_identity":
                arms.append(
                    _evaluate_arm(
                        arm_id="html-identity-oracle",
                        tool="html_identity",
                        provenance={
                            "binary_sha256": None,
                            "build_id": None,
                            "git_rev": git_rev,
                            "features": [],
                            "runtime_config": {"adapter": "oracle", "mode": "passthrough_html"},
                            "custody_class": "local_zero_telemetry",
                        },
                        pages=pages,
                        extractor=lambda pg: (pg.html, 0),
                        pred_format="html",
                    )
                )
            elif bname == "plain_text":
                arms.append(
                    _evaluate_arm(
                        arm_id="plain-text-strip",
                        tool="plain_text",
                        provenance={
                            "binary_sha256": None,
                            "build_id": None,
                            "git_rev": git_rev,
                            "features": [],
                            "runtime_config": {"adapter": "python_baseline", "mode": "strip_tags"},
                            "custody_class": "local_zero_telemetry",
                        },
                        pages=pages,
                        extractor=lambda pg: (_plain_text_baseline(pg.html), 0),
                        pred_format="markdown",
                    )
                )
            elif bname == "trafilatura":
                try:
                    import trafilatura  # type: ignore[import-not-found]
                except ImportError:
                    print("warning: trafilatura not installed; skipping baseline", file=sys.stderr)
                    continue
                arms.append(
                    _evaluate_arm(
                        arm_id="trafilatura-md",
                        tool="trafilatura",
                        provenance={
                            "binary_sha256": None,
                            "build_id": None,
                            "git_rev": git_rev,
                            "features": [],
                            "runtime_config": {"adapter": "python_baseline", "include_tables": True, "include_links": True},
                            "custody_class": "local_zero_telemetry",
                        },
                        pages=pages,
                        extractor=lambda pg: (
                            trafilatura.extract(pg.html, url=pg.url, output_format="markdown", include_tables=True, include_links=True, include_images=True) or "",
                            0,
                        ),
                        pred_format="markdown",
                    )
                )
            else:
                parser.error(f"unknown baseline: {bname}")

    envelope: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "run": {
            "suite": "e2_structural",
            "cohort_id": cohort_id,
            "cohort_sha256": panel_sha256(pages),
            "split": env_split,
            "scorer_version": SCORER_VERSION,
            "tokenizer": "none_structural",
            "budgets": {},
            "look_number": 0,
            "cohort_created_utc": "2026-12-19T00:00:00Z",
            "cohort_status": "smoke" if args.limit else "active",
            "aggregate_only": False,
            "is_durable_cohort": False,
            "expected_case_ids": [p.case_id for p in pages],
        },
        "arms": arms,
        "metadata": {
            "redacted": True,
            "panel_stats": stats_meta,
            "notes": "tracking_hygiene is reported as a separate preference metric; exact_href_f1 is tool-neutral.",
        },
    }

    _try_validate_with_contract(envelope)
    payload = json.dumps(envelope, indent=2, ensure_ascii=False) + "\n"
    if args.out == "-":
        sys.stdout.write(payload)
    else:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(payload, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
