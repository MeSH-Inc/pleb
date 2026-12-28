"""Follow the shipped reading instructions against the binary under test.

Keep the single-read baselines and their scoring rules independent of these
additional calls. Selectors come from the first response. All provider calls use loopback.
"""
from dataclasses import replace
import json
from pathlib import Path
import unittest
from urllib.parse import quote

from bench import eval_contract as ec, mcp_guidance, search_allocation
from bench.eval_e1 import e1a_reader, e1c_discovery_and_conflicts as discovery
from bench.eval_e1._common import LocalFixtureServer, resolve_pleb_bin, run_pleb
from bench.structural import relationship_study as tables


class ReadRecovery(unittest.TestCase):
    def setUp(self):
        self.binary = Path(resolve_pleb_bin())
        self.state = self.enterContext(ec.isolated_state_dir())

    def cli(self, *args, source=None, provider=None, exit_code=0):
        env = {"PLEB_NO_DAEMON": "1"}
        if provider:
            env["SEARXNG_URL"] = provider
        code, out, err, _ = run_pleb(str(self.binary), str(self.state), ["--json", *args],
                                    env_extra=env, stdin_text=source)
        self.assertEqual(code, exit_code, err)
        if code:
            self.assertFalse(out)
        return json.loads(err if code else out)

    @staticmethod
    def fetch(url, **options):
        return "tools/call", {"name": "pleb_fetch", "arguments": {"url": url, **options}}

    def read(self, requests):
        replies, _ = mcp_guidance.exchange(self.binary, self.state, requests)
        pages = []
        for key in requests:
            result = replies[key]["result"]
            self.assertFalse(result["isError"])
            meta, body = result["content"]
            pages.append((json.loads(meta["text"]), body["text"]))
        return pages

    def test_core_read_cues_and_pinned_table_followup(self):
        key = mcp_guidance.MAX_ID
        listing, metrics = mcp_guidance.exchange(self.binary, self.state, {key: ("tools/list", {})})
        self.assertLess(metrics["stdout_bytes"], mcp_guidance.LIMIT)
        description = mcp_guidance.tools_by_name(listing[key])["pleb_search"]["description"]
        for word in ("publisher", "edition", "truncation"):
            self.assertIn(word, description)
        with LocalFixtureServer() as server:
            cases = tables.panel()
            urls = {c.case_id: server.base_url + "/" + c.case_id for c in cases}
            for c in cases:
                server.set("/" + c.case_id, c.source)
            first = self.read({key: self.fetch(url) for key, url in urls.items()})
            second = self.read({
                c.case_id: self.fetch(urls[c.case_id], structure="1:3",
                                      expected_sha256=meta["acquired_sha256"])
                for c, (meta, _) in zip(cases, first)
            })
            for c, (meta, content), (follow, _) in zip(cases, first, second):
                with self.subTest(case=c.case_id):
                    self.assertEqual(meta["url"], urls[c.case_id])
                    self.assertEqual("--structure tables" in (meta.get("warning") or ""),
                                     c.origin == "inherited" or c.intervention == "headers")
                    self.assertNotIn("--structure tables", content)
                    self.assertEqual(tables.read_structure(follow["structure"], c.source,
                                                           content, c.labels), (c.answer, c.origin))

    def test_table_advice_tracks_the_source_not_the_gaps(self):
        for c in tables.panel():
            with self.subTest(case=c.case_id):
                cmd = ("extract", "-", "--content-type", "text/html")
                page = self.cli(*cmd, source=c.source)
                risky = c.origin == "inherited" or c.intervention == "headers"
                self.assertEqual("--structure tables" in (page.get("warning") or ""), risky)
                row = self.cli(*cmd, "--structure", "1:3", "--expect-sha256",
                               page["acquired_sha256"], source=c.source)
                self.assertEqual(tables.read_structure(row["structure"], c.source,
                                                       page["content"], c.labels),
                                 (c.answer, c.origin))
                self.assertFalse(row.get("warning"))
        for page in tables.build_panel(split="dev"):
            result = self.cli("extract", "-", "--content-type", "text/html",
                              "--url", page.url, source=page.html)
            self.assertEqual("--structure tables" in (result.get("warning") or ""),
                             page.has_spans, page.case_id)

    def test_heading_only_reopens_the_returned_ordinal_and_pin(self):
        task = next(t for t in e1a_reader.build_pilot_panel() if t.task_id == "de_warranty_terms")
        edited = e1a_reader.generate_counterfactual_case(task)
        cmd = ("extract", "-", "--content-type", "text/html", "--url", task.url)
        for version, other in [(task, edited), (edited, task)]:
            first = self.cli(*cmd, "--focus", task.focus_query, source=version.source_html)
            self.assertEqual(first["focus_outcome"], "ranked")
            self.assertNotIn("Monate", first["content"])
            retry = (*cmd, "--section", first["focus_section"], "--expect-sha256",
                     first["acquired_sha256"], "--max-bytes", "256")
            second = self.cli(*retry, source=version.source_html)
            self.assertFalse(second["truncated"])
            self.assertEqual(first["acquired_sha256"], second["acquired_sha256"])
            self.assertIn(version.required_claims[0].quote_hint, second["content"])
            self.assertNotIn(other.required_claims[0].quote_hint, second["content"])
            mismatch = self.cli(*retry, source=other.source_html, exit_code=8)
            self.assertEqual(mismatch["kind"], "digest_mismatch")

    def test_only_child_can_be_unrelated(self):
        with LocalFixtureServer() as server:
            server.set("/warranty", "<main><h1>Product warranty</h1><h2>Shipping</h2>"
                                    "<p>Delivery takes three days.</p></main>")
            url = server.base_url + "/warranty"
            (meta, body), = self.read({"hit": self.fetch(url, focus="warranty duration exclusions")})
            self.assertEqual(meta["focus_outcome"], "ranked")
            self.assertNotIn("three days", body)
            self.assertIn("Heading only", meta["warning"])
            (retry, passage), = self.read({"retry": self.fetch(
                url, sections=[meta["focus_section"]], expected_sha256=meta["acquired_sha256"])})
            self.assertFalse(retry["truncated"])
            self.assertIn("Delivery takes three days.", passage)
            self.assertNotIn("warranty", passage.lower())

    def test_publisher_scope_disambiguates_identical_passages_in_both_orders(self):
        case = next(c for c in discovery.DISCOVERY_CASES if c.case_id == "key_rotation")
        with LocalFixtureServer() as server:
            for reverse in (False, True):
                for scoped in (False, True):
                    # The fixture prepends its mirror only in the scoped variant.
                    target = discovery.install_discovery_routes(
                        server, replace(case, scoped=scoped), reverse != scoped)
                    flags = ["--site", server.base_url + "/manual"] if scoped else []
                    hits = self.cli("search", "--provider", "searxng", "--no-cache",
                                    "-n", "1" if scoped else "2", *flags, case.question,
                                    provider=server.base_url)
                    urls = [hit["url"] for hit in hits["results"]]
                    pair = [target, server.base_url + "/mirror-copy/unofficial"]
                    self.assertEqual(urls, [target] if scoped else pair[::(-1 if reverse else 1)])
                    if scoped:
                        self.assertEqual(hits["site_dropped_results"], 1)
                    pages = [self.cli("fetch", u, "--no-cache") for u in urls]
                    self.assertTrue(all(case.passage in p["content"] for p in pages))
                    self.assertEqual(len({p["acquired_sha256"] for p in pages}), len(urls))
                    self.assertEqual(sum(discovery._page_supports_discovery(p, case, server)
                                         for p in pages), 1)

    def test_clipped_current_edition_is_reopened_before_using_its_exception(self):
        with LocalFixtureServer() as server:
            for case in search_allocation.panel():
                if case.scenario not in {"late", "ambiguous", "overlong"}:
                    continue
                server.set("/a", case.current)
                server.set("/b", case.archive)
                order = ["/b", "/a"] if case.reverse else ["/a", "/b"]
                route = "/search?format=json&q=" + quote(case.query, safe="") + "&pageno=1"
                server.set(route, json.dumps({"results": [
                    {"url": server.base_url + path, "title": "Manual", "content": "Record"}
                    for path in order]}), content_type="application/json")
                server.clear_requests()
                hits = self.cli("search", "--provider", "searxng", "-n", "2", "--no-cache",
                                case.query, provider=server.base_url)["results"]
                self.assertEqual([h["url"] for h in hits], [server.base_url + p for p in order])

                initial = self.read({str(i): self.fetch(h["url"], sections=["#2"], max_bytes=560)
                                     for i, h in enumerate(hits)})
                # Require the requested printed edition. A competing complete
                # section is ineligible even if it came first and looks relevant.
                eligible = [(m, b) for m, b in initial if b.startswith("## " + case.query + "\n")]
                if case.scenario == "ambiguous":
                    self.assertFalse(eligible)
                    self.assertTrue(any("Exception:" in b for _, b in initial))
                    continue
                (current, excerpt), = eligible
                self.assertTrue(current["truncated"] and current["sections"][0]["truncated"])
                self.assertNotIn("Exception:", excerpt)
                if case.scenario == "late":
                    self.assertTrue(any(not m["truncated"] and "Exception:" in b for m, b in initial))
                self.assertEqual(current["url"], server.base_url + "/a")
                (meta, text), = self.read({"retry": self.fetch(
                    current["url"], max_bytes=1024, sections=[current["sections"][0]["selector"]],
                    expected_sha256=current["acquired_sha256"])})
                self.assertEqual(meta["acquired_sha256"], ec.sha256_bytes(case.current.encode()))
                self.assertEqual(meta.get("final_url", meta["url"]), current["url"])
                self.assertIn(case.answer, text)
                if case.scenario == "overlong":
                    self.assertTrue(meta["truncated"] and meta["sections"][0]["truncated"])
                    self.assertNotIn(case.exception, text)
                else:
                    self.assertFalse(meta["truncated"] or meta["sections"][0]["truncated"])
                    self.assertIn(case.exception, text)
                self.assertEqual(sum(r["path"].startswith("/search?") for r in
                                     server.snapshot_requests()), 1)
