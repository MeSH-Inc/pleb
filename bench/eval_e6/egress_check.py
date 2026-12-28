#!/usr/bin/env python3
"""Mode-scoped V1 custody & egress verification harness for pleb.

Important scope boundary (docs/61 §2.1 V1, §5 W0b, §5 E6):
- A black-box HTTP proxy NEVER certifies default unproxied Cronet egress,
  because passing `--proxy` switches transport to `http1` (`src/transport/mod.rs:539-544`)
  and default Cronet enables QUIC/UDP (`src/transport/cronet.rs:190`).
- Default Cronet needs independent, calibrated OS observations. The Linux
  namespace measures packets and macOS tracks the exact child PID's payload
  bytes. Neither check attests to a different backend, process or binary.
- CEF renderer egress is covered by `tests/cef_protocol_tests.rs` (`egress-v2` NetLog).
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
import threading
import urllib.parse
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "pleb-eval-v1"
SUITE_NAME = "e6_egress_custody"
SCORER_VERSION = "e6-egress-v5"
LINUX_METHOD = "linux-netns-nftables-v1"
PROBE_BODY = b"<html><main><p>Local measurement control</p></main></html>"

REPO_ROOT = Path(__file__).resolve().parents[2]
BENCH_DIR = Path(__file__).resolve().parent.parent


if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))
import eval_contract as ec  # noqa: E402
from eval_e6 import darwin_egress  # noqa: E402


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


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
                "fn live_cef_renderer_egress_v2_netlog_has_zero_unexpected_egress",
                "egress-v2",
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
        with ec.isolated_state_dir() as state_dir:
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
                env=ec.pleb_env(state_dir),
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
    try:
        response = json.loads(proc.stdout)
    except ValueError:
        response = {}
    strategy = response.get("strategy") if isinstance(response, dict) else None
    url = f"http://127.0.0.1:{target_port}/probe"
    ok = (proc.returncode == 0 and saw_allowed and dest_ok and not target_hits and strategy == "http1"
          and response.get("url") == response.get("final_url") == url
          and response.get("status_code") == 200 and response.get("content_outcome") == "complete"
          and response.get("acquired_sha256") == _sha256_bytes(body))
    reason = None
    if not ok:
        if unexpected:
            reason = f"http1 proxy saw unexpected destination(s): {unexpected}"
        elif not saw_allowed:
            reason = "pleb --proxy did not route the loopback request through the configured proxy"
        elif target_hits:
            reason = "pleb --proxy bypassed the configured proxy and hit loopback origin directly"
        else:
            reason = f"invalid HTTP/1 response, exit {proc.returncode}, strategy={strategy}"

    return {
        "case_id": "http1_proxy_loopback_isolation",
        "status": "pass" if ok else "fail",
        "metrics": {
            "observed_destinations": len(observed),
            "unexpected_destinations": len(unexpected),
            "direct_origin_bypasses": len(target_hits),
            "exit_code": proc.returncode,
            "certifies_default_cronet": 0,
            "strategy": strategy,
        },
        "tier0_vetoes": [] if ok else ["V1"],
        "failure_reason": reason,
        "stratum": "http1_proxy_mode_only",
    }


def os_method(requested: bool) -> str:
    if not requested:
        return "unrequested"
    return {"Darwin": darwin_egress.METHOD, "Linux": LINUX_METHOD}.get(platform.system(), "unavailable")


def os_egress_runner_design() -> dict[str, Any]:
    """Return reproducible OS-level default-Cronet egress verification plans (no proxy!)."""
    return {
        "linux_netns_nftables": {
            "scope": "default_unproxied_cronet_udp_quic_tcp",
            "requires": ["private user and network namespaces", "unshare", "ip", "nft", "dummy link", "IPv6"],
            "commands": ["python3 bench/eval_e6/egress_check.py --pleb PATH --verify-os-egress"],
            "pass_condition": "Same binary hash and build ID, Cronet enabled and observed, fixture digest matched, loopback packets observed and zero non-loopback packets dropped during acquisition. Four independent TCP and UDP controls must hit the same drop rule after the measurement.",
        },
        "macos_process_bytes": {
            "scope": "one process, default unproxied Cronet, TCP and UDP payload bytes",
            "requires": ["sandbox-exec", "nettop", "IPv4 and IPv6 loopback"],
            "commands": ["python3 bench/eval_e6/egress_check.py --pleb PATH --verify-os-egress"],
            "pass_condition": "The same PID calibrates both byte counters with IPv4 and IPv6 datagrams. "
                              "Only the loopback TCP fixture and UDP port 443 are allowed during acquisition. "
                              "All payload bytes must reconcile with the fixture and calibration traffic.",
        },
        "proxy_disclaimer": (
            "HTTP proxy tests do NOT certify default Cronet because --proxy switches to http1 "
            "(src/transport/mod.rs:539-544) while default Cronet enables QUIC/UDP (src/transport/cronet.rs:190)."
        ),
    }


def parse_nft_counters(stdout: str) -> tuple[int, int]:
    """Require a positive control on the same OS counter path as the drop rule."""
    counters = re.findall(r"\bcounter\s+packets\s+(\d+)\s+bytes\s+\d+\s+(accept|drop)\b", stdout)
    if [action for _, action in counters] != ["accept", "drop"]:
        raise ValueError("expected exactly the loopback accept and non-loopback drop counters")
    return int(counters[0][0]), int(counters[1][0])


def parse_cargo_test_summary(stdout: str) -> tuple[int, int, int]:
    """Parse the trailing Cargo test summary line `(passed, failed, ignored)`, failing closed if missing."""
    matches = re.findall(
        r"^test result:\s+(?:ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;",
        stdout,
        flags=re.MULTILINE,
    )
    if len(matches) != 1:
        raise ValueError("expected exactly one cargo test result summary line")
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
    elif (passed != 1 or ignored != 0 or stdout.splitlines().count(f"test {test_name} ... ok") != 1
          or not re.search(r"(?m)^test result: ok\.", stdout)):
        status = "fail"
        reason = f"{target}::{test_name} missing exact single-test receipt"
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


def _fetch_evidence(binary, rc, output, url, gets):
    payload = json.loads(output) if rc == 0 else {}
    return {
        "exit_code": rc, "strategy": payload.get("strategy"),
        "acquisition_matches": (payload.get("url") == payload.get("final_url") == url
                                and payload.get("status_code") == 200
                                and payload.get("content_outcome") == "complete"
                                and payload.get("acquired_sha256") == _sha256_bytes(PROBE_BODY)),
        "origin_gets": gets, "binary_sha256": ec.sha256_file(binary),
    }


def _probe_local_fetch(pleb_bin: Path) -> dict[str, Any]:
    """Run inside the private namespace. Return only attestation fields."""
    from eval_e3._common import make_loopback_server
    body = PROBE_BODY
    server, base, counts = make_loopback_server({
        "/probe": {"headers": {"Content-Type": "text/html"}, "body": body}
    })
    try:
        with ec.isolated_state_dir() as state:
            proc = subprocess.run(
                [str(pleb_bin), "fetch", "--json", "--no-daemon", "--no-cache", base + "/probe"],
                env=ec.pleb_env(state), capture_output=True, timeout=15,
            )
        return _fetch_evidence(pleb_bin, proc.returncode, proc.stdout, base + "/probe", counts.get("/probe", 0))
    finally:
        server.shutdown()
        server.server_close()


def _grade_cronet(provenance: dict[str, Any], observation: dict[str, Any],
                  counters: tuple[int, int] | None) -> dict[str, Any]:
    accepted, dropped = counters if counters is not None else (None, None)
    valid_counters = all(type(n) is int and n >= 0 for n in (accepted, dropped))
    violation = type(dropped) is int and dropped > 0
    calibration = observation.get("control_drops")
    proved = (valid_counters and accepted > 0 and dropped == 0
              and type(calibration) is int and calibration == 4)
    return _os_result(provenance, {**observation, "allowed_packets": accepted, "dropped_packets": dropped},
                      valid_counters, proved, violation)


def _grade_darwin(provenance: dict, observation: dict) -> dict:
    grade = darwin_egress.grade(observation)
    return _os_result(provenance, observation, grade != "unknown", grade == "pass", grade == "fail")


def _os_result(provenance, observation, valid_counters, proved, violation):
    features, build_id, digest = (provenance.get(k) for k in ("features", "build_id", "binary_sha256"))
    proved = (proved and type(observation.get("exit_code")) is int and observation["exit_code"] == 0
              and type(observation.get("origin_gets")) is int and observation["origin_gets"] == 1
              and observation.get("acquisition_matches") is True and observation.get("strategy") == "cronet"
              and isinstance(features, list) and "cronet" in features
              and isinstance(build_id, str) and re.fullmatch("[0-9a-f]{8,64}", build_id)
              and isinstance(digest, str) and re.fullmatch("[0-9a-f]{64}", digest)
              and digest == observation.get("binary_sha256"))
    status = "fail" if violation else "pass" if proved else "unknown"
    return {
        "case_id": "default_cronet_os_egress", "status": status,
        "metrics": {**observation, "proxy_used": 0, "os_counters_executed": int(valid_counters)},
        "tier0_vetoes": ["V1"] if violation else [],
        "failure_reason": ("unexpected network traffic" if violation else
                           None if proved else "default Cronet identity, acquisition or OS observation unavailable"),
        "stratum": "default_cronet_os_level",
    }


def verify_os_case(provenance, case, method):
    metrics = case["metrics"]
    if method == darwin_egress.METHOD:
        if any(key in metrics for key in ("allowed_packets", "dropped_packets", "control_drops")):
            raise ValueError("Linux packet counters in a macOS observation")
        checked = _grade_darwin(provenance, metrics)
    else:
        if any(key in metrics for key in ("udp_controls", "udp_samples", "total_samples")):
            raise ValueError("unexpected macOS byte counters")
        checked = _grade_cronet(provenance, metrics, (metrics.get("allowed_packets"), metrics.get("dropped_packets")))
    if (checked["status"] != case["status"] or checked["tier0_vetoes"] != case["tier0_vetoes"]
            or (checked["status"] == "pass" and (
                method not in (LINUX_METHOD, darwin_egress.METHOD)
                or type(metrics.get("proxy_used")) is not int or metrics["proxy_used"] != 0
                or type(metrics.get("os_counters_executed")) is not int or metrics["os_counters_executed"] != 1))):
        raise ValueError("OS claim disagrees with backend, binary, or independent counters")


def _grade_os_output(provenance: dict[str, Any], output: str) -> dict[str, Any]:
    response, _, telemetry = output.partition("\n")
    raw, _, calibration = telemetry.partition("PLEB_CONTROL_BEGIN\n")
    try:
        counters = parse_nft_counters(raw)
    except ValueError:
        counters = None
    try:
        data = json.loads(response)
    except ValueError:
        # The independently recorded OS counters still disclose observed violations.
        data = {}
    observed = data if isinstance(data, dict) else {}
    observed["control_drops"] = None
    try:
        after = parse_nft_counters(calibration)
    except ValueError:
        after = None
    if counters is not None and after is not None and counters[0] == after[0]:
        observed["control_drops"] = after[1] - counters[1]
    return _grade_cronet(provenance, observed, counters)


def check_os_default_cronet_egress(
    pleb_bin: Path,
    *,
    verify_os_egress: bool = False,
) -> dict[str, Any]:
    """Only an explicitly requested, private OS observation can certify Cronet."""
    if os_method(verify_os_egress) == darwin_egress.METHOD:
        provenance = ec.collect_binary_provenance(pleb_bin, repo_dir=REPO_ROOT)
        try:
            with ec.isolated_state_dir() as state:
                rc, output, url, gets, readings = darwin_egress.observe(
                    pleb_bin.resolve(), ec.pleb_env(state), PROBE_BODY)
        except (OSError, ValueError, subprocess.SubprocessError):
            return _grade_darwin(provenance, {})
        try:
            fetch = _fetch_evidence(pleb_bin, rc, output, url, gets)
        except (ValueError, AttributeError, OSError):
            fetch = {}
        return _grade_darwin(provenance, {**readings, **fetch})
    if not (verify_os_egress and platform.system() == "Linux"
            and all(shutil.which(tool) for tool in ("unshare", "nft", "ip"))):
        return _grade_cronet({}, {}, None)
    provenance = ec.collect_binary_provenance(pleb_bin, repo_dir=REPO_ROOT)
    # The only interfaces in this new namespace are loopback and an
    # unconnected dummy. A loopback-only namespace with no default route
    # would hide unexpected connection attempts before the output counter.
    script = """
        set -eu
        ip link set lo up
        ip link add sink type dummy
        ip link set dev sink addrgenmode none
        ip link set sink up
        ip addr add 192.0.2.1/24 dev sink
        ip -6 addr add 2001:db8::1/64 dev sink nodad
        ip route add default dev sink
        ip -6 route add default dev sink
        nft add table inet pleb_egress
        nft add chain inet pleb_egress out '{ type filter hook output priority 0; policy drop; }'
        nft add rule inet pleb_egress out oif lo counter accept
        nft add rule inet pleb_egress out counter drop
        "$1" -B -c "$2" "$3" "$4" || echo '{}'
        nft list table inet pleb_egress
        echo PLEB_CONTROL_BEGIN
        "$1" -B -c "$5"
        nft list table inet pleb_egress
    """
    probe = ("import sys,json;from pathlib import Path;sys.path.insert(0,sys.argv[1]);"
             "from egress_check import _probe_local_fetch;"
             "print(json.dumps(_probe_local_fetch(Path(sys.argv[2]))))")
    # Synthetic traffic never leaves the private namespace. Exercise both
    # protocols and both address families only after capturing the result.
    control = """
import socket
for family, host in ((socket.AF_INET, "192.0.2.2"), (socket.AF_INET6, "2001:db8::2")):
    for kind in (socket.SOCK_DGRAM, socket.SOCK_STREAM):
        with socket.socket(family, kind) as sock:
            sock.setblocking(False)
            try:
                if kind == socket.SOCK_STREAM:
                    sock.connect_ex((host, 9))
                else:
                    sock.sendto(b"counter", (host, 9))
            except PermissionError:
                pass
"""
    try:
        proc = subprocess.run(
            ["unshare", "--map-root-user", "--net", "sh", "-c", script, "pleb-egress",
             sys.executable, probe, str(Path(__file__).parent.resolve()), str(pleb_bin.resolve()), control],
            capture_output=True, text=True, timeout=30,
        )
    except subprocess.TimeoutExpired as error:
        # Once measured, a veto survives even a failed calibration.
        return _grade_os_output(provenance, (error.stdout or b"").decode(errors="replace"))
    except (ValueError, OSError, subprocess.SubprocessError):
        return _grade_cronet(provenance, {}, None)
    if proc.returncode:
        return _grade_os_output(provenance, proc.stdout.partition("PLEB_CONTROL_BEGIN")[0])
    return _grade_os_output(provenance, proc.stdout)


def run_rust_egress_tests(cargo_target_dir: str | None = None) -> list[dict[str, Any]]:
    """Optionally execute the authoritative Rust CEF NetLog and CDP allowlist integration tests."""
    cargo = str(Path.home() / ".local/bin/cargo")
    env = dict(os.environ)
    env["PLEB_NO_HOME_CEF"] = "1"
    env["PLEB_NO_KEYCHAIN"] = "1"
    env["CARGO_BUILD_JOBS"] = "2"
    run_live_cef = env.get("PLEB_RUN_LIVE_CEF") == "1"
    if cargo_target_dir:
        env["CARGO_TARGET_DIR"] = cargo_target_dir

    tests = [
        (
            "rust_cef_netlog_egress_v2",
            "cef_protocol_tests",
            "live_cef_renderer_egress_v2_netlog_has_zero_unexpected_egress",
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
        cmd = [cargo, "test", "--locked", "--features", "cronet", "--test", target, test_name, "--", "--exact"]
        expect_ignored = is_ignored_test and run_live_cef
        if expect_ignored:
            cmd.append("--ignored")
        with ec.isolated_state_dir() as state:
            proc = subprocess.run(
                cmd,
                cwd=str(REPO_ROOT),
                env=env | {"PLEB_HOME": str(state)},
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
    prov = ec.collect_binary_provenance(pleb_bin, tool="pleb", repo_dir=REPO_ROOT)
    os_case = next((c for c in cases if c["case_id"] == "default_cronet_os_egress"), None)
    if not os_case:
        raise ValueError("missing or mismatched OS probe for this binary")
    method = os_method(verify_os_egress)
    verify_os_case(prov, os_case, method)
    ec_cases = [
        ec.make_case(
            c["case_id"],
            c["status"],
            metrics=c["metrics"],
            tier0_vetoes=c["tier0_vetoes"],
            tier0_observations=(
                {} if c["stratum"] == "static_wiring" else
                {"V1": "unattempted" if c["status"] == "unknown" and not verify_os_egress
                 and c["stratum"] == "default_cronet_os_level" else c["status"]}
            ),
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
            "verify_os_egress": verify_os_egress, "os_probe": method,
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


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run mode-scoped V1 egress/custody checks.")
    parser.add_argument("--pleb", type=Path, required=True, help="Path to compiled pleb binary")
    parser.add_argument("--output", type=Path, help="Write pleb-eval-v1 JSON report to path")
    parser.add_argument("--verify-os-egress", action="store_true", help="Measure default Cronet with Linux packet or macOS process counters")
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

    return int(any(c["status"] != "pass" for c in cases))


if __name__ == "__main__":
    raise SystemExit(main())
