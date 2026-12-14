#!/usr/bin/env python3
"""Zero-invasion streaming telemetry wrapper for pleb ergonomics swarms.

Forwards stdin/stdout/stderr and exit codes verbatim to the real `pleb` binary
while appending one JSONL telemetry record per invocation under an advisory
flock. Designed to run strictly on Python 3 stdlib with zero edits to pleb.
"""

from __future__ import annotations

import datetime as dt
import fcntl
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any
from urllib.parse import urlsplit, urlunsplit

MAX_STDERR_CAPTURE_BYTES = 4096
MAX_DEFERRED_BYTES = 4 * 1024 * 1024
MAX_STDOUT_JSON_CAPTURE_BYTES = 524_288

GLOBAL_VALUE_FLAGS = {"--state-dir"}
GLOBAL_BOOL_FLAGS = {"-v", "--verbose", "-q", "--quiet", "--json", "-h", "--help", "-V", "--version"}

CUE_PATTERNS = [
    ("Sections", re.compile(r"^Sections\b", re.MULTILINE)),
    ("Resources", re.compile(r"^Resources:", re.MULTILINE)),
    ("UI-Gated", re.compile(r"^UI-Gated:", re.MULTILINE)),
    ("Tools", re.compile(r"^Tools:", re.MULTILINE)),
    ("Warning", re.compile(r"^Warning:", re.MULTILINE)),
    ("Next-Offset", re.compile(r"^Next-Offset:", re.MULTILINE)),
    ("Provider", re.compile(r"^Provider\s*\|", re.MULTILINE)),
]

CLAP_ERROR_MARKERS = (
    "Usage:",
    "error: unexpected argument",
    "error: the following required arguments",
    "error: invalid value",
    "error: the argument ",
    "cannot be used with",
    "cannot be combined with",
    "unrecognized subcommand",
    "unknown option",
    "requires --",
    "must be used with",
)


def extract_subcommand(argv: list[str]) -> str:
    """Return the first subcommand token skipping global flags."""
    i = 0
    while i < len(argv):
        tok = argv[i]
        if tok in GLOBAL_VALUE_FLAGS:
            i += 2
            continue
        if any(tok.startswith(flag + "=") for flag in GLOBAL_VALUE_FLAGS):
            i += 1
            continue
        if tok in GLOBAL_BOOL_FLAGS:
            i += 1
            continue
        if tok.startswith("-"):
            i += 1
            continue
        return tok
    return ""


def sanitize_url(raw: str) -> str:
    """Strip any embedded userinfo from URLs before logging."""
    try:
        parts = urlsplit(raw)
        if "@" not in parts.netloc:
            return raw
        host_port = parts.netloc.rsplit("@", 1)[1]
        return urlunsplit((parts.scheme, host_port, parts.path, parts.query, parts.fragment))
    except ValueError:
        return "<invalid-url>"


def extract_urls(argv: list[str]) -> list[str]:
    urls: list[str] = []
    tokens = iter(argv)
    for tok in tokens:
        if tok in {"--origin", "--referer", "--url"}:
            next(tokens, None)
            continue
        if tok.startswith("http://") or tok.startswith("https://"):
            urls.append(sanitize_url(tok))
    return urls


def detect_cues(stderr_text: str) -> list[str]:
    return [name for name, pat in CUE_PATTERNS if pat.search(stderr_text)]


def parse_stderr_diagnostics(stderr_text: str, exit_code: int) -> tuple[bool, str | None, str | None]:
    """Return (clap_or_arg_error, error_kind, block_reason)."""
    error_kind: str | None = None
    reason = re.search(r"\[block_reason: ([a-z_]+);", stderr_text)
    block_reason = reason.group(1) if reason else None

    for line in stderr_text.splitlines():
        stripped = line.strip()
        if stripped.startswith("{") and stripped.endswith("}"):
            try:
                obj = json.loads(stripped)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict):
                if isinstance(obj.get("kind"), str):
                    error_kind = obj["kind"]
                if isinstance(obj.get("block_reason"), str):
                    block_reason = obj["block_reason"]

    clap_err = False
    # 1/2 are legacy usage exits. Current exit 6 also covers policy refusals
    # and invalid citations, so require a diagnostic, not the code alone.
    if exit_code in (1, 2, 6) and error_kind in (None, "invalid_input", "invalid_url"):
        if error_kind == "invalid_url" or (exit_code == 6 and "invalid URL" in stderr_text):
            return True, error_kind, block_reason
        if error_kind == "invalid_input" and any(
            m in stderr_text for m in ("cannot be combined", "requires ", "invalid ", "expected ")
        ):
            clap_err = True
        elif any(marker in stderr_text for marker in CLAP_ERROR_MARKERS):
            clap_err = True

    return clap_err, error_kind, block_reason


def extract_json_meta(subcommand: str, argv: list[str], stdout_buf: bytes) -> dict[str, Any]:
    """Extract non-content metadata fields from JSON/JSONL stdout."""
    if subcommand == "auth" or not stdout_buf:
        return {}
    if "--json" not in argv and "--jsonl" not in argv:
        return {}

    text = stdout_buf.decode("utf-8", errors="replace").strip()
    if not text:
        return {}

    if "--jsonl" in argv:
        ok_count = 0
        fail_count = 0
        cached_hits = 0
        escalated_count = 0
        challenge_urls: list[str] = []
        block_reasons: list[str] = []
        strategies: list[str] = []
        for line in text.splitlines():
            line = line.strip()
            if not line:
                continue
            try:
                item = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(item, dict):
                continue
            if item.get("ok") is False:
                fail_count += 1
                if item.get("kind") == "challenge" and isinstance(item.get("url"), str):
                    challenge_urls.append(sanitize_url(item["url"]))
                if isinstance(item.get("block_reason"), str):
                    block_reasons.append(item["block_reason"])
            elif item.get("ok") is True and not item.get("omitted"):
                ok_count += 1
                if item.get("cached") is True:
                    cached_hits += 1
                if item.get("escalated") is True:
                    escalated_count += 1
                if isinstance(item.get("strategy"), str):
                    strategies.append(item["strategy"])
        meta: dict[str, Any] = {
            "batch_ok_count": ok_count,
            "batch_fail_count": fail_count,
            "cached_hits": cached_hits,
            "escalated_count": escalated_count,
        }
        if challenge_urls:
            meta["challenge_urls"] = challenge_urls
        if block_reasons:
            meta["block_reasons"] = sorted(set(block_reasons))
        if strategies:
            meta["strategies"] = sorted(set(strategies))
        return meta

    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        return {}

    if isinstance(parsed, list):
        ok_count = sum(1 for x in parsed if isinstance(x, dict) and x.get("ok") is not False)
        fail_count = sum(1 for x in parsed if isinstance(x, dict) and x.get("ok") is False)
        cached_hits = sum(1 for x in parsed if isinstance(x, dict) and x.get("cached") is True)
        return {
            "batch_ok_count": ok_count,
            "batch_fail_count": fail_count,
            "cached_hits": cached_hits,
        }

    if not isinstance(parsed, dict):
        return {}

    meta = {}
    for key in (
        "cached",
        "strategy",
        "content_outcome",
        "escalated",
        "truncated",
        "status_code",
        "provider",
        "providers_used",
        "stop_reason",
        "collapsed_duplicates",
        "fallback_from",
        "paced_ms",
        "timing_ms",
        "content_bytes",
    ):
        if key in parsed and parsed[key] is not None:
            meta[key] = parsed[key]
    if parsed.get("warning"):
        meta["warning"] = True
    if parsed.get("next_offset"):
        meta["next_offset"] = parsed["next_offset"]
    if isinstance(parsed.get("results"), list):
        meta["results_count"] = len(parsed["results"])
    if isinstance(parsed.get("pages"), list):
        meta["pages_count"] = len(parsed["pages"])
    if isinstance(parsed.get("failed_pages"), list):
        meta["failed_pages_count"] = len(parsed["failed_pages"])
    if isinstance(parsed.get("urls"), list):
        meta["urls_count"] = len(parsed["urls"])
    if isinstance(parsed.get("document_leaves"), list):
        meta["document_leaves_count"] = len(parsed["document_leaves"])
    if isinstance(parsed.get("ui_gates"), list):
        meta["ui_gates_count"] = len(parsed["ui_gates"])
    if isinstance(parsed.get("resources"), list):
        meta["resources_count"] = len(parsed["resources"])
    return meta


def write_all(fd: int, data: bytes | bytearray) -> bool:
    view = memoryview(data)
    while view:
        try:
            size = os.write(fd, view)
        except BrokenPipeError:
            return False
        if size <= 0:
            return False
        view = view[size:]
    return True


CACHE_HEADER = re.compile(rb"^(?:Status:\s*\d+\s*\|\s*(?:Strategy:[^|]*\|\s*)?)?Cached:\s*true\b")


def defer_stderr(subcommand: str) -> bool:
    return subcommand not in ("auth", "mcp") and os.path.sameopenfile(1, 2)


def pump_stream(
    src_fd: int,
    dst_fd: int | None,
    capture_limit: int,
    state: dict[str, Any],
) -> None:
    """Relay bytes from src_fd to dst_fd in real time while counting and capping capture."""
    total = 0
    captured = bytearray()
    broken_pipe = False
    cache_tail = b""
    state["ends_line"] = True
    try:
        while True:
            chunk = os.read(src_fd, 8192)
            if not chunk:
                break
            total += len(chunk)
            state["ends_line"] = chunk.endswith(b"\n")
            if len(captured) < capture_limit:
                take = min(len(chunk), capture_limit - len(captured))
                captured.extend(chunk[:take])
            if dst_fd is None:
                # Continue draining the pipe even if the spool fills or disk I/O fails.
                if not state.get("deferred_truncated"):
                    available = MAX_DEFERRED_BYTES - (total - len(chunk))
                    try:
                        written = state["pending"].write(chunk[:available]) if available else 0
                        state["deferred_truncated"] = written != len(chunk)
                    except OSError:
                        state["deferred_truncated"] = True
            elif not broken_pipe:
                broken_pipe = not write_all(dst_fd, chunk)
            if capture_limit and "cached_header" in state:
                # Keep only the prefix of an unfinished line, even for huge titles.
                lines = chunk.split(b"\n")
                lines[0] = cache_tail + lines[0]
                cache_tail = lines.pop()[:512]
                if any(CACHE_HEADER.match(line) for line in lines):
                    state["cached_header"] = True
        if CACHE_HEADER.match(cache_tail):
            state["cached_header"] = True
    finally:
        try:
            os.close(src_fd)
        except OSError:
            pass
    state["bytes"] = total
    state["captured"] = bytes(captured)
    state["broken_pipe"] = broken_pipe


def append_jsonl(path: str, record: dict[str, Any]) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    line = (json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        os.write(fd, line)
    finally:
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)


def main() -> int:
    pleb_real = os.environ.get("PLEB_REAL")
    if not pleb_real:
        sys.stderr.write("pleb_trace: PLEB_REAL is not set\n")
        return 1

    argv = sys.argv[1:]
    subcommand = extract_subcommand(argv)
    worker = re.sub(r"[^a-zA-Z0-9._-]", "_", os.environ.get("PLEB_TRACE_WORKER", "unknown")) or "unknown"
    task_id = os.environ.get("PLEB_TRACE_TASK", "")
    trace_dir = os.environ.get("PLEB_TRACE_DIR", "")

    child_env = os.environ.copy()
    erg_state_dir = child_env.get("PLEB_ERG_STATE_DIR")
    if erg_state_dir:
        child_env["PLEB_HOME"] = erg_state_dir

    capture_stdout_limit = (
        MAX_STDOUT_JSON_CAPTURE_BYTES
        if (subcommand != "auth" and ("--json" in argv or "--jsonl" in argv))
        else 0
    )
    capture_stderr_limit = 0 if subcommand == "auth" else MAX_STDERR_CAPTURE_BYTES

    started_wall = dt.datetime.now(dt.timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
    t0 = time.monotonic()

    proc = subprocess.Popen(
        [pleb_real, *argv],
        stdin=sys.stdin,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=child_env,
        close_fds=True,
    )
    assert proc.stdout is not None and proc.stderr is not None

    out_state: dict[str, Any] = {}
    err_state: dict[str, Any] = {"cached_header": False}
    # Drain both pipes concurrently. On a shared destination, defer diagnostics
    # until stdout is complete, even when a single line spans many reads.
    merged = defer_stderr(subcommand)
    if merged:
        err_state["pending"] = tempfile.SpooledTemporaryFile(max_size=64 * 1024)

    # Detach raw FDs so pump_stream owns closing cleanly.
    out_fd = os.dup(proc.stdout.fileno())
    err_fd = os.dup(proc.stderr.fileno())
    proc.stdout.close()
    proc.stderr.close()

    t_out = threading.Thread(
        target=pump_stream,
        args=(out_fd, sys.stdout.fileno(), capture_stdout_limit, out_state),
        daemon=True,
    )
    t_err = threading.Thread(
        target=pump_stream,
        args=(err_fd, None if merged else sys.stderr.fileno(), capture_stderr_limit, err_state),
        daemon=True,
    )
    t_out.start()
    t_err.start()

    rc = proc.wait()
    t_out.join()
    t_err.join()
    if merged:
        try:
            with err_state["pending"] as pending:
                if pending.tell() and not out_state["ends_line"]:
                    write_all(2, b"\n")
                pending.seek(0)
                while chunk := pending.read(8192):
                    if not write_all(2, chunk):
                        break
        except OSError:
            err_state["deferred_truncated"] = True
        if err_state.get("deferred_truncated"):
            write_all(2, b"\npleb_trace: deferred stderr truncated\n")
    wall_ms = int(round((time.monotonic() - t0) * 1000))

    exit_code = rc if rc >= 0 else 128 + abs(rc)
    stderr_text = err_state.get("captured", b"").decode("utf-8", errors="replace")
    cues = [] if subcommand == "auth" else detect_cues(stderr_text)
    clap_err, error_kind, block_reason = (
        (False, None, None) if subcommand == "auth" else parse_stderr_diagnostics(stderr_text, exit_code)
    )
    meta = extract_json_meta(subcommand, argv, out_state.get("captured", b""))

    if trace_dir:
        safe_argv = [sanitize_url(a) if a.startswith(("http://", "https://")) else a for a in argv]
        record: dict[str, Any] = {
            "ts": started_wall,
            "worker": worker,
            "task_id": task_id,
            "subcommand": subcommand,
            "argv": safe_argv,
            "urls": extract_urls(argv),
            "exit_code": exit_code,
            "wall_ms": wall_ms,
            "stdout_bytes": out_state.get("bytes", 0),
            "stderr_bytes": err_state.get("bytes", 0),
            "broken_pipe": bool(out_state.get("broken_pipe")),
            "cues": cues,
            "clap_or_arg_error": clap_err,
            "error_kind": error_kind,
            "block_reason": block_reason,
            "meta": meta,
            "cached_header": err_state["cached_header"],
            "stderr_head": "" if subcommand == "auth" else stderr_text[:600],
        }
        try:
            append_jsonl(os.path.join(trace_dir, f"{worker}.jsonl"), record)
        except OSError as exc:
            sys.stderr.write(f"pleb_trace warning: failed to append telemetry: {exc}\n")

    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
