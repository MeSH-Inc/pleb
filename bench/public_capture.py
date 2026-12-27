"""Exercise a public evidence capture offline in two disposable Linux network namespaces."""

import argparse
from contextlib import contextmanager
import http.server
import json
import os
from pathlib import Path
import socket
import subprocess
import threading
import traceback

from bench.eval_contract import isolated_state_dir, pleb_env, sha256_bytes, sha256_file


# A global address is required for the actual public-only route checks. Only
# the isolated fixture owns this address. Neither namespace has a default route.
ADDRESS = "93.184.216.34"
SCHEMA = "schema::public_evidence_capture_cli_json_matches_its_schema"


def require(condition, context):
    if not condition:
        raise RuntimeError(context)


def ip(*args):
    return subprocess.check_output(["ip", *args], text=True, timeout=5)


def isolate():
    # Always create a new network before touching any link or route. Running
    # directly without permission to unshare must fail before executing ip.
    os.unshare(os.CLONE_NEWNET)
    require([r["ifname"] for r in json.loads(ip("-j", "link"))] == ["lo"], "unexpected interface")
    ip("link", "set", "lo", "up")
    require(not ip("route", "show", "default"), "unexpected default route")


def serve(channel, record, doc):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            with record.open("a") as log:
                print(self.path, file=log)
            if self.path not in ("/doc", "/cookie", "/no-store", "/robots.txt"):
                self.send_error(404)
                return
            robots = self.path == "/robots.txt"
            body = b"User-agent: *\nAllow: /\n" if robots else doc
            self.send_response(200)
            self.send_header("Content-Type", "text/plain" if robots else "text/html; charset=utf-8")
            if self.path == "/cookie":
                self.send_header("Set-Cookie", "fixture=private; Path=/")
            if self.path == "/no-store":
                self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    isolate()
    channel.sendall(b"ready")
    require(channel.recv(32) == b"linked", "missing origin link")
    ip("link", "set", "origin", "up")
    ip("addr", "add", "192.0.2.2/30", "dev", "origin")
    ip("addr", "add", ADDRESS + "/32", "dev", "lo")
    with http.server.HTTPServer((ADDRESS, 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        channel.sendall(str(server.server_port).encode())
        try:
            channel.recv(1)
        finally:
            server.shutdown()
            thread.join()


@contextmanager
def separate_origin(record, doc):
    isolate()
    ip("link", "add", "reader", "type", "veth", "peer", "name", "origin")
    reader, origin = socket.socketpair(type=socket.SOCK_SEQPACKET)
    pid = os.fork()
    if pid == 0:
        reader.close()
        try:
            serve(origin, record, doc)
        except Exception:
            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    origin.close()
    reader.settimeout(10)
    try:
        require(reader.recv(32) == b"ready", "origin not isolated")
        ip("link", "set", "origin", "netns", str(pid))
        ip("link", "set", "reader", "up")
        ip("addr", "add", "192.0.2.1/30", "dev", "reader")
        ip("route", "add", ADDRESS + "/32", "via", "192.0.2.2")
        reader.sendall(b"linked")
        port = int(reader.recv(32))
        yield f"http://{ADDRESS}:{port}"
    finally:
        reader.close()
        require(os.waitpid(pid, 0)[1] == 0, "origin failed")


def probe(binary, schema_test, state, fixtures):
    document = Path("tests/golden/contracts-v2.json")
    doc = json.loads(document.read_bytes())["document"].encode()
    digest = sha256_bytes(doc)
    executable = sha256_file(binary)
    record = fixtures / "requests"
    env = dict(pleb_env(state), PLEB_NO_DAEMON="1")

    def call(*args, refusal=None):
        proc = subprocess.run([binary, "evidence", "--json", *args], env=env, capture_output=True,
                              stdin=subprocess.DEVNULL, timeout=20)
        require(proc.returncode == (6 if refusal else 0), (args, proc.stderr[:360]))
        result = json.loads(proc.stderr if refusal else proc.stdout)
        if refusal:
            require(result["kind"] == "invalid_input" and result["exit_code"] == 6
                    and f"({refusal})" in result["error"], (refusal, result))
        return result

    with separate_origin(record, doc) as url:
        if schema_test:
            proc = subprocess.run([schema_test, "--ignored", "--exact", SCHEMA],
                                  env=dict(env, PLEB_TEST_PUBLIC_EVIDENCE_URL=url + "/doc"),
                                  check=True, capture_output=True, timeout=60)
            require(f"test {SCHEMA} ... ok".encode() in proc.stdout and
                    record.read_text().splitlines().count("/doc") == 1, "schema control")
            record.write_bytes(b"")
        saved = call("capture", "routes", url + "/doc")
        require(saved["acquired_sha256"] == digest, "unexpected capture bytes")
        call("capture", "routes", url + "/cookie", refusal="set_cookie")
        call("capture", "routes", url + "/no-store", refusal="no_store")
        gets = [p for p in record.read_text().splitlines() if p != "/robots.txt"]
        require(gets == ["/doc", "/cookie", "/no-store"], gets)

    # The origin is gone. Verify publication, row provenance and exact quotes.
    items = call("list", "routes")["snapshots"]
    require([item["citation"] for item in items] == [saved["citation"]], "publication")
    row = call("read", saved["citation"], "--structure", "1:3", "--verify-blob")
    cells = row["structure"]["row"]["cells"]
    require(cells[0]["inherited"] and cells[2]["headers"] == [3, 4], "relationships")
    replayed = []
    for cell in cells:
        quote = call("read", cell["citation"], "--verify-blob")
        require(quote["integrity"] and all(quote["integrity"].values()), "citation integrity")
        replayed.append(quote["content"])
    require(replayed == ["North", "09:40", "$15"], replayed)
    require(not (state / "daemon.sock").exists(), "detached daemon")
    require(sha256_file(binary) == executable, "executable changed")
    return dict(binary_sha256=executable, source=digest, public=1, cookie=1, no_store=1,
                verified_refusals=["set_cookie", "no_store"], visible=len(items),
                replayed=replayed, schema_checked=schema_test is not None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    parser.add_argument("--schema-test", type=Path, help="matching cli_tests executable")
    args = parser.parse_args()
    with isolated_state_dir() as state, isolated_state_dir() as fixtures:
        print(json.dumps(probe(args.pleb_bin.resolve(strict=True), args.schema_test, state, fixtures)))


if __name__ == "__main__":
    main()
