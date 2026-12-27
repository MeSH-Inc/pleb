"""Account for one unproxied fetch on macOS, without changing any host policy.

Restrict just the measured child to the fixture's TCP port and UDP 443. A UDP
connect for route selection can occur without a datagram. Compare both total
and UDP payload counters against independently received loopback bytes. This
is a per-process payload observation, not a packet capture or a system audit.
"""
from __future__ import annotations

from contextlib import ExitStack, contextmanager
import re
import socket
import subprocess
import sys
import time

METHOD = "darwin-nettop-seatbelt-v1"
SAMPLES = 6
CONTROLS = [43, 61]
SANDBOX = "/usr/bin/sandbox-exec"
NETTOP = "/usr/bin/nettop"

# Both datagrams are sent on short-lived sockets before exec. They must be
# accounted for by both observers on the same PID, even after the image changes.
_LAUNCH = """
import os, socket, sys
if sys.stdin.buffer.read(1) != b'C':
    sys.exit(2)
for fam, ip, port, size in [(socket.AF_INET, '127.0.0.1', sys.argv[1], sys.argv[2]),
                            (socket.AF_INET6, '::1', sys.argv[3], sys.argv[4])]:
    with socket.socket(fam, socket.SOCK_DGRAM) as s:
        s.sendto(b'X' * int(size), (ip, int(port)))
if sys.stdin.buffer.read(1) != b'E':
    sys.exit(2)
os.execv(sys.argv[5], sys.argv[5:])
"""


@contextmanager
def _process(command, **kwargs):
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kwargs) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.kill()


def _listener(stack, family, kind):
    s = stack.enter_context(socket.socket(family, kind))
    s.bind(("127.0.0.1" if family == socket.AF_INET else "::1", 0))
    s.settimeout(5)
    if kind == socket.SOCK_STREAM:
        s.listen(1)
    return s


def _exchange(listener, body):
    with listener.accept()[0] as client:
        client.settimeout(3)
        request = b""
        while not request.endswith(b"\r\n\r\n") and len(request) < 16384:
            part = client.recv(4096)
            if not part:
                break
            request += part
        if (not request.startswith(b"GET /probe HTTP/1.1\r\n")
                or not request.endswith(b"\r\n\r\n") or request.count(b"\r\n\r\n") != 1):
            raise ValueError("unexpected loopback request")
        response = (b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: %d\r\n"
                    b"Connection: close\r\n\r\n" % len(body)) + body
        client.sendall(response)
        return len(request), len(response)


def parse_samples(output, pid):
    rows = []
    for line in output.splitlines():
        if line == ",bytes_in,bytes_out,":
            rows.append(None)
            continue
        found = re.fullmatch(rf"[^,]+\.{pid},([0-9]+),([0-9]+),", line)
        if not found or not rows or rows[-1] is not None:
            raise ValueError("incomplete or mismatched per-process counter")
        rows[-1] = [int(v) for v in found.groups()]
    if len(rows) != SAMPLES:
        raise ValueError("missing observer sample")
    return rows


def grade(metrics):
    """Both cumulative streams must contain the calibration and settle at the measured totals."""
    expected = sum(CONTROLS)
    request, response = metrics.get("request_bytes"), metrics.get("response_bytes")
    controls = metrics.get("udp_controls")
    sizes = all(type(n) is int and n > 0 for n in (request, response))
    complete = (metrics.get("observer_spanned_exit") is True and sizes and controls == CONTROLS
                and all(type(n) is int for n in controls))
    # A measured UDP surplus is still evidence when the HTTP exchange fails.
    targets = {"udp_samples": [0, expected]}
    if sizes:
        targets["total_samples"] = [response, request + expected]
    for name, target in targets.items():
        series = metrics.get(name)
        if not isinstance(series, list):
            complete = False
            continue
        prev = [0, 0]
        for pair in series:
            if (not isinstance(pair, list) or len(pair) != 2
                    or any(type(n) is not int or n < 0 for n in pair)):
                if pair is not None or prev != [0, 0]:
                    complete = False
                continue
            if any(n > limit for n, limit in zip(pair, target)):
                return "fail"
            if any(n < earlier for n, earlier in zip(pair, prev)):
                complete = False
            prev = pair
        if len(series) != SAMPLES or [0, expected] not in series[:-2] or series[-2:] != [target, target]:
            complete = False
    return "pass" if complete else "unknown"


def observe(binary, env, body):
    with ExitStack() as stack:
        listener = _listener(stack, socket.AF_INET, socket.SOCK_STREAM)
        port = listener.getsockname()[1]
        url = f"http://127.0.0.1:{port}/probe"
        profile = (f'(version 1)(allow default)(deny network-outbound (with send-signal SIGKILL) (remote ip))'
                   f'(allow network-outbound (remote tcp "localhost:{port}") (remote udp "*:443"))')
        sinks = [_listener(stack, fam, socket.SOCK_DGRAM) for fam in (socket.AF_INET, socket.AF_INET6)]
        args = [str(n) for s, size in zip(sinks, CONTROLS) for n in (s.getsockname()[1], size)]
        child = stack.enter_context(_process(
            [sys.executable, "-I", "-B", "-S", "-c", _LAUNCH, *args, SANDBOX, "-p", profile,
             str(binary), "fetch", "--json", "--no-daemon", "--no-cache", url],
            stdin=subprocess.PIPE, env=env))
        observers = {name: stack.enter_context(_process(
            [NETTOP, "-n", "-x", "-P", "-L", str(SAMPLES), "-p", str(child.pid),
             "-J", "bytes_in,bytes_out", *flags], text=True, env=env))
            for name, flags in (("total_samples", []), ("udp_samples", ["-m", "udp"]))}

        # Allow the observers to subscribe and collect a baseline. The tests
        # below still require the actual control bytes and settled counters.
        time.sleep(0.75)
        child.stdin.write(b"C")
        child.stdin.flush()
        calibration = [len(s.recv(1024)) for s in sinks]
        time.sleep(1.4)
        child.stdin.write(b"E")
        child.stdin.flush()
        try:
            request, response = _exchange(listener, body)
        except (ValueError, OSError):
            request = response = 0
        try:
            output, _ = child.communicate(timeout=8)
        except subprocess.TimeoutExpired:
            child.kill()
            output, _ = child.communicate()
        time.sleep(1.1)
        metrics = {"udp_controls": calibration, "request_bytes": request, "response_bytes": response,
                   "observer_spanned_exit": all(m.poll() is None for m in observers.values())}
        for name, monitor in observers.items():
            raw, err = monitor.communicate(timeout=10)
            if monitor.returncode or err:
                metrics["observer_spanned_exit"] = False
            try:
                metrics[name] = parse_samples(raw, child.pid)
            except ValueError:
                metrics[name] = []
        # A second request or connection is never part of the control.
        listener.setblocking(False)
        try:
            listener.accept()[0].close()
        except BlockingIOError:
            return child.returncode, output, url, int(request > 0), metrics
        return child.returncode, output, url, 2, metrics
