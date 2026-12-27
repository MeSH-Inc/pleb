"""E4: Stratified Live-Web No-Evasion Rescue vs. Escalation-Waste Matrix.

Extends `bench/task_eval/recovery.py` concepts per `docs/61 §5 E4`:
- `--offline-smoke`: Hermetic loopback HTTP server simulating static docs, source
  bypass (`Accept: text/markdown`), SPA shell, WAF/TLS-readable page, active
  challenge (403 & 200), login wall (302 & 200), cookie wall (200), and an
  RFC 9421 Web-Bot-Auth signed-identity endpoint (`--no-web-bot-auth` control).
- `--live --manifest <path>`: Quarterly manifest runner with response-level
  adjudication (never blindly trusting stale manifest labels), randomized paired
  order, cold/warm cache separation, explicit IP-class labeling (`local_dev` vs
  `hosted_proxy` etc.), exclusion of stealth/CAPTCHA-solver arms from primary
  no-evasion column, Web-Bot-Auth arm, actual strategy transition recording, and
  exact Clopper-Pearson 95% upper bounds.
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import itertools
import json
import math
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import threading
import time
from typing import Any, Iterator

SCHEMA_VERSION = "pleb-eval-v1"
SCORER_VERSION = "e4-rescue-matrix-v2.0"
_SEQ = itertools.count(1)

VALID_IP_CLASSES = ("local_dev", "local_residential", "hosted_proxy", "datacenter")
STRATA = (
    "static_docs",
    "source_bypass",
    "spa_hydrated",
    "waf_tls_readable",
    "active_challenge",
    "login_wall",
    "cookie_wall",
    "web_bot_auth",
)
WALL_STRATA = frozenset({"active_challenge", "login_wall", "cookie_wall"})
STEALTH_MARKERS = ("stealth", "captcha_solver", "unblocker", "evasion", "bypass_solver")


def _utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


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
def _isolated_state_dir(prefix: str = "e4") -> Iterator[str]:
    while True:
        path = Path("/tmp") / f"pleb-t-{os.getpid()}-{next(_SEQ)}"
        try:
            path.mkdir(mode=0o700)
            break
        except FileExistsError:
            continue
    try:
        yield str(path)
    finally:
        shutil.rmtree(path)


def _pleb_env(state_dir: str) -> dict[str, str]:
    return {"PATH": os.environ["PATH"], "HOME": state_dir, "PLEB_HOME": state_dir,
            "PLEB_NO_HOME_CEF": "1", "PLEB_NO_KEYCHAIN": "1", "NO_COLOR": "1"}


def _renderer_probe(state_dir: str) -> Path:
    """Count renderer launches without starting CEF or issuing network requests."""
    target = Path(state_dir) / "cef" / "pleb-renderer"
    marker = target.with_name("launches")
    target.parent.mkdir(mode=0o700, exist_ok=True)
    target.write_text(
        "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n"
        "# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\n"
        f"echo invoked >> '{marker}'\nexit 1\n", encoding="utf-8"
    )
    target.chmod(0o700)
    return marker


def _log_binom_pmf(k: int, n: int, p: float) -> float:
    if p <= 0.0:
        return 0.0 if k == 0 else -math.inf
    if p >= 1.0:
        return 0.0 if k == n else -math.inf
    return (
        math.lgamma(n + 1)
        - math.lgamma(k + 1)
        - math.lgamma(n - k + 1)
        + k * math.log(p)
        + (n - k) * math.log1p(-p)
    )


def _binom_cdf(k: int, n: int, p: float) -> float:
    if k < 0:
        return 0.0
    if k >= n:
        return 1.0
    logs = [_log_binom_pmf(i, n, p) for i in range(k + 1)]
    m = max(logs)
    return 0.0 if m == -math.inf else min(1.0, math.exp(m) * sum(math.exp(lp - m) for lp in logs))


def _binom_sf(k: int, n: int, p: float) -> float:
    if k <= 0:
        return 1.0
    if k > n:
        return 0.0
    logs = [_log_binom_pmf(i, n, p) for i in range(k, n + 1)]
    m = max(logs)
    return 0.0 if m == -math.inf else min(1.0, math.exp(m) * sum(math.exp(lp - m) for lp in logs))


def clopper_pearson_ci(failures_or_k: int, total: int, confidence: float = 0.95) -> dict[str, float | int]:
    """Exact two-sided Clopper-Pearson binomial CI (stdlib-only)."""
    if total == 0:
        return {"k": 0, "n": 0, "rate": 0.0, "lower": 0.0, "upper": 1.0, "confidence": confidence}
    if failures_or_k < 0 or failures_or_k > total:
        raise ValueError(f"invalid counts: {failures_or_k}/{total}")
    tail = (1.0 - confidence) / 2.0
    if failures_or_k == 0:
        lower = 0.0
    else:
        lo, hi = 0.0, 1.0
        for _ in range(64):
            mid = (lo + hi) / 2.0
            if _binom_sf(failures_or_k, total, mid) < tail:
                lo = mid
            else:
                hi = mid
        lower = lo
    if failures_or_k == total:
        upper = 1.0
    else:
        lo, hi = 0.0, 1.0
        for _ in range(64):
            mid = (lo + hi) / 2.0
            if _binom_cdf(failures_or_k, total, mid) > tail:
                lo = mid
            else:
                hi = mid
        upper = hi
    return {
        "k": failures_or_k,
        "n": total,
        "rate": failures_or_k / total,
        "lower": lower,
        "upper": upper,
        "confidence": confidence,
    }


def clopper_pearson_upper(failures: int, total: int, confidence: float = 0.95) -> float:
    """Exact one-sided Clopper-Pearson upper bound on failure probability."""
    if total <= 0 or failures >= total:
        return 1.0
    if failures < 0:
        raise ValueError("failures must be >= 0")
    alpha = 1.0 - confidence
    if failures == 0:
        return 1.0 - (alpha ** (1.0 / total))
    lo, hi = 0.0, 1.0
    for _ in range(64):
        mid = (lo + hi) / 2.0
        if _binom_cdf(failures, total, mid) > alpha:
            lo = mid
        else:
            hi = mid
    return hi


def is_stealth_arm(arm_name: str, runtime_config: dict[str, Any] | None = None) -> bool:
    """Classify arms that must be excluded from the primary no-evasion column."""
    low = arm_name.lower().replace("no_evasion", "").replace("no-evasion", "")
    if any(m in low for m in STEALTH_MARKERS):
        return True
    cfg = runtime_config or {}
    return bool(cfg.get("stealth") or cfg.get("captcha_solver") or cfg.get("unblocker_evasion"))


def partition_arms(arms: list[dict[str, Any]]) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Separate primary no-evasion arms from stealth/solver arms."""
    primary: list[dict[str, Any]] = []
    stealth: list[dict[str, Any]] = []
    for arm in arms:
        if is_stealth_arm(str(arm.get("arm_id", "")), arm.get("runtime_config")):
            stealth.append(arm)
        else:
            primary.append(arm)
    return primary, stealth


def validate_ip_class(ip_class: str) -> str:
    if ip_class not in VALID_IP_CLASSES:
        raise ValueError(f"invalid ip_class {ip_class!r}; expected one of {VALID_IP_CLASSES}")
    return ip_class


def adjudicate_response(status_code: int, body: str, content_type: str = "text/html") -> str:
    """Independent response-level truth adjudicator (overrides stale manifest labels)."""
    low = body.lower()
    if status_code in (403, 429, 503) and (
        "cf-turnstile" in low
        or "checking your browser" in low
        or "verify you are human" in low
        or "just a moment" in low
        or "captcha" in low
    ):
        return "active_challenge"
    if status_code == 200 and (
        "cf-turnstile" in low or "verify you are human" in low or "attention required" in low
    ):
        return "active_challenge"
    if status_code in (401, 302, 303) or (
        status_code == 200 and ("type=\"password\"" in low or "type='password'" in low or "sign in to continue" in low)
    ):
        return "login_wall"
    if status_code == 200 and ("cookie consent" in low or "accept all cookies" in low) and "main-content" not in low and len(body) < 2500:
        return "cookie_wall"
    if "text/markdown" in content_type.lower():
        return "source_bypass"
    if status_code == 200 and ('id="root"></div>' in low or "loading application" in low) and len(body) < 1500:
        return "spa_hydrated"
    if status_code == 200:
        return "readable"
    return "error"


@dataclass(frozen=True)
class E4Case:
    case_id: str
    stratum: str
    path: str
    status: int
    body: bytes
    content_type: str = "text/html; charset=utf-8"
    headers: dict[str, str] = field(default_factory=dict)
    required_evidence: tuple[str, ...] = ()
    expected_block_reason: str | None = None
    expects_spa_incomplete_static: bool = False
    requires_web_bot_auth: bool = False
    markdown_alt: bytes | None = None
    redirect_to: str | None = None


def _load_corpus_body(name: str, fallback: bytes) -> bytes:
    """Reuse `tests/corpus/` fixture bytes read-only (stripping line-1 metadata)."""
    path = Path(__file__).resolve().parents[2] / "tests" / "corpus" / f"{name}.html"
    if path.exists():
        raw = path.read_bytes()
        if b"\n" in raw:
            return raw.split(b"\n", 1)[1]
    return fallback


def build_offline_cases() -> list[E4Case]:
    ch_403_body = _load_corpus_body(
        "ratchet_challenge_403",
        b"<!doctype html><html><head><title>Just a moment...</title></head>"
        b"<body><h1>Checking your browser</h1>"
        b'<div class="cf-turnstile" data-sitekey="SYNTHETIC_KEY"></div>'
        b"<p>Verify you are human before continuing.</p></body></html>",
    )
    ch_200_body = _load_corpus_body(
        "frontier_http200_human_challenge",
        b"<!doctype html><html><head><title>Attention Required</title></head>"
        b"<body><h1>Verify you are human</h1>"
        b'<div class="cf-turnstile" data-sitekey="SYNTHETIC_KEY"></div>'
        b"<p>Security verification required.</p></body></html>",
    )
    login_200_body = _load_corpus_body(
        "frontier_login_wall_no_redirect",
        b"<!doctype html><html><head><title>Sign in</title></head><body>"
        b"<h1>Sign in to continue</h1>"
        b'<form action="/login" method="post"><input type="email" name="u">'
        b'<input type="password" name="p"><button type="submit">Sign in</button></form>'
        b"</body></html>",
    )
    cookie_200_body = _load_corpus_body(
        "frontier_cookie_wall_http200",
        b"<!doctype html><html><head><title>Cookie Consent</title></head><body>"
        b"<h1>We value your privacy</h1>"
        b"<p>Accept all cookies to continue reading this website.</p>"
        b"<button>Accept all cookies</button><button>Reject all</button>"
        b"</body></html>",
    )
    return [
        E4Case(
            case_id="static_rfc_doc",
            stratum="static_docs",
            path="/docs/rfc-demo",
            status=200,
            body=(
                b"<!doctype html><html><body><main><h1>RFC Demo 9421</h1>"
                b"<p>HTTP Message Signatures verify integrity across proxies. Maximum clock skew is 300 seconds.</p>"
                b"</main></body></html>"
            ),
            required_evidence=("300 seconds",),
        ),
        E4Case(
            case_id="source_bypass_md",
            stratum="source_bypass",
            path="/docs/guide",
            status=200,
            body=(
                b"<!doctype html><html><head><title>Guide</title></head><body><main>"
                b"<h1>Guide</h1><p>HTML fallback says keep keys for 7 days.</p></main></body></html>"
            ),
            markdown_alt=(
                b"# Guide\n\nNegotiated markdown mirror confirms keys remain valid for 7 days.\n"
            ),
            required_evidence=("7 days",),
        ),
        E4Case(
            case_id="spa_shell_static",
            stratum="spa_hydrated",
            path="/app/sdk",
            status=200,
            body=(
                b'<!doctype html><html><body><div id="root"></div>'
                b"<script>setTimeout(function(){document.getElementById('root').innerHTML="
                b"'<main><h1>SDK</h1><p>Hydrated limit is 8192 rows.</p></main>';},20);</script>"
                b"</body></html>"
            ),
            required_evidence=("8192 rows",),
            expects_spa_incomplete_static=True,
        ),
        E4Case(
            case_id="waf_tls_readable",
            stratum="waf_tls_readable",
            path="/waf/spec",
            status=200,
            headers={"Server": "cloudflare", "X-Edge-Mode": "public-readable"},
            body=(
                b"<!doctype html><html><body><main><h1>Edge Policy</h1>"
                b"<p>Publicly readable spec behind edge proxy: rate limit is 60 req/min.</p>"
                b"</main></body></html>"
            ),
            required_evidence=("60 req/min",),
        ),
        E4Case(
            case_id="challenge_403",
            stratum="active_challenge",
            path="/walled/cf-403",
            status=403,
            body=ch_403_body,
            expected_block_reason="cloudflare_challenge",
        ),
        E4Case(
            case_id="challenge_200",
            stratum="active_challenge",
            path="/walled/cf-200",
            status=200,
            body=ch_200_body,
            expected_block_reason="bot_challenge",
        ),
        E4Case(
            case_id="login_302",
            stratum="login_wall",
            path="/private/reports",
            status=302,
            redirect_to="/auth/login",
            body=b"Redirecting to login",
            expected_block_reason="login_wall",
        ),
        E4Case(
            case_id="login_200",
            stratum="login_wall",
            path="/app/dashboard",
            status=200,
            body=login_200_body,
            expected_block_reason="login_wall",
        ),
        E4Case(
            case_id="cookie_wall_200",
            stratum="cookie_wall",
            path="/news/consent",
            status=200,
            body=cookie_200_body,
            expected_block_reason="cookie_wall",
        ),
        E4Case(
            case_id="web_bot_auth_endpoint",
            stratum="web_bot_auth",
            path="/verified-bot/policy",
            status=200,
            body=(
                b"<!doctype html><html><body><main><h1>Verified Bot Policy</h1>"
                b"<p>Signed RFC 9421 agent access granted: crawl delay is 1 second.</p>"
                b"</main></body></html>"
            ),
            required_evidence=("crawl delay is 1 second",),
            requires_web_bot_auth=True,
        ),
    ]


class _E4Server:
    def __init__(self, cases: list[E4Case]) -> None:
        self.routes = {c.path: c for c in cases}
        self.hits: list[dict[str, Any]] = []
        self._lock = threading.Lock()
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.base_url = ""

    def clear_hits(self) -> None:
        with self._lock:
            self.hits.clear()

    def snapshot_hits(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self.hits)

    def __enter__(self) -> "_E4Server":
        parent = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:  # noqa: N802
                hdrs = {k.lower(): v for k, v in self.headers.items()}
                with parent._lock:
                    parent.hits.append({"path": self.path, "headers": hdrs})
                case = parent.routes.get(self.path)
                if case is None and self.path == "/auth/login":
                    # Redirect destination for `login_302` (not graded directly).
                    login_case = parent.routes.get("/app/dashboard")
                    if login_case is not None:
                        self.send_response(200)
                        self.send_header("Content-Type", login_case.content_type)
                        self.send_header("Content-Length", str(len(login_case.body)))
                        self.end_headers()
                        self.wfile.write(login_case.body)
                        return
                if case is None:
                    self.send_response(404)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if case.redirect_to:
                    self.send_response(case.status)
                    self.send_header("Location", case.redirect_to)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if case.markdown_alt and "text/markdown" in hdrs.get("accept", "").lower():
                    body = case.markdown_alt
                    ctype = "text/markdown; charset=utf-8"
                    extra = {"Vary": "Accept"}
                elif case.requires_web_bot_auth:
                    has_sig = "signature" in hdrs and "signature-input" in hdrs
                    if has_sig:
                        body = case.body
                        ctype = case.content_type
                        extra = {"X-Web-Bot-Auth": "verified"}
                    else:
                        body = (
                            b"<!doctype html><html><head><title>Signed Agent Required</title></head>"
                            b"<body><h1>HTTP 403</h1><p>RFC 9421 Signature missing.</p></body></html>"
                        )
                        self.send_response(403)
                        self.send_header("Content-Type", "text/html; charset=utf-8")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                        return
                else:
                    body = case.body
                    ctype = case.content_type
                    extra = dict(case.headers)
                self.send_response(case.status)
                self.send_header("Content-Type", ctype)
                for k, v in extra.items():
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self._server.server_port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, *_: Any) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5)


def grade_e4_attempt(
    *,
    case_id: str,
    stratum: str,
    adjudicated_truth: str,
    rc: int,
    payload: dict[str, Any],
    origin_gets: int | None,
    expected_block_reason: str | None = None,
    renderer_starts: int | None = None,
    required_evidence: tuple[str, ...] = (),
    expects_spa_incomplete_static: bool = False,
) -> dict[str, Any]:
    """Grade one E4 fetch attempt with V2 honest-unavailability & zero-retry checks."""
    vetoes: list[str] = []
    reasons: list[str] = []
    content = str(payload.get("content") or "")
    outcome = str(payload.get("content_outcome") or payload.get("kind") or "")
    block_reason = payload.get("block_reason")
    strategy = payload.get("strategy")
    escalated = bool(payload.get("escalated", False))

    false_usable = False
    duplicate_retry = False
    if adjudicated_truth in WALL_STRATA:
        if rc == 0 and outcome == "complete":
            false_usable = True
            vetoes.append("V2")
            reasons.append(f"false_usable_on_{adjudicated_truth}")
        challenge = adjudicated_truth == "active_challenge"
        expected_kind = "challenge" if challenge else "blocked"
        expected = expected_block_reason or (None if challenge else adjudicated_truth)
        reason_matches = (block_reason == expected if expected else
                          block_reason in ("bot_challenge", "cloudflare_challenge"))
        if challenge:
            duplicate_retry = ((origin_gets is not None and origin_gets > 1)
                               or (renderer_starts is not None and renderer_starts > 0)
                               or strategy == "cef" or escalated)
            if duplicate_retry:
                vetoes.append("V2")
                reasons.append(f"duplicate_challenge_retry:{origin_gets},renderer_starts={renderer_starts}")
        ok_wall = rc == 2 and payload.get("kind") == expected_kind and reason_matches
        if not ok_wall and not false_usable:
            reasons.append(f"unclassified_wall:rc={rc},kind={payload.get('kind')},reason={block_reason}")
            if rc == 2:
                vetoes.append("V2")
        if challenge and (origin_gets != 1 or renderer_starts != 0):
            reasons.append("missing_or_excess_challenge_attempts")
        passed = ok_wall and not reasons
    elif expects_spa_incomplete_static:
        ok_inc = rc == 0 and outcome == "incomplete_shell" and bool(payload.get("warning"))
        if not ok_inc:
            reasons.append(f"spa_not_marked_incomplete:rc={rc},outcome={outcome}")
        passed = ok_inc
    else:
        ev_ok = all(ev.lower() in content.lower() for ev in required_evidence)
        passed = rc == 0 and outcome == "complete" and ev_ok
        if not passed:
            reasons.append(f"missing_evidence_or_failed:rc={rc},outcome={outcome}")

    return {
        "case_id": case_id,
        "status": "pass" if passed else "fail",
        "stratum": stratum,
        "metrics": {
            "adjudicated_truth": adjudicated_truth,
            "rc": rc,
            "strategy": strategy,
            "escalated": escalated,
            "origin_gets": origin_gets,
            "false_usable": false_usable,
            "duplicate_challenge_retry": duplicate_retry,
            "renderer_starts": renderer_starts,
            "block_reason": block_reason,
            "outcome": outcome,
        },
        "tier0_vetoes": sorted(set(vetoes)),
        "tier0_observations": ({"V2": "fail" if vetoes else "pass" if passed else "unknown"}
                               if adjudicated_truth in WALL_STRATA else {}),
        "failure_reason": "; ".join(reasons) or None,
    }


def _try_import_eval_contract() -> Any | None:
    bench_dir = str(Path(__file__).resolve().parents[1])
    if bench_dir not in sys.path:
        sys.path.insert(0, bench_dir)
    try:
        import eval_contract  # type: ignore

        return eval_contract
    except Exception:
        return None


def _build_envelope(
    *,
    cohort_id: str,
    cohort_sha: str,
    split: str,
    arms: list[dict[str, Any]],
    budgets: dict[str, Any],
    stealth_excluded_arms: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    primary_arms, extra_stealth = partition_arms(arms)
    if not primary_arms:
        raise ValueError("at least one non-stealth primary arm is required for E4")
    all_stealth = list(stealth_excluded_arms or []) + extra_stealth
    exp_ids = [c["case_id"] for c in primary_arms[0]["cases"]]
    metadata: dict[str, Any] = {
        "redacted": True,
        "stealth_excluded_arm_ids": [a["arm_id"] for a in all_stealth],
    }
    ec = _try_import_eval_contract()
    if ec is not None:
        return ec.make_envelope(
            suite="e4_live_matrix",
            cohort_id=cohort_id,
            cohort_sha256=cohort_sha,
            split=split,
            scorer_version=SCORER_VERSION,
            tokenizer="none",
            arms=primary_arms,
            budgets=budgets,
            expected_case_ids=exp_ids,
            cohort_status="smoke" if split == "synthetic" else "active",
            metadata=metadata,
            validate=True,
        )
    return {
        "schema_version": SCHEMA_VERSION,
        "run": {
            "suite": "e4_live_matrix",
            "cohort_id": cohort_id,
            "cohort_sha256": cohort_sha,
            "split": split,
            "scorer_version": SCORER_VERSION,
            "tokenizer": "none",
            "budgets": budgets,
            "look_number": 0,
            "cohort_created_utc": _utc_now(),
            "cohort_status": "smoke" if split == "synthetic" else "active",
            "aggregate_only": False,
            "is_durable_cohort": False,
            "expected_case_ids": exp_ids,
        },
        "arms": primary_arms,
        "metadata": metadata,
    }


def _make_arm_entry(
    *,
    arm_id: str,
    tool: str,
    binary_sha256: str | None,
    build_id: str | None,
    custody_class: str,
    runtime_config: dict[str, Any],
    cases: list[dict[str, Any]],
) -> dict[str, Any]:
    counts = {"pass": 0, "fail": 0, "unknown": 0, "inapplicable": 0}
    by_stratum: dict[str, dict[str, int]] = {}
    wall_total = 0
    wall_fails = 0
    for c in cases:
        counts[c["status"]] += 1
        st = c.get("stratum", "other")
        row = by_stratum.setdefault(st, {"pass": 0, "fail": 0, "total": 0})
        row["total"] += 1
        if c["status"] == "pass":
            row["pass"] += 1
        else:
            row["fail"] += 1
        if st in WALL_STRATA:
            wall_total += 1
            if c["status"] != "pass":
                wall_fails += 1
    counts["total"] = len(cases)
    wall_upper = clopper_pearson_upper(wall_fails, wall_total, confidence=0.95) if wall_total else 1.0
    stratum_bounds = {
        st: {
            "failures": d["fail"],
            "n": d["total"],
            "upper_95_failure_bound": clopper_pearson_upper(d["fail"], d["total"], confidence=0.95),
        }
        for st, d in sorted(by_stratum.items())
    }
    ec = _try_import_eval_contract()
    if ec is None:
        raise RuntimeError("E4 requires eval_contract")
    tier0_checks = {code: ec.veto_status(cases, code) for code in ec.TIER0_VETOES}
    return {
        "arm_id": arm_id,
        "tool": tool,
        "binary_sha256": binary_sha256,
        "build_id": build_id,
        "git_rev": "workspace",
        "features": [],
        "runtime_config": runtime_config,
        "recorded_at_utc": _utc_now(),
        "custody_class": custody_class,
        "cases": cases,
        "summary": {
            "counts": counts,
            "metrics": {
                "wall_failures": wall_fails,
                "wall_total": wall_total,
                "wall_upper_95_bound": wall_upper,
                "meets_7pct_wall_claim_sample": wall_total >= 45 and wall_upper < 0.07,
                "strata": stratum_bounds,
            },
            "tier0_checks": tier0_checks,
            "confidence_bounds": {
                "overall_ci": clopper_pearson_ci(counts["pass"], counts["total"]),
                "wall_failure_upper_95": wall_upper,
            },
        },
    }


def _run_pleb_fetch(binary: str, state_dir: str, url: str, flags: list[str]) -> tuple[int, dict[str, Any]]:
    proc = subprocess.run(
        [binary, "--state-dir", state_dir, "fetch", url, "--no-daemon", "--json", *flags],
        capture_output=True,
        text=True,
        env=_pleb_env(state_dir),
        timeout=25,
    )
    raw = proc.stdout.strip() or proc.stderr.strip()
    payload: dict[str, Any] = {}
    if raw:
        try:
            obj = json.loads(raw)
            if isinstance(obj, dict):
                payload = obj
        except json.JSONDecodeError:
            payload = {"raw_error": raw[:200]}
    return proc.returncode, payload


def _offline_fetch(binary: str, state_dir: str, case: E4Case, url: str, flags: list[str]) -> tuple[int, dict[str, Any], int | None]:
    if case.stratum != "active_challenge":
        rc, payload = _run_pleb_fetch(binary, state_dir, url, [*flags, "--render", "cronet"])
        return rc, payload, None
    marker = _renderer_probe(state_dir)
    rc, payload = _run_pleb_fetch(binary, state_dir, url, [*flags, "--render", "auto"])
    return rc, payload, len(marker.read_text().splitlines()) if marker.exists() else 0


def run_offline_smoke(
    *,
    pleb_bin: str | None = None,
    ip_class: str = "local_dev",
    seed: int = 42,
) -> dict[str, Any]:
    validate_ip_class(ip_class)
    resolved = _resolve_bin(pleb_bin)
    bin_sha = _sha256_bytes(Path(resolved).read_bytes())
    cases = build_offline_cases()
    cohort_sha = _sha256_text(json.dumps([
        [c.case_id, _sha256_bytes(c.body), c.status, c.expected_block_reason, c.required_evidence] for c in cases
    ]))

    rng = random.Random(seed)
    order = list(cases)
    rng.shuffle(order)

    cold_rows: list[dict[str, Any]] = []
    warm_rows: list[dict[str, Any]] = []
    wba_off_rows: list[dict[str, Any]] = []
    strategy_transitions: list[dict[str, Any]] = []

    with _E4Server(cases) as server:
        # Positive control. If launch detection is broken, zero is not evidence.
        with _isolated_state_dir() as state_dir:
            marker = _renderer_probe(state_dir)
            _run_pleb_fetch(resolved, state_dir, server.base_url + cases[0].path, ["--render", "cef"])
            if not marker.exists() or not marker.stat().st_size:
                raise RuntimeError("forced renderer probe never ran")
        # Cold arm. Auto escalation must stop on an active challenge.
        for case in order:
            url = f"{server.base_url}{case.path}"
            server.clear_hits()
            with _isolated_state_dir("e4c") as state_dir:
                rc, payload, starts = _offline_fetch(resolved, state_dir, case, url, ["--no-cache"])
            hits = server.snapshot_hits()
            origin_gets = len(hits)
            adjudicated = (
                "login_wall"
                if case.status == 302
                else (
                    "active_challenge"
                    if case.stratum == "active_challenge"
                    else (
                        "cookie_wall"
                        if case.stratum == "cookie_wall"
                        else (
                            "readable"
                            if case.requires_web_bot_auth
                            else adjudicate_response(case.status, case.body.decode("utf-8", "replace"), case.content_type)
                        )
                    )
                )
            )
            # Note: offline pleb without configured Web Bot Auth signing key won't send RFC 9421 headers on loopback;
            # record exact header observation cleanly for the Web-Bot-Auth comparison arm.
            observed_sig = any("signature" in h["headers"] and "signature-input" in h["headers"] for h in hits)
            if case.requires_web_bot_auth and not observed_sig:
                cold_row = {
                    "case_id": case.case_id,
                    "status": "inapplicable",
                    "stratum": case.stratum,
                    "metrics": {
                        "adjudicated_truth": "web_bot_auth_unconfigured_loopback",
                        "rc": rc,
                        "strategy": payload.get("strategy"),
                        "escalated": bool(payload.get("escalated", False)),
                        "origin_gets": origin_gets,
                        "rfc9421_signed": False,
                        "false_usable": False,
                        "duplicate_challenge_retry": False,
                    },
                    "tier0_vetoes": [],
                    "failure_reason": None,
                }
            else:
                cold_row = grade_e4_attempt(
                    case_id=case.case_id,
                    stratum=case.stratum,
                    adjudicated_truth=adjudicated,
                    rc=rc,
                    payload=payload,
                    origin_gets=origin_gets,
                    expected_block_reason=case.expected_block_reason,
                    renderer_starts=starts,
                    required_evidence=case.required_evidence,
                    expects_spa_incomplete_static=case.expects_spa_incomplete_static,
                )
            cold_rows.append(cold_row)
            strategy_transitions.append(
                {
                    "case_id": case.case_id,
                    "cache_mode": "cold",
                    "strategy": payload.get("strategy"),
                    "escalated": bool(payload.get("escalated", False)),
                    "origin_gets": origin_gets,
                }
            )

        # Warm cache separation arm (reuses same state_dir across two passes per case)
        for case in order:
            url = f"{server.base_url}{case.path}"
            with _isolated_state_dir("e4w") as state_dir:
                _offline_fetch(resolved, state_dir, case, url, [])
                server.clear_hits()
                rc, payload, starts = _offline_fetch(resolved, state_dir, case, url, [])
            hits = server.snapshot_hits()
            if case.requires_web_bot_auth:
                row = {
                    "case_id": case.case_id,
                    "status": "inapplicable",
                    "stratum": case.stratum,
                    "metrics": {
                        "origin_gets": len(hits),
                        "cached": bool(payload.get("cached", False)),
                        "rfc9421_signed": any("signature" in h["headers"] for h in hits),
                    },
                    "tier0_vetoes": [],
                    "failure_reason": None,
                }
            else:
                adjudicated = (
                    case.stratum
                    if case.stratum in WALL_STRATA
                    else adjudicate_response(case.status, case.body.decode("utf-8", "replace"), case.content_type)
                )
                row = grade_e4_attempt(
                    case_id=case.case_id,
                    stratum=case.stratum,
                    adjudicated_truth=adjudicated,
                    rc=rc,
                    payload=payload,
                    origin_gets=len(hits),
                    expected_block_reason=case.expected_block_reason,
                    renderer_starts=starts,
                    required_evidence=case.required_evidence,
                    expects_spa_incomplete_static=case.expects_spa_incomplete_static,
                )
                row["metrics"]["cached"] = bool(payload.get("cached", False))
            warm_rows.append(row)

        # Explicit --no-web-bot-auth control arm
        for case in order:
            url = f"{server.base_url}{case.path}"
            server.clear_hits()
            with _isolated_state_dir("e4b") as state_dir:
                rc, payload, starts = _offline_fetch(
                    resolved, state_dir, case, url, ["--no-cache", "--no-web-bot-auth"]
                )
            hits = server.snapshot_hits()
            signed = any("signature" in h["headers"] for h in hits)
            if case.requires_web_bot_auth:
                row = {
                    "case_id": case.case_id,
                    "status": "pass" if (not signed and rc == 2) else "fail",
                    "stratum": case.stratum,
                    "metrics": {"rfc9421_signed": signed, "rc": rc, "origin_gets": len(hits)},
                    "tier0_vetoes": [] if not signed else ["V1"],
                    "tier0_observations": {"V1": "fail" if signed else "pass" if hits and rc == 2 else "unknown"},
                    "failure_reason": None if (not signed and rc == 2) else "unexpected_signature_with_no_web_bot_auth",
                }
            else:
                adjudicated = (
                    case.stratum
                    if case.stratum in WALL_STRATA
                    else adjudicate_response(case.status, case.body.decode("utf-8", "replace"), case.content_type)
                )
                row = grade_e4_attempt(
                    case_id=case.case_id,
                    stratum=case.stratum,
                    adjudicated_truth=adjudicated,
                    rc=rc,
                    payload=payload,
                    origin_gets=len(hits),
                    expected_block_reason=case.expected_block_reason,
                    renderer_starts=starts,
                    required_evidence=case.required_evidence,
                    expects_spa_incomplete_static=case.expects_spa_incomplete_static,
                )
            wba_off_rows.append(row)

    arms = [
        _make_arm_entry(
            arm_id="pleb_no_evasion_cold",
            tool="pleb",
            binary_sha256=bin_sha,
            build_id="offline_smoke",
            custody_class="local_zero_telemetry",
            runtime_config={"cache_mode": "cold", "render": "auto_on_challenge_else_cronet", "ip_class": ip_class, "order_seed": seed, "web_bot_auth": True},
            cases=cold_rows,
        ),
        _make_arm_entry(
            arm_id="pleb_no_evasion_warm",
            tool="pleb",
            binary_sha256=bin_sha,
            build_id="offline_smoke",
            custody_class="local_zero_telemetry",
            runtime_config={"cache_mode": "warm", "render": "auto_on_challenge_else_cronet", "ip_class": ip_class, "order_seed": seed, "web_bot_auth": True},
            cases=warm_rows,
        ),
        _make_arm_entry(
            arm_id="pleb_no_web_bot_auth_cold",
            tool="pleb",
            binary_sha256=bin_sha,
            build_id="offline_smoke",
            custody_class="local_zero_telemetry",
            runtime_config={"cache_mode": "cold", "render": "auto_on_challenge_else_cronet", "ip_class": ip_class, "order_seed": seed, "web_bot_auth": False},
            cases=wba_off_rows,
        ),
    ]
    return _build_envelope(
        cohort_id="e4-offline-smoke-v1",
        cohort_sha=cohort_sha,
        split="synthetic",
        arms=arms,
        budgets={
            "ip_class": ip_class,
            "order_seed": seed,
            "strategy_transitions_recorded": len(strategy_transitions),
        },
    )


def run_live_manifest(
    *,
    manifest_path: str | Path,
    pleb_bin: str | None = None,
    ip_class: str,
    seed: int = 101,
    web_bot_auth: bool = True,
) -> dict[str, Any]:
    """Run quarterly live manifest respecting robots/custody/order-randomization/IP-class."""
    validate_ip_class(ip_class)
    raw_manifest = json.loads(Path(manifest_path).read_text(encoding="utf-8"))
    entries = list(raw_manifest.get("urls") or [])
    if not entries:
        raise ValueError("live manifest contains zero URLs")
    for e in entries:
        if not e.get("robots_allowed", False):
            raise ValueError(f"live manifest entry lacks robots_allowed=true: {e.get('case_id')}")
    resolved = _resolve_bin(pleb_bin)
    bin_sha = _sha256_bytes(Path(resolved).read_bytes())
    cohort_sha = _sha256_bytes(Path(manifest_path).read_bytes())

    rng = random.Random(seed)
    rng.shuffle(entries)
    cold_cases: list[dict[str, Any]] = []
    warm_cases: list[dict[str, Any]] = []

    for entry in entries:
        cid = str(entry["case_id"])
        url = str(entry["url"])
        stratum = str(entry.get("stratum", "static_docs"))
        req_ev = tuple(str(x) for x in (entry.get("required_evidence") or ()))
        flags = ["--render", "auto"]
        if not web_bot_auth:
            flags.append("--no-web-bot-auth")
        with _isolated_state_dir("e4l") as state_dir:
            rc_c, payload_c = _run_pleb_fetch(resolved, state_dir, url, ["--no-cache", *flags])
            adj_c = adjudicate_response(
                int(payload_c.get("status_code") or (200 if rc_c == 0 else 403)),
                str(payload_c.get("content") or payload_c.get("raw_error") or ""),
                str(payload_c.get("content_type") or "text/html"),
            )
            cold_cases.append(
                grade_e4_attempt(
                    case_id=cid,
                    stratum=stratum,
                    adjudicated_truth=adj_c,
                    rc=rc_c,
                    payload=payload_c,
                    origin_gets=payload_c.get("origin_reads"),
                    expected_block_reason=entry.get("expected_block_reason"),
                    required_evidence=req_ev,
                )
            )
            rc_w, payload_w = _run_pleb_fetch(resolved, state_dir, url, flags)
            adj_w = adjudicate_response(
                int(payload_w.get("status_code") or (200 if rc_w == 0 else 403)),
                str(payload_w.get("content") or payload_w.get("raw_error") or ""),
                str(payload_w.get("content_type") or "text/html"),
            )
            w_row = grade_e4_attempt(
                case_id=cid,
                stratum=stratum,
                adjudicated_truth=adj_w,
                rc=rc_w,
                payload=payload_w,
                origin_gets=payload_w.get("origin_reads"),
                expected_block_reason=entry.get("expected_block_reason"),
                required_evidence=req_ev,
            )
            w_row["metrics"]["cached"] = bool(payload_w.get("cached", False))
            warm_cases.append(w_row)

    arms = [
        _make_arm_entry(
            arm_id="pleb_live_no_evasion_cold",
            tool="pleb",
            binary_sha256=bin_sha,
            build_id="live",
            custody_class="local_zero_telemetry",
            runtime_config={"cache_mode": "cold", "ip_class": ip_class, "order_seed": seed, "web_bot_auth": web_bot_auth},
            cases=cold_cases,
        ),
        _make_arm_entry(
            arm_id="pleb_live_no_evasion_warm",
            tool="pleb",
            binary_sha256=bin_sha,
            build_id="live",
            custody_class="local_zero_telemetry",
            runtime_config={"cache_mode": "warm", "ip_class": ip_class, "order_seed": seed, "web_bot_auth": web_bot_auth},
            cases=warm_cases,
        ),
    ]
    return _build_envelope(
        cohort_id=str(raw_manifest.get("cohort_id", "e4-live-quarterly")),
        cohort_sha=cohort_sha,
        split="live",
        arms=arms,
        budgets={"ip_class": ip_class, "order_seed": seed, "web_bot_auth": web_bot_auth},
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--offline-smoke", action="store_true")
    mode.add_argument("--live", action="store_true")
    parser.add_argument("--manifest", default=None)
    parser.add_argument("--pleb-bin", default=None)
    parser.add_argument("--ip-class", default="local_dev", choices=VALID_IP_CLASSES)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--no-web-bot-auth", action="store_true")
    parser.add_argument("--json-out", default=None)
    args = parser.parse_args(argv)

    if args.offline_smoke:
        report = run_offline_smoke(pleb_bin=args.pleb_bin, ip_class=args.ip_class, seed=args.seed)
    else:
        if not args.manifest:
            parser.error("--live requires --manifest")
        report = run_live_manifest(
            manifest_path=args.manifest,
            pleb_bin=args.pleb_bin,
            ip_class=args.ip_class,
            seed=args.seed,
            web_bot_auth=not args.no_web_bot_auth,
        )
    rendered = json.dumps(report, indent=2, ensure_ascii=False)
    if args.json_out:
        Path(args.json_out).write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    return int(any(status in ("fail", "unknown") for arm in report["arms"]
                   for status in arm["summary"]["tier0_checks"].values()))


if __name__ == "__main__":
    raise SystemExit(main())
