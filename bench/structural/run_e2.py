#!/usr/bin/env python3
"""E2 Structural-Binding evaluation CLI emitting `pleb-eval-v1` JSON (docs/61 §5 E2).

Runs `pleb extract` (and optional comparison baselines) against the hermetic
40-page developer-docs panel (or strictly `dev`-only WebMainBench JSONL rows via
`--wmb-dev-only`) and writes a `pleb-eval-v1` JSON report matching `bench/eval_contract.py`.

Strict safety invariants:
- Never touches `~/.pleb` (allocates a private state directory for each run).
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
import hashlib
import json
from contextlib import nullcontext
import re
import shutil
import statistics
import subprocess
from typing import Any, Callable, Sequence

from bench import eval_contract as ec
from bench.eval_contract import clopper_pearson_ci as _clopper_pearson_ci
from bench.structural.code import score_code_documents
from bench.structural.dev_docs_panel import PanelPage, build_panel, panel_sha256, panel_stats
from bench.structural.links import score_link_documents, verify_presigned_custody
from bench.structural.math import score_math_documents
from bench.structural.tables import score_table_documents

SCHEMA_VERSION = "pleb-eval-v1"
SCORER_VERSION = "e2-structural-v2.1.0"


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
    if not resolved.is_dir() or resolved.stat().st_mode & 0o077:
        raise ValueError("provide an existing private state directory or omit --state-dir")
    return resolved


def _collect_pleb_provenance(pleb_bin: Path, scope: str) -> dict[str, Any]:
    return {
        **ec.collect_binary_provenance(pleb_bin, repo_dir=Path(__file__).resolve().parents[2]),
        "runtime_config": {"scope": scope, "format": "markdown", "no_home_cef": True},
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
    env = ec.pleb_env(state_dir)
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
    except OSError:
        return ("", 127)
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
    extractor_errors = 0
    gutter_leak_total = 0
    double_bs_total = 0
    syntax_reg_total = 0
    pass_count = 0

    for page in pages:
        pred, rc = extractor(page)
        unavailable = rc != 0 or not pred.strip()
        if unavailable:
            # Missing output is a miss for every applicable gold feature.
            # Do not grant credit for no leakage or healthy syntax on errors.
            extractor_errors += 1
            pred = ""
        scores = _score_page(page, pred, pred_format=pred_format)
        t, l, c, m = scores["tables"], scores["links"], scores["code"], scores["math"]

        vetoes: list[str] = []
        observations = {}
        if not l["presigned_custody_ok"]:
            vetoes.append("V1")
            observations["V1"] = "fail"
        elif tool == "pleb" and (l["presigned_gold_count"] or l["presigned_pred_count"]):
            observations["V1"] = "unknown" if unavailable else "pass"

        tbl_raw.append(t["raw_grid_f1"])
        tbl_exp.append(t["span_expanded_f1"])
        tbl_carry.append(t["empty_carry_f1"])
        tbl_match.append(t["table_match_f1"])
        tbl_ctx.append(t["context_binding_f1"])

        lnk_exact.append(l["exact_href_f1"])
        lnk_nt.append(l["navigation_f1"])
        trk_rates.append(l["tracking_hygiene"]["tracking_stripped_rate"])
        lnk_rel.append(l["relative_resolution_accuracy"])
        if l["fragment_gold_count"] > 0 or l["fragment_pred_count"] > 0:
            lnk_frag.append(l["fragment_preservation_f1"])
        if l["presigned_gold_count"] > 0 or l["presigned_pred_count"] > 0:
            lnk_ps.append(l["presigned_integrity_f1"])
        if l["images"]["gold_image_count"] > 0 or l["images"]["pred_image_count"] > 0:
            img_f1.append(l["images"]["image_f1"])
            img_any_f1.append(l["images"]["image_src_or_srcset_f1"])
        if l["images"]["gold_srcset_candidate_count"] > 0 or l["images"]["pred_srcset_candidate_count"] > 0:
            ss_f1.append(l["images"]["srcset_resolution_f1"])

        cod_ord.append(c["ordered_token_alignment"])
        cod_syn.append(0.0 if unavailable else c["syntax_valid_rate"])
        cod_ind.append(c["leading_indent_exact_match"])
        cod_lang.append(c["language_tag_f1"])
        if not unavailable:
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
            not unavailable and not vetoes
            and t["span_expanded_f1"] == 1.0
            and l["navigation_f1"] == 1.0
            and l["presigned_integrity_f1"] == 1.0
            and l["images"]["image_src_or_srcset_f1"] == 1.0
            and c["ordered_token_alignment"] >= 0.999
            and c["gutter_leak_blocks"] == 0
            and m["double_backslash_count"] == 0
            and m["currency_false_trigger_count"] == 0
            and m["bracket_false_trigger_count"] == 0
            and m["ast_structural_f1"] == 1.0
        )
        status = "pass" if case_ok else "fail"
        if case_ok:
            pass_count += 1

        reason: str | None = None
        if not case_ok:
            parts = [f"extractor_exit_{rc}"] if rc else []
            if unavailable and rc == 0:
                parts.append("extractor_empty")
            if vetoes:
                parts.append("presigned_custody")
            if t["span_expanded_f1"] < 1.0:
                parts.append(f"table_exp={t['span_expanded_f1']:.3f}")
            if l["navigation_f1"] < 1.0:
                parts.append(f"navigation={l['navigation_f1']:.3f}")
            if l["presigned_integrity_f1"] < 1.0:
                parts.append("signed_link_changed")
            if l["images"]["image_src_or_srcset_f1"] < 1.0:
                parts.append("invalid_image_selection")
            if c["ordered_token_alignment"] < 0.999:
                parts.append(f"code_ord={c['ordered_token_alignment']:.3f}")
            if c["gutter_leak_blocks"] > 0:
                parts.append(f"gutter={c['gutter_leak_blocks']}")
            if m["double_backslash_count"] > 0:
                parts.append(f"double_bs={m['double_backslash_count']}")
            if m["currency_false_trigger_count"] or m["bracket_false_trigger_count"]:
                parts.append("false_math_trigger")
            if m["ast_structural_f1"] < 1.0:
                parts.append(f"math_ast={m['ast_structural_f1']:.3f}")
            reason = ",".join(parts)

        # Keep case.metrics strictly finite JSON numbers (eval_contract rule).
        case_metrics: dict[str, float | int] = {
            "exit_code": rc,
            "span_factor": int(page.has_spans),
            "tracking_factor": int(page.has_tracking),
            "link_navigation_f1": float(l["navigation_f1"]),
            "link_fragment_preservation_f1": float(l["fragment_preservation_f1"]),
            "link_presigned_integrity_f1": float(l["presigned_integrity_f1"]),
            "image_src_or_srcset_f1": float(l["images"]["image_src_or_srcset_f1"]),
            "srcset_resolution_f1": float(l["images"]["srcset_resolution_f1"]),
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
                "tier0_observations": observations,
                "failure_reason": reason,
                "stratum": page.stratum,
                "family_id": page.family_id,
            }
        )

    total = len(cases)
    summary_metrics: dict[str, Any] = {
        "extractor_errors": extractor_errors,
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
        "link_navigation_f1": _opt_mean(lnk_nt),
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

    custody = ec.veto_counts(cases, "V1")
    return ec.make_arm(
        arm_id=arm_id,
        tool=tool,
        binary_sha256=provenance.get("binary_sha256"),
        build_id=provenance.get("build_id"),
        git_rev=provenance.get("git_rev", "unknown"),
        features=provenance.get("features", []),
        runtime_config=provenance.get("runtime_config", {}),
        custody_class=provenance.get("custody_class", "local_zero_telemetry"),
        cases=cases,
        summary_metrics=summary_metrics,
        confidence_bounds={
            "case_pass_rate_95ci": _clopper_pearson_ci(pass_count, total),
            "custody_failure_95ci": _clopper_pearson_ci(custody["violations"], custody["evaluated"]),
        },
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pleb-bin", help="Path to pleb binary (defaults to pleb on PATH)")
    parser.add_argument("--state-dir", help="Existing private state dir (defaults to isolated /tmp)")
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

    run_state = (nullcontext(_check_safe_state_dir(Path(args.state_dir)))
                 if args.state_dir else ec.isolated_state_dir())
    with run_state as run_state_path:
        pleb_prov = _collect_pleb_provenance(pleb_bin, args.scope)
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
            "notes": "Navigation preserves non-tracking query and fragment. Exact URL, hygiene and responsive descriptor retention are separate metrics.",
        },
    }

    ec.assert_valid_envelope(envelope)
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
