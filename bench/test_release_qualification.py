"""Run the shipped shell checks under optimized Python without signing or publishing."""
from __future__ import annotations

from contextlib import redirect_stdout
from copy import deepcopy
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from . import soak_daemon_mcp as soak
else:
    import soak_daemon_mcp as soak


SCRIPT = Path(__file__).resolve().parents[1] / "scripts/test-release.sh"
BLOCKS = dict(re.findall(
    r"""(?m)^\s*python3 - "\$(\w+)"[^\n]*<<'PY'\s*(?:&\s*)?\n([\s\S]*?)^PY$""",
    SCRIPT.read_text(encoding="utf-8"),
))


def run_optimized(block, *args):
    if block in {"SCHEMA_OUT", "payload", "STATUS_JSON"}:
        with tempfile.NamedTemporaryFile() as payload:
            payload.write(args[0].encode())
            payload.flush()
            return execute_block(block, payload.name, *args[1:])
    return execute_block(block, *args)


def execute_block(block, *args):
    # Execute the actual validation block, including when unittest runs without -O.
    code = compile(BLOCKS[block], f"{SCRIPT.name}:{block}", "exec", optimize=2)
    with patch.object(sys, "argv", ["-", *args]), redirect_stdout(io.StringIO()):
        exec(code, {})


class ReleaseChecks(unittest.TestCase):
    def test_every_user_can_use_the_package(self):
        def check(folder, program, document):
            with tempfile.NamedTemporaryFile(suffix=".tar.gz") as package:
                with tarfile.open(package.name, "w:gz") as archive:
                    for name, kind, mode in [("pleb/bin", tarfile.DIRTYPE, folder),
                                             ("pleb/bin/pleb", tarfile.REGTYPE, program),
                                             ("pleb/LICENSE", tarfile.REGTYPE, document)]:
                        entry = tarfile.TarInfo(name)
                        entry.type, entry.mode = kind, mode
                        archive.addfile(entry)
                run_optimized("ARCHIVE_ABS", package.name)

        check(0o755, 0o755, 0o644)
        for modes, name in [((0o700, 0o755, 0o644), "0700 pleb/bin"), ((0o755, 0o700, 0o644), "0700 pleb/bin/pleb"),
                            ((0o755, 0o755, 0o600), "0600 pleb/LICENSE"), ((0o755, 0o755, 0o666), "0666 pleb/LICENSE"),
                            ((0o755, 0o4755, 0o644), "4755 pleb/bin/pleb")]:
            with self.subTest(name=name), self.assertRaisesRegex(SystemExit, f": {name}$"):
                check(*modes)

    def test_version_and_feature_are_both_observed(self):
        valid = {"version": "1.2.3", "cronet_enabled": True}
        run_optimized("STATUS_JSON", json.dumps(valid), "1.2.3")
        for bad in (dict(valid, version="other"), dict(valid, cronet_enabled=False), {}):
            with self.assertRaises(SystemExit):
                run_optimized("STATUS_JSON", json.dumps(bad), "1.2.3")

    def test_status_url_markers_and_schema(self):
        for name in ("HTML-PASSAGE", "PDF-WORKER"):
            marker = f"RELEASE-SMOKE-{name}-OK"
            valid = dict(url="local", status_code=200, content=marker, content_outcome="complete", truncated=False)
            run_optimized("payload", json.dumps(valid), "local", marker)
            for field, value in [("content", "another response"), ("url", "wrong"), ("status_code", 500),
                                 ("truncated", True), ("content_outcome", "incomplete")]:
                with self.assertRaises(SystemExit):
                    run_optimized("payload", json.dumps({**valid, field: value}), "local", marker)
        for operation in ("fetch", "evidence"):
            example = dict(contract_version=2, outputs=dict(mcp_structured={}, cli_read_json={}))
            run_optimized("SCHEMA_OUT", json.dumps(example), operation)
            for bad in [dict(example, contract_version=1), dict(example, outputs={}),
                        dict(example, contract_version=2.0), dict(outputs=example["outputs"])]:
                with self.assertRaises(SystemExit):
                    run_optimized("SCHEMA_OUT", json.dumps(bad), operation)
        with self.assertRaises(SystemExit):
            run_optimized("SCHEMA_OUT", '{"contract_version":2,"outputs":{"mcp_structured":{}}}', "evidence")

    def test_catalog_above_the_linux_argument_limit(self):
        example = {"contract_version": 2, "outputs": {"mcp_structured": {"description": "a" * 262144}}}
        with tempfile.NamedTemporaryFile() as catalog:
            catalog.write(json.dumps(example).encode())
            catalog.flush()
            result = subprocess.run([sys.executable, "-O", "-S", "-", catalog.name, "fetch"],
                                    text=True, input=BLOCKS["SCHEMA_OUT"], capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_catalog_wire_budget_and_tool_replies(self):
        def fake(command, *, input, **kwargs):
            ids = [json.loads(row)["id"] for row in input.splitlines()]
            self.assertEqual(len(json.dumps(ids[1]).encode()), 1024)
            tools = [{"name": f"pleb_{name}"} for name in ("fetch", "search", "status")]
            pinned = {"type": "string"}
            tools[0]["inputSchema"] = {"properties": {"expected_sha256": pinned, "structure": pinned}}
            if defect == "fetch_schema":
                tools[0]["inputSchema"]["properties"].pop("structure")
            replies = [
                {"protocolVersion": "2025-11-25", "serverInfo": {"name": "pleb", "version": "1.2.3"}},
                {"tools": tools},
            ]
            if "core" not in command:
                props = {key: {"type": kind} for key, kind in [
                    ("citation", "string"), ("collection", "string"), ("expected_sha256", "string"),
                    ("left", "string"), ("limit", "integer"), ("max_bytes", "integer"),
                    ("max_collection_bytes", "integer"), ("offset", "integer"), ("query", "string"),
                    ("reextract", "boolean"), ("right", "string"), ("snapshot_id", "string"),
                    ("structure", "string"), ("url", "string"), ("verify_blob", "boolean"),
                ]}
                props["action"] = {"type": "string", "enum": [
                    "capture", "outline", "read", "search", "diff", "list", "delete",
                ]}
                if defect == "missing_parameter":
                    props["unused"] = props.pop("citation")
                if defect == "wrong_type":
                    props["reextract"]["type"] = "integer"
                if defect == "wrong_action":
                    props["action"]["enum"][0] = "list"
                tools.extend({"name": f"pleb_{name}"} for name in ("crawl", "map", "extract"))
                tools[-1]["inputSchema"] = tools[0]["inputSchema"]
                tools.append({"name": "pleb_evidence", "inputSchema": {"properties": props}})
                replies.extend([
                    {"isError": False, "content": [
                        {"text": '{"content_outcome":"complete"}'}, {"text": "Release smoke."},
                    ]},
                    {"isError": False, "structuredContent": {"action": "list", "collections": []}},
                ])
                if defect == "extract":
                    replies[2]["content"][1]["text"] = "wrong request"
                if defect == "evidence":
                    replies[3]["isError"] = True
            if defect == "boolean":
                ids[0] = True
            if defect == "duplicate":
                ids[1] = 1
            if defect == "size":
                replies[1]["unexpected"] = "x" * 12288
            data = b"".join(
                json.dumps(dict(jsonrpc="2.0", id=i, result=r)).encode() + b"\n"
                for i, r in zip(ids, replies)
            )
            return subprocess.CompletedProcess(command, 0, data)

        with patch.object(subprocess, "run", side_effect=fake):
            defect = None
            run_optimized("PLEB_BIN", "fixture", "1.2.3")
            for defect in ("extract", "evidence", "boolean", "duplicate", "size", "fetch_schema",
                           "missing_parameter", "wrong_type", "wrong_action"):
                with self.subTest(defect=defect), self.assertRaises(SystemExit):
                    run_optimized("PLEB_BIN", "fixture", "1.2.3")


class SoakChecks(unittest.TestCase):
    def test_cli_and_mcp_cannot_exchange_content(self):
        base, path = "http://127.0.0.1", "/mcp-1"
        marker = f"Delivered marker [{path}]"
        doc = dict(url=base + path, status_code=200, content_outcome="complete", truncated=False,
                   content=marker, acquired_sha256=soak.ec.sha256_bytes(soak.body(path)))
        soak.check_read(doc, base, path)
        for tampered in [dict(doc, content="Delivered marker [/mcp-10]"), dict(doc, url=base),
                         dict(doc, acquired_sha256="0" * 64)]:
            with self.assertRaises(ValueError):
                soak.check_read(tampered, base, path)

        results = [
            {"protocolVersion": "2025-11-25"}, {"tools": [
                {"name": f"pleb_{name}"} for name in ("fetch", "search", "status", "crawl", "map", "evidence", "extract")
            ]},
            {"isError": False, "content": [{"text": json.dumps(doc)}, {"text": marker}]},
            {"isError": False, "structuredContent": {"daemon": {"pid": 123}}},
        ]
        frames = [dict(jsonrpc="2.0", id=i, result=r) for i, r in enumerate(results, 1)]

        def wire(rows):
            return b"".join(json.dumps(item).encode() + b"\n" for item in rows)

        soak.check_mcp(wire(frames), base, path, 123)
        bad_marker = deepcopy(frames)
        bad_marker[2]["result"]["content"][1]["text"] = "Delivered marker [/cli-1-0]"
        wrong_catalog = deepcopy(frames)
        wrong_catalog[1]["result"]["tools"][0]["name"] = "pleb_status"
        for change in (dict(truncated=True), dict(acquired_sha256="0" * 64), dict(status_code=403)):
            rows = deepcopy(frames)
            rows[2]["result"]["content"][0]["text"] = json.dumps(doc | change)
            with self.assertRaises(ValueError):
                soak.check_mcp(wire(rows), base, path, 123)
        for mutated in (
            wire(wrong_catalog), wire([frames[1], frames[0], *frames[2:]]),
            wire(bad_marker), wire([dict(frames[0], id=True), *frames[1:]]),
            wire(frames[:-1] + [frames[2]]), wire(frames)[:-1],
        ):
            with self.assertRaises(ValueError):
                soak.check_mcp(mutated, base, path, 123)
        with self.assertRaises(ValueError):
            soak.check_mcp(wire(frames), base, path, 124)

    def test_peak_and_late_growth_have_independent_limits(self):
        soak.check_growth([100, 105, 106, 105, 104], 10, 3, "rss")
        for values in ([100, 115, 103, 102, 101], [100, 101, 102, 108, 109], [100, 100]):
            with self.assertRaises(ValueError):
                soak.check_growth(values, 10, 3, "rss")

    def test_overlap_requires_both_clients(self):
        current = soak.Round(3)
        current.release.set()
        self.assertTrue(current.enter("/cli-3-0"))
        self.assertFalse(current.enter("/mcp-4"))
        self.assertFalse(current.arrived.is_set())
        self.assertTrue(current.enter("/mcp-3"))
        self.assertTrue(current.arrived.is_set())


if __name__ == "__main__":
    unittest.main()
