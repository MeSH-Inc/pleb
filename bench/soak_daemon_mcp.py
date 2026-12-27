"""Overlap CLI and MCP against one isolated daemon and check request and resource bounds."""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
from threading import Event, Lock, Thread
import time

if __package__:
    from . import eval_contract as ec
else:
    import eval_contract as ec


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def body(path: str) -> bytes:
    return (
        "<!doctype html><html><body><main><h1>Soak</h1>"
        f"<p>Delivered marker [{path}] for this request.</p>"
        "</main></body></html>"
    ).encode()


@dataclass
class Round:
    seq: int
    arrived: Event = field(default_factory=Event)
    release: Event = field(default_factory=Event)
    lock: Lock = field(default_factory=Lock)
    requests: list[str] = field(default_factory=list)

    @property
    def paths(self) -> list[str]:
        return [f"/mcp-{self.seq}", *(f"/cli-{self.seq}-{i}" for i in range(4))]

    def enter(self, path: str) -> bool:
        with self.lock:
            self.requests.append(path)
            if path not in self.paths:
                return False
            if path not in self.paths[:2]:
                return True
            if all(p in self.requests for p in self.paths[:2]):
                self.arrived.set()
        # Both callers must be awaiting their distinct origin responses.
        return self.release.wait(10)


@contextmanager
def origin():
    class Handler(BaseHTTPRequestHandler):
        current: Round | None = None

        def do_GET(self):
            current = self.current
            if self.path != "/prime" and (current is None or not current.enter(self.path)):
                self.send_error(409)
                return
            data = body(self.path)
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", Handler
        finally:
            server.shutdown()
            thread.join()


def check_read(doc: dict, base: str, path: str) -> None:
    require(doc.get("url") == base + path and doc.get("status_code") == 200, "wrong response")
    require(doc.get("acquired_sha256") == ec.sha256_bytes(body(path)), "wrong origin bytes")
    require(doc.get("content_outcome") == "complete" and doc.get("truncated") is False, "incomplete read")
    require(f"Delivered marker [{path}]" in doc.get("content", ""), "missing body marker")


def check_mcp(data: bytes, base: str, path: str, pid: int) -> None:
    wire = data.splitlines(keepends=True)
    require(len(wire) == 4 and all(line.endswith(b"\n") for line in wire), "invalid MCP framing")
    replies = {}
    for raw in wire:
        reply = json.loads(raw)
        ident = reply.get("id")
        require(reply.get("jsonrpc") == "2.0" and "error" not in reply, "invalid MCP response")
        require(type(ident) is int and ident not in replies, "wrong or duplicate MCP ID")
        replies[ident] = reply["result"]
        if ident == 2:
            require(len(raw) < 12288, "oversized tools/list")
    require(set(replies) == {1, 2, 3, 4} and next(iter(replies)) == 1, "missing MCP reply or late initialize")
    require(replies[1].get("protocolVersion") == "2025-11-25", "wrong protocol")
    tools = replies[2]["tools"]
    expected = {"pleb_fetch", "pleb_search", "pleb_crawl", "pleb_map", "pleb_status", "pleb_evidence", "pleb_extract"}
    require(len(tools) == len(expected) and {tool.get("name") for tool in tools} == expected,
            "incorrect full tool catalog")
    fetch = replies[3]
    require(fetch.get("isError") is False and "structuredContent" not in fetch, "invalid compact fetch")
    metadata, page = (part["text"] for part in fetch["content"])
    meta = json.loads(metadata)
    check_read(meta | {"content": page}, base, path)
    status = replies[4]
    require(status.get("isError") is False and status["structuredContent"]["daemon"]["pid"] == pid,
            "MCP observed a different daemon")


def rss_kb(pid: int) -> int:
    value = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], timeout=3))
    require(value > 0, "invalid daemon RSS")
    return value


def open_fds(pid: int) -> int:
    root = Path(f"/proc/{pid}/fd")
    if root.is_dir():
        count = len(list(root.iterdir()))
    else:
        raw = subprocess.check_output(["lsof", "-nP", "-a", "-p", str(pid), "-Ff"], timeout=5)
        count = sum(line.startswith(b"f") and line[1:].isdigit() for line in raw.splitlines())
    require(count > 0, "unable to count daemon file descriptors")
    return count


def child_pids(pid: int) -> list[int]:
    proc = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, timeout=5)
    require(proc.returncode in (0, 1), "unable to enumerate daemon children")
    return [int(p) for p in proc.stdout.split()]


def wait_exit(pid: int) -> None:
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.05)
    raise ValueError(f"process {pid} survived daemon stop")


def check_growth(samples: list[int], peak_limit: int, sustained_limit: int, label: str) -> str:
    require(len(samples) >= 3 and min(samples) > 0, f"insufficient {label} samples")
    start, mid, peak, end = samples[0], samples[len(samples) // 2], max(samples), samples[-1]
    # Medians distinguish sustained late growth from a spike that recedes.
    quarter = max(1, len(samples) // 4)
    growth = statistics.median(samples[-quarter:]) - statistics.median(samples[-2 * quarter:-quarter])
    stats = f"{label} samples={len(samples)} start={start} mid={mid} peak={peak} end={end} late={growth:+g}"
    require(peak - start <= peak_limit, f"peak limit exceeded, {stats}")
    require(max(end - mid, growth) <= sustained_limit, f"sustained limit exceeded, {stats}")
    return stats


def exercise(binary: str, state: Path, duration: int, peak: int, sustained: int, max_fd: int) -> None:
    env = ec.pleb_env(state)

    def run(*args: str, data: bytes | None = None) -> bytes:
        return subprocess.run(
            [binary, "--state-dir", str(state), *args], input=data, env=env,
            stdout=subprocess.PIPE, timeout=20, check=True,
        ).stdout

    with origin() as (base, handler):
        def cli(path: str) -> None:
            check_read(json.loads(run("--json", "fetch", base + path)), base, path)

        def mcp(path: str) -> None:
            messages = [
                ("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                "clientInfo": {"name": "pleb-soak", "version": "1.0"}}),
                ("tools/list", {}),
                ("tools/call", {"name": "pleb_fetch", "arguments": {"url": base + path}}),
                ("tools/call", {"name": "pleb_status", "arguments": {}}),
            ]
            frames = b"".join(
                json.dumps(dict(jsonrpc="2.0", id=index, method=method, params=params)).encode() + b"\n"
                for index, (method, params) in enumerate(messages, 1)
            )
            check_mcp(run("mcp", data=frames), base, path, pid)

        try:
            cli("/prime")
            daemon = json.loads(run("--json", "status"))["daemon"]
            pid = daemon.get("pid")
            require(type(pid) is int and pid > 0 and daemon["running"] is True, "daemon failed to start")
            rss = [rss_kb(pid)]
            fds = [open_fds(pid)]
            started = time.monotonic()
            deadline = started + duration
            seq = 0
            with ThreadPoolExecutor(max_workers=5) as pool:
                while time.monotonic() < deadline or not seq:
                    current = Round(seq)
                    handler.current = current
                    paths = current.paths
                    pending = [pool.submit(mcp, paths[0]), pool.submit(cli, paths[1])]
                    try:
                        require(current.arrived.wait(5), "CLI and MCP were not concurrent at the origin")
                        # Hold the first two responses while the remaining CLI calls start.
                        pending.extend(pool.submit(cli, path) for path in paths[2:])
                        rss.append(rss_kb(pid))
                    finally:
                        current.release.set()
                    for future in pending:
                        future.result()
                    require(sorted(current.requests) == sorted(paths), "duplicate or missing origin request")
                    rss.append(rss_kb(pid))
                    if len(fds) == 1 and time.monotonic() >= started + duration / 2:
                        fds.append(open_fds(pid))
                    seq += 1
            final = json.loads(run("--json", "status"))["daemon"]
            require(final["pid"] == pid and final["active_requests"] == 0, "daemon changed or failed to drain")
            rss.append(rss_kb(pid))
            fds.append(open_fds(pid))
            children = child_pids(pid)
        finally:
            run("daemon", "stop")
        wait_exit(pid)
        for child in children:
            wait_exit(child)
        require(not (state / "daemon.sock").exists(), "daemon socket remained after stop")
        rss_result = check_growth(rss, peak, sustained, "rss_kb")
        fd_result = check_growth(fds, max_fd, max_fd, "fds")
        print(f"Soak PASS duration={duration}s cli_fetches={seq*4} mcp_sessions={seq} overlaps={seq} "
              f"daemon_pid={pid} {rss_result} {fd_result} active_end=0 daemon_exited=yes "
              "child_leaks=0 socket_removed=yes")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default=os.getenv("PLEB_BIN") or "pleb")
    parser.add_argument("--duration-secs", type=int, default=30)
    parser.add_argument("--max-rss-delta-kb", type=int, default=os.getenv("MAX_RSS_DELTA_KB", "65536"))
    parser.add_argument("--max-sustained-rss-kb", type=int, default=os.getenv("MAX_SUSTAINED_RSS_KB", "16384"))
    parser.add_argument("--max-fd-delta", type=int, default=os.getenv("MAX_FD_DELTA", "16"))
    args = parser.parse_args()
    binary = shutil.which(args.pleb_bin)
    if not binary:
        parser.error("pass --pleb-bin pointing at a compiled pleb")
    if args.duration_secs < 1 or min(args.max_rss_delta_kb, args.max_sustained_rss_kb, args.max_fd_delta) < 0:
        parser.error("duration must be positive and limits nonnegative")
    with ec.isolated_state_dir() as state:
        exercise(str(Path(binary).resolve()), state, args.duration_secs,
                 args.max_rss_delta_kb, args.max_sustained_rss_kb, args.max_fd_delta)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        sys.exit(f"Soak FAIL {exc}")
