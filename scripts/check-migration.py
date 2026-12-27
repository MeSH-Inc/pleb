#!/usr/bin/env python3
"""Offline rehearsal against independent rc.17 and audited executables."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess


def require(condition, description):
    if not condition:
        raise RuntimeError(description)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def fixture_files(root):
    return {str(path.relative_to(root)): digest(path) for path in root.rglob("*")
            if path.is_file() and path.suffix != ".lock"}


def rehearse(old, current, home, expected):
    env = {key: os.environ[key] for key in ("PATH", "TMPDIR", "LANG") if key in os.environ}
    env.update(HOME=str(home), PLEB_HOME=str(home), PLEB_NO_KEYCHAIN="1", PLEB_NO_HOME_CEF="1")

    def run(binary, *args, data=b""):
        proc = subprocess.run([binary, *args, "--json"], env=env, input=data,
                              timeout=15, capture_output=True)
        require(proc.returncode == 0, (args, proc.stderr, proc.stdout))
        return json.loads(proc.stdout)

    run(old, "auth", "budget", "exa", "--once", "10", "--free")
    run(old, "history", "config", "--mode", "metadata")
    run(old, "evidence", "init", "audit", "--mcp-access", "none")
    receipt = run(old, "evidence", "import", "audit", "-", "--content-type", "text/markdown",
                  data="## Inventory\n\n|Reference|Count|\n|---|---|\n|café|72|\n".encode())
    require(receipt["extractor_version"] == expected, "unexpected input executable")
    read = ("evidence", "read", receipt["citation"], "--verify-blob")
    prior = run(old, *read)
    original = fixture_files(home)
    preview = run(current, "session", "migrate")
    require(preview["status"] == "ready" and fixture_files(home) == original, "preview mutated state")
    apply = ("session", "migrate", "--writers-drained")
    active = run(current, *apply)
    require(active["status"] == "activated" and
            active["source_sha256"] == preview["source_sha256"], "upgrade source mismatch")
    backup_path = home / active["backup"]
    require(backup_path.stat().st_mode & 0o777 == 0o600, "backup is accessible to others")
    require(active["source_sha256"] == digest(backup_path), "backup digest mismatch")
    copied = json.loads(backup_path.read_bytes())["budget"]
    require(hashlib.sha256(copied.encode()).hexdigest() == original["search-budgets.json"],
            "original policy bytes lost")
    for path, sha in original.items():
        if path != "search-budgets.json":
            require(digest(home / path) == sha, f"unrelated durable data changed at {path}")
    live = home / "search-budgets.json"
    grant = json.loads(live.read_text())["providers"]["exa"]
    require(grant["allowance"] == 10 and not grant["free"], "legacy billing proof upgraded silently")
    after = run(current, *read)
    for key in ("citation", "content", "slice_sha256", "byte_start", "byte_end", "returned_bytes"):
        require(prior[key] == after[key], f"archive replay mismatch for {key}")
    for key in ("acquired_sha256", "projected_sha256", "unit_index_sha256", "extractor_version"):
        require(prior["provenance"][key] == after["provenance"][key], f"provenance changed for {key}")
    run(current, "auth", "budget", "exa", "--once", "8", "--free")
    added = run(current, "evidence", "import", "audit", "-", "--content-type", "text/plain",
                data=b"Post-cutover entry")
    changed = digest(live)
    repeat = run(current, *apply)
    require(repeat["status"] == "current" and digest(live) == changed, "reimport erased new activity")
    require("Post-cutover entry" in run(current, "evidence", "read", added["citation"],
                                       "--verify-blob")["content"], "post-cutover evidence lost")
    require(run(current, *read)["content"] == prior["content"], "second replay changed citation")
    print(json.dumps({"source": expected, "old_binary": digest(old),
                      "candidate_binary": digest(current), "verified": True}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("release_candidate", "audit_checkout", "candidate"):
        parser.add_argument(name, type=lambda p: Path(p).resolve(strict=True))
    args = parser.parse_args()
    for seq, (exe, version) in enumerate([(args.release_candidate, "pleb-extract-e7"),
                                          (args.audit_checkout, "pleb-extract-e8")]):
        directory = Path(f"/tmp/pleb-t-{os.getpid()}-{seq}")
        directory.mkdir(mode=0o700)
        try:
            rehearse(exe, args.candidate, directory, version)
        finally:
            shutil.rmtree(directory)
