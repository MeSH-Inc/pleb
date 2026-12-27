"""Shared stdlib helpers for E3 evaluation harnesses.

Guarantees isolated `/tmp/pleb-t-<pid>-<seq>` state directories (never touching
`~/.pleb`), `PLEB_NO_HOME_CEF=1`, optional `tiktoken:o200k_base` with explicit
`fallback:ceil(utf8_bytes/4)` reporting, and `pleb-eval-v1` envelope output.
"""

from __future__ import annotations

import hashlib
import http.server
import itertools
import json
import os
import shutil
import subprocess
import sys
import threading
import time
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterator

SCHEMA_VERSION = "pleb-eval-v1"
REPO_ROOT = Path(__file__).resolve().parents[2]
_STATE_SEQ = itertools.count(1)


class TokenCounter:
    """Count tokens using tiktoken:o200k_base when available, else ceil(utf8_bytes/4)."""

    def __init__(self, prefer_tiktoken: bool = True) -> None:
        self._enc = None
        self.name = "fallback:ceil(utf8_bytes/4)"
        if prefer_tiktoken:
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


@contextmanager
def isolated_state_dir(prefix: str = "pleb-t") -> Iterator[Path]:
    """Allocate a short-path 0700 temp dir under /tmp below sun_path limits."""
    while True:
        path = Path(f"/tmp/pleb-t-{os.getpid()}-{next(_STATE_SEQ)}")
        try:
            path.mkdir(mode=0o700)
            break
        except FileExistsError:
            continue
    try:
        yield path
    finally:
        shutil.rmtree(path, ignore_errors=True)


def pleb_env(state_dir: Path) -> dict[str, str]:
    """Minimal isolated environment that never touches ~/.pleb or host CEF/Keychain."""
    state_str = str(state_dir)
    return {
        "HOME": state_str,
        "PLEB_HOME": state_str,
        "PLEB_NO_HOME_CEF": "1",
        "PLEB_NO_KEYCHAIN": "1",
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LANG": os.environ.get("LANG", "C.UTF-8"),
        "TMPDIR": "/tmp",
    }


def resolve_pleb_binary(pleb_bin: str | Path | None = None) -> Path:
    if pleb_bin is not None:
        raw = str(pleb_bin)
        found = shutil.which(raw) or raw
        path = Path(found).resolve()
        if not path.is_file():
            raise FileNotFoundError(f"pleb binary not found: {pleb_bin}")
        return path
    found = shutil.which("pleb")
    if not found:
        raise FileNotFoundError("pleb binary not found on PATH; pass --pleb-bin")
    return Path(found).resolve()


def file_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def bytes_sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def git_rev(cwd: Path = REPO_ROOT) -> str:
    try:
        proc = subprocess.run(
            ["git", "rev-parse", "--short=12", "HEAD"],
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=5,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()
    except Exception:
        pass
    return "unknown"


def collect_arm_provenance(
    pleb_bin: Path | None,
    *,
    arm_id: str = "pleb",
    tool: str = "pleb",
    features: list[str] | None = None,
    runtime_config: dict[str, Any] | None = None,
    custody_class: str = "local_zero_telemetry",
) -> dict[str, Any]:
    binary_sha: str | None = file_sha256(pleb_bin) if pleb_bin and pleb_bin.is_file() else None
    build_id: str | None = None
    if pleb_bin and pleb_bin.is_file():
        try:
            with isolated_state_dir() as state:
                proc = subprocess.run(
                    [str(pleb_bin), "--version"], capture_output=True, text=True,
                    timeout=5, env=pleb_env(state),
                )
            if proc.returncode == 0 and proc.stdout.strip():
                build_id = proc.stdout.strip()
        except Exception:
            pass
    default_cfg: dict[str, Any] = {"no_daemon": True, "no_home_cef": True}
    if tool != "pleb" and binary_sha is None:
        default_cfg["adapter"] = "python_baseline"
    return {
        "arm_id": arm_id,
        "tool": tool,
        "binary_sha256": binary_sha,
        "build_id": build_id,
        "git_rev": git_rev(),
        "features": list(features or []),
        "runtime_config": dict(runtime_config if runtime_config is not None else default_cfg),
        "recorded_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "custody_class": custody_class,
    }


def run_pleb_fetch(
    pleb_bin: Path,
    state_dir: Path,
    url: str,
    extra_args: list[str],
    *,
    counter: TokenCounter,
    timeout: float = 30.0,
) -> dict[str, Any]:
    """Run `pleb --state-dir <dir> fetch <url> --no-daemon --no-cache --json ...`."""
    cmd = [
        str(pleb_bin),
        "--state-dir",
        str(state_dir),
        "fetch",
        url,
        "--no-daemon",
        "--no-cache",
        "--json",
        *extra_args,
    ]
    start = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            env=pleb_env(state_dir),
            capture_output=True,
            stdin=subprocess.DEVNULL,
            timeout=timeout,
        )
        elapsed_ms = (time.monotonic() - start) * 1000.0
        stdout_text = proc.stdout.decode("utf-8", errors="replace")
        stderr_text = proc.stderr.decode("utf-8", errors="replace")
        returncode = proc.returncode
    except subprocess.TimeoutExpired as exc:
        elapsed_ms = (time.monotonic() - start) * 1000.0
        stdout_text = (exc.stdout or b"").decode("utf-8", errors="replace")
        stderr_text = (exc.stderr or b"").decode("utf-8", errors="replace")
        returncode = -1

    raw_json_stream = stdout_text if returncode == 0 else stderr_text
    payload: dict[str, Any] = {}
    if raw_json_stream.strip():
        try:
            parsed = json.loads(raw_json_stream)
            if isinstance(parsed, dict):
                payload = parsed
        except json.JSONDecodeError:
            payload = {"raw_parse_error": raw_json_stream[:300]}

    total_bytes = len(stdout_text.encode("utf-8")) + len(stderr_text.encode("utf-8"))
    total_tokens = counter.count(stdout_text) + counter.count(stderr_text)
    return {
        "cmd": cmd,
        "returncode": returncode,
        "stdout": stdout_text,
        "stderr": stderr_text,
        "payload": payload,
        "elapsed_ms": round(elapsed_ms, 2),
        "total_bytes": total_bytes,
        "total_tokens": total_tokens,
        "stdout_tokens": counter.count(stdout_text),
        "stderr_tokens": counter.count(stderr_text),
    }


def make_loopback_server(
    routes: dict[str, dict[str, Any]],
) -> tuple[http.server.ThreadingHTTPServer, str, dict[str, int]]:
    """Start a threaded loopback HTTP/1.1 fixture server returning fixed route specs.

    Each route entry maps path -> {status, headers, body (bytes)}.
    """
    counts: dict[str, int] = {}
    lock = threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            with lock:
                counts[path] = counts.get(path, 0) + 1
            spec = routes.get(path)
            if spec is None:
                body = b"Not Found"
                self.send_response(404)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)
                return
            body = spec.get("body", b"")
            if isinstance(body, str):
                body = body.encode("utf-8")
            self.send_response(int(spec.get("status", 200)))
            headers = dict(spec.get("headers", {}))
            if not any(k.lower() == "content-length" for k in headers):
                headers["Content-Length"] = str(len(body))
            if not any(k.lower() == "connection" for k in headers):
                headers["Connection"] = "close"
            for key, value in headers.items():
                self.send_header(key, str(value))
            self.end_headers()
            if body:
                self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}", counts


def _zero_failure_upper_95(n: int) -> float | None:
    """Exact Clopper-Pearson 95% two-sided upper bound when k=0."""
    if n <= 0:
        return None
    return round(1.0 - (0.05 ** (1.0 / n)), 6)


def _normalize_veto_ids(vetoes: list[str]) -> list[str]:
    allowed = {"V1", "V2", "V3", "V4"}
    out: list[str] = []
    for raw in vetoes:
        tag = raw.split(":", 1)[0].strip()
        if tag in allowed and tag not in out:
            out.append(tag)
    return out


def build_eval_envelope(
    *,
    suite: str,
    cohort_id: str,
    cohort_sha256: str,
    split: str,
    scorer_version: str,
    tokenizer: str,
    budgets: dict[str, Any] | list[int],
    arm: dict[str, Any],
    cases: list[dict[str, Any]],
    summary_metrics: dict[str, Any],
    tier0_checks: dict[str, str] | None = None,
    confidence_bounds: dict[str, Any] | None = None,
    look_number: int = 0,
    cohort_status: str = "active",
    aggregate_only: bool = False,
    is_durable_cohort: bool = False,
    extra_metadata: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Emit a `pleb-eval-v1` envelope matching `bench/eval_contract.py` (#8)."""
    now_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    budgets_dict = budgets if isinstance(budgets, dict) else {"token_budgets": list(budgets)}
    normalized_cases: list[dict[str, Any]] = []
    triggered: set[str] = set()
    counts = {"pass": 0, "fail": 0, "unknown": 0, "inapplicable": 0, "total": 0}
    for case in cases:
        veto_ids = _normalize_veto_ids(list(case.get("tier0_vetoes") or []))
        triggered.update(veto_ids)
        status = case["status"]
        counts[status] = counts.get(status, 0) + 1
        counts["total"] += 1
        row: dict[str, Any] = {
            "case_id": case["case_id"],
            "status": status,
            "metrics": dict(case.get("metrics") or {}),
            "tier0_vetoes": veto_ids,
            "tier0_observations": dict(case.get("tier0_observations", {})),
            "failure_reason": case.get("failure_reason"),
        }
        if "stratum" in case and case["stratum"] is not None:
            row["stratum"] = case["stratum"]
        if "family_id" in case and case["family_id"] is not None:
            row["family_id"] = case["family_id"]
        normalized_cases.append(row)

    checks = {
        "V1": "inapplicable",
        "V2": "inapplicable",
        "V3": "inapplicable",
        "V4": "inapplicable",
    }
    if tier0_checks:
        checks.update(tier0_checks)
    for veto_id in triggered:
        checks[veto_id] = "fail"

    bounds = dict(confidence_bounds or {})
    expected_case_ids = [c["case_id"] for c in normalized_cases]
    run_obj: dict[str, Any] = {
        "suite": suite,
        "cohort_id": cohort_id,
        "cohort_sha256": cohort_sha256,
        "split": split,
        "scorer_version": scorer_version,
        "tokenizer": tokenizer,
        "budgets": budgets_dict,
        "look_number": look_number,
        "cohort_created_utc": now_utc,
        "cohort_status": cohort_status,
        "aggregate_only": aggregate_only,
        "is_durable_cohort": is_durable_cohort,
        "expected_case_ids": expected_case_ids,
    }
    arm_obj: dict[str, Any] = {
        **arm,
        "cases": normalized_cases,
        "summary": {
            "counts": counts,
            "metrics": summary_metrics,
            "tier0_checks": checks,
            "confidence_bounds": bounds,
        },
    }
    metadata: dict[str, Any] = {"redacted": True}
    if extra_metadata:
        metadata.update(extra_metadata)

    envelope: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "run": run_obj,
        "arms": [arm_obj],
        "metadata": metadata,
    }

    if str(REPO_ROOT / "bench") not in sys.path:
        sys.path.insert(0, str(REPO_ROOT / "bench"))
    import eval_contract
    eval_contract.assert_valid_envelope(envelope)
    return envelope


def observed_find(
    payload: dict[str, Any],
    args: list[str],
    literal: str,
    digest: str,
    scope: str = "clean",
) -> dict[str, Any] | None:
    """Check the actual single-term request, delivered scope and fixture bytes.

    Compact single-term CLI results omit the query. Bind the returned result to
    its own invocation and reject any conflicting query metadata.
    """
    def values(flag: str) -> list[str]:
        return [args[i + 1] if arg == flag and i + 1 < len(args) else arg.partition("=")[2]
                for i, arg in enumerate(args) if arg == flag or arg.startswith(flag + "=")]

    result = payload.get("find_result")
    if (not isinstance(result, dict) or not literal or not re.fullmatch("[0-9a-f]{64}", digest)
            or values("--find") != [literal] or (values("--scope") or ["clean"]) != [scope]
            or result.get("query", literal) != literal or result.get("terms")
            or result.get("checked_scope") != scope or result.get("digest") != digest
            or payload.get("acquired_sha256") != digest
            or type(result.get("complete")) is not bool
            or type(result.get("certified_absent")) is not bool
            or type(result.get("total_matches")) is not int or result["total_matches"] < 0):
        return None
    return result


def certified_absence(payload: dict[str, Any], result: dict[str, Any] | None) -> bool:
    return bool(result and result["complete"] and result["certified_absent"]
                and result["total_matches"] == 0 and not result.get("matches")
                and payload.get("content_outcome") == "complete" and payload.get("truncated") is False)


import re

_MD_ESCAPE_RE = re.compile(r"(?<!\\)\\([_*\[\]~`])")


def normalize_text(text: str) -> str:
    """Collapse whitespace and unescape common Markdown punctuation escapes."""
    unescaped = _MD_ESCAPE_RE.sub(r"\1", text)
    cleaned = unescaped.replace("**", "").replace("__", "").replace("`", "")
    return " ".join(cleaned.lower().split())


def max_bytes_for_token_budget(budget_tokens: int) -> int:
    """Map caller-visible token budget B to explicit --max-bytes cap (matches task_eval)."""
    return max(512, (budget_tokens - 140) * 3)
