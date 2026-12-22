"""Charge both CLI streams and whole MCP replies before parsing any output."""
import hashlib
import json
import os
from pathlib import Path
import select
import subprocess
import time
import tempfile


def token_counter():
    # tiktoken normally downloads missing merges on first use. Require a
    # prewarmed, hash-checked cache so the measurement stays offline.
    import tiktoken
    url = "https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken"
    default = Path(tempfile.gettempdir()) / "data-gym-cache"
    cache = os.getenv("TIKTOKEN_CACHE_DIR", os.getenv("DATA_GYM_CACHE_DIR", str(default)))
    path = Path(cache) / hashlib.sha1(url.encode()).hexdigest()
    expected = "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d"
    if not cache or not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != expected:
        raise RuntimeError("prewarm o200k_base before running offline (docs/45)")
    enc = tiktoken.get_encoding("o200k_base")
    return lambda text: len(enc.encode_ordinary(text))


class Failure(Exception):
    pass


def environment(home):
    return dict(HOME=home, PLEB_HOME=home, PLEB_NO_HOME_CEF="1", PLEB_NO_KEYCHAIN="1")


class Client:
    def __init__(self, binary, home, surface, count):
        self.command = [str(binary), "--state-dir", home]
        self.env = environment(home)
        self.surface = surface
        self.count = count
        self.calls = []
        self.server = None
        self.buffer = b""
        self.seq = 0

    def record(self, operation, stdout, stderr=b"", error=None):
        streams = [s.decode("utf-8") for s in (stdout, stderr)]
        self.calls.append(dict(operation=operation, error=error, streams=streams,
                               bytes=len(stdout) + len(stderr),
                               tokens=sum(map(self.count, streams))))

    def cli(self, operation, *args):
        try:
            proc = subprocess.run(self.command + list(args), env=self.env,
                                  capture_output=True, timeout=25, stdin=subprocess.DEVNULL)
        except subprocess.TimeoutExpired as e:
            self.record(operation, e.stdout or b"", e.stderr or b"", "timeout")
            raise Failure("timeout") from e
        self.record(operation, proc.stdout, proc.stderr, proc.returncode or None)
        if operation in ("download", "help"):
            if proc.returncode:
                raise Failure(operation)
            return
        data = json.loads(proc.stderr if proc.returncode else proc.stdout)
        if proc.returncode:
            if not data.get("kind"):
                raise Failure("untyped error")
            self.calls[-1]["error"] = data["kind"]
        return data

    def send(self, method, params=None, notification=False):
        message = dict(jsonrpc="2.0", method=method, params=params or {})
        if not notification:
            self.seq += 1
            message["id"] = self.seq
        self.server.stdin.write(json.dumps(message).encode() + b"\n")
        self.server.stdin.flush()
        return message.get("id")

    def receive(self, operation, timeout=25):
        end = time.monotonic() + timeout
        while b"\n" not in self.buffer:
            if not select.select([self.server.stdout], [], [], max(0, end-time.monotonic()))[0]:
                raise TimeoutError(operation)
            chunk = os.read(self.server.stdout.fileno(), 65536)
            if not chunk:
                raise Failure("MCP EOF")
            self.buffer += chunk
        line, _, self.buffer = self.buffer.partition(b"\n")
        self.record(operation, line + b"\n")
        return json.loads(line)

    def start(self):
        if self.surface == "mcp":
            self.diagnostics = tempfile.TemporaryFile(dir=self.env["HOME"])
            self.server = subprocess.Popen(self.command + ["mcp", "--no-daemon"],
                                           env=self.env, stdin=subprocess.PIPE,
                                           stdout=subprocess.PIPE, stderr=self.diagnostics)
            version = "2025-11-25"
            self.send("initialize", dict(protocolVersion=version, capabilities={},
                                         clientInfo=dict(name="wave3", version="1")))
            reply = self.receive("initialize")
            if reply["id"] != self.seq or reply["result"]["protocolVersion"] != version:
                raise Failure("MCP handshake")
            self.send("notifications/initialized", notification=True)

    def close(self):
        if self.server is None:
            return
        try:
            rest, _ = self.server.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            self.server.kill()
            rest, _ = self.server.communicate()
        self.diagnostics.seek(0)
        diagnostics = self.diagnostics.read()
        self.diagnostics.close()
        if diagnostics:
            self.record("stderr", b"", diagnostics)
        if rest or self.buffer or self.server.returncode:
            self.record("shutdown", self.buffer + rest, error=self.server.returncode or None)
        if rest or self.buffer or self.server.returncode:
            raise Failure("MCP did not drain")

    def tool(self, operation, name, **arguments):
        number = self.send("tools/call", dict(name=name, arguments=arguments))
        try:
            message = self.receive(operation)
        except TimeoutError as e:
            self.record(operation, self.buffer, error="timeout")
            self.buffer = b""
            raise Failure("timeout") from e
        if message.get("id") != number or "error" in message:
            raise Failure("MCP reply")
        result = message["result"]
        if "structuredContent" in result:
            data = result["structuredContent"]
            if result["isError"]:
                self.calls[-1]["error"] = data["kind"]
            return data
        # A page result holds metadata JSON in its first block and the page text after it.
        head, *pages = [block["text"] for block in result["content"]]
        return dict(json.loads(head), content="".join(pages))

    def fetch(self, operation, url, expected=None):
        if self.surface == "mcp":
            pin = dict(expected_sha256=expected) if expected else {}
            return self.tool(operation, "pleb_fetch", url=url, no_cache=True, **pin)
        pin = ["--expect-sha256", expected] if expected else []
        return self.cli(operation, "fetch", url, "--no-cache", "--no-daemon", "--json", *pin)

    def download(self, url):
        path = Path(self.env["HOME"]) / "source"
        self.cli("download", "fetch", url, "--raw", "--output", str(path), "--no-cache", "--no-daemon")
        return path

    def store(self, url, path, mime):
        extra = []
        if self.surface == "mcp":
            self.cli("grant", "evidence", "init", "study", "--mcp-access", "read-only", "--json")
            extra = ["--allow-mcp-exposure"]
        return self.cli("import", "evidence", "import", "study", str(path), "--url", url,
                        "--content-type", mime, "--json", *extra)

    def replay(self, citation):
        if self.surface == "mcp":
            return self.tool("read", "pleb_evidence", action="read", citation=citation, verify_blob=True)
        return self.cli("read", "evidence", "read", citation, "--verify-blob", "--json")
