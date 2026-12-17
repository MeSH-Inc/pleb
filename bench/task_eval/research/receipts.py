"""Loopback gate for one checked download followed by a digest-pinned local citation."""
import argparse
import json
from pathlib import Path
import time

from client import Client, Failure, token_counter
from journey import complete, discover, isolated, verify
from panel import QUESTIONS, digest, origin, publication
from score import REVIEW

# One download sees the first publication (April downstream 14 cm). The older
# two-fetch journey instead reviews the second edition (17 cm). Keep both gates.
FIRST_CSV = "d66679e1e114e85422c01ed8694db658a113807ca9e7dff6cd3795bc593aba1d"


def require(ok, detail):
    if not ok:
        raise Failure(detail)


def cite(client, base, key, path):
    ref = REVIEW[key]
    catalogue = client.fetch("discover", base + "/")
    complete(catalogue)
    url, pin = discover(QUESTIONS[key], catalogue["content"], base)
    route = ref["route"]
    require(url == base + route and bool(pin) == (key == "api"), "source selection")
    options = ["fetch", url, "--raw", "--output", str(path), "--json", "--no-cache", "--no-daemon"]
    if pin:
        # This fixture explicitly permits looking up a new edition after a stale catalogue pin.
        stale = client.cli("pinned", *options, "--expect-sha256", pin)
        require(stale.get("kind") == "digest_mismatch" and not path.exists(), "stale pin")
    saved = client.cli("save", *options)
    if "passage_sha256" not in ref:
        kind = ref["terminal"] if key != "shell" else "unsupported_content_type"
        require(saved.get("kind") == kind and saved.get("block_reason") == ref.get("reason")
                and not path.exists(), f"unsafe download: {saved}")
        return kind

    status, mime, body = publication(route, 1 + bool(pin))
    sha = digest(body)
    require(saved["url"] == saved["final_url"] == url and saved["status_code"] == status
            and saved["content_type"] == mime and saved["byte_count"] == len(body)
            and saved["acquired_sha256"] == sha and path.read_bytes() == body, "receipt")
    extra = []
    if client.surface == "mcp":
        client.cli("grant", "evidence", "init", "study", "--mcp-access", "read-only", "--json")
        extra = ["--allow-mcp-exposure"]
    receipt = client.cli("import", "evidence", "import", "study", str(path),
                         "--url", saved["final_url"], "--content-type", saved["content_type"],
                         "--expect-sha256", saved["acquired_sha256"], "--json", *extra)
    read = client.replay(receipt["citation"])
    verify(url, sha, receipt, read)
    expected = FIRST_CSV if key == "dataset" else ref["passage_sha256"]
    require(digest(read["content"].replace(base + "/", "/").encode()) == expected, "passage")
    return "read"


def attempt(binary, surface, key, count):
    with isolated() as home, origin() as (base, requests, _, _):
        client = Client(binary, home, surface, count)
        start = time.perf_counter()
        try:
            client.start()
            terminal = cite(client, base, key, Path(home) / "source")
        finally:
            client.close()
        elapsed = time.perf_counter() - start
        require(requests == ["/"] + [REVIEW[key]["route"]] * (1 + (key == "api")), "request count")
        require(not any("net/disk_cache" in c["streams"][1] for c in client.calls), "cache errors")
        return dict(task=key, surface=surface, terminal=terminal, requests=requests,
                    elapsed_ms=round(1000 * elapsed, 2), tokens=sum(c["tokens"] for c in client.calls),
                    calls=[{k: c[k] for k in ("operation", "tokens", "bytes", "error")}
                           for c in client.calls])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True, type=Path)
    parser.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    if args.repeats < 1:
        parser.error("expected at least one repetition")
    count = token_counter()
    for run in range(args.repeats):
        for surface in ("cli", "mcp"):
            for key in QUESTIONS:
                try:
                    row = attempt(args.pleb_bin.resolve(strict=True), surface, key, count)
                except Exception as error:
                    raise Failure(f"{surface} {key}: {error}") from error
                print(json.dumps(dict(row, run=run)), flush=True)


if __name__ == "__main__":
    main()
