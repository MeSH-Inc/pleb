"""Shared stdlib-only helpers for the E1 evaluation suite.

Zero third-party dependencies required. Uses `tiktoken:o200k_base` when
installed and falls back to `ceil(utf8_bytes / 4)`, always recording which
tokenizer ran. Never touches `~/.pleb`.
"""
from __future__ import annotations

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
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Iterator

SCHEMA_VERSION = "pleb-eval-v1"
_SEQ = itertools.count(1)
_WS_RE = re.compile(r"\s+")

_SENSITIVE_ENV_KEYS = (
    "PLEB_HOME",
    "PLEB_PROXY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "BRAVE_API_KEY",
    "TAVILY_API_KEY",
    "SERPER_API_KEY",
    "EXA_API_KEY",
    "FIRECRAWL_API_KEY",
    "JINA_API_KEY",
    "PLEB_CDP_URL",
)

FORBIDDEN_HEADER_VALUES = (
    "set-cookie",
)


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def normalize_ws(text: str) -> str:
    return _WS_RE.sub(" ", text).strip()


def resolve_pleb_bin(explicit: str | None = None) -> str:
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
def isolated_state_dir(prefix: str = "e1") -> Iterator[str]:
    """Allocate a short-path 0o700 temp dir (< 100 B for Unix `sun_path`)."""
    seq = next(_SEQ)
    base = Path("/tmp")
    path = base / f"pleb-t-{prefix}-{os.getpid()}-{seq}-{os.urandom(3).hex()}"
    path.mkdir(mode=0o700, parents=False, exist_ok=False)
    os.chmod(path, 0o700)
    resolved = str(path)
    if len(resolved.encode("utf-8")) >= 96:
        shutil.rmtree(path, ignore_errors=True)
        raise RuntimeError(f"state dir path exceeds Unix socket ceiling: {resolved}")
    try:
        yield resolved
    finally:
        shutil.rmtree(path, ignore_errors=True)


def pleb_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ)
    for key in _SENSITIVE_ENV_KEYS:
        env.pop(key, None)
    env["PLEB_NO_HOME_CEF"] = "1"
    env["NO_COLOR"] = "1"
    if extra:
        env.update(extra)
    return env


class TokenCounter:
    """Count caller-visible tokens with o200k_base when available, else UTF-8/4."""

    def __init__(self) -> None:
        try:
            import tiktoken  # type: ignore

            self._enc = tiktoken.get_encoding("o200k_base")
            self.name = "tiktoken:o200k_base"
        except Exception:
            self._enc = None
            self.name = "fallback:ceil(utf8_bytes/4)"

    def count(self, text: str) -> int:
        if self._enc is not None:
            return len(self._enc.encode(text, disallowed_special=()))
        return (len(text.encode("utf-8")) + 3) // 4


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
    if m == -math.inf:
        return 0.0
    return min(1.0, math.exp(m) * sum(math.exp(lp - m) for lp in logs))


def _binom_sf(k: int, n: int, p: float) -> float:
    """P(X >= k) for X ~ Binomial(n, p)."""
    if k <= 0:
        return 1.0
    if k > n:
        return 0.0
    logs = [_log_binom_pmf(i, n, p) for i in range(k, n + 1)]
    m = max(logs)
    if m == -math.inf:
        return 0.0
    return min(1.0, math.exp(m) * sum(math.exp(lp - m) for lp in logs))


def clopper_pearson_ci(
    successes: int, total: int, confidence: float = 0.95
) -> dict[str, float | int]:
    """Exact two-sided Clopper-Pearson binomial CI using stdlib log-PMF bisection."""
    if total < 0 or successes < 0 or successes > total:
        raise ValueError(f"invalid binomial counts: {successes}/{total}")
    if not (0.0 < confidence < 1.0):
        raise ValueError(f"invalid confidence: {confidence}")
    if total == 0:
        return {"k": 0, "n": 0, "rate": 0.0, "lower": 0.0, "upper": 1.0, "confidence": confidence}
    alpha = 1.0 - confidence
    tail = alpha / 2.0
    if successes == 0:
        lower = 0.0
    else:
        lo, hi = 0.0, 1.0
        for _ in range(64):
            mid = (lo + hi) / 2.0
            if _binom_sf(successes, total, mid) < tail:
                lo = mid
            else:
                hi = mid
        lower = lo
    if successes == total:
        upper = 1.0
    else:
        lo, hi = 0.0, 1.0
        for _ in range(64):
            mid = (lo + hi) / 2.0
            if _binom_cdf(successes, total, mid) > tail:
                lo = mid
            else:
                hi = mid
        upper = hi
    return {
        "k": successes,
        "n": total,
        "rate": successes / total,
        "lower": lower,
        "upper": upper,
        "confidence": confidence,
    }


def clopper_pearson_one_sided_upper(
    failures: int, total: int, confidence: float = 0.95
) -> float:
    """Exact one-sided upper bound p_U with P(X <= failures | p_U) = 1 - confidence."""
    if total <= 0:
        return 1.0
    if failures >= total:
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


def clopper_pearson_one_sided_lower(
    successes: int, total: int, confidence: float = 0.95
) -> float:
    """Exact one-sided lower bound p_L with P(X >= successes | p_L) = 1 - confidence."""
    if total <= 0 or successes <= 0:
        return 0.0
    if successes > total:
        raise ValueError("successes must be <= total")
    alpha = 1.0 - confidence
    if successes == total:
        return alpha ** (1.0 / total)
    lo, hi = 0.0, 1.0
    for _ in range(64):
        mid = (lo + hi) / 2.0
        if _binom_sf(successes, total, mid) < alpha:
            lo = mid
        else:
            hi = mid
    return lo


def cohens_kappa(labels_a: list[str], labels_b: list[str]) -> float:
    """Compute exact Cohen's kappa between two aligned categorical sequences."""
    if len(labels_a) != len(labels_b):
        raise ValueError("label sequences must have equal length")
    n = len(labels_a)
    if n == 0:
        return 0.0
    po = sum(1 for a, b in zip(labels_a, labels_b) if a == b) / n
    categories = set(labels_a) | set(labels_b)
    pe = sum(
        (labels_a.count(c) / n) * (labels_b.count(c) / n) for c in categories
    )
    if abs(1.0 - pe) < 1e-12:
        return 1.0 if abs(po - 1.0) < 1e-12 else 0.0
    return (po - pe) / (1.0 - pe)


def run_pleb(
    binary: str,
    state_dir: str,
    args: list[str],
    *,
    env_extra: dict[str, str] | None = None,
    stdin_text: str | None = None,
    timeout: int = 30,
) -> tuple[int, str, str, float]:
    cmd = [binary, "--state-dir", state_dir, *args]
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        input=stdin_text,
        capture_output=True,
        text=True,
        env=pleb_env(env_extra),
        timeout=timeout,
    )
    ms = (time.perf_counter() - t0) * 1000.0
    return proc.returncode, proc.stdout, proc.stderr, ms


def parse_json_payload(raw: str) -> dict[str, Any]:
    raw = raw.strip()
    if not raw:
        return {}
    obj = json.loads(raw)
    if isinstance(obj, dict):
        return obj
    raise ValueError(f"expected JSON object, got {type(obj).__name__}")


def git_rev_for_cwd(cwd: Path | None = None) -> str:
    try:
        out = subprocess.check_output(
            ["git", "rev-parse", "--short=12", "HEAD"],
            cwd=str(cwd or Path(__file__).resolve().parents[2]),
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=5,
        )
        return out.strip()
    except Exception:
        return "unknown"


def collect_arm_provenance(
    arm_id: str,
    binary: str | None,
    *,
    tool: str = "pleb",
    custody_class: str = "local_zero_telemetry",
    runtime_config: dict[str, Any] | None = None,
) -> dict[str, Any]:
    bin_sha: str | None = None
    build_id: str | None = None
    features: list[str] = []
    if binary:
        resolved = resolve_pleb_bin(binary)
        bin_sha = sha256_bytes(Path(resolved).read_bytes())
        if tool == "pleb":
            try:
                with isolated_state_dir("prov") as state_dir:
                    rc, out, _, _ = run_pleb(resolved, state_dir, ["status", "--json"], timeout=10)
                    if rc == 0:
                        status = parse_json_payload(out)
                        build_id = status.get("version") or (
                            (status.get("daemon") or {}).get("build_id") or "unknown"
                        )
                        if status.get("cronet_enabled"):
                            features.append("cronet")
            except Exception:
                build_id = "unknown"
    return {
        "arm_id": arm_id,
        "tool": tool,
        "binary_sha256": bin_sha,
        "build_id": build_id,
        "git_rev": git_rev_for_cwd(),
        "features": features,
        "runtime_config": dict(runtime_config or {}),
        "recorded_at_utc": utc_now_iso(),
        "custody_class": custody_class,
    }


def _try_import_eval_contract() -> Any | None:
    try:
        import eval_contract  # type: ignore

        return eval_contract
    except Exception:
        bench_dir = str(Path(__file__).resolve().parents[1])
        if bench_dir not in sys.path:
            sys.path.insert(0, bench_dir)
        try:
            import eval_contract  # type: ignore

            return eval_contract
        except Exception:
            return None


def make_arm_record(
    provenance: dict[str, Any],
    cases: list[dict[str, Any]],
    *,
    summary_metrics: dict[str, Any] | None = None,
    tier0_checks: dict[str, str] | None = None,
    confidence_bounds: dict[str, Any] | None = None,
) -> dict[str, Any]:
    counts = {"pass": 0, "fail": 0, "unknown": 0, "inapplicable": 0}
    triggered: set[str] = set()
    for c in cases:
        counts[c["status"]] = counts.get(c["status"], 0) + 1
        for v in c.get("tier0_vetoes") or []:
            triggered.add(v)
    counts["total"] = len(cases)
    checks: dict[str, str] = {}
    for code in ("V1", "V2", "V3", "V4"):
        if tier0_checks and code in tier0_checks:
            checks[code] = tier0_checks[code]
        elif code in triggered:
            checks[code] = "fail"
        else:
            checks[code] = "inapplicable"
    return {
        **provenance,
        "cases": list(cases),
        "summary": {
            "counts": counts,
            "metrics": dict(summary_metrics or {}),
            "tier0_checks": checks,
            "confidence_bounds": dict(confidence_bounds or {}),
        },
    }


def build_envelope(
    *,
    suite: str,
    cohort_id: str,
    cohort_sha256: str,
    split: str,
    scorer_version: str,
    tokenizer: str,
    budgets: dict[str, Any],
    arms: list[dict[str, Any]],
    cases: list[dict[str, Any]] | None = None,
    summary: dict[str, Any] | None = None,
    tier0_checks: dict[str, str] | None = None,
    confidence_bounds: dict[str, Any] | None = None,
    look_number: int = 0,
    cohort_status: str = "active",
    aggregate_only: bool = False,
    is_durable_cohort: bool = False,
    expected_case_ids: list[str] | None = None,
    cohort_storage_path: str | None = None,
    metadata: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Build an exact `pleb-eval-v1` envelope matching `bench/eval_contract.py`."""
    built_arms: list[dict[str, Any]] = []
    if cases is not None and len(arms) == 1 and "summary" not in arms[0]:
        built_arms.append(
            make_arm_record(
                arms[0],
                cases,
                summary_metrics=summary,
                tier0_checks=tier0_checks,
                confidence_bounds=confidence_bounds,
            )
        )
    else:
        built_arms = [dict(a) for a in arms]

    exp_ids = expected_case_ids
    if exp_ids is None and built_arms:
        exp_ids = [c["case_id"] for c in built_arms[0].get("cases", [])]

    ec = _try_import_eval_contract()
    if ec is not None:
        return ec.make_envelope(
            suite=suite,
            cohort_id=cohort_id,
            cohort_sha256=cohort_sha256,
            split=split,
            scorer_version=scorer_version,
            tokenizer=tokenizer,
            arms=built_arms,
            budgets=budgets,
            look_number=look_number,
            expected_case_ids=exp_ids,
            cohort_status=cohort_status,
            aggregate_only=aggregate_only,
            is_durable_cohort=is_durable_cohort,
            cohort_storage_path=cohort_storage_path,
            metadata=metadata if metadata is not None else {"redacted": True},
            validate=True,
        )

    run: dict[str, Any] = {
        "suite": suite,
        "cohort_id": cohort_id,
        "cohort_sha256": cohort_sha256,
        "split": split,
        "scorer_version": scorer_version,
        "tokenizer": tokenizer,
        "budgets": dict(budgets),
        "look_number": look_number,
        "cohort_created_utc": utc_now_iso(),
        "cohort_status": cohort_status,
        "aggregate_only": bool(aggregate_only),
        "is_durable_cohort": bool(is_durable_cohort),
    }
    if exp_ids is not None:
        run["expected_case_ids"] = list(exp_ids)
    if cohort_storage_path is not None:
        run["cohort_storage_path"] = str(cohort_storage_path)
    return {
        "schema_version": SCHEMA_VERSION,
        "run": run,
        "arms": built_arms,
        "metadata": dict(metadata if metadata is not None else {"redacted": True}),
    }


@dataclass
class RouteResponse:
    status: int = 200
    body: bytes = b""
    content_type: str = "text/html; charset=utf-8"
    headers: dict[str, str] = field(default_factory=dict)


class LocalFixtureServer:
    """Hermetic loopback HTTP server recording every request and headers."""

    def __init__(self) -> None:
        self.routes: dict[str, RouteResponse] = {}
        self.requests: list[dict[str, Any]] = []
        self._lock = threading.Lock()
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.base_url = ""

    def set(
        self,
        path: str,
        body: bytes | str,
        *,
        status: int = 200,
        content_type: str = "text/html; charset=utf-8",
        headers: dict[str, str] | None = None,
    ) -> None:
        raw = body.encode("utf-8") if isinstance(body, str) else body
        self.routes[path] = RouteResponse(
            status=status,
            body=raw,
            content_type=content_type,
            headers=dict(headers or {}),
        )

    def clear_routes(self) -> None:
        self.routes.clear()

    def clear_requests(self) -> None:
        with self._lock:
            self.requests.clear()

    def snapshot_requests(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self.requests)

    def __enter__(self) -> "LocalFixtureServer":
        parent = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:  # noqa: N802
                with parent._lock:
                    parent.requests.append(
                        {
                            "path": self.path,
                            "headers": {k.lower(): v for k, v in self.headers.items()},
                        }
                    )
                route = parent.routes.get(self.path)
                if route is None:
                    body = b"not found"
                    self.send_response(404)
                    self.send_header("Content-Type", "text/plain; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_response(route.status)
                self.send_header("Content-Type", route.content_type)
                for k, v in route.headers.items():
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(route.body)))
                self.end_headers()
                self.wfile.write(route.body)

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
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None


def check_offline_mode_legal(mode: str, render_flag: str | None) -> None:
    """Enforce `docs/61 §5 E1a`: no offline `--render cef` on frozen top-level bytes."""
    if mode in ("static_single_shot", "static_2turn") and render_flag in ("cef", "auto"):
        raise ValueError(
            f"illegal offline render flag {render_flag!r} for mode {mode!r}; "
            "frozen top-level HTML lacks subresources for CEF (use --section, --find, --reveal only)"
        )
