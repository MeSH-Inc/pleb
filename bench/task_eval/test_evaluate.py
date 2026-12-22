import json
import os
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

from evaluate import (
    isolated,
    evaluate_batch_tasks,
    evaluate_live_track,
    mcp_batch_items,
    mcp_client_view,
    mcp_pages,
    run_pleb,
    run_pleb_batch,
    run_pleb_mcp_fetch,
    score_batch_result,
)


class ByteCounter:
    def count(self, text):
        return len(text.encode("utf-8"))


class EvaluationTests(unittest.TestCase):
    base_url = "https://fixture.test"

    def setUp(self):
        self.counter = ByteCounter()
        self.task = {
            "id": "batch",
            "paths": ["/first", "/second", "/third"],
            "query": "first evidence",
            "required_evidence": ["first evidence"],
        }

    def item(self, path, content, outcome="complete"):
        return {
            "url": self.base_url + path,
            "ok": True,
            "content": content,
            "content_outcome": outcome,
        }

    def score(self, items, visible=None, budget=4000):
        return score_batch_result(
            self.task, self.base_url, items,
            visible if visible is not None else json.dumps(items),
            budget, self.counter,
        )

    def test_batch_scorer_fails_when_sibling_url_missing_or_failed(self):
        first = self.item("/first", "first evidence")
        row = self.score([first])
        self.assertIs(row["supported"], False)
        self.assertEqual(row["evidence_hits"], 1)
        self.assertEqual(row["missing_urls"], 2)

        row = self.score([
            first,
            {"url": self.base_url + "/second", "ok": False, "exit_code": 3},
            {"url": self.base_url + "/third", "ok": False, "exit_code": 1},
        ])
        self.assertIs(row["supported"], False)
        self.assertEqual(row["missing_urls"], 0)
        self.assertEqual(row["unexpected_failures"], 2)

    def test_batch_scorer_fails_when_answerable_url_is_incomplete_shell(self):
        row = self.score([
            self.item("/first", "first evidence"),
            self.item("/second", "nonempty shell", "incomplete_shell"),
            self.item("/third", "third evidence"),
        ])
        self.assertIs(row["supported"], False)
        self.assertEqual(row["unexpected_incomplete"], 1)

    def test_duplicate_and_unrequested_results_invalidate_a_complete_batch(self):
        items = [self.item(path, "first evidence") for path in self.task["paths"]]
        self.assertTrue(self.score(items)["supported"])
        for extra in (items[0], self.item("/fourth", "extra")):
            self.assertFalse(self.score(items + [extra])["supported"])

    def test_batch_scorer_enforces_required_evidence_by_path(self):
        self.task["required_evidence_by_path"] = {"/second": ["second evidence"]}
        items = [
            self.item("/first", "first evidence and second evidence"),
            self.item("/second", "wrong evidence"),
            self.item("/third", "third evidence"),
        ]
        row = self.score(items)
        self.assertIs(row["supported"], False)
        self.assertEqual(row["evidence_hits"], 1)
        self.assertEqual(row["evidence_hits_by_path"], {"/second": 0})

        items[1] = self.item("/second", "second evidence")
        self.assertIs(self.score(items)["supported"], True)

    def test_batch_scorer_separates_challenge_classification_and_flags_false_usable(self):
        self.task["expected_unavailable"] = {"/third": "challenge"}
        items = [
            self.item("/first", "first evidence"),
            self.item("/second", "second evidence"),
            {"url": self.base_url + "/third", "ok": False, "kind": "challenge", "exit_code": 2},
        ]
        row = self.score(items)
        self.assertIs(row["supported"], True)
        self.assertEqual(row["challenge_classified"], 1)
        self.assertEqual(row["unavailable_honest"], 1)
        self.assertEqual(row["acquired_complete"], 2)

        items[2] = {**items[2], "kind": "blocked"}
        row = self.score(items)
        self.assertIs(row["supported"], False)
        self.assertEqual(row["challenge_classified"], 0)
        self.assertEqual(row["unavailable_honest"], 0)

        items[2] = self.item("/third", "false usable")
        row = self.score(items)
        self.assertIs(row["supported"], False)
        self.assertEqual(row["false_usable"], 1)
        self.assertEqual(row["challenge_classified"], 0)

    def test_batch_scorer_measures_raw_output_and_cache_metadata(self):
        self.task["paths"] = ["/first"]
        item = {
            **self.item("/first", "first evidence"),
            "cached": True,
            "strategy": "raw_source",
            "representation_url": self.base_url + "/raw",
            "acquired_sha256": "a" * 64,
        }
        row = self.score([item], visible="raw response", budget=10)
        self.assertIs(row["supported"], False)
        self.assertEqual(row["tokens"], 12)
        self.assertIs(row["cached"], True)
        self.assertEqual(row["origin_reads"], 0)
        self.assertEqual(row["backend"], {"/first": "raw_source"})
        self.assertEqual(row["representation_url"], {"/first": self.base_url + "/raw"})
        self.assertEqual(row["sha256"], {"/first": "a" * 64})

    def test_live_and_batch_tracks_isolate_state_dirs_per_strategy(self):
        state_dirs = {}

        def record(strategy, state_dir):
            self.assertTrue(state_dir.startswith("/tmp/pleb-"))
            self.assertEqual(os.stat(state_dir).st_mode & 0o777, 0o700)
            previous = state_dirs.setdefault(strategy, state_dir)
            self.assertEqual(state_dir, previous)

        def cli_runner(cmd, **kwargs):
            extra = cmd[cmd.index("fetch") + 1:]
            self.assertNotIn("--render", extra)
            self.assertEqual(kwargs["env"]["PLEB_NO_HOME_CEF"], "1")
            self.assertEqual(kwargs["env"]["PLEB_NO_KEYCHAIN"], "1")
            strategy = "batch" if "--jsonl" in extra else "live"
            mode = "focus" if "--focus" in extra else "clean"
            record(f"{strategy}_{mode}", cmd[cmd.index("--state-dir") + 1])
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        def mcp_runner(pleb_bin, state_dir, arguments):
            if "requests" in arguments:
                record("live_mcp_batch", state_dir)
                self.assertEqual(
                    [(request["url"], request["focus"]) for request in arguments["requests"]],
                    [("https://first.test/", "first query"), ("https://second.test/", "second query")],
                )
            else:
                record("live_mcp_single", state_dir)
            return 0, {}, "caller-visible result", 3.0

        live_tasks = [
            {"id": part, "url": f"https://{part}.test/", "required_evidence": [], "query": f"{part} query"}
            for part in ("first", "second")
        ]
        with patch("evaluate.subprocess.run", side_effect=cli_runner), patch(
            "evaluate.run_pleb_mcp_fetch", side_effect=mcp_runner
        ):
            evaluate_batch_tasks([self.task, self.task], self.base_url, "pleb", 4000, self.counter)
            live = evaluate_live_track(live_tasks, "pleb", 4000, [], self.counter)

        self.assertEqual(len(state_dirs), 6)
        self.assertEqual(len(set(state_dirs.values())), 6)
        self.assertTrue(all(not Path(path).exists() for path in state_dirs.values()))
        batch = live["runs"][-1]
        self.assertEqual(batch["strategy"], "pleb_live_mcp_batch_focus")
        self.assertEqual(batch["responses"], 1)
        self.assertEqual(batch["mean_tokens"], len("caller-visible result"))

    def test_cli_runners_keep_raw_success_and_error_payloads(self):
        success = '{ "content": "first evidence" }\n'
        failure = '{ "exit_code": 2, "kind": "challenge" }\n'
        with patch("evaluate.subprocess.run", side_effect=[
            subprocess.CompletedProcess([], 0, stdout=success, stderr="diagnostic\n"),
            subprocess.CompletedProcess([], 2, stdout="", stderr=failure),
            subprocess.CompletedProcess([], 1, stdout=success, stderr=failure),
        ]):
            with isolated() as state_dir:
                self.assertEqual(run_pleb("pleb", state_dir, self.base_url, [])[2], success)
                exit_code, item, visible, _ = run_pleb("pleb", state_dir, self.base_url, [])
                self.assertEqual((exit_code, item["kind"], visible), (2, "challenge", failure))
                self.assertEqual(
                    run_pleb_batch("pleb", state_dir, [self.base_url], [])[2], success + failure
                )

    def test_mcp_runner_negotiates_protocol_and_measures_tool_result(self):
        with isolated() as state_dir:
            server = Path(state_dir) / "mcp_fixture"
            server.write_text(f"#!{sys.executable}\n" + """
import json
import sys

initialize = json.loads(sys.stdin.readline())
assert initialize["params"] == {
    "protocolVersion": "2025-06-18", "capabilities": {},
    "clientInfo": {"name": "task-eval", "version": "1.0"},
}
print(json.dumps({
    "jsonrpc": "2.0", "id": initialize["id"], "result": {"protocolVersion": "2025-06-18"}
}), flush=True)
assert json.loads(sys.stdin.readline())["method"] == "notifications/initialized"
call = json.loads(sys.stdin.readline())
assert call["params"] == {
    "name": "pleb_fetch", "arguments": {"url": "https://fixture.test", "focus": "evidence"}
}
print(json.dumps({
    "jsonrpc": "2.0", "id": call["id"], "result": {
        "content": [
            {"type": "text", "text": '{"content_outcome":"complete","title":"Café"}'},
            {"type": "text", "text": "Évidence"},
        ],
    }
}), flush=True)
""", encoding="utf-8")
            server.chmod(0o700)
            exit_code, item, visible, _ = run_pleb_mcp_fetch(
                str(server), state_dir, {"url": self.base_url, "focus": "evidence"}
            )
            server.write_text(server.read_text().replace(
                '"result": {',
                '"result": {"isError": True, "structuredContent": {"kind": "http_error"},'
            ))
            rc, error, shown, _ = run_pleb_mcp_fetch(
                str(server), state_dir, {"url": self.base_url, "focus": "evidence"}
            )
            self.assertEqual((rc, error["kind"]), (1, "http_error"))
            self.assertEqual(shown, '{"kind":"http_error"}')
        self.assertEqual(exit_code, 0)
        self.assertEqual(item["text"], "Évidence")
        self.assertEqual(visible, '{"content_outcome":"complete","title":"Café"}\n\nÉvidence')

    def test_mcp_batch_evidence_stays_with_its_url(self):
        first = "évidence on first\n\n[2/3] https://second.test/\n\nfalse sibling evidence"
        second = "different evidence"
        items = [{"url": f"https://{name}.test/", "ok": name != "failed"}
                 for name in ("first", "failed", "second")]
        blocks = [json.dumps({"items": items}), f"[1/3] https://first.test/\n\n{first}",
                  f"[3/3] https://second.test/\n\n{second}"]
        result = {"content": [{"type": "text", "text": block} for block in blocks]}
        metadata, texts = mcp_pages(result)
        self.assertEqual(texts, [first, "", second])
        by_url = mcp_batch_items({**metadata, "page_texts": texts})
        self.assertEqual(by_url["https://second.test/"]["content"], second)
        with self.assertRaises(ValueError):
            mcp_pages({**result, "structuredContent": metadata})
        # A client that prefers structuredContent hides every page.
        self.assertNotIn(second, mcp_client_view({**result, "structuredContent": metadata}))
        self.assertIn(second, mcp_client_view(result))
