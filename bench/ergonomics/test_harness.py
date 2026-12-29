#!/usr/bin/env python3
"""Hermetic unit tests for bench/ergonomics/{pleb_trace.py,score_traces.py}."""

from __future__ import annotations

import errno
import json
import os
import select
import pty
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import mcp_call
import pleb_trace  # noqa: E402
import score_traces  # noqa: E402
from srep08 import scorecard


FAKE_PLEB_SCRIPT = """#!/usr/bin/env python3
import json, os, sys

argv = sys.argv[1:]
if argv == ["fetch", "https://example.com/ok"]:
    sys.stderr.write("Sections (3): Overview, Usage, Notes\\nResources: 1 diagram (r_11)\\n")
    sys.stdout.write("# Example\\nHello world\\n")
    sys.exit(0)
if argv == ["fetch", "--json", "https://example.com/ok"]:
    sys.stdout.write(json.dumps({"cached": True, "strategy": "cronet", "content": "hi"}))
    sys.exit(0)
if argv == ["fetch", "--bad-flag", "https://example.com/ok"]:
    sys.stderr.write("error: unexpected argument '--bad-flag' found\\n\\nUsage: pleb fetch [URL]...\\n")
    sys.exit(6)
if argv == ["fetch", "-", "--jsonl"]:
    data = sys.stdin.read().splitlines()
    for u in data:
        sys.stdout.write(json.dumps({"url": u, "ok": True, "cached": False, "strategy": "cronet"}) + "\\n")
        sys.stdout.flush()
    sys.exit(0)
if argv == ["fetch", "title"]:
    sys.stdout.write("Last sentence.")
    sys.stderr.write("Title: A | Cached: true\\n")
    sys.exit(0)
if argv == ["fetch", "long"]:
    for i in range(16):
        sys.stdout.write("a" * 20000 + "\\n")
        sys.stdout.flush()
        sys.stderr.write("b" * 12000 + "\\n")
        sys.stderr.flush()
    sys.stderr.write("Status: 200 | Cached: true | Time: 1ms\\n")
    sys.exit(0)
if argv == ["fetch", "overflow"]:
    sys.stderr.write("x" * (5 * 1024 * 1024))
    sys.stdout.write("done\\n")
    sys.exit(0)
if argv == ["auth", "prompt"]:
    print("Enter code:", file=sys.stderr, flush=True)
    if sys.stdin.readline().strip() == "answer":
        print("authenticated")
        sys.exit(0)
    sys.exit(2)
if argv == ["auth", "status"]:
    sys.stderr.write("SUPER_SECRET_NEVER_CAPTURE\\n")
    sys.stdout.write("ok\\n")
    sys.exit(0)
sys.stderr.write("unexpected stub invocation\\n")
sys.exit(1)
"""


class TestErgonomicsHarness(unittest.TestCase):
    def test_audited_output_cost_includes_guide_errors_and_mcp(self):
        folder = Path(self.root) / "captures"
        folder.mkdir()
        rows = [{"argv": ["skill", "print"], "task_id": "guide", "stdout_bytes": 4},
                {"tool": "pleb_fetch", "task_id": "A1", "resp_bytes": 5},
                {"argv": ["fetch"], "task_id": "A1", "stdout_bytes": 0, "stderr_bytes": 2}]
        for n, (row, out, err) in enumerate(zip(rows, ("read", "reply", ""), ("", "", "no"))):
            prefix = folder / f"fielda-{row['task_id']}-{n}"
            prefix.with_suffix(".out").write_text(out)
            prefix.with_suffix(".err").write_text(err)
        workers = {"fielda": rows}
        tokens, _ = scorecard.captures(Path(self.root), workers, list)
        self.assertEqual(tokens, {"fielda": 4, "A1": 7})
        (folder / "fielda-A1-1.out").write_text("shortened")
        with self.assertRaisesRegex(ValueError, "capture mismatch"):
            scorecard.captures(Path(self.root), workers, list)

    def test_protocol_anchors(self):
        self.assertEqual(score_traces.anchored(.85, .97, .85, .7, 15), 7.5)
        self.assertEqual(score_traces.anchored(.2, .05, .2, .45, 20), 10)
        self.assertEqual(score_traces.anchored(.01, .05, .2, .45, 20), 20)
        self.assertEqual(score_traces.anchored(.6, .05, .2, .45, 20), 0)

    def test_skill_discovery_and_recovery(self):
        self.assertTrue(score_traces.is_help_call({"argv": ["skill", "print"]}))
        classify = score_traces.classify_repeat
        fetch = {"subcommand": "fetch"}
        self.assertEqual(classify(dict(fetch, cues=["Next-Offset"]),
                                  dict(fetch, argv=["--section", "Table"])), "productive:pagination")
        failure = dict(fetch, exit_code=8, argv=["--render", "cef"])
        self.assertEqual(classify(failure, dict(fetch, argv=["--format", "html"])),
                         "productive:source_inspection")
        self.assertEqual(classify(failure, failure), "friction:repeat_refetch")

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="pe-test-")
        self.root = self.tmp.name
        self.trace_dir = os.path.join(self.root, "traces")
        self.state_dir = os.path.join(self.root, "state")
        os.makedirs(self.trace_dir)
        os.makedirs(self.state_dir)
        self.fake_pleb = os.path.join(self.root, "fake_pleb.py")
        with open(self.fake_pleb, "w", encoding="utf-8") as fh:
            fh.write(FAKE_PLEB_SCRIPT)
        os.chmod(self.fake_pleb, 0o755)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def run_shim(
        self,
        args: list[str],
        worker: str = "res-docs",
        task: str = "A1",
        stdin_text: str | None = None,
        merged: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env.pop("PLEB_HOME", None)
        env.update(
            {
                "PLEB_REAL": self.fake_pleb,
                "PLEB_TRACE_DIR": self.trace_dir,
                "PLEB_ERG_STATE_DIR": self.state_dir,
                "PLEB_TRACE_WORKER": worker,
                "PLEB_TRACE_TASK": task,
            }
        )
        return subprocess.run(
            [sys.executable, os.path.join(HERE, "pleb_trace.py"), *args],
            input=stdin_text,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT if merged else subprocess.PIPE,
            env=env,
            check=False,
        )

    def test_merged_lines_and_late_cache_header(self) -> None:
        result = self.run_shim(["fetch", "long"], merged=True)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout.splitlines(), ["a" * 20000] * 16 +
                         ["b" * 12000] * 16 + ["Status: 200 | Cached: true | Time: 1ms"])
        with open(os.path.join(self.trace_dir, "res-docs.jsonl")) as stream:
            record = json.load(stream)
        self.assertTrue(record["cached_header"])
        self.assertEqual(len(record["stderr_head"]), 600)
        self.assertNotIn("Cached:", record["stderr_head"])

    def test_deferred_limit_and_spool_failure(self) -> None:
        result = self.run_shim(["fetch", "overflow"], merged=True)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "done\n" + "x" * pleb_trace.MAX_DEFERRED_BYTES +
                         "\npleb_trace: deferred stderr truncated\n")

        class BrokenSpool:
            def write(self, chunk):
                raise OSError("disk full")

        with tempfile.TemporaryFile() as stream:
            stream.write(b"z" * 30000)
            stream.seek(0)
            state = {"pending": BrokenSpool()}
            pleb_trace.pump_stream(os.dup(stream.fileno()), None, 16, state)
            self.assertTrue(state["deferred_truncated"])
            self.assertEqual(state["bytes"], 30000)

    def relay_pty(self, *args: str) -> bytes:
        master, slave = pty.openpty()
        env = dict(os.environ, PLEB_REAL=self.fake_pleb, PLEB_HOME=self.state_dir,
                   PLEB_TRACE_DIR=self.trace_dir, PLEB_NO_HOME_CEF="1")
        try:
            with subprocess.Popen(
                [sys.executable, os.path.join(HERE, "pleb_trace.py"), *args],
                stdin=subprocess.PIPE, stdout=slave, stderr=slave, env=env,
            ) as proc:
                os.close(slave)
                slave = None
                output = bytearray()
                answered = False
                try:
                    while True:
                        self.assertTrue(select.select([master], [], [], 10)[0], "PTY stalled")
                        try:
                            chunk = os.read(master, 8192)
                        except OSError as error:
                            if error.errno == errno.EIO:
                                break
                            raise
                        if not chunk:
                            break
                        output.extend(chunk)
                        if args[0] == "auth" and not answered and b"Enter code:" in output:
                            self.assertIsNone(proc.poll())
                            proc.stdin.write(b"answer\n")
                            proc.stdin.flush()
                            answered = True
                    self.assertEqual(proc.wait(timeout=5), 0)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                return bytes(output).replace(b"\r\n", b"\n")
        finally:
            if slave is not None:
                os.close(slave)
            os.close(master)

    def test_live_prompts_and_merged_separator(self) -> None:
        self.assertEqual(self.relay_pty("fetch", "long").splitlines(),
                         [b"a" * 20000] * 16 + [b"b" * 12000] * 16 +
                         [b"Status: 200 | Cached: true | Time: 1ms"])
        self.assertEqual(self.relay_pty("auth", "prompt"), b"Enter code:\nauthenticated\n")

        result = self.run_shim(["fetch", "title"], merged=True)
        self.assertEqual(result.stdout, "Last sentence.\nTitle: A | Cached: true\n")
        with open(os.path.join(self.trace_dir, "res-docs.jsonl")) as stream:
            self.assertFalse(json.load(stream)["cached_header"])

    def test_cache_headers_and_scoring(self) -> None:
        for line in (b"Cached: true", b"Status: 200 | Strategy: cronet | Cached: true | Time: 1ms"):
            self.assertRegex(line, pleb_trace.CACHE_HEADER)
        for line in (b"Title: Cached: true", b"Cached: trueish"):
            self.assertNotRegex(line, pleb_trace.CACHE_HEADER)
        plain = {"urls": ["https://example.com"], "cached_header": True}
        explicit = {**plain, "meta": {"cached": False}}
        miss = {"subcommand": "fetch", "exit_code": 0, "cached_header": False}
        scores = score_traces.analyze_cli_worker("a", [plain, explicit, miss])
        self.assertEqual((scores["json_cache_hits"], scores["json_cache_obs"]), (1, 3))
        overlap = score_traces.compute_overlap_urls({"a": [plain], "b": [explicit]})
        self.assertEqual([h["cached"] for h in overlap[0]["hits"]], [True, False])

    def test_target_urls_and_plain_block_reason(self) -> None:
        self.assertEqual(pleb_trace.extract_urls([
            "fetch", "--referer", "https://ref.test", "--url", "https://source.test",
            "--origin", "https://origin.test", "https://target.test/a",
        ]), ["https://target.test/a"])
        self.assertEqual(pleb_trace.parse_stderr_diagnostics(
            "error: blocked [block_reason: bot_challenge; do not retry via pleb]", 2
        )[2], "bot_challenge")
        clap_err, _, reason = pleb_trace.parse_stderr_diagnostics(
            "error: blocked [block_reason: cloudflare_challenge; do not retry via pleb]; "
            "hint: Pivot to another source via pleb search --exclude-site or official APIs, "
            "or open in a browser and read a saved file with pleb extract <file>.",
            2,
        )
        self.assertFalse(clap_err)
        self.assertEqual(reason, "cloudflare_challenge")
        clap_err_rl, _, reason_rl = pleb_trace.parse_stderr_diagnostics(
            "error: rate limited [block_reason: rate_limited; wait before retrying]; "
            "hint: Rate limited by origin; pause before retrying, or pivot to another domain "
            "via pleb search --exclude-site or official APIs.",
            2,
        )
        self.assertFalse(clap_err_rl)
        self.assertEqual(reason_rl, "rate_limited")

    def test_streaming_cues_json_and_auth_redaction(self) -> None:
        r1 = self.run_shim(["fetch", "https://example.com/ok"])
        self.assertEqual(r1.returncode, 0)
        self.assertIn("Hello world", r1.stdout)
        self.assertIn("Sections (3):", r1.stderr)

        r2 = self.run_shim(["fetch", "--json", "https://example.com/ok"])
        self.assertEqual(r2.returncode, 0)

        r3 = self.run_shim(["fetch", "--bad-flag", "https://example.com/ok"])
        self.assertEqual(r3.returncode, 6)

        r4 = self.run_shim(
            ["fetch", "-", "--jsonl"],
            stdin_text="https://a.example/1\nhttps://b.example/2\n",
        )
        self.assertEqual(r4.returncode, 0)
        self.assertEqual(len(r4.stdout.strip().splitlines()), 2)

        r5 = self.run_shim(["auth", "status"])
        self.assertEqual(r5.returncode, 0)

        trace_path = os.path.join(self.trace_dir, "res-docs.jsonl")
        with open(trace_path, "r", encoding="utf-8") as fh:
            records = [json.loads(line) for line in fh]
        self.assertEqual(len(records), 5)

        self.assertEqual(records[0]["cues"], ["Sections", "Resources"])
        self.assertFalse(records[0]["clap_or_arg_error"])

        self.assertTrue(records[1]["meta"]["cached"])
        self.assertEqual(records[1]["meta"]["strategy"], "cronet")

        self.assertTrue(records[2]["clap_or_arg_error"])

        self.assertEqual(records[3]["meta"]["batch_ok_count"], 2)
        self.assertEqual(records[3]["meta"]["batch_fail_count"], 0)

        # Auth stderr must never be captured.
        self.assertEqual(records[4]["stderr_head"], "")
        self.assertEqual(records[4]["cues"], [])

    def test_url_userinfo_redacted(self) -> None:
        self.assertEqual(
            pleb_trace.sanitize_url("https://user:pass@example.com/path?x=1"),
            "https://example.com/path?x=1",
        )

    def test_current_and_legacy_usage_and_policy_refusals(self):
        for rc in (2, 6):
            self.assertTrue(pleb_trace.parse_stderr_diagnostics("error: unexpected argument", rc)[0])
        for diagnostic in ("--offset cannot be combined with --focus", "invalid URL: bad"):
            self.assertTrue(pleb_trace.parse_stderr_diagnostics(diagnostic, 6)[0])
        for kind in ("invalid_citation", "invalid_input"):
            msg = json.dumps(dict(kind=kind, error="capture refused (set_cookie)"))
            self.assertFalse(pleb_trace.parse_stderr_diagnostics(msg, 6)[0])

    def test_mixed_surfaces_and_task_boundaries(self):
        url = "https://example.com/doc"
        def rpc(args, data, size=30):
            return mcp_call.record("pleb_fetch", {"url": url, **args}, data, size, 2)
        ok = {"result": {"structuredContent": {"cached": True}}}
        rows = [dict(argv=["fetch", url], urls=[url], task_id="A1"),
                rpc({"outline": True}, ok),
                rpc({"sections": ["X"]}, ok, 50000),
                rpc({}, {"error": {"code": -32602}}),
                {**rpc({}, {"result": {"isError": True, "structuredContent": {
                    "kind": "challenge", "block_reason": "bot_challenge"}}}), "task_id": "B"},
                {**rpc({}, ok), "task_id": "B"},
                {**rpc({}, ok), "task_id": "C"}]
        with open(os.path.join(self.trace_dir, "one.jsonl"), "w") as stream:
            for row in rows:
                print(json.dumps(row), file=stream)
        summary = score_traces.summarize_run(self.root)
        agg = summary["mechanical_aggregate"]
        self.assertEqual(agg["total_non_help_calls"], 7)
        self.assertEqual(agg["total_syntax_errors"], 1)
        self.assertEqual(agg["total_challenge_retries"], 1)
        self.assertEqual(agg["total_context_blowups"], 1)
        self.assertEqual(agg["total_friction_calls"], 2)
        self.assertEqual(summary["workers"][1]["productive_drilldowns"], 1)
        self.assertAlmostEqual(agg["first_try_valid_rate"], 6/7, places=4)

    def test_empty_run_does_not_score_full_marks(self):
        with self.assertRaises(ValueError):
            score_traces.summarize_run(self.root)

    def test_score_traces_distinguishes_drilldown_vs_friction(self) -> None:
        w1 = [
            {
                "worker": "res-docs",
                "task_id": "A1",
                "subcommand": "fetch",
                "argv": ["fetch", "--outline", "https://docs.example.com/spec"],
                "urls": ["https://docs.example.com/spec"],
                "exit_code": 0,
                "wall_ms": 200,
                "stdout_bytes": 1200,
                "stderr_bytes": 40,
                "cues": ["Sections"],
                "clap_or_arg_error": False,
                "meta": {"cached": False},
            },
            {
                "worker": "res-docs",
                "task_id": "A1",
                "subcommand": "fetch",
                "argv": ["fetch", "--section", "Migration", "https://docs.example.com/spec"],
                "urls": ["https://docs.example.com/spec"],
                "exit_code": 0,
                "wall_ms": 50,
                "stdout_bytes": 2400,
                "stderr_bytes": 0,
                "cues": [],
                "clap_or_arg_error": False,
                "meta": {"cached": True},
            },
            {
                "worker": "res-docs",
                "task_id": "A2",
                "subcommand": "fetch",
                "argv": ["fetch", "https://walled.example.com/p"],
                "urls": ["https://walled.example.com/p"],
                "exit_code": 2,
                "wall_ms": 300,
                "stdout_bytes": 0,
                "stderr_bytes": 120,
                "cues": [],
                "clap_or_arg_error": False,
                "block_reason": "cloudflare_challenge",
                "meta": {},
            },
            {
                "worker": "res-docs",
                "task_id": "A2",
                "subcommand": "fetch",
                "argv": ["fetch", "--render", "cef", "https://walled.example.com/p"],
                "urls": ["https://walled.example.com/p"],
                "exit_code": 2,
                "wall_ms": 500,
                "stdout_bytes": 0,
                "stderr_bytes": 120,
                "cues": [],
                "clap_or_arg_error": False,
                "block_reason": "cloudflare_challenge",
                "meta": {},
            },
            {
                "worker": "res-docs",
                "task_id": "A2",
                "subcommand": "fetch",
                "argv": ["fetch", "https://huge.example.com/big"],
                "urls": ["https://huge.example.com/big"],
                "exit_code": 0,
                "wall_ms": 400,
                "stdout_bytes": 55_000,
                "stderr_bytes": 30,
                "cues": ["Sections"],
                "clap_or_arg_error": False,
                "meta": {},
            },
        ]
        w2 = [
            {
                "worker": "res-evidence",
                "task_id": "F1",
                "subcommand": "fetch",
                "argv": ["fetch", "https://docs.example.com/spec"],
                "urls": ["https://docs.example.com/spec"],
                "exit_code": 0,
                "wall_ms": 60,
                "stdout_bytes": 1500,
                "stderr_bytes": 0,
                "cues": [],
                "clap_or_arg_error": False,
                "meta": {"cached": True},
            }
        ]
        with open(os.path.join(self.trace_dir, "res-docs.jsonl"), "w", encoding="utf-8") as fh:
            for r in w1:
                fh.write(json.dumps(r) + "\n")
        with open(os.path.join(self.trace_dir, "res-evidence.jsonl"), "w", encoding="utf-8") as fh:
            for r in w2:
                fh.write(json.dumps(r) + "\n")

        summary = score_traces.summarize_run(self.root)
        docs = next(w for w in summary["workers"] if w["worker"] == "res-docs")
        self.assertEqual(docs["productive_drilldowns"], 1)
        self.assertEqual(docs["friction_calls"], 1)
        self.assertEqual(docs["challenge_retries"], 1)
        self.assertEqual(docs["context_blowup_count"], 1)
        self.assertEqual(len(summary["overlap_urls"]), 1)
        self.assertEqual(summary["overlap_urls"][0]["url"], "https://docs.example.com/spec")
        md = score_traces.render_markdown(summary)
        self.assertIn("SREP Mechanical Telemetry Summary", md)


if __name__ == "__main__":
    unittest.main()
