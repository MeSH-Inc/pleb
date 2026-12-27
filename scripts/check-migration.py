#!/usr/bin/env python3
"""Offline rehearsal against independent rc.17 and audited executables."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import tempfile


def require(condition, description):
    if not condition:
        raise RuntimeError(description)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def fixture_files(root):
    return {
        str(path.relative_to(root)): digest(path)
        for path in root.rglob("*")
        if path.is_file() and path.suffix != ".lock"
    }


def stage_executable(binary, path):
    """Keep a packaged Linux CLI together with its adjacent runtime."""
    sibling = binary.with_name("libcronet.so")
    active = path.with_name("libcronet.so")
    if sibling.is_file():
        # The old MCP process may still be using the previous inode.
        pending = path.with_name("libcronet.next")
        shutil.copy(sibling, pending)
        require(digest(pending) == digest(sibling), "Cronet staging mismatch")
        pending.replace(active)
    else:
        active.unlink(missing_ok=True)
    shutil.copy(binary, path)
    require(digest(path) == digest(binary), "executable staging mismatch")


def check_process_upgrade(old, current, env):
    """Check the executable answering on a live pipe, not the path on disk."""
    with tempfile.TemporaryDirectory(dir=env["PLEB_HOME"]) as scratch:
        live = Path(scratch) / "pleb"
        replacement = Path(scratch) / "next"
        stage_executable(old, live)
        child = subprocess.Popen(
            [live, "mcp"],
            env={**env, "PLEB_NO_DAEMON": "1"},
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )

        def request(index, method, params, *, error=False):
            body = {"jsonrpc": "2.0", "id": index, "method": method, "params": params}
            child.stdin.write(json.dumps(body).encode() + b"\n")
            child.stdin.flush()
            require(select.select([child.stdout], [], [], 30)[0], "MCP cutover stalled")
            line = child.stdout.readline(128 * 1024)
            if not line:
                raise RuntimeError(
                    (
                        "MCP closed during cutover",
                        child.wait(timeout=5),
                        child.stderr.read(1024),
                    )
                )
            response = json.loads(line)
            if index == 4:
                require(
                    response
                    == {"jsonrpc": "2.0", "method": "notifications/tools/list_changed"},
                    "working replacement did not announce the changed contracts",
                )
                require(
                    select.select([child.stdout], [], [], 30)[0], "MCP list stalled"
                )
                response = json.loads(child.stdout.readline(128 * 1024))
            field = "error" if error else "result"
            require(response.get("id") == index and field in response, response)
            return response[field]

        def schema(index):
            tools = request(index, "tools/list", {})["tools"]
            extract = next(t for t in tools if t["name"] == "pleb_extract")
            return extract["inputSchema"]["properties"]

        try:
            version = "2025-06-18"
            negotiated = request(
                1,
                "initialize",
                {
                    "protocolVersion": version,
                    "capabilities": {},
                    "clientInfo": {"name": "cutover-fixture", "version": "1"},
                },
            )
            require(negotiated["protocolVersion"] == version, "unexpected MCP protocol")
            before = schema(2)
            require(
                "expected_sha256" not in before and "structure" not in before,
                "old MCP input does not match the fixture",
            )
            replacement.write_text("#!/bin/sh\nexit 1\n")
            replacement.chmod(0o700)
            replacement.replace(live)
            require(
                schema(3) == before, "a failed replacement changed the running image"
            )
            # The client must tolerate the old binary continuing to run. A working
            # replacement on the same pipe must actually start before we trust it.
            stage_executable(current, replacement)
            replacement.replace(live)
            after = schema(4)
            require(
                {"expected_sha256", "structure"} <= set(after), "MCP did not cut over"
            )
            content = "verified after exec"
            result = request(
                5,
                "tools/call",
                {
                    "name": "pleb_extract",
                    "arguments": {
                        "content": content,
                        "content_type": "text/plain",
                        "expected_sha256": hashlib.sha256(content.encode()).hexdigest(),
                    },
                },
            )
            metadata, page = result["content"]
            require(
                result.get("isError") is False
                and page["text"] == content
                and json.loads(metadata["text"])["acquired_sha256"]
                == hashlib.sha256(content.encode()).hexdigest(),
                "post-exec call lost content or byte pin",
            )
            mismatch = request(
                6,
                "tools/call",
                {
                    "name": "pleb_extract",
                    "arguments": {"content": content, "expected_sha256": "f" * 64},
                },
                error=True,
            )
            require(
                mismatch.get("code") == -32602 and content not in json.dumps(mismatch),
                "post-exec call released changed input",
            )
            denial = request(
                7,
                "tools/call",
                {
                    "name": "pleb_extract",
                    "arguments": {"content": "\0", "content_type": "image/png"},
                },
            )
            require(
                denial.get("isError") is True and "structuredContent" in denial,
                "post-exec call lost negotiated protocol",
            )
            child.stdin.close()
            require(child.wait(timeout=10) == 0, "upgraded MCP did not finish cleanly")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            child.stdin.close()
            child.stdout.close()
            child.stderr.close()


def check_overwritten_grant(old, current, env):
    """Replay the old writer through a private daemon, with no provider access."""
    with tempfile.TemporaryDirectory(dir=env["PLEB_HOME"]) as tmp:
        root = Path(tmp)
        local = {**env, "PLEB_HOME": tmp, "HOME": tmp, "EXA_API_KEY": "offline-fixture"}
        ledger = root / "search-budgets.json"

        def run(binary, *args):
            result = subprocess.run([binary, *args, "--json"], env=local, capture_output=True, timeout=15)
            require(result.returncode == 0, (args, result.stderr))
            return json.loads(result.stdout)

        def dispatch(listener, query):
            with subprocess.Popen(
                [old, "search", query, "--provider", "exa", "--json"],
                env=local, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            ) as client:
                try:
                    peer, _ = listener.accept()
                    with peer, peer.makefile("rb") as reader:
                        peer.settimeout(10)
                        request = json.loads(reader.readline(65536))
                        require(request["op"] == "search_http" and
                                request["url"] == "https://api.exa.ai/search",
                                "unexpected legacy provider")
                        payload = reader.read(request["body_bytes"])
                        require(json.loads(payload)["query"] == query, "wrong attempt")
                        body = b'{"results":[{"title":"fixture","url":"https://example.org/"}]}'
                        header = dict(ok=True, protocol_version=request["expected_protocol_version"],
                                      build_id=request["expected_build_id"], status_code=200,
                                      body_bytes=len(body), content_type="application/json")
                        peer.sendall(json.dumps(header).encode() + b"\n" + body)
                    out, err = client.communicate(timeout=10)
                    require(client.returncode == 0 and json.loads(out)["results"], err)
                finally:
                    if client.poll() is None:
                        client.kill()

        with socket.socket(socket.AF_UNIX) as server:
            server.bind(str(root / "daemon.sock"))
            server.settimeout(10)
            server.listen()
            dispatch(server, "first default")
            run(old, "auth", "budget", "exa", "--once", "10", "--free")
            declared = json.loads(ledger.read_bytes())["providers"]["exa"]
            require(declared["period"] == "once" and declared["allowance"] == 10,
                    "legacy declaration was not applied")
            dispatch(server, "second default")
        (root / "daemon.sock").unlink()
        overwritten = json.loads(ledger.read_bytes())["providers"]["exa"]
        require(overwritten.get("builtin") and overwritten["period"] == "monthly"
                and overwritten["allowance"] in (1428, 2500), "legacy bug not reproduced")
        for options in ([], ["--writers-drained"], []):
            result = run(current, "session", "migrate", *options)
            require(result["needs_redeclaration"] == ["exa"], "old grant was trusted")
        run(current, "auth", "budget", "exa", "--free")
        view = run(current, "status")["search_providers"]["exa"]["budget"]
        require(view["remaining"] == 0 and not view["balance_known"]
                and view["source"] == "needs_redeclaration", "estimate funded a new search")
        run(current, "auth", "budget", "exa", "--once", "9", "--free")
        view = run(current, "status")["search_providers"]["exa"]["budget"]
        require(view["remaining"] == 9 and view["balance_known"] and view["free"],
                "cannot redeclare a verified allowance")


def rehearse(old, current, home, expected):
    env = {
        key: os.environ[key] for key in ("PATH", "TMPDIR", "LANG") if key in os.environ
    }
    env.update(
        HOME=str(home), PLEB_HOME=str(home), PLEB_NO_KEYCHAIN="1", PLEB_NO_HOME_CEF="1"
    )

    def run(binary, *args, data=b""):
        proc = subprocess.run(
            [binary, *args, "--json"],
            env=env,
            input=data,
            timeout=15,
            capture_output=True,
        )
        require(proc.returncode == 0, (args, proc.stderr, proc.stdout))
        return json.loads(proc.stdout)

    check_process_upgrade(old, current, env)
    check_overwritten_grant(old, current, env)
    run(old, "auth", "budget", "exa", "--once", "10", "--free")
    run(old, "history", "config", "--mode", "metadata")
    run(old, "evidence", "init", "audit", "--mcp-access", "none")
    receipt = run(
        old,
        "evidence",
        "import",
        "audit",
        "-",
        "--content-type",
        "text/markdown",
        data="## Inventory\n\n|Reference|Count|\n|---|---|\n|café|72|\n".encode(),
    )
    require(receipt["extractor_version"] == expected, "unexpected input executable")
    read = ("evidence", "read", receipt["citation"], "--verify-blob")
    prior = run(old, *read)
    original = fixture_files(home)
    preview = run(current, "session", "migrate")
    require(
        preview["status"] == "ready" and fixture_files(home) == original,
        "preview mutated state",
    )
    apply = ("session", "migrate", "--writers-drained")
    active = run(current, *apply)
    require(
        active["status"] == "activated"
        and active["source_sha256"] == preview["source_sha256"],
        "upgrade source mismatch",
    )
    backup_path = home / active["backup"]
    require(
        backup_path.stat().st_mode & 0o777 == 0o600, "backup is accessible to others"
    )
    require(active["source_sha256"] == digest(backup_path), "backup digest mismatch")
    copied = json.loads(backup_path.read_bytes())["budget"]
    require(
        hashlib.sha256(copied.encode()).hexdigest() == original["search-budgets.json"],
        "original policy bytes lost",
    )
    for path, sha in original.items():
        if path != "search-budgets.json":
            require(
                digest(home / path) == sha, f"unrelated durable data changed at {path}"
            )
    live = home / "search-credits.json"
    legacy = home / "search-budgets.json"
    require(not legacy.exists(), "legacy writer path was not retired")
    grant = json.loads(live.read_text())["providers"]["exa"]
    require(
        grant["allowance"] == 10 and not grant["free"],
        "legacy billing proof upgraded silently",
    )
    after = run(current, *read)
    for key in (
        "citation",
        "content",
        "slice_sha256",
        "byte_start",
        "byte_end",
        "returned_bytes",
    ):
        require(prior[key] == after[key], f"archive replay mismatch for {key}")
    for key in (
        "acquired_sha256",
        "projected_sha256",
        "unit_index_sha256",
        "extractor_version",
    ):
        require(
            prior["provenance"][key] == after["provenance"][key],
            f"provenance changed for {key}",
        )
    run(current, "auth", "budget", "exa", "--once", "8", "--free")
    added = run(
        current,
        "evidence",
        "import",
        "audit",
        "-",
        "--content-type",
        "text/plain",
        data=b"Post-cutover entry",
    )
    changed = digest(live)
    repeat = run(current, *apply)
    require(
        repeat["status"] == "current" and digest(live) == changed,
        "reimport erased new activity",
    )
    require(
        "Post-cutover entry"
        in run(current, "evidence", "read", added["citation"], "--verify-blob")[
            "content"
        ],
        "post-cutover evidence lost",
    )
    require(
        run(current, *read)["content"] == prior["content"],
        "second replay changed citation",
    )
    # Demonstrate what a pre-upgrade writer can do in this isolated copy.
    # It cannot see the format receipt. The new binary must never treat a
    # rollback as a fresh installation or an interrupted conversion.
    active_ledger = live.read_bytes()
    seal = home / "search-v2.active"
    require(
        seal.stat().st_mode & 0o777 == 0o600
        and seal.read_text() == active["source_sha256"],
        "bad activation record",
    )
    mixed = subprocess.run(
        [old, "auth", "budget", "exa", "--once", "10", "--free", "--json"],
        capture_output=True,
        env=env,
        timeout=15,
    )
    rewritten = live.read_bytes() != active_ledger
    require(
        mixed.returncode == 0 and legacy.is_file(), "old-writer control did not write"
    )
    require(not rewritten, "an old writer overwrote active spending")
    for rollback in [legacy.read_bytes(), copied.encode(), None]:
        if rollback is None:
            legacy.unlink()
            live.unlink()
        else:
            legacy.write_bytes(rollback)
        for operation in (apply, ("auth", "budget", "exa", "--free")):
            result = subprocess.run(
                [current, *operation, "--json"],
                capture_output=True,
                env=env,
                timeout=15,
            )
            require(result.returncode != 0, "a rollback was accepted as current state")
            require(
                (legacy.read_bytes() if legacy.exists() else None) == rollback,
                "activation after rollback replaced the legacy file",
            )
            require(
                (live.read_bytes() if live.exists() else None)
                == (active_ledger if rollback is not None else None),
                "activation after rollback replaced the current ledger",
            )
    # Only recover from the saved post-upgrade bytes, never the old archive.
    live.write_bytes(active_ledger)
    require(
        run(current, *apply)["status"] == "current" and digest(live) == changed,
        "could not reopen the last live version",
    )
    require(
        run(current, *read)["content"] == prior["content"], "recovery changed citation"
    )
    print(
        json.dumps(
            {
                "source": expected,
                "old_binary": digest(old),
                "mcp_replaced": True,
                "legacy_estimate_withheld": True,
                "older_writer_overwrote_ledger": rewritten,
                "candidate_binary": digest(current),
                "verified": True,
            }
        )
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("release_candidate", "audit_checkout", "candidate"):
        parser.add_argument(name, type=lambda p: Path(p).resolve(strict=True))
    args = parser.parse_args()
    for seq, (exe, version) in enumerate(
        [
            (args.release_candidate, "pleb-extract-e7"),
            (args.audit_checkout, "pleb-extract-e8"),
        ]
    ):
        directory = Path(f"/tmp/pleb-t-{os.getpid()}-{seq}")
        directory.mkdir(mode=0o700)
        try:
            rehearse(exe, args.candidate, directory, version)
        finally:
            shutil.rmtree(directory)
