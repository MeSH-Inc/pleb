#!/usr/bin/env python3
"""SREP client: one real MCP exchange, one trace per visible result, no body in traces."""
import hashlib
import json
import os
import re
import subprocess
import sys
import time

from pleb_trace import append_jsonl, detect_cues, sanitize_url


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def record(tool, args, response, size, elapsed):
    error = response.get("error", {})
    result = response.get("result", {})
    blocks = [part.get("text", "") for part in result.get("content", [])]
    text = "\n".join(blocks)
    # Page results carry their metadata as JSON in the first text block.
    meta = result.get("structuredContent")
    if meta is None:
        meta = json.loads(blocks[0]) if blocks and blocks[0].startswith("{") else {}
    urls = args.get("urls") or [it.get("url") for it in args.get("requests", [])]
    urls = [sanitize_url(u) for u in [args.get("url"), *urls] if isinstance(u, str)]
    flags = []
    for key, value in args.items():
        if key in ("url", "urls", "requests", "content") or value is False:
            continue
        flags.append("--" + ("section" if key == "sections" else key.replace("_", "-")))
        if key in ("focus", "sections", "offset", "max_bytes"):
            flags.append(hashlib.sha256(compact(value).encode()).hexdigest()[:16])
    if tool == "pleb_evidence" and isinstance(args.get("action"), str):
        flags.append(args["action"])
    facts = {k: meta[k] for k in ("cached", "strategy", "escalated", "truncated",
             "content_outcome", "content_bytes") if k in meta}
    if "items" in meta:
        items = meta["items"]
        facts.update(batch_ok_count=sum(i.get("ok") is True for i in items),
                     cached_hits=sum(i.get("cached") is True for i in items),
                     challenge_urls=[sanitize_url(i["url"]) for i in items
                                     if i.get("kind") == "challenge" and i.get("url")])
    return dict(tool=tool, flags=flags, urls=urls, is_error=bool(error or result.get("isError")),
                rpc_code=error.get("code"), error_kind=meta.get("kind"),
                block_reason=meta.get("block_reason"), resp_bytes=size, wall_ms=elapsed,
                task_id=os.environ.get("PLEB_TRACE_TASK", ""), meta=facts,
                cues=detect_cues(text.partition("\n\n")[0]))


def main():
    tool = sys.argv[1]
    args = json.loads(sys.argv[2] if len(sys.argv) > 2 else "{}")
    if not isinstance(args, dict):
        raise SystemExit("expected a JSON argument object")
    version = "2025-06-18"
    params = {"protocolVersion": version, "capabilities": {},
              "clientInfo": {"name": "srep", "version": "1"}}
    call = {"method": "tools/list"} if tool == "tools/list" else {
        "method": "tools/call", "params": {"name": tool, "arguments": args}}
    messages = [{"id": 1, "method": "initialize", "params": params},
                {"method": "notifications/initialized"}, {"id": 2, **call}]
    wire = "".join(compact({"jsonrpc": "2.0", **msg}) + "\n" for msg in messages)
    start = time.monotonic()
    proc = subprocess.run([os.environ["PLEB_REAL"], "mcp"], input=wire.encode(),
                          stdout=subprocess.PIPE, check=True, timeout=120)
    elapsed = round((time.monotonic() - start) * 1000)
    handshake, reply = map(json.loads, proc.stdout.splitlines())
    if handshake["result"]["protocolVersion"] != version or reply["id"] != 2:
        raise SystemExit("MCP protocol mismatch")
    visible = (compact(reply.get("result", reply)) + "\n").encode()
    row = record(tool, args, reply, len(visible), elapsed)
    worker = re.sub(r"[^a-zA-Z0-9._-]", "_", os.environ.get("PLEB_TRACE_WORKER", "mcp"))
    append_jsonl(os.path.join(os.environ["PLEB_TRACE_DIR"], worker + ".jsonl"), row)
    sys.stdout.buffer.write(visible)


if __name__ == "__main__":
    main()
