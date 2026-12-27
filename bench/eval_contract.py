#!/usr/bin/env python3
"""Shared versioned evaluation envelope and governance contract (`pleb-eval-v1`).

Stdlib-only (Python 3.11+) contract library implementing Wave 0 (`W0a`) of
`docs/61-evaluation-and-scorer-roadmap.md`:

- Versioned JSON envelope (`SCHEMA_VERSION = "pleb-eval-v1"`) with per-arm
  binary provenance, custody class, shared cohort/run metadata, and case-level
  outcomes (`pass` | `fail` | `unknown` | `inapplicable`).
- Strict paired-denominator validation (missing/duplicate/extra `case_id`s
  invalidate comparisons per `docs/45 §2` rule 3).
- WebMainBench split-authority guard (`docs/36 §3`) refusing unverified
  `open` / `holdout` / `vault` / `all` access and forbidding per-page sealed
  failure IDs in aggregate reports.
- Custody/redaction manifest validator rejecting raw `Set-Cookie`,
  `Cache-Control: private`/`no-store`, unsupported `Vary` (matching
  `src/http_evidence.rs:is_vary_supported`), real presigned tokens, raw
  NetLogs, credential env values, and ephemeral temp paths for durable cohorts.
- Exact Clopper-Pearson binomial CI and paired (optionally clustered) bootstrap
  delta helpers.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import itertools
import shutil
from contextlib import contextmanager
import json
import math
import os
import random
import re
import subprocess
import sys
import tempfile
from time import perf_counter_ns, sleep
from collections import defaultdict
from pathlib import Path
from typing import Any, Iterable, Iterator, Mapping, Sequence
from urllib.parse import parse_qs, urlsplit

SCHEMA_VERSION = "pleb-eval-v1"

CUSTODY_CLASSES: tuple[str, ...] = (
    "local_zero_telemetry",
    "local_telemetry",
    "hosted_cloud",
)
SPLITS: tuple[str, ...] = (
    "dev",
    "holdout",
    "vault",
    "blind",
    "synthetic",
    "live",
)
CASE_STATUSES: tuple[str, ...] = (
    "pass",
    "fail",
    "unknown",
    "inapplicable",
)
TIER0_VETOES: tuple[str, ...] = ("V1", "V2", "V3", "V4")
TIER0_CHECK_STATUSES: tuple[str, ...] = (
    "pass",
    "fail",
    "unknown",
    "inapplicable",
)
COHORT_STATUSES: tuple[str, ...] = (
    "active",
    "retired",
    "contaminated",
    "smoke",
)

WMB_SPLITS: tuple[str, ...] = ("dev", "holdout", "vault", "open", "all")
WMB_SPLIT_SIZES: dict[str, int] = {
    "dev": 1497,
    "holdout": 4723,
    "vault": 1589,
    "open": 6220,
    "all": 7809,
}
WMB_FINE_SPLIT_SIZES: dict[str, int] = {
    "dev": 103,
    "holdout": 331,
    "vault": 111,
    "open": 434,
    "all": 545,
}

# Mirrors `is_vary_supported` in `src/http_evidence.rs:266-282`.
SUPPORTED_VARY_TOKENS: frozenset[str] = frozenset({"accept", "accept-encoding"})

DEFAULT_DURABLE_EVAL_ROOT = "/Volumes/rabbitx10/build/pleb-eval"

_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
_ISO_UTC_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|\+00:00)$"
)

_SEALED_FORBIDDEN_KEYS: frozenset[str] = frozenset(
    {
        "worst",
        "worst_cases",
        "failed_case_ids",
        "failing_ids",
        "failing_case_ids",
        "per_page_ids",
        "sealed_ids",
        "sealed_failures",
        "track_ids",
        "track_id",
        "sample_ids",
        "sample_id",
        "page_ids",
    }
)
_SEALED_TEXT_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"(?m)^\s*new tail\s+[A-Za-z0-9_.:-]{6,}\s*$"),
    re.compile(r"(?m)^\s*rec\s+[+-]\d+\.\d+\s+[A-Za-z0-9_.:-]{6,}\s*$"),
    re.compile(r"(?m)^\s*[-+]\d+\.\d{2,}\s+[0-9a-f]{8,}\b"),
)

_REDACTED_MARKERS: frozenset[str] = frozenset(
    {"redacted", "<redacted>", "[redacted]", "***", "omitted"}
)
_SYNTHETIC_PREFIXES: tuple[str, ...] = (
    "synthetic",
    "fake",
    "test_",
    "test-",
    "example",
    "mock",
    "redacted",
    "<redacted>",
    "[redacted]",
)
_SET_COOKIE_LINE_RE = re.compile(
    r"(?im)(?:^|[\r\n])\s*set-cookie\s*:\s*([^\r\n]+)"
)
_CACHE_CONTROL_LINE_RE = re.compile(
    r"(?im)(?:^|[\r\n])\s*cache-control\s*:\s*([^\r\n]+)"
)
_VARY_LINE_RE = re.compile(r"(?im)(?:^|[\r\n])\s*vary\s*:\s*([^\r\n]+)")
_AUTH_COOKIE_LINE_RE = re.compile(
    r"(?im)(?:^|[\r\n])\s*(authorization|cookie)\s*:\s*([^\r\n]+)"
)
_CC_FORBIDDEN_DIRECTIVES: frozenset[str] = frozenset({"private", "no-store"})
_NETLOG_KEYS: frozenset[str] = frozenset(
    {
        "netlog",
        "raw_netlog",
        "net_log",
        "net_log_events",
        "polleddata",
        "polled_data",
    }
)
_NETLOG_EVENT_RE = re.compile(
    r"\b(?:SOURCE_URL_REQUEST|URL_REQUEST_START_JOB|HTTP_TRANSACTION_SEND_REQUEST|PHASE_BEGIN)\b"
)
_SECRET_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("openai_or_api_key", re.compile(r"\bsk-(?:ant-)?[A-Za-z0-9_-]{20,}\b")),
    ("firecrawl_key", re.compile(r"\bfc-[A-Za-z0-9]{20,}\b")),
    ("github_token", re.compile(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b")),
    ("github_pat", re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b")),
    ("aws_access_key", re.compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b")),
    ("google_api_key", re.compile(r"\bAIza[0-9A-Za-z_-]{30,}\b")),
    ("slack_token", re.compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b")),
    ("bearer_token", re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._~+/-]{24,}={0,2}")),
    (
        "private_key_pem",
        re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH |DSA |ENCRYPTED )?PRIVATE KEY-----"),
    ),
)
_URL_CANDIDATE_RE = re.compile(r"https?://[^\s\"'<>]+|\?[A-Za-z0-9_%&=+/.-]+")
_PRESIGNED_PARAM_KEYS: frozenset[str] = frozenset(
    {
        "x-amz-signature",
        "x-amz-security-token",
        "x-amz-credential",
        "x-goog-signature",
        "x-goog-credential",
    }
)
_SECRET_ENV_SUFFIXES: tuple[str, ...] = (
    "_API_KEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_COOKIE",
)
_SECRET_ENV_SUBSTRINGS: tuple[str, ...] = (
    "_API_KEY_",
    "_ACCESS_KEY",
    "_SECRET_KEY",
    "_AUTH_TOKEN",
)
_HEX_RE = re.compile(r"^[0-9a-fA-F]+$")
_NON_BINARY_ADAPTERS: frozenset[str] = frozenset(
    {"mock", "oracle", "synthetic", "hosted_api", "python_baseline"}
)
_EPHEMERAL_PREFIXES: tuple[str, ...] = (
    "/tmp",
    "/private/tmp",
    "/var/tmp",
    "/private/var/tmp",
)
_MAC_VAR_FOLDERS_T_RE = re.compile(r"^/(?:private/)?var/folders/[^/]+/[^/]+/T(?:/|$)")


class ContractError(ValueError):
    """Raised when a `pleb-eval-v1` envelope violates schema or parity rules."""


class SplitAuthorityError(ContractError):
    """Raised when a WebMainBench split guard or sealed-ID rule is violated."""


class CustodyError(ContractError):
    """Raised when a custody, redaction, or durable-storage rule is violated."""


# ----------------------------------------------------------------- utilities


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: str | Path) -> str:
    h = hashlib.sha256()
    with Path(path).open("rb") as fh:
        while chunk := fh.read(1 << 16):
            h.update(chunk)
    return h.hexdigest()


def sha256_json(obj: Any) -> str:
    canonical = json.dumps(
        obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False
    ).encode("utf-8")
    return sha256_bytes(canonical)


def utc_now_iso() -> str:
    return dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _is_nonempty_str(val: Any) -> bool:
    return isinstance(val, str) and bool(val.strip())


def _is_nonneg_int(val: Any) -> bool:
    return type(val) is int and val >= 0


def _is_sha256(val: Any) -> bool:
    return isinstance(val, str) and bool(_SHA256_RE.match(val))


def _is_redacted(val: Any) -> bool:
    return isinstance(val, str) and val.strip().lower() in _REDACTED_MARKERS


def _is_synthetic_value(val: str) -> bool:
    low = val.strip().lower()
    if any(low.startswith(prefix) for prefix in _SYNTHETIC_PREFIXES):
        return True
    if len(set(low)) <= 1:
        return True
    if low and _HEX_RE.match(low) and all(
        low[i : i + 16] == "0123456789abcdef"[: len(low[i : i + 16])]
        for i in range(0, len(low), 16)
    ):
        return True
    return False


def _is_wmb_suite(suite: str | None, sealed_source: str | None = None) -> bool:
    if sealed_source and sealed_source.lower() in ("webmainbench", "wmb"):
        return True
    if not suite:
        return False
    low = suite.lower()
    return (
        low == "wmb"
        or low.startswith("wmb_")
        or low.startswith("wmb-")
        or "webmainbench" in low
    )


def _check_finite_json(obj: Any, path: str = "$") -> list[str]:
    issues: list[str] = []
    if isinstance(obj, float):
        if not math.isfinite(obj):
            issues.append(f"{path}: non-finite float {obj!r}")
    elif isinstance(obj, dict):
        for k, v in obj.items():
            if not isinstance(k, str):
                issues.append(f"{path}: non-string dict key {k!r}")
            issues.extend(_check_finite_json(v, f"{path}.{k}"))
    elif isinstance(obj, list):
        for idx, item in enumerate(obj):
            issues.extend(_check_finite_json(item, f"{path}[{idx}]"))
    elif obj is not None and not isinstance(obj, (str, int, bool)):
        issues.append(f"{path}: unsupported JSON type {type(obj).__name__}")
    return issues


# ------------------------------------------------------------ split authority


def wmb_bucket(track_id: str) -> int:
    """Matches `bench/webmainbench/score.py:63` (`docs/36 §3`)."""
    return int(hashlib.sha256(track_id.encode("utf-8")).hexdigest()[:8], 16) % 5


def wmb_in_split(track_id: str, split: str) -> bool:
    """Matches `bench/webmainbench/score.py:55-66` (`docs/36 §3`)."""
    if split not in WMB_SPLITS:
        raise SplitAuthorityError(f"unknown WebMainBench split {split!r}")
    if split == "all":
        return True
    bucket = wmb_bucket(track_id)
    if split == "open":
        return bucket != 4
    return {0: "dev", 4: "vault"}.get(bucket, "holdout") == split


def authorize_wmb_split(
    split: str,
    *,
    verifier_authorized: bool = False,
    milestone_claim: bool = False,
    look_number: int | None = None,
    purpose: str = "dev",
) -> dict[str, Any]:
    """Enforce `docs/36 §3` WebMainBench split authority rules.

    - `dev`: open for author and scorer development.
    - `open` / `holdout`: requires `verifier_authorized=True` and `look_number >= 1`.
    - `vault` / `all`: requires `verifier_authorized=True`, `milestone_claim=True`,
      and `look_number >= 1`.
    """
    if split not in WMB_SPLITS:
        raise SplitAuthorityError(
            f"invalid WebMainBench split {split!r}; expected one of {WMB_SPLITS}"
        )
    if split == "dev":
        return {
            "split": split,
            "verifier_authorized": bool(verifier_authorized),
            "milestone_claim": bool(milestone_claim),
            "look_number": 0 if look_number is None else look_number,
            "aggregate_only": False,
            "purpose": purpose,
        }
    if not verifier_authorized:
        raise SplitAuthorityError(
            f"WebMainBench split {split!r} requires verifier_authorized=True (docs/36 §3)"
        )
    if type(look_number) is not int or look_number < 1:
        raise SplitAuthorityError(
            f"WebMainBench split {split!r} requires integer look_number >= 1 (docs/36 §3 rule 5)"
        )
    if split in ("vault", "all") and not milestone_claim:
        raise SplitAuthorityError(
            f"WebMainBench split {split!r} touches the sealed vault and requires milestone_claim=True (docs/36 §3)"
        )
    return {
        "split": split,
        "verifier_authorized": True,
        "milestone_claim": bool(milestone_claim),
        "look_number": look_number,
        "aggregate_only": True,
        "purpose": purpose,
    }


def _scan_sealed_ids(obj: Any, path: str, out: list[str]) -> None:
    if isinstance(obj, dict):
        for k, v in obj.items():
            kl = k.lower() if isinstance(k, str) else ""
            if kl in _SEALED_FORBIDDEN_KEYS:
                if v not in (None, "", [], {}):
                    out.append(f"{path}.{k}: forbidden per-page sealed identifier field")
                    continue
            _scan_sealed_ids(v, f"{path}.{k}", out)
    elif isinstance(obj, list):
        for idx, item in enumerate(obj):
            _scan_sealed_ids(item, f"{path}[{idx}]", out)
    elif isinstance(obj, str):
        for pat in _SEALED_TEXT_PATTERNS:
            if pat.search(obj):
                out.append(f"{path}: contains per-page sealed failure listing pattern")
                break


def check_no_sealed_ids(
    payload: Any,
    *,
    split: str | None = None,
    suite: str | None = None,
    aggregate_only: bool = False,
    sealed_source: str | None = None,
) -> list[str]:
    """Check that aggregate or sealed WebMainBench reports leak no per-page IDs."""
    is_wmb = _is_wmb_suite(suite, sealed_source)
    enforced = aggregate_only or split == "vault" or (is_wmb and split in ("holdout", "vault", "open", "all"))
    if not enforced:
        return []
    violations: list[str] = []
    _scan_sealed_ids(payload, "$", violations)
    if isinstance(payload, dict):
        run = payload.get("run")
        if isinstance(run, dict):
            expected = run.get("expected_case_ids")
            if expected:
                violations.append("$.run.expected_case_ids: must be empty/omitted for aggregate_only or sealed reports")
        arms = payload.get("arms")
        if isinstance(arms, list):
            for idx, arm in enumerate(arms):
                if isinstance(arm, dict) and arm.get("cases"):
                    violations.append(
                        f"$.arms[{idx}].cases: must be empty for aggregate_only or sealed reports"
                    )
    return violations


# ----------------------------------------------------------- custody/redaction


def is_ephemeral_path(path: str | Path) -> bool:
    """Return True if `path` resides in an ephemeral temp directory."""
    raw = str(path)
    candidates = {os.path.normpath(raw)}
    try:
        candidates.add(os.path.realpath(raw))
    except OSError:
        pass
    tmpdir = os.environ.get("TMPDIR")
    env_prefixes: list[str] = []
    if tmpdir:
        env_prefixes.append(os.path.normpath(tmpdir))
        try:
            env_prefixes.append(os.path.realpath(tmpdir))
        except OSError:
            pass
    sys_tmp = os.path.realpath(tempfile.gettempdir())
    if sys_tmp not in env_prefixes:
        env_prefixes.append(sys_tmp)

    for cand in candidates:
        for prefix in (*_EPHEMERAL_PREFIXES, *env_prefixes):
            if cand == prefix or cand.startswith(prefix.rstrip("/") + "/"):
                return True
        if _MAC_VAR_FOLDERS_T_RE.match(cand):
            return True
    return False


def _collect_ambient_env_secrets(
    extra: Mapping[str, str] | None = None,
    *,
    scan_ambient: bool = True,
) -> list[tuple[str, str]]:
    secrets: list[tuple[str, str]] = []
    seen: set[str] = set()
    if extra:
        for name, val in extra.items():
            if isinstance(val, str) and len(val) >= 8 and not _is_redacted(val) and not _is_synthetic_value(val):
                secrets.append((name, val))
                seen.add(val)
    if not scan_ambient:
        return secrets
    for name, val in os.environ.items():
        up = name.upper()
        if any(up.endswith(s) for s in _SECRET_ENV_SUFFIXES) or any(
            s in up for s in _SECRET_ENV_SUBSTRINGS
        ):
            if (
                len(val) >= 12
                and val not in seen
                and val.lower() not in {"true", "false", "localhost", "development"}
                and not _is_redacted(val)
                and not _is_synthetic_value(val)
            ):
                secrets.append((name, val))
                seen.add(val)
    return secrets


def _unsupported_vary_tokens(value: str, *, anonymous: bool) -> list[str]:
    bad: list[str] = []
    for token in value.split(","):
        trimmed = token.strip()
        if not trimmed or _is_redacted(trimmed):
            continue
        low = trimmed.lower()
        if low in SUPPORTED_VARY_TOKENS:
            continue
        if anonymous and low == "authorization":
            continue
        bad.append(trimmed)
    return bad


def _check_presigned_string(text: str, path: str, out: list[str]) -> None:
    if "?" not in text:
        return
    for match in _URL_CANDIDATE_RE.finditer(text):
        candidate = match.group(0)
        query = urlsplit(candidate).query if candidate.startswith("http") else candidate.lstrip("?")
        if not query:
            continue
        params = parse_qs(query, keep_blank_values=True)
        low_params = {k.lower(): v for k, v in params.items()}
        for key in _PRESIGNED_PARAM_KEYS:
            for val in low_params.get(key, []):
                if not val or _is_synthetic_value(val):
                    continue
                if key == "x-amz-credential":
                    if re.search(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", val) or len(val) >= 20:
                        out.append(f"{path}: potential real presigned credential parameter {key}")
                elif len(val) >= 16:
                    out.append(f"{path}: potential real presigned token parameter {key}")
        # Azure SAS signature pattern (`sig` paired with `se` or `sv`)
        if ("se" in low_params or "sv" in low_params) and "sig" in low_params:
            for val in low_params["sig"]:
                if len(val) >= 20 and not _is_synthetic_value(val):
                    out.append(f"{path}: potential real Azure SAS presigned token (sig)")


def _check_header_kv(
    key: str,
    val: Any,
    path: str,
    *,
    anonymous: bool,
    out: list[str],
) -> None:
    kl = key.lower()
    values: list[str]
    if isinstance(val, str):
        values = [val]
    elif isinstance(val, list) and all(isinstance(x, str) for x in val):
        values = val
    else:
        return
    if kl == "set-cookie":
        for item in values:
            if item.strip() and not _is_redacted(item):
                out.append(f"{path}.{key}: raw Set-Cookie header forbidden in manifests/reports")
    elif kl == "cache-control":
        for item in values:
            if _is_redacted(item):
                continue
            for part in item.split(","):
                directive = part.split("=", 1)[0].strip().lower()
                if directive in _CC_FORBIDDEN_DIRECTIVES:
                    out.append(
                        f"{path}.{key}: Cache-Control contains disallowed directive {directive!r}"
                    )
    elif kl == "vary":
        for item in values:
            bad = _unsupported_vary_tokens(item, anonymous=anonymous)
            if bad:
                out.append(
                    f"{path}.{key}: unsupported Vary token(s) {bad!r}"
                )
    elif kl in ("authorization", "cookie"):
        for item in values:
            if item.strip() and not _is_redacted(item):
                out.append(f"{path}.{key}: raw {key} header forbidden in manifests/reports")


def _scan_custody(
    obj: Any,
    path: str,
    secrets: list[tuple[str, str]],
    out: list[str],
    *,
    parent_anonymous: bool = False,
) -> None:
    if isinstance(obj, dict):
        anon = bool(obj.get("anonymous_cache_request") or obj.get("anonymous") or parent_anonymous)
        if "constants" in obj and "events" in obj and isinstance(obj.get("events"), list):
            out.append(f"{path}: raw Chromium NetLog structure forbidden")
        for k, v in obj.items():
            kl = k.lower() if isinstance(k, str) else ""
            if kl in _NETLOG_KEYS and v not in (None, "", [], {}):
                out.append(f"{path}.{k}: raw NetLog payload forbidden")
                continue
            if isinstance(k, str):
                _check_header_kv(k, v, path, anonymous=anon, out=out)
            _scan_custody(v, f"{path}.{k}", secrets, out, parent_anonymous=anon)
    elif isinstance(obj, list):
        for idx, item in enumerate(obj):
            _scan_custody(item, f"{path}[{idx}]", secrets, out, parent_anonymous=parent_anonymous)
    elif isinstance(obj, str):
        for m in _SET_COOKIE_LINE_RE.finditer(obj):
            if not _is_redacted(m.group(1)):
                out.append(f"{path}: raw Set-Cookie header line forbidden")
                break
        for m in _CACHE_CONTROL_LINE_RE.finditer(obj):
            val = m.group(1)
            if not _is_redacted(val):
                for part in val.split(","):
                    directive = part.split("=", 1)[0].strip().lower()
                    if directive in _CC_FORBIDDEN_DIRECTIVES:
                        out.append(
                            f"{path}: raw Cache-Control header contains {directive!r}"
                        )
                        break
        for m in _VARY_LINE_RE.finditer(obj):
            bad = _unsupported_vary_tokens(m.group(1), anonymous=parent_anonymous)
            if bad:
                out.append(f"{path}: raw Vary header contains unsupported token(s) {bad!r}")
        for m in _AUTH_COOKIE_LINE_RE.finditer(obj):
            if not _is_redacted(m.group(2)):
                out.append(f"{path}: raw {m.group(1)} header line forbidden")
                break
        if _NETLOG_EVENT_RE.search(obj):
            out.append(f"{path}: raw NetLog event content forbidden")
        _check_presigned_string(obj, path, out)
        for label, pat in _SECRET_PATTERNS:
            if pat.search(obj):
                out.append(f"{path}: matches secret pattern ({label})")
        for env_name, secret_val in secrets:
            if secret_val in obj:
                out.append(f"{path}: leaks credential environment value from {env_name}")


def validate_custody(
    payload: Any,
    *,
    env_secrets: Mapping[str, str] | None = None,
    check_env_secrets: bool = True,
    is_durable_cohort: bool = False,
    cohort_storage_path: str | Path | None = None,
) -> list[str]:
    """Validate custody, redaction, and durable-storage rules on a manifest or report."""
    secrets = _collect_ambient_env_secrets(env_secrets, scan_ambient=check_env_secrets)
    violations: list[str] = []
    _scan_custody(payload, "$", secrets, violations)
    if is_durable_cohort:
        if cohort_storage_path is None or not str(cohort_storage_path).strip():
            violations.append(
                "durable blind/holdout cohort requires non-empty cohort_storage_path outside ephemeral temp storage"
            )
        elif is_ephemeral_path(cohort_storage_path):
            violations.append(
                f"durable cohort_storage_path {str(cohort_storage_path)!r} resides in ephemeral temp storage (use {DEFAULT_DURABLE_EVAL_ROOT})"
            )
    elif cohort_storage_path is not None and str(cohort_storage_path).strip():
        # Flag explicit durable root violations even if caller forgot flag only when split is blind/holdout/vault.
        pass
    return violations


# ----------------------------------------------------------------- statistics


def _betacf(a: float, b: float, x: float) -> float:
    """Lentz continued fraction for regularized incomplete beta `I_x(a, b)`."""
    max_iter = 300
    eps = 1e-14
    fpmin = 1e-300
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
            return h
    return h


def _betainc(a: float, b: float, x: float) -> float:
    if x <= 0.0:
        return 0.0
    if x >= 1.0:
        return 1.0
    lbeta = math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b)
    front = math.exp(lbeta + a * math.log(x) + b * math.log(1.0 - x))
    if x < (a + 1.0) / (a + b + 2.0):
        return front * _betacf(a, b, x) / a
    return 1.0 - front * _betacf(b, a, 1.0 - x) / b


def _beta_ppf(p: float, a: float, b: float) -> float:
    """Invert regularized incomplete beta `I_x(a, b) = p` via bisection."""
    if p <= 0.0:
        return 0.0
    if p >= 1.0:
        return 1.0
    lo, hi = 0.0, 1.0
    for _ in range(80):
        mid = 0.5 * (lo + hi)
        if _betainc(a, b, mid) < p:
            lo = mid
        else:
            hi = mid
        if hi - lo < 1e-13:
            break
    return 0.5 * (lo + hi)


def clopper_pearson_ci(
    successes: int,
    trials: int,
    *,
    alpha: float = 0.05,
) -> dict[str, Any]:
    """Exact Clopper-Pearson binomial confidence interval (two-sided and one-sided upper).

    For `successes == 0`, also reports `rule_of_three_upper = min(1.0, 3.0 / trials)`.
    """
    if type(successes) is not int or type(trials) is not int:
        raise ValueError("successes and trials must be integers")
    if trials < 0 or successes < 0 or successes > trials:
        raise ValueError(f"invalid binomial counts k={successes}, n={trials}")
    if not (0.0 < alpha < 1.0):
        raise ValueError(f"alpha must be in (0, 1), got {alpha!r}")
    if trials == 0:
        return {
            "k": 0,
            "n": 0,
            "rate": None,
            "lower": 0.0,
            "upper": 1.0,
            "one_sided_upper": 1.0,
            "rule_of_three_upper": None,
            "alpha": alpha,
            "method": "clopper_pearson_exact",
        }
    lower = 0.0 if successes == 0 else _beta_ppf(alpha / 2.0, successes, trials - successes + 1)
    upper = 1.0 if successes == trials else _beta_ppf(1.0 - alpha / 2.0, successes + 1, trials - successes)
    one_sided_upper = (
        1.0 if successes == trials else _beta_ppf(1.0 - alpha, successes + 1, trials - successes)
    )
    if successes == 0:
        # Closed form matches beta ppf closely and avoids any tail rounding drift.
        upper = 1.0 - (alpha / 2.0) ** (1.0 / trials)
        one_sided_upper = 1.0 - alpha ** (1.0 / trials)
    if successes == trials:
        lower = (alpha / 2.0) ** (1.0 / trials)
    return {
        "k": successes,
        "n": trials,
        "rate": successes / trials,
        "lower": lower,
        "upper": upper,
        "one_sided_upper": one_sided_upper,
        "rule_of_three_upper": min(1.0, 3.0 / trials) if successes == 0 else None,
        "alpha": alpha,
        "method": "clopper_pearson_exact",
    }


def paired_bootstrap_delta(
    base_values: Sequence[float],
    cand_values: Sequence[float],
    *,
    n_resamples: int = 2000,
    alpha: float = 0.05,
    seed: int = 0,
    cluster_ids: Sequence[str] | None = None,
) -> dict[str, Any]:
    """Paired bootstrap CI on `mean(cand) - mean(base)`, with optional cluster resampling."""
    if len(base_values) != len(cand_values):
        raise ValueError("base_values and cand_values must have equal length")
    n = len(base_values)
    if n == 0:
        raise ValueError("cannot bootstrap empty sequences")
    if n_resamples < 100:
        raise ValueError("n_resamples must be >= 100")
    if not (0.0 < alpha < 1.0):
        raise ValueError(f"alpha must be in (0, 1), got {alpha!r}")
    base_f = [float(x) for x in base_values]
    cand_f = [float(x) for x in cand_values]
    if any(not math.isfinite(x) for x in base_f) or any(not math.isfinite(x) for x in cand_f):
        raise ValueError("bootstrap inputs must all be finite numbers")
    deltas = [c - b for b, c in zip(base_f, cand_f)]
    if cluster_ids is not None:
        if len(cluster_ids) != n:
            raise ValueError("cluster_ids must match length of values")
        groups: dict[str, list[float]] = defaultdict(list)
        for cid, d in zip(cluster_ids, deltas):
            groups[str(cid)].append(d)
        cluster_list = [groups[k] for k in sorted(groups)]
    else:
        cluster_list = [[d] for d in deltas]

    # Store (sum, count) per cluster so resampled weighted means match exact observation weights.
    cluster_stats = [(sum(g), len(g)) for g in cluster_list]
    n_clusters = len(cluster_stats)
    rng = random.Random(seed)
    boot_means: list[float] = []
    for _ in range(n_resamples):
        total = 0.0
        count = 0
        for s, c in rng.choices(cluster_stats, k=n_clusters):
            total += s
            count += c
        boot_means.append(total / count)
    boot_means.sort()
    lo_idx = max(0, min(n_resamples - 1, int(math.floor((alpha / 2.0) * n_resamples))))
    hi_idx = max(0, min(n_resamples - 1, int(math.ceil((1.0 - alpha / 2.0) * n_resamples)) - 1))
    ge0 = sum(1 for x in boot_means if x >= 0.0) / n_resamples
    le0 = sum(1 for x in boot_means if x <= 0.0) / n_resamples
    p_two_sided = min(1.0, 2.0 * min(ge0, le0))
    base_mean = sum(base_f) / n
    cand_mean = sum(cand_f) / n
    return {
        "n": n,
        "n_clusters": n_clusters,
        "base_mean": base_mean,
        "cand_mean": cand_mean,
        "delta": cand_mean - base_mean,
        "ci_lower": boot_means[lo_idx],
        "ci_upper": boot_means[hi_idx],
        "alpha": alpha,
        "n_resamples": n_resamples,
        "seed": seed,
        "p_two_sided": p_two_sided,
    }


# ------------------------------------------------------- envelope builders


_STATE_SEQ = itertools.count(1)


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


def run_child(command: list[str], *, state: Path, data: bytes, env: dict[str, str],
              timeout: float = 15) -> tuple[subprocess.CompletedProcess, int | None]:
    """Use this child's high-water mark, never the running maximum of previous trials."""
    if sys.platform not in {"darwin", "linux"} or not hasattr(os, "wait4"):
        return subprocess.run(command, input=data, env=env, capture_output=True, timeout=timeout), None
    with (tempfile.TemporaryFile(dir=state) as source,
          tempfile.TemporaryFile(dir=state) as out,
          tempfile.TemporaryFile(dir=state) as err):
        source.write(data)
        source.seek(0)
        deadline = perf_counter_ns() + int(timeout * 1e9)
        with subprocess.Popen(command, stdin=source, stdout=out, stderr=err, env=env) as child:
            while True:
                pid, status, usage = os.wait4(child.pid, os.WNOHANG)
                if pid:
                    child.returncode = os.waitstatus_to_exitcode(status)
                    break
                if perf_counter_ns() >= deadline:
                    child.kill()
                    raise subprocess.TimeoutExpired(command, timeout)
                sleep(0.0005)
        out.seek(0)
        err.seek(0)
        proc = subprocess.CompletedProcess(command, child.returncode, out.read(), err.read())
        rss = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
        return proc, rss or None


def collect_binary_provenance(
    binary_path: str | Path,
    *,
    tool: str = "pleb",
    repo_dir: str | Path | None = None,
    features: Sequence[str] | None = None,
    build_id: str | None = None,
    git_rev: str | None = None,
) -> dict[str, Any]:
    """Collect reproducible provenance fields for a compiled local binary."""
    path = Path(binary_path)
    bsha = sha256_file(path)
    detected_build_id = build_id
    if tool == "pleb":
        # Never infer a transport from requested build flags or the package version.
        features = []
        detected_build_id = None
        try:
            with isolated_state_dir() as state:
                proc = subprocess.run(
                    [str(path), "--json", "status"], capture_output=True, text=True,
                    timeout=10, env=pleb_env(state), check=True,
                )
            status = json.loads(proc.stdout)
            if isinstance(status, dict):
                observed = status.get("build_id")
                if isinstance(observed, str) and re.fullmatch("[0-9a-f]{8,64}", observed):
                    detected_build_id = observed
                if status.get("cronet_enabled") is True:
                    features.append("cronet")
        except (OSError, subprocess.SubprocessError, ValueError):
            pass
        if bsha != sha256_file(path):
            raise ContractError("binary changed during provenance check")
    detected_rev = git_rev
    if detected_rev is None and repo_dir is not None:
        try:
            proc = subprocess.run(
                ["git", "-C", str(repo_dir), "rev-parse", "--short=12", "HEAD"],
                capture_output=True,
                text=True,
                timeout=10,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                detected_rev = proc.stdout.strip()
        except (OSError, subprocess.SubprocessError):
            pass
    return {
        "tool": tool,
        "binary_sha256": bsha,
        "build_id": detected_build_id,
        "git_rev": detected_rev or "unknown",
        "features": list(features) if features is not None else [],
        "recorded_at_utc": utc_now_iso(),
    }


def make_case(
    case_id: str,
    status: str,
    *,
    metrics: Mapping[str, Any] | None = None,
    tier0_vetoes: Sequence[str] | None = None,
    tier0_observations: Mapping[str, str] | None = None,
    failure_reason: str | None = None,
    stratum: str | None = None,
    family_id: str | None = None,
) -> dict[str, Any]:
    if not _is_nonempty_str(case_id):
        raise ContractError("case_id must be a non-empty string")
    if status not in CASE_STATUSES:
        raise ContractError(f"invalid case status {status!r}; expected one of {CASE_STATUSES}")
    vetoes = list(tier0_vetoes or [])
    for v in vetoes:
        if v not in TIER0_VETOES:
            raise ContractError(f"invalid tier0 veto {v!r}; expected one of {TIER0_VETOES}")
    if len(vetoes) != len(set(vetoes)):
        raise ContractError(f"duplicate tier0 vetoes in case {case_id!r}: {vetoes!r}")
    out: dict[str, Any] = {
        "case_id": case_id,
        "status": status,
        "metrics": dict(metrics or {}),
        "tier0_vetoes": vetoes,
        "failure_reason": failure_reason,
    }
    if stratum is not None:
        out["stratum"] = stratum
    if tier0_observations is not None:
        out["tier0_observations"] = dict(tier0_observations)
    if family_id is not None:
        out["family_id"] = family_id
    return out


def veto_counts(cases: Sequence[Mapping[str, Any]], code: str) -> dict[str, int]:
    """One independent observation per eligible case and veto, never per arm.

    An absent key is out of scope. An explicit veto is itself a failed
    observation, even on a legacy row without positive observation metadata.
    """
    eligible = attempted = evaluated = violations = 0
    for case in cases:
        failed = code in case["tier0_vetoes"]
        observation = "fail" if failed else case.get("tier0_observations", {}).get(code)
        if observation is None:
            continue
        eligible += 1
        attempted += observation != "unattempted"
        evaluated += observation in ("pass", "fail")
        violations += failed
    return {
        "eligible": eligible, "attempted": attempted, "evaluated": evaluated,
        "violations": violations, "unknown": eligible - evaluated,
    }


def veto_status(cases: Sequence[Mapping[str, Any]], code: str) -> str:
    counts = veto_counts(cases, code)
    if counts["violations"]:
        return "fail"
    if counts["unknown"]:
        return "unknown"
    return "pass" if counts["evaluated"] else "inapplicable"


def compute_arm_summary(
    cases: Sequence[Mapping[str, Any]],
    *,
    extra_metrics: Mapping[str, Any] | None = None,
    tier0_checks: Mapping[str, str] | None = None,
    confidence_bounds: Mapping[str, Any] | None = None,
    counts_override: Mapping[str, int] | None = None,
) -> dict[str, Any]:
    if counts_override is not None:
        counts = {k: int(counts_override.get(k, 0)) for k in CASE_STATUSES}
        counts["total"] = int(counts_override.get("total", sum(counts.values())))
    else:
        counts = {k: 0 for k in CASE_STATUSES}
        for c in cases:
            counts[c["status"]] += 1
        counts["total"] = len(cases)
    checks: dict[str, str] = {}
    for code in TIER0_VETOES:
        if tier0_checks and code in tier0_checks:
            checks[code] = tier0_checks[code]
        else:
            checks[code] = veto_status(cases, code)
    return {
        "counts": counts,
        "metrics": dict(extra_metrics or {}),
        "tier0_checks": checks,
        "confidence_bounds": dict(confidence_bounds or {}),
    }


def make_arm(
    *,
    arm_id: str,
    tool: str,
    custody_class: str,
    cases: Sequence[Mapping[str, Any]] = (),
    binary_sha256: str | None = None,
    build_id: str | None = None,
    git_rev: str = "unknown",
    features: Sequence[str] = (),
    runtime_config: Mapping[str, Any] | None = None,
    recorded_at_utc: str | None = None,
    summary_metrics: Mapping[str, Any] | None = None,
    tier0_checks: Mapping[str, str] | None = None,
    confidence_bounds: Mapping[str, Any] | None = None,
    counts_override: Mapping[str, int] | None = None,
) -> dict[str, Any]:
    case_list = [dict(c) for c in cases]
    return {
        "arm_id": arm_id,
        "tool": tool,
        "binary_sha256": binary_sha256,
        "build_id": build_id,
        "git_rev": git_rev,
        "features": list(features),
        "runtime_config": dict(runtime_config or {}),
        "recorded_at_utc": recorded_at_utc or utc_now_iso(),
        "custody_class": custody_class,
        "cases": case_list,
        "summary": compute_arm_summary(
            case_list,
            extra_metrics=summary_metrics,
            tier0_checks=tier0_checks,
            confidence_bounds=confidence_bounds,
            counts_override=counts_override,
        ),
    }


def make_envelope(
    *,
    suite: str,
    cohort_id: str,
    cohort_sha256: str,
    split: str,
    scorer_version: str,
    tokenizer: str,
    arms: Sequence[Mapping[str, Any]],
    budgets: Mapping[str, Any] | None = None,
    look_number: int = 0,
    expected_case_ids: Sequence[str] | None = None,
    cohort_created_utc: str | None = None,
    cohort_status: str = "active",
    aggregate_only: bool = False,
    is_durable_cohort: bool = False,
    cohort_storage_path: str | None = None,
    authorization: Mapping[str, Any] | None = None,
    sealed_source: str | None = None,
    metadata: Mapping[str, Any] | None = None,
    validate: bool = True,
) -> dict[str, Any]:
    run: dict[str, Any] = {
        "suite": suite,
        "cohort_id": cohort_id,
        "cohort_sha256": cohort_sha256,
        "split": split,
        "scorer_version": scorer_version,
        "tokenizer": tokenizer,
        "budgets": dict(budgets or {}),
        "look_number": look_number,
        "cohort_created_utc": cohort_created_utc or utc_now_iso(),
        "cohort_status": cohort_status,
        "aggregate_only": bool(aggregate_only),
        "is_durable_cohort": bool(is_durable_cohort),
    }
    if expected_case_ids is not None:
        run["expected_case_ids"] = list(expected_case_ids)
    if cohort_storage_path is not None:
        run["cohort_storage_path"] = str(cohort_storage_path)
    if authorization is not None:
        run["authorization"] = dict(authorization)
    if sealed_source is not None:
        run["sealed_source"] = sealed_source

    env: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "run": run,
        "arms": [dict(a) for a in arms],
        "metadata": dict(metadata if metadata is not None else {"redacted": True}),
    }
    if validate:
        assert_valid_envelope(env)
    return env


# --------------------------------------------------------------- validation


def _validate_case_list(
    cases: Any,
    arm_label: str,
    *,
    aggregate_only: bool,
) -> tuple[list[str], set[str], set[str]]:
    issues: list[str] = []
    seen_ids: set[str] = set()
    triggered_vetoes: set[str] = set()
    if not isinstance(cases, list):
        return [f"{arm_label}.cases: must be a list"], seen_ids, triggered_vetoes
    if aggregate_only and cases:
        issues.append(f"{arm_label}.cases: must be empty when aggregate_only=true")
        return issues, seen_ids, triggered_vetoes
    for idx, case in enumerate(cases):
        cp = f"{arm_label}.cases[{idx}]"
        if not isinstance(case, dict):
            issues.append(f"{cp}: must be an object")
            continue
        cid = case.get("case_id")
        if not _is_nonempty_str(cid):
            issues.append(f"{cp}.case_id: must be a non-empty string")
        elif cid in seen_ids:
            issues.append(f"{cp}.case_id: duplicate case_id {cid!r}")
        else:
            seen_ids.add(cid)
        status = case.get("status")
        if status not in CASE_STATUSES:
            issues.append(f"{cp}.status: invalid status {status!r}")
        if not isinstance(case.get("metrics"), dict):
            issues.append(f"{cp}.metrics: must be an object")
        vetoes = case.get("tier0_vetoes")
        if not isinstance(vetoes, list):
            issues.append(f"{cp}.tier0_vetoes: must be a list")
        else:
            seen_v: set[str] = set()
            for v in vetoes:
                if v not in TIER0_VETOES:
                    issues.append(f"{cp}.tier0_vetoes: invalid veto {v!r}")
                elif v in seen_v:
                    issues.append(f"{cp}.tier0_vetoes: duplicate veto {v!r}")
                else:
                    seen_v.add(v)
                    triggered_vetoes.add(v)
        observations = case.get("tier0_observations", {})
        if not isinstance(observations, dict):
            issues.append(f"{cp}.tier0_observations: must be an object")
        elif isinstance(vetoes, list):
            for code, result in observations.items():
                if code not in TIER0_VETOES or result not in ("pass", "fail", "unknown", "unattempted"):
                    issues.append(f"{cp}.tier0_observations: invalid {code!r} or result {result!r}")
                elif (result == "fail") != (code in vetoes):
                    issues.append(f"{cp}.tier0_observations.{code}: disagrees with tier0_vetoes")
                elif result == "pass" and status in ("unknown", "inapplicable"):
                    issues.append(f"{cp}.tier0_observations.{code}: unusable case cannot certify pass")
        fr = case.get("failure_reason")
        if fr is not None and not isinstance(fr, str):
            issues.append(f"{cp}.failure_reason: must be string or null")
    return issues, seen_ids, triggered_vetoes


def validate_paired_arms(
    arms: Sequence[Mapping[str, Any]],
    *,
    expected_case_ids: Sequence[str] | None = None,
    aggregate_only: bool = False,
) -> list[str]:
    """Validate exact paired denominators across arms (`docs/45 §2` rule 3)."""
    issues: list[str] = []
    if not arms:
        return ["arms: must be non-empty"]
    if aggregate_only:
        totals: dict[str, int] = {}
        for arm in arms:
            aid = str(arm.get("arm_id", "?"))
            summary = arm.get("summary")
            counts = summary.get("counts") if isinstance(summary, dict) else None
            total = counts.get("total") if isinstance(counts, dict) else None
            if not _is_nonneg_int(total):
                issues.append(f"arm {aid!r}: aggregate_only requires integer summary.counts.total")
            else:
                totals[aid] = total
        unique_totals = set(totals.values())
        if len(unique_totals) > 1:
            issues.append(f"aggregate_only arms disagree on denominator totals: {totals}")
        return issues

    expected_set: set[str] | None = None
    if expected_case_ids is not None:
        if not isinstance(expected_case_ids, list) and not isinstance(expected_case_ids, tuple):
            issues.append("run.expected_case_ids: must be a list of strings")
        else:
            seen_exp: set[str] = set()
            for cid in expected_case_ids:
                if not _is_nonempty_str(cid):
                    issues.append(f"run.expected_case_ids: invalid case_id {cid!r}")
                elif cid in seen_exp:
                    issues.append(f"run.expected_case_ids: duplicate case_id {cid!r}")
                else:
                    seen_exp.add(cid)
            expected_set = seen_exp

    arm_sets: list[tuple[str, set[str]]] = []
    for idx, arm in enumerate(arms):
        aid = str(arm.get("arm_id", f"arm[{idx}]"))
        cases = arm.get("cases", [])
        if not isinstance(cases, list):
            continue
        ids: set[str] = set()
        for c in cases:
            if isinstance(c, dict) and _is_nonempty_str(c.get("case_id")):
                cid = c["case_id"]
                if cid in ids:
                    issues.append(f"arm {aid!r}: duplicate case_id {cid!r}")
                ids.add(cid)
        arm_sets.append((aid, ids))
        if expected_set is not None:
            missing = sorted(expected_set - ids)
            extra = sorted(ids - expected_set)
            if missing:
                issues.append(f"arm {aid!r}: missing expected case_id(s): {missing[:10]}")
            if extra:
                issues.append(f"arm {aid!r}: unexpected extra case_id(s): {extra[:10]}")

    if len(arm_sets) >= 2:
        ref_id, ref_set = arm_sets[0]
        for aid, ids in arm_sets[1:]:
            missing = sorted(ref_set - ids)
            extra = sorted(ids - ref_set)
            if missing or extra:
                issues.append(
                    f"paired denominator mismatch between {ref_id!r} and {aid!r}: "
                    f"missing={missing[:5]} extra={extra[:5]}"
                )
    return issues


def validate_envelope(
    envelope: Any,
    *,
    env_secrets: Mapping[str, str] | None = None,
    check_env_secrets: bool = True,
    require_pleb_binary: bool = False,
) -> list[str]:
    """Validate a `pleb-eval-v1` envelope; return a list of violation strings."""
    if not isinstance(envelope, dict):
        return ["$: envelope must be a JSON object"]
    issues = _check_finite_json(envelope)
    if envelope.get("schema_version") != SCHEMA_VERSION:
        issues.append(
            f"$.schema_version: expected {SCHEMA_VERSION!r}, got {envelope.get('schema_version')!r}"
        )

    run = envelope.get("run")
    if not isinstance(run, dict):
        issues.append("$.run: must be an object")
        return issues

    suite = run.get("suite")
    if not _is_nonempty_str(suite):
        issues.append("$.run.suite: must be a non-empty string")
    for field in ("cohort_id", "scorer_version", "tokenizer"):
        if not _is_nonempty_str(run.get(field)):
            issues.append(f"$.run.{field}: must be a non-empty string")
    if not _is_sha256(run.get("cohort_sha256")):
        issues.append("$.run.cohort_sha256: must be 64 lowercase hex characters")
    split = run.get("split")
    if split not in SPLITS:
        issues.append(f"$.run.split: invalid split {split!r}; expected one of {SPLITS}")
    if not isinstance(run.get("budgets"), dict):
        issues.append("$.run.budgets: must be an object")
    look_number = run.get("look_number")
    if not _is_nonneg_int(look_number):
        issues.append("$.run.look_number: must be a non-negative integer")
    created = run.get("cohort_created_utc")
    if created is not None and (not isinstance(created, str) or not _ISO_UTC_RE.match(created)):
        issues.append(f"$.run.cohort_created_utc: invalid ISO-8601 UTC timestamp {created!r}")
    cstatus = run.get("cohort_status", "active")
    if cstatus not in COHORT_STATUSES:
        issues.append(f"$.run.cohort_status: invalid status {cstatus!r}")
    aggregate_only = run.get("aggregate_only", False)
    if type(aggregate_only) is not bool:
        issues.append("$.run.aggregate_only: must be a boolean")
        aggregate_only = False
    is_durable = run.get("is_durable_cohort", False)
    if type(is_durable) is not bool:
        issues.append("$.run.is_durable_cohort: must be a boolean")
        is_durable = False
    storage_path = run.get("cohort_storage_path")
    if storage_path is not None and not isinstance(storage_path, str):
        issues.append("$.run.cohort_storage_path: must be a string or null")
        storage_path = None
    sealed_source = run.get("sealed_source")
    is_wmb = _is_wmb_suite(suite if isinstance(suite, str) else None, sealed_source)

    # Split authority enforcement for WebMainBench sealed splits.
    if is_wmb and split in ("holdout", "vault"):
        auth = run.get("authorization")
        if not isinstance(auth, dict):
            issues.append(
                f"$.run.authorization: required for WebMainBench split {split!r} (docs/36 §3)"
            )
        else:
            try:
                authorize_wmb_split(
                    split,
                    verifier_authorized=bool(auth.get("verifier_authorized")),
                    milestone_claim=bool(auth.get("milestone_claim")),
                    look_number=look_number if _is_nonneg_int(look_number) else None,
                    purpose=str(auth.get("purpose", "barrier")),
                )
            except SplitAuthorityError as exc:
                issues.append(f"$.run.authorization: {exc}")
        if not aggregate_only:
            issues.append(
                f"$.run.aggregate_only: must be true for WebMainBench split {split!r} (docs/36 §3)"
            )

    if split == "vault" and not aggregate_only:
        issues.append("$.run.aggregate_only: must be true for vault split (docs/36 §3)")

    # Validate arms.
    arms = envelope.get("arms")
    if not isinstance(arms, list) or not arms:
        issues.append("$.arms: must be a non-empty list")
        return issues

    seen_arm_ids: set[str] = set()
    for idx, arm in enumerate(arms):
        ap = f"$.arms[{idx}]"
        if not isinstance(arm, dict):
            issues.append(f"{ap}: must be an object")
            continue
        arm_id = arm.get("arm_id")
        if not _is_nonempty_str(arm_id):
            issues.append(f"{ap}.arm_id: must be a non-empty string")
        elif arm_id in seen_arm_ids:
            issues.append(f"{ap}.arm_id: duplicate arm_id {arm_id!r}")
        else:
            seen_arm_ids.add(arm_id)
        tool = arm.get("tool")
        if not _is_nonempty_str(tool):
            issues.append(f"{ap}.tool: must be a non-empty string")
        cc = arm.get("custody_class")
        if cc not in CUSTODY_CLASSES:
            issues.append(
                f"{ap}.custody_class: invalid value {cc!r}; expected one of {CUSTODY_CLASSES}"
            )
        rc = arm.get("runtime_config")
        if not isinstance(rc, dict):
            issues.append(f"{ap}.runtime_config: must be an object")
            rc = {}
        bsha = arm.get("binary_sha256")
        adapter = str(rc.get("adapter", "")).lower()
        is_mock_or_nonbin = adapter in _NON_BINARY_ADAPTERS or rc.get("mock") is True
        if bsha is None:
            if tool == "pleb" and (require_pleb_binary or not is_mock_or_nonbin):
                issues.append(
                    f"{ap}.binary_sha256: required (64-hex sha256) for non-mock pleb arm"
                )
        elif not _is_sha256(bsha):
            issues.append(f"{ap}.binary_sha256: must be 64 lowercase hex characters or null")
        bid = arm.get("build_id")
        if bid is not None and not _is_nonempty_str(bid):
            issues.append(f"{ap}.build_id: must be a non-empty string or null")
        if not _is_nonempty_str(arm.get("git_rev")):
            issues.append(f"{ap}.git_rev: must be a non-empty string")
        feats = arm.get("features")
        if not isinstance(feats, list) or not all(isinstance(f, str) for f in feats):
            issues.append(f"{ap}.features: must be a list of strings")
        rec_at = arm.get("recorded_at_utc")
        if not isinstance(rec_at, str) or not _ISO_UTC_RE.match(rec_at):
            issues.append(f"{ap}.recorded_at_utc: invalid ISO-8601 UTC timestamp {rec_at!r}")

        case_issues, _, triggered_vetoes = _validate_case_list(
            arm.get("cases"), ap, aggregate_only=aggregate_only
        )
        issues.extend(case_issues)

        summary = arm.get("summary")
        if not isinstance(summary, dict):
            issues.append(f"{ap}.summary: must be an object")
            continue
        counts = summary.get("counts")
        if not isinstance(counts, dict) or not all(
            _is_nonneg_int(counts.get(st)) for st in (*CASE_STATUSES, "total")
        ):
            issues.append(f"{ap}.summary.counts: require all non-negative integer counts")
        elif sum(counts[st] for st in CASE_STATUSES) != counts["total"]:
            issues.append(f"{ap}.summary.counts: status sum differs from total")
        elif not aggregate_only and not case_issues:
            for st in CASE_STATUSES:
                if counts[st] != sum(c["status"] == st for c in arm["cases"]):
                    issues.append(f"{ap}.summary.counts.{st}: disagrees with cases")
        checks = summary.get("tier0_checks")
        if not isinstance(checks, dict) or set(checks) != set(TIER0_VETOES):
            issues.append(f"{ap}.summary.tier0_checks: require exactly {TIER0_VETOES}")
            checks = checks if isinstance(checks, dict) else {}
        for code in TIER0_VETOES:
            status = checks.get(code)
            if code in triggered_vetoes and status != "fail":
                issues.append(f"{ap}.summary.tier0_checks.{code}: case triggered {code}, require fail")
            elif status not in TIER0_CHECK_STATUSES:
                issues.append(f"{ap}.summary.tier0_checks.{code}: invalid status {status!r}")
            elif not case_issues and status == "inapplicable" and veto_counts(arm["cases"], code)["eligible"]:
                issues.append(f"{ap}.summary.tier0_checks.{code}: cannot omit eligible observations")

    issues.extend(
        validate_paired_arms(
            [arm for arm in arms if isinstance(arm, dict)],
            expected_case_ids=run.get("expected_case_ids"),
            aggregate_only=aggregate_only,
        )
    )
    issues.extend(
        check_no_sealed_ids(
            envelope,
            split=split if isinstance(split, str) else None,
            suite=suite if isinstance(suite, str) else None,
            aggregate_only=aggregate_only,
            sealed_source=sealed_source,
        )
    )
    issues.extend(
        validate_custody(
            envelope,
            env_secrets=env_secrets,
            check_env_secrets=check_env_secrets,
            is_durable_cohort=is_durable,
            cohort_storage_path=storage_path,
        )
    )
    return issues


def assert_valid_envelope(
    envelope: Any,
    *,
    env_secrets: Mapping[str, str] | None = None,
    check_env_secrets: bool = True,
    require_pleb_binary: bool = False,
) -> None:
    issues = validate_envelope(
        envelope,
        env_secrets=env_secrets,
        check_env_secrets=check_env_secrets,
        require_pleb_binary=require_pleb_binary,
    )
    if issues:
        raise ContractError("; ".join(issues))


def validate_paired_envelopes(
    base_env: Mapping[str, Any],
    cand_env: Mapping[str, Any],
) -> list[str]:
    """Ensure two envelopes are directly comparable (`docs/45 §2` rules 3–4)."""
    issues: list[str] = []
    issues.extend(f"base: {m}" for m in validate_envelope(base_env))
    issues.extend(f"cand: {m}" for m in validate_envelope(cand_env))
    if issues:
        return issues
    br, cr = base_env["run"], cand_env["run"]
    for field in (
        "suite",
        "cohort_id",
        "cohort_sha256",
        "split",
        "scorer_version",
        "tokenizer",
        "budgets",
        "aggregate_only",
    ):
        if br.get(field) != cr.get(field):
            issues.append(
                f"unpaired run.{field}: base={br.get(field)!r} vs cand={cr.get(field)!r}"
            )
    if issues:
        return issues
    combined_arms = [
        {**a, "arm_id": f"base::{a['arm_id']}"} for a in base_env["arms"]
    ] + [{**a, "arm_id": f"cand::{a['arm_id']}"} for a in cand_env["arms"]]
    issues.extend(
        validate_paired_arms(
            combined_arms,
            expected_case_ids=br.get("expected_case_ids"),
            aggregate_only=bool(br.get("aggregate_only")),
        )
    )
    return issues


def write_envelope(
    path: str | Path,
    envelope: Mapping[str, Any],
    *,
    validate: bool = True,
) -> Path:
    if validate:
        assert_valid_envelope(envelope)
    out = Path(path)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(
        json.dumps(envelope, indent=2, ensure_ascii=False, allow_nan=False) + "\n",
        encoding="utf-8",
    )
    return out


def load_envelope(path: str | Path, *, validate: bool = True) -> dict[str, Any]:
    data = json.loads(Path(path).read_text(encoding="utf-8"))
    if validate:
        assert_valid_envelope(data)
    return data


# ----------------------------------------------------------------------- CLI


def _cli(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    pv = sub.add_parser("validate", help="Validate a pleb-eval-v1 JSON envelope")
    pv.add_argument("path", type=Path)
    pv.add_argument("--require-pleb-binary", action="store_true")

    ps = sub.add_parser("check-wmb-split", help="Verify WebMainBench split authorization")
    ps.add_argument("--split", choices=WMB_SPLITS, required=True)
    ps.add_argument("--verifier-authorized", action="store_true")
    ps.add_argument("--milestone-claim", action="store_true")
    ps.add_argument("--look-number", type=int)

    pc = sub.add_parser("check-custody", help="Scan a JSON file for custody/redaction violations")
    pc.add_argument("path", type=Path)
    pc.add_argument("--durable", action="store_true")
    pc.add_argument("--storage-path")

    args = parser.parse_args(argv)
    if args.cmd == "validate":
        data = json.loads(args.path.read_text(encoding="utf-8"))
        issues = validate_envelope(data, require_pleb_binary=args.require_pleb_binary)
        if issues:
            print(json.dumps({"valid": False, "issues": issues}, indent=2))
            return 2
        print(json.dumps({"valid": True, "schema_version": SCHEMA_VERSION}))
        return 0
    if args.cmd == "check-wmb-split":
        try:
            auth = authorize_wmb_split(
                args.split,
                verifier_authorized=args.verifier_authorized,
                milestone_claim=args.milestone_claim,
                look_number=args.look_number,
            )
        except SplitAuthorityError as exc:
            print(json.dumps({"authorized": False, "error": str(exc)}, indent=2))
            return 2
        print(json.dumps({"authorized": True, "authorization": auth}, indent=2))
        return 0
    if args.cmd == "check-custody":
        data = json.loads(args.path.read_text(encoding="utf-8"))
        issues = validate_custody(
            data,
            is_durable_cohort=args.durable,
            cohort_storage_path=args.storage_path,
        )
        if issues:
            print(json.dumps({"valid": False, "issues": issues}, indent=2))
            return 2
        print(json.dumps({"valid": True}))
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(_cli())
