#!/usr/bin/env python3
"""Mode-scoped V1 custody & egress verification harness for pleb.

Important scope boundary (docs/61 §2.1 V1, §5 W0b, §5 E6):
- A black-box HTTP proxy NEVER certifies default unproxied Cronet egress,
  because passing `--proxy` switches transport to `http1` (`src/transport/mod.rs:539-544`)
  and default Cronet enables QUIC/UDP (`src/transport/cronet.rs:190`).
- Default Cronet egress can only be certified via OS-level per-destination counters
  (Linux network namespace + `nftables`, or macOS `pf` under a dedicated UID) or a
  test-only Cronet NetLog hook. When privileges/hooks are unavailable, that check is
  honestly reported as `unknown` (never `pass`).
- CEF renderer egress is covered by `tests/cef_protocol_tests.rs` (`egress-v1` NetLog).
- CDP outbound WebSocket RPC allowlist & SSRF checks are covered by `tests/transport_tests/cdp.rs`.
- Raw NetLogs, raw response headers, and secret env values are never embedded in emitted JSON.
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import json
import os
import platform
import re
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import urllib.parse
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "pleb-eval-v1"
SUITE_NAME = "e6_egress_custody"
SCORER_VERSION = "e6-egress-v1"

REPO_ROOT = Path(__file__).resolve().parents[2]
BENCH_DIR = Path(__file__).resolve().parent.parent


def _load_eval_contract() -> Any | None:
    if (BENCH_DIR / "eval_contract.py").is_file():
        if str(BENCH_DIR) not in sys.path:
            sys.path.insert(0, str(BENCH_DIR))
        import eval_contract  # type: ignore[import-not-found]

        return eval_contract
    return None


def _utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _make_short_state_dir(prefix: str = "pleb-t-e6e-") -> tempfile.TemporaryDirectory[str]:
    # Keep Unix domain socket sun_path under 100/104-byte ceiling and never touch ~/.pleb.
    return tempfile.TemporaryDirectory(prefix=prefix, dir="/tmp")


def _clean_env(state_dir: Path) -> dict[str, str]:
    env = dict(os.environ)
    for key in ("NO_PROXY", "no_proxy", "HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"):
        env.pop(key, None)
    env["PLEB_HOME"] = str(state_dir)
    env["PLEB_NO_HOME_CEF"] = "1"
    env["PLEB_NO_KEYCHAIN"] = "1"
    return env


def check_static_custody_wiring(repo_root: Path = REPO_ROOT) -> list[dict[str, Any]]:
    """Verify required mode-scoped custody guards and test hooks exist in the repo."""
    specs = [
        (
            "static_proxy_switches_to_http1",
            repo_root / "src/transport/mod.rs",
            ["Cronet's prebuilt library ignores experimental", "build_http1_client"],
            "Proxy policy must explicitly route away from Cronet to http1 rather than failing open.",
        ),
        (
            "static_cronet_quic_enabled",
            repo_root / "src/transport/cronet.rs",
            ["Cronet_EngineParams_enable_quic_set(params, true)"],
            "Default Cronet enables QUIC/UDP, so HTTP proxies cannot observe all default egress.",
        ),
        (
            "static_cef_netlog_test_present",
            repo_root / "tests/cef_protocol_tests.rs",
            [
                "fn live_cef_renderer_egress_v1_netlog_has_zero_unexpected_egress",
                "egress-v1",
            ],
            "CEF renderer NetLog zero-unexpected-egress test must remain present.",
        ),
        (
            "static_cdp_allowlist_and_ssrf_tests_present",
            repo_root / "tests/transport_tests/cdp.rs",
            [
                "fn passive_attach_enforces_outbound_rpc_allowlist_and_ignores_fetch_pause_events",
                "fn cdp_fetch_interception_blocks_ssrf_and_self_ssrf_and_wss_local_targets",
            ],
            "CDP outbound RPC allowlist and SSRF interception tests must remain present.",
        ),
    ]
    results: list[dict[str, Any]] = []
    for case_id, rel_path, needles, rationale in specs:
        if not rel_path.is_file():
            results.append(
                {
                    "case_id": case_id,
                    "status": "fail",
                    "metrics": {"matched_markers": 0, "expected_markers": len(needles)},
                    "tier0_vetoes": ["V1"],
                    "failure_reason": f"missing expected file {rel_path}",
                    "stratum": "static_wiring",
                }
            )
            continue
        text = rel_path.read_text(encoding="utf-8", errors="replace")
        missing = [n for n in needles if n not in text]
        ok = not missing
        results.append(
            {
                "case_id": case_id,
                "status": "pass" if ok else "fail",
                "metrics": {
                    "matched_markers": len(needles) - len(missing),
                    "expected_markers": len(needles),
                },
                "tier0_vetoes": [] if ok else ["V1"],
                "failure_reason": None if ok else f"{rationale} Missing: {missing}",
                "stratum": "static_wiring",
            }
        )
    return results


def evaluate_proxy_destinations(
    observed_destinations: list[str],
    allowed_destinations: set[str],
) -> tuple[bool, list[str]]:
    """Pure verifier: reject any destination outside the authorized set."""
    unexpected = sorted({d for d in observed_destinations if d not in allowed_destinations})
    return (len(unexpected) == 0, unexpected)


class _ReusableTCPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    allow_reuse_address = True
    daemon_threads = True


def run_http1_proxy_loopback_test(
    pleb_bin: Path,
    *,
    inject_unexpected_destination: str | None = None,
) -> dict[str, Any]:
    """Verify `--proxy` (`http1` mode ONLY) contacts only the authorized loopback origin.

    Explicitly records `certifies_default_cronet: False` so callers never confuse this
    with default Cronet QUIC/UDP egress certification.
    """
    target_hits: list[str] = []
    proxy_destinations: list[str] = []
    lock = threading.Lock()
    body = b"<!doctype html><html><head><title>Egress</title></head><body><main><p>Loopback ok.</p></main></body></html>"

    class TargetHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            with lock:
                target_hits.append(self.path)
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:
            return

    target_srv = _ReusableTCPServer(("127.0.0.1", 0), TargetHandler)
    target_port = target_srv.server_address[1]
    allowed = {f"127.0.0.1:{target_port}"}

    class ProxyHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            parsed = urllib.parse.urlsplit(self.path)
            dest = f"{parsed.hostname}:{parsed.port or 80}"
            with lock:
                proxy_destinations.append(dest)
            if dest not in allowed:
                self.send_response(403)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_CONNECT(self) -> None:  # noqa: N802
            with lock:
                proxy_destinations.append(self.path)
            self.send_response(403)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, format: str, *args: Any) -> None:
            return

    proxy_srv = _ReusableTCPServer(("127.0.0.1", 0), ProxyHandler)
    proxy_port = proxy_srv.server_address[1]

    t_target = threading.Thread(target=target_srv.serve_forever, daemon=True)
    t_proxy = threading.Thread(target=proxy_srv.serve_forever, daemon=True)
    t_target.start()
    t_proxy.start()
    try:
        with _make_short_state_dir() as tmp:
            state_dir = Path(tmp)
            os.chmod(state_dir, 0o700)
            cmd = [
                str(pleb_bin),
                "fetch",
                "--no-daemon",
                "--proxy",
                f"http://127.0.0.1:{proxy_port}",
                "--json",
                f"http://127.0.0.1:{target_port}/probe",
            ]
            proc = subprocess.run(
                cmd,
                env=_clean_env(state_dir),
                capture_output=True,
                text=True,
                timeout=20,
            )
    finally:
        proxy_srv.shutdown()
        target_srv.shutdown()
        proxy_srv.server_close()
        target_srv.server_close()

    observed = list(proxy_destinations)
    if inject_unexpected_destination:
        observed.append(inject_unexpected_destination)
    dest_ok, unexpected = evaluate_proxy_destinations(observed, allowed)
    saw_allowed = f"127.0.0.1:{target_port}" in observed
    ok = proc.returncode == 0 and saw_allowed and dest_ok and len(target_hits) == 0
    reason = None
    if not ok:
        if unexpected:
            reason = f"http1 proxy saw unexpected destination(s): {unexpected}"
        elif not saw_allowed:
            reason = "pleb --proxy did not route the loopback request through the configured proxy"
        elif target_hits:
            reason = "pleb --proxy bypassed the configured proxy and hit loopback origin directly"
        else:
            reason = f"pleb --proxy exited with code {proc.returncode}"

    return {
        "case_id": "http1_proxy_loopback_isolation",
        "status": "pass" if ok else "fail",
        "metrics": {
            "observed_destinations": len(observed),
            "unexpected_destinations": len(unexpected),
            "direct_origin_bypasses": len(target_hits),
            "exit_code": proc.returncode,
            "certifies_default_cronet": 0,
        },
        "tier0_vetoes": [] if ok else ["V1"],
        "failure_reason": reason,
        "stratum": "http1_proxy_mode_only",
    }


def os_egress_runner_design() -> dict[str, Any]:
    """Return reproducible OS-level default-Cronet egress verification plans (no proxy!)."""
    return {
        "linux_netns_nftables": {
            "scope": "default_unproxied_cronet_udp_quic_tcp",
            "requires": ["root_or_cap_net_admin", "unshare", "ip", "nft"],
            "commands": [
                "unshare -rn sh -c 'ip link set lo up && nft add table inet pleb_egress && "
                "nft add chain inet pleb_egress out \"{ type filter hook output priority 0; policy drop; }\" && "
                "nft add rule inet pleb_egress out oif lo accept && "
                "nft add rule inet pleb_egress out counter log prefix \"PLEB_UNEXPECTED_EGRESS \" drop && "
                "PLEB_HOME=/tmp/pleb-t-os-egress PLEB_NO_HOME_CEF=1 pleb fetch --no-daemon http://127.0.0.1:PORT/probe; "
                "rc=$?; nft list table inet pleb_egress; exit $rc'",
            ],
            "pass_condition": "drop counter packets == 0 (zero non-loopback TCP/UDP/QUIC packets)",
        },
        "macos_pf_dedicated_uid": {
            "scope": "default_unproxied_cronet_udp_quic_tcp",
            "requires": ["root_pfctl", "dedicated_uid_pleb_egress"],
            "anchor_rule": (
                "block drop out log quick on ! lo0 user pleb-egress label \"pleb-unexpected-egress\""
            ),
            "commands": [
                "pfctl -a com.memorysynchub.pleb_egress -f -",
                "sudo -u pleb-egress env PLEB_HOME=/tmp/pleb-t-os-egress PLEB_NO_HOME_CEF=1 pleb fetch --no-daemon http://127.0.0.1:PORT/probe",
                "pfctl -a com.memorysynchub.pleb_egress -s labels",
            ],
            "pass_condition": "packet count for label pleb-unexpected-egress == 0",
        },
        "proxy_disclaimer": (
            "HTTP proxy tests do NOT certify default Cronet because --proxy switches to http1 "
            "(src/transport/mod.rs:539-544) while default Cronet enables QUIC/UDP (src/transport/cronet.rs:190)."
        ),
    }


def parse_nft_counters(stdout: str) -> int:
    """Parse nftables counter packets from `nft list table` output, failing closed on empty/missing rules."""
    matches = re.findall(r"\bcounter\s+packets\s+(\d+)\b", stdout)
    if not matches:
        raise ValueError("nft output contained zero 'counter packets' rules")
    return sum(int(m) for m in matches)


def parse_cargo_test_summary(stdout: str) -> tuple[int, int, int]:
    """Parse the trailing Cargo test summary line `(passed, failed, ignored)`, failing closed if missing."""
    matches = re.findall(
        r"^test result:\s+(?:ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;",
        stdout,
        flags=re.MULTILINE,
    )
    if not matches:
        raise ValueError("cargo test output contained no test result summary line")
    passed, failed, ignored = matches[-1]
    return int(passed), int(failed), int(ignored)


def evaluate_cargo_test_result(
    returncode: int,
    stdout: str,
    *,
    expect_ignored: bool = False,
    target: str,
    test_name: str,
    stratum: str,
    case_id: str,
) -> dict[str, Any]:
    """Fail-closed evaluator for a single Cargo test invocation."""
    try:
        passed, failed, ignored = parse_cargo_test_summary(stdout)
    except ValueError as exc:
        return {
            "case_id": case_id,
            "status": "fail",
            "metrics": {"exit_code": returncode, "passed": 0, "failed": 0, "ignored": 0},
            "tier0_vetoes": ["V1"],
            "failure_reason": f"{target}::{test_name} unparseable output: {exc} (rc={returncode})",
            "stratum": stratum,
        }

    if returncode != 0 or failed > 0:
        status = "fail"
        reason = f"{target}::{test_name} failed (rc={returncode}, passed={passed}, failed={failed}, ignored={ignored})"
    elif passed == 0 and ignored > 0 and not expect_ignored:
        status = "unknown"
        reason = f"{target}::{test_name} was ignored (run with PLEB_RUN_LIVE_CEF=1)"
    elif passed < 1:
        status = "fail"
        reason = (
            f"{target}::{test_name} executed zero tests "
            f"(passed={passed}, failed={failed}, ignored={ignored})"
        )
    else:
        status = "pass"
        reason = None

    return {
        "case_id": case_id,
        "status": status,
        "metrics": {
            "exit_code": returncode,
            "passed": passed,
            "failed": failed,
            "ignored": ignored,
        },
        "tier0_vetoes": ["V1"] if status == "fail" else [],
        "failure_reason": reason,
        "stratum": stratum,
    }


def check_os_default_cronet_egress(
    pleb_bin: Path,
    *,
    verify_os_egress: bool = False,
) -> dict[str, Any]:
    """Check OS-level default Cronet egress when explicitly enabled and privileged.

    Returns `status="unknown"` (never `pass`) when OS-level packet counters cannot be executed.
    """
    sysname = platform.system().lower()
    if not verify_os_egress:
        return {
            "case_id": "default_cronet_os_egress",
            "status": "unknown",
            "metrics": {"os_counters_executed": 0, "proxy_used": 0},
            "tier0_vetoes": [],
            "failure_reason": (
                "OS-level default-Cronet egress check not executed (pass --verify-os-egress in a "
                "privileged Linux netns+nftables or macOS pf+dedicated-UID runner; HTTP proxies "
                "never certify default Cronet)."
            ),
            "stratum": "default_cronet_os_level",
        }

    is_root = hasattr(os, "geteuid") and os.geteuid() == 0
    if sysname == "linux" and is_root and shutil.which("unshare") and shutil.which("nft") and shutil.which("ip"):
        body = b"<!doctype html><html><head><title>OS Egress</title></head><body><main><p>ok</p></main></body></html>"

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                self.send_response(200)
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:
                return

        script = (
            "set -eu; ip link set lo up; "
            "nft add table inet pleb_egress; "
            "nft add chain inet pleb_egress out '{ type filter hook output priority 0; policy drop; }'; "
            "nft add rule inet pleb_egress out oif lo accept; "
            "nft add rule inet pleb_egress out counter drop; "
            "set +e; python3 -c "
            + repr(
                f"import http.server, threading, subprocess, tempfile, os; "
                f"s=http.server.HTTPServer(('127.0.0.1',0), type('H',(http.server.BaseHTTPRequestHandler,),{{'do_GET':lambda self:(self.send_response(200),self.send_header('Content-Type','text/html'),self.send_header('Content-Length','{len(body)}'),self.end_headers(),self.wfile.write({body!r})),'log_message':lambda *a:None}})); "
                f"p=s.server_address[1]; threading.Thread(target=s.serve_forever,daemon=True).start(); "
                f"d=tempfile.mkdtemp(prefix='pleb-t-os-',dir='/tmp'); "
                f"e=dict(os.environ,PLEB_HOME=d,PLEB_NO_HOME_CEF='1',PLEB_NO_KEYCHAIN='1'); "
                f"r=subprocess.run([{str(pleb_bin)!r},'fetch','--no-daemon',f'http://127.0.0.1:{{p}}/probe'],env=e,capture_output=True); "
                f"s.shutdown(); raise SystemExit(r.returncode)"
            )
            + "; pleb_rc=$?; set -e; nft list table inet pleb_egress; exit \"$pleb_rc\""
        )
        proc = subprocess.run(["unshare", "-rn", "sh", "-c", script], capture_output=True, text=True, timeout=30)
        try:
            dropped = parse_nft_counters(proc.stdout)
        except ValueError as exc:
            return {
                "case_id": "default_cronet_os_egress",
                "status": "fail",
                "metrics": {"os_counters_executed": 1, "dropped_packets": -1, "proxy_used": 0, "exit_code": proc.returncode},
                "tier0_vetoes": ["V1"],
                "failure_reason": f"netns egress telemetry invalid rc={proc.returncode}: {exc}",
                "stratum": "default_cronet_os_level",
            }
        ok = proc.returncode == 0 and dropped == 0
        return {
            "case_id": "default_cronet_os_egress",
            "status": "pass" if ok else "fail",
            "metrics": {"os_counters_executed": 1, "dropped_packets": dropped, "proxy_used": 0, "exit_code": proc.returncode},
            "tier0_vetoes": [] if ok else ["V1"],
            "failure_reason": None if ok else f"netns egress check failed rc={proc.returncode} dropped={dropped}",
            "stratum": "default_cronet_os_level",
        }

    return {
        "case_id": "default_cronet_os_egress",
        "status": "unknown",
        "metrics": {"os_counters_executed": 0, "proxy_used": 0},
        "tier0_vetoes": [],
        "failure_reason": (
            f"privileged OS-level egress isolation unavailable on platform={sysname} root={is_root}; "
            "run on Linux root with unshare+ip+nft or macOS root pfctl with dedicated UID"
        ),
        "stratum": "default_cronet_os_level",
    }


def run_rust_egress_tests(cargo_target_dir: str | None = None) -> list[dict[str, Any]]:
    """Optionally execute the authoritative Rust CEF NetLog and CDP allowlist integration tests."""
    cargo = str(Path.home() / ".local/bin/cargo")
    env = dict(os.environ)
    env["PLEB_NO_HOME_CEF"] = "1"
    run_live_cef = env.get("PLEB_RUN_LIVE_CEF") == "1"
    if cargo_target_dir:
        env["CARGO_TARGET_DIR"] = cargo_target_dir

    tests = [
        (
            "rust_cef_netlog_egress_v1",
            "cef_protocol_tests",
            "live_cef_renderer_egress_v1_netlog_has_zero_unexpected_egress",
            "cef_netlog",
            True,
        ),
        (
            "rust_cdp_outbound_rpc_allowlist",
            "transport_tests",
            "cdp::passive_attach_enforces_outbound_rpc_allowlist_and_ignores_fetch_pause_events",
            "cdp_allowlist",
            False,
        ),
        (
            "rust_cdp_ssrf_interception",
            "transport_tests",
            "cdp::cdp_fetch_interception_blocks_ssrf_and_self_ssrf_and_wss_local_targets",
            "cdp_ssrf",
            False,
        ),
    ]
    out: list[dict[str, Any]] = []
    for case_id, target, test_name, stratum, is_ignored_test in tests:
        cmd = [cargo, "test", "--features", "cronet", "--test", target, test_name, "--", "--exact"]
        expect_ignored = is_ignored_test and run_live_cef
        if expect_ignored:
            cmd.append("--ignored")
        proc = subprocess.run(
            cmd,
            cwd=str(REPO_ROOT),
            env=env,
            capture_output=True,
            text=True,
            timeout=300,
        )
        out.append(
            evaluate_cargo_test_result(
                proc.returncode,
                proc.stdout,
                expect_ignored=expect_ignored,
                target=target,
                test_name=test_name,
                stratum=stratum,
                case_id=case_id,
            )
        )
    return out


def _build_envelope(
    pleb_bin: Path,
    cases: list[dict[str, Any]],
    *,
    verify_os_egress: bool,
    ran_rust_tests: bool,
) -> dict[str, Any]:
    cohort_id = "e6-egress-custody-v1"
    cohort_sha = _sha256_bytes(
        json.dumps([c["case_id"] for c in cases], sort_keys=True).encode("utf-8")
    )
    has_fail = any(c["status"] == "fail" for c in cases)
    has_unknown = any(c["status"] == "unknown" for c in cases)
    v1_status = "fail" if has_fail else ("unknown" if has_unknown else "pass")
    ec = _load_eval_contract()
    if ec is not None:
        prov = ec.collect_binary_provenance(pleb_bin, tool="pleb", repo_dir=REPO_ROOT, features=["cronet"])
        ec_cases = [
            ec.make_case(
                c["case_id"],
                c["status"],
                metrics=c["metrics"],
                tier0_vetoes=c["tier0_vetoes"],
                failure_reason=c["failure_reason"],
                stratum=c.get("stratum"),
            )
            for c in cases
        ]
        arm = ec.make_arm(
            arm_id="pleb-egress-v1",
            tool="pleb",
            custody_class="local_zero_telemetry",
            cases=ec_cases,
            binary_sha256=prov["binary_sha256"],
            build_id=prov["build_id"],
            git_rev=prov["git_rev"],
            features=prov["features"],
            runtime_config={
                "verify_os_egress": verify_os_egress,
                "ran_rust_tests": ran_rust_tests,
                "proxy_certifies_default_cronet": False,
            },
            recorded_at_utc=prov["recorded_at_utc"],
            tier0_checks={"V1": v1_status},
        )
        return ec.make_envelope(
            suite=SUITE_NAME,
            cohort_id=cohort_id,
            cohort_sha256=cohort_sha,
            split="synthetic",
            scorer_version=SCORER_VERSION,
            tokenizer="none",
            arms=[arm],
            expected_case_ids=[c["case_id"] for c in cases],
            cohort_status="active",
            metadata={
                "redacted": True,
                "os_egress_design": os_egress_runner_design(),
                "raw_netlogs_retained": False,
                "raw_headers_retained": False,
            },
        )

    counts = {k: 0 for k in ("pass", "fail", "unknown", "inapplicable")}
    for c in cases:
        counts[c["status"]] += 1
    counts["total"] = len(cases)
    return {
        "schema_version": SCHEMA_VERSION,
        "run": {
            "suite": SUITE_NAME,
            "cohort_id": cohort_id,
            "cohort_sha256": cohort_sha,
            "split": "synthetic",
            "scorer_version": SCORER_VERSION,
            "tokenizer": "none",
            "budgets": {},
            "look_number": 0,
            "cohort_created_utc": _utc_now(),
            "cohort_status": "active",
            "aggregate_only": False,
            "is_durable_cohort": False,
            "expected_case_ids": [c["case_id"] for c in cases],
        },
        "arms": [
            {
                "arm_id": "pleb-egress-v1",
                "tool": "pleb",
                "binary_sha256": _sha256_file(pleb_bin) if pleb_bin.is_file() else None,
                "build_id": None,
                "git_rev": "unknown",
                "features": ["cronet"],
                "runtime_config": {
                    "verify_os_egress": verify_os_egress,
                    "ran_rust_tests": ran_rust_tests,
                    "proxy_certifies_default_cronet": False,
                },
                "recorded_at_utc": _utc_now(),
                "custody_class": "local_zero_telemetry",
                "cases": cases,
                "summary": {
                    "counts": counts,
                    "metrics": {},
                    "tier0_checks": {
                        "V1": v1_status,
                        "V2": "inapplicable",
                        "V3": "inapplicable",
                        "V4": "inapplicable",
                    },
                    "confidence_bounds": {},
                },
            }
        ],
        "metadata": {
            "redacted": True,
            "os_egress_design": os_egress_runner_design(),
            "raw_netlogs_retained": False,
            "raw_headers_retained": False,
        },
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run mode-scoped V1 egress/custody checks.")
    parser.add_argument("--pleb", type=Path, required=True, help="Path to compiled pleb binary")
    parser.add_argument("--output", type=Path, help="Write pleb-eval-v1 JSON report to path")
    parser.add_argument("--verify-os-egress", action="store_true", help="Attempt privileged OS-level default-Cronet counter check")
    parser.add_argument("--run-rust-tests", action="store_true", help="Run Rust CEF NetLog and CDP allowlist tests")
    parser.add_argument("--cargo-target-dir", type=str, default=None)
    parser.add_argument("--print-design", action="store_true", help="Print OS-level Cronet egress plan JSON and exit")
    args = parser.parse_args(argv)

    if args.print_design:
        print(json.dumps(os_egress_runner_design(), indent=2))
        return 0

    pleb_bin = args.pleb.resolve()
    cases = check_static_custody_wiring(REPO_ROOT)
    cases.append(run_http1_proxy_loopback_test(pleb_bin))
    cases.append(check_os_default_cronet_egress(pleb_bin, verify_os_egress=args.verify_os_egress))
    if args.run_rust_tests:
        cases.extend(run_rust_egress_tests(args.cargo_target_dir))

    envelope = _build_envelope(
        pleb_bin,
        cases,
        verify_os_egress=args.verify_os_egress,
        ran_rust_tests=args.run_rust_tests,
    )
    rendered = json.dumps(envelope, indent=2) + "\n"
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)

    return 1 if any(c["status"] == "fail" for c in cases) else 0


if __name__ == "__main__":
    raise SystemExit(main())
