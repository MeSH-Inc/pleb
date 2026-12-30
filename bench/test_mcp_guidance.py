"""Independent wire and lexical controls for the compact catalog study."""
from copy import deepcopy
import unittest

from bench import eval_contract as ec
from bench import mcp_guidance as study


def catalog():
    tools = []
    for name in ("pleb_fetch", "pleb_search", "pleb_status"):
        fields = {field: {"type": "string"} for n, field, _ in study.RUBRIC.values() if n == name}
        tools.append({"name": name, "inputSchema": {"properties": fields}})
    tools[0]["inputSchema"]["properties"]["sections"]["description"] = "Heading or #index"
    return {"jsonrpc": "2.0", "id": study.MAX_ID, "result": {"tools": tools}}


class GuidanceTests(unittest.TestCase):
    def test_projection_preserves_other_fields_and_reports_missing_guidance(self):
        original = catalog()
        before = deepcopy(original)
        baseline = study.proposal(original, study.BASELINE)
        candidate = study.proposal(original, study.CANDIDATE)
        self.assertEqual(before, original)
        self.assertEqual(study.proposal(candidate, study.BASELINE), baseline)
        self.assertEqual({k for k, v in study.cue_presence(baseline).items() if not v},
                         {"rank", "pin", "resume", "miss"})
        self.assertTrue(all(study.cue_presence(candidate).values()))
        self.assertEqual(study.measure_catalog(candidate) - study.measure_catalog(baseline), 24)
        fields = study.tools_by_name(candidate)["pleb_fetch"]["inputSchema"]["properties"]
        del fields["focus"]
        self.assertFalse(study.cue_presence(candidate)["rank"])
        fields["find"]["description"] = "zero matches"
        self.assertFalse(study.cue_presence(candidate)["miss"])
        tools = study.tools_by_name(candidate)
        tools["pleb_fetch"]["description"] = "Fetch Markdown. Use outline (+find) then sections."
        self.assertTrue(study.cue_presence(candidate)["headings"])
        tools["pleb_fetch"]["description"] = "Fetch Markdown. Use sections then outline."
        self.assertFalse(study.cue_presence(candidate)["headings"])

    def test_missing_or_duplicated_tool_is_invalid(self):
        response = catalog()
        response["result"]["tools"][2] = response["result"]["tools"][0]
        with self.assertRaises(ec.ContractError):
            study.cue_presence(response)

    def test_budget_includes_maximum_id_and_lf(self):
        obj = catalog() | {"padding": ""}
        obj["padding"] = "x" * (4095 - len(study.encode(obj)))
        self.assertEqual(study.measure_catalog(obj), 4095)
        self.assertTrue(study.encode(obj).endswith(b"\n"))
        with self.assertRaises(ec.ContractError):
            study.measure_catalog(obj | {"id": 1})
        obj["padding"] += "x"
        with self.assertRaises(ec.ContractError):
            study.measure_catalog(obj)

    def test_async_reordering_cannot_mask_missing_or_duplicate_replies(self):
        one = study.encode({"jsonrpc": "2.0", "id": 1, "result": {}})
        two = study.encode({"jsonrpc": "2.0", "id": 2, "result": {}})
        boolean = study.encode({"jsonrpc": "2.0", "id": True, "result": {}})
        self.assertEqual(list(study.decode(two + one, {1, 2})), [2, 1])
        for bad in (one + two[:-1], one, one + one, boolean + two):
            with self.assertRaises(ec.ContractError):
                study.decode(bad, {1, 2})

    def test_expected_render_strategy_tracks_cronet_feature(self):
        from unittest import mock
        from pathlib import Path

        self.assertEqual(study.expected_render_strategy(True), "cronet")
        self.assertEqual(study.expected_render_strategy(False), "http1")
        for payload, expected in (
            (b'{"cronet_enabled":true}', True),
            (b'{"cronet_enabled":false}', False),
        ):
            proc = mock.Mock(returncode=0, stdout=payload)
            with mock.patch.object(ec, "run_child", return_value=(proc, None)):
                self.assertIs(study.probe_cronet_enabled(Path("/bin/pleb"), Path("/tmp")), expected)
        for bad_proc in (
            mock.Mock(returncode=1, stdout=b'{"cronet_enabled":true}'),
            mock.Mock(returncode=0, stdout=b"{}"),
            mock.Mock(returncode=0, stdout=b'{"cronet_enabled":"true"}'),
        ):
            with mock.patch.object(ec, "run_child", return_value=(bad_proc, None)), \
                    self.assertRaises(ec.ContractError):
                study.probe_cronet_enabled(Path("/bin/pleb"), Path("/tmp"))
