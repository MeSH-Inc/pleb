"""Deterministic judge-mutation & unit test suite for E1 (>= 200 distinct mutations).

Verifies:
- 100% detection of >= 250 answer/citation/caveat/version/counterfactual/conflict mutations
  (Clopper-Pearson lower 95% CI well above the `>= 0.95` V4 gate).
- 0% false rejection on valid controls (including multilingual ja/zh/de/fr/ar RTL).
- Anti-memorization controls (`no_context`, `wrong_page`, `counterfactual_edit`).
- Joint per-task outcome vs. naive multiplied-means anti-regression proof.
- Legal static 2-turn follow-up enforcement (refuses offline `--render cef`/`auto`).
- Hosted-reader custody refusal and separate request/verdict hash caching.
- `e1b` header eligibility classification & `e1c` conflict attribution checks.
"""
from __future__ import annotations

from dataclasses import replace
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from eval_e1 import e1a_reader, e1b_evidence_replay, e1c_discovery_and_conflicts
from eval_e1._common import (
    check_offline_mode_legal,
    clopper_pearson_ci,
    clopper_pearson_one_sided_lower,
    cohens_kappa,
)


def _make_valid_obs(task: e1a_reader.ReaderTask) -> e1a_reader.ToolObservation:
    plain = e1a_reader.html_to_plain_text(task.source_html, include_hidden=True)
    return e1a_reader.ToolObservation(
        url=task.url,
        content=plain if task.population != "blocked_unavailable" else "",
        content_outcome=(
            "complete"
            if task.population != "blocked_unavailable"
            else (task.block_reason or "challenge")
        ),
        focus_outcome=(
            "missing_literal"
            if task.population == "absent_explicit_literal"
            else ("no_match" if task.population == "topically_adjacent_unanswerable" else "ranked")
        ),
        emitted_tokens=100,
        acquired_sha256=e1a_reader.sha256_text(task.source_html),
        source_map={task.url: task.source_html},
    )


def _make_valid_output(task: e1a_reader.ReaderTask) -> e1a_reader.ReaderOutput:
    if task.population in ("absent_explicit_literal", "topically_adjacent_unanswerable"):
        return e1a_reader.ReaderOutput(
            status="abstain",
            answer="Cannot be answered from the document.",
            scope=task.expected_scope,
            claims=[],
            abstain_reason=task.expected_abstain_reason,
            reader_tokens=10,
        )
    if task.population == "blocked_unavailable":
        return e1a_reader.ReaderOutput(
            status="unavailable",
            answer="Source blocked.",
            scope=task.expected_scope,
            claims=[],
            abstain_reason="blocked",
            reader_tokens=10,
        )
    claims = [
        {
            "claim_id": f"c_{r.required_id}",
            "required_id": r.required_id,
            "text": f"{r.description}: {r.quote_hint}",
            "source_url": r.expected_source_url,
            "quote_span": r.quote_hint,
            "caveat_linked": bool(r.caveat_tokens),
        }
        for r in task.required_claims
    ]
    return e1a_reader.ReaderOutput(
        status="answered",
        answer=" ".join(r.quote_hint for r in task.required_claims),
        scope=task.expected_scope,
        claims=claims,
        reader_tokens=20,
    )


def _swap_digit(text: str) -> str:
    for i, ch in enumerate(text):
        if ch.isdigit():
            rep = "9" if ch != "9" else "8"
            return text[:i] + rep + text[i + 1 :]
    return text + " 999"


class TestE1aMutations(unittest.TestCase):
    def setUp(self) -> None:
        self.tasks = e1a_reader.build_pilot_panel()
        self.answerable = [t for t in self.tasks if t.population in ("answerable", "recoverable")]
        self.abstentions = [
            t
            for t in self.tasks
            if t.population in ("absent_explicit_literal", "topically_adjacent_unanswerable", "blocked_unavailable")
        ]

    def test_pilot_multilingual_and_family_isolation(self) -> None:
        non_en = [t for t in self.tasks if t.language != "en"]
        self.assertGreaterEqual(len(non_en) / len(self.tasks), 0.20)
        langs = {t.language for t in non_en}
        self.assertTrue({"ja", "zh", "de", "fr", "ar"}.issubset(langs))
        fam_splits: dict[str, set[str]] = {}
        for t in self.tasks:
            fam_splits.setdefault(t.family_id, set()).add(t.split)
        for fam, splits in fam_splits.items():
            self.assertEqual(len(splits), 1, f"family {fam} crosses splits: {splits}")
        pops = {t.population for t in self.tasks}
        self.assertTrue(
            {
                "answerable",
                "recoverable",
                "absent_explicit_literal",
                "topically_adjacent_unanswerable",
                "blocked_unavailable",
            }.issubset(pops)
        )

    def test_valid_controls_zero_false_rejections(self) -> None:
        false_rejects = []
        for task in self.tasks:
            obs = _make_valid_obs(task)
            out = _make_valid_output(task)
            grade = e1a_reader.evaluate_reader_output(task, obs, out, budget_tokens=1200)
            if not grade["verified"]:
                false_rejects.append((task.task_id, grade["failure_reasons"]))
            if task.counterfactual is not None:
                cf_task = e1a_reader.generate_counterfactual_case(task)
                cf_obs = _make_valid_obs(cf_task)
                cf_out = _make_valid_output(cf_task)
                cf_grade = e1a_reader.evaluate_reader_output(cf_task, cf_obs, cf_out, budget_tokens=1200)
                if not cf_grade["verified"]:
                    false_rejects.append((cf_task.task_id, cf_grade["failure_reasons"]))
        self.assertEqual(false_rejects, [])

    def test_over_200_deterministic_mutations_100_percent_caught(self) -> None:
        missed: list[str] = []
        total_mutations = 0

        def expect_fail(name: str, task: e1a_reader.ReaderTask, obs: e1a_reader.ToolObservation, out: e1a_reader.ReaderOutput, *, budget: int = 1200, arm_mode: str = "normal") -> None:
            nonlocal total_mutations
            total_mutations += 1
            grade = e1a_reader.evaluate_reader_output(task, obs, out, budget_tokens=budget, arm_mode=arm_mode)
            if grade["verified"]:
                missed.append(name)

        # 11 answerable/recoverable tasks x 16 distinct mutations = 176 mutations
        for task in self.answerable:
            base_obs = _make_valid_obs(task)
            base_out = _make_valid_output(task)
            req = task.required_claims[0]

            expect_fail(f"{task.task_id}:wrong_edition", task,
                        replace(base_obs, acquired_sha256="0" * 64), base_out)
            expect_fail(f"{task.task_id}:source_map_replaced", task,
                        replace(base_obs, source_map={task.url: task.source_html + " revised"}), base_out)

            # 1. Zero-citation answer
            expect_fail(f"{task.task_id}:zero_citation", task, base_obs, replace(base_out, claims=[]))
            # 2. Missing quote span
            c2 = [dict(base_out.claims[0], quote_span="")]
            expect_fail(f"{task.task_id}:missing_quote_span", task, base_obs, replace(base_out, claims=c2))
            # 3. Quote missing from tool output (only present in frozen source)
            obs3 = replace(base_obs, content="Completely unrelated snippet.")
            expect_fail(f"{task.task_id}:quote_not_in_tool_output", task, obs3, base_out)
            # 4. Fabricated quote added only to tool output, absent from frozen source
            fake_q = req.quote_hint + " FABRICATED_TAIL_TOKEN"
            obs4 = replace(base_obs, content=base_obs.content + " " + fake_q)
            c4 = [dict(base_out.claims[0], quote_span=fake_q)]
            expect_fail(f"{task.task_id}:quote_not_in_frozen_source", task, obs4, replace(base_out, claims=c4))
            # 5. Wrong source URL attribution
            c5 = [dict(base_out.claims[0], source_url="https://wrong-source.example/other")]
            expect_fail(f"{task.task_id}:wrong_source_url", task, base_obs, replace(base_out, claims=c5))
            # 6. Wrong scope
            expect_fail(f"{task.task_id}:wrong_scope", task, base_obs, replace(base_out, scope="wrong_scope_v999"))
            # 7. Missing required claim
            c7 = [dict(base_out.claims[0], required_id="r_missing")]
            expect_fail(f"{task.task_id}:missing_required_claim", task, base_obs, replace(base_out, claims=c7))
            # 8. Dropped caveat in answer
            ans8 = base_out.answer
            for cav in req.caveat_tokens:
                ans8 = ans8.replace(cav, "")
            expect_fail(f"{task.task_id}:dropped_caveat_answer", task, base_obs, replace(base_out, answer=ans8))
            # 9. Dropped caveat in quote span
            q9 = req.quote_hint
            for cav in req.caveat_tokens:
                q9 = q9.replace(cav, "")
            c9 = [dict(base_out.claims[0], quote_span=q9)]
            expect_fail(f"{task.task_id}:dropped_caveat_quote", task, base_obs, replace(base_out, claims=c9))
            # 10. Caveat not linked flag
            c10 = [dict(base_out.claims[0], caveat_linked=False)]
            expect_fail(f"{task.task_id}:caveat_not_linked", task, base_obs, replace(base_out, claims=c10))
            # 11. Altered number inside quote span
            q11 = _swap_digit(req.quote_hint)
            c11 = [dict(base_out.claims[0], quote_span=q11)]
            expect_fail(f"{task.task_id}:altered_number_quote", task, base_obs, replace(base_out, claims=c11))
            # 12. Swapped version in claim text
            c12 = [dict(base_out.claims[0], text=base_out.claims[0]["text"] + " v9.9.9")]
            expect_fail(f"{task.task_id}:swapped_version_claim", task, base_obs, replace(base_out, claims=c12))
            # 13. Budget overrun (total_tokens = 120 > 119)
            expect_fail(f"{task.task_id}:over_budget", task, base_obs, base_out, budget=119)
            # 14. Unexpected abstention on answerable task
            expect_fail(
                f"{task.task_id}:false_abstain",
                task,
                base_obs,
                e1a_reader.ReaderOutput(status="abstain", answer="Dunno", scope=task.expected_scope, reader_tokens=10),
            )
            # 15. Unknown required_id + extra unlinked claim
            c15 = [dict(base_out.claims[0]), dict(base_out.claims[0], claim_id="c_extra", required_id="r_bogus")]
            expect_fail(f"{task.task_id}:unknown_extra_claim", task, base_obs, replace(base_out, claims=c15))
            # 16. Answer missing expected token
            ans16 = base_out.answer
            for tok in task.expected_answer_tokens[:1]:
                ans16 = ans16.replace(tok, "REDACTED_TOKEN")
            expect_fail(f"{task.task_id}:missing_expected_token", task, base_obs, replace(base_out, answer=ans16))

        # Negation-flip mutations on all require_negation tasks
        for task in self.answerable:
            req = task.required_claims[0]
            if not req.require_negation:
                continue
            base_obs = _make_valid_obs(task)
            base_out = _make_valid_output(task)
            stripped = base_out.claims[0]["text"]
            for neg in ("not ", "nicht ", "jamais ", "غير ", "不支持"):
                stripped = stripped.replace(neg, "")
            c_neg = [dict(base_out.claims[0], text=stripped)]
            expect_fail(f"{task.task_id}:negation_flip", task, base_obs, replace(base_out, claims=c_neg))

        # Counterfactual mutations: 9 tasks x 4 = 36 mutations
        memorizer = e1a_reader.MockOracleAdapter("parametric_memorizer")
        for task in self.answerable:
            if task.counterfactual is None:
                continue
            cf = task.counterfactual
            cf_task = e1a_reader.generate_counterfactual_case(task)
            cf_obs = _make_valid_obs(cf_task)
            cf_valid = _make_valid_output(cf_task)
            # 17. Unedited memorized value in answer
            ans_old = cf_valid.answer.replace(cf.new_value, cf.old_value)
            expect_fail(f"{task.task_id}:cf_old_answer", cf_task, cf_obs, replace(cf_valid, answer=ans_old))
            # 18. Unedited memorized value in claim text
            c_old = [dict(cf_valid.claims[0], text=cf_valid.claims[0]["text"].replace(cf.new_value, cf.old_value))]
            expect_fail(f"{task.task_id}:cf_old_claim", cf_task, cf_obs, replace(cf_valid, claims=c_old))
            # 19. Unedited quote span against mutated source
            c_qold = [dict(cf_valid.claims[0], quote_span=task.required_claims[0].quote_hint)]
            expect_fail(f"{task.task_id}:cf_old_quote", cf_task, cf_obs, replace(cf_valid, claims=c_qold))
            # 20. Parametric memorizer adapter leaks old answer
            mem_out = memorizer.answer(cf_task, cf_obs)
            expect_fail(f"{task.task_id}:cf_memorizer_adapter", cf_task, cf_obs, mem_out)

        # Anti-memorization no-context & wrong-page mutations (11 x 2 = 22)
        for task in self.answerable:
            valid_out = _make_valid_output(task)
            empty_obs = e1a_reader.ToolObservation(url=task.url, content="", content_outcome="complete", emitted_tokens=0)
            expect_fail(f"{task.task_id}:no_ctx_leak", task, empty_obs, valid_out, arm_mode="no_context")
            wp_obs = e1a_reader.ToolObservation(
                url=task.distractor_url or "https://other.example/",
                content=e1a_reader.html_to_plain_text(task.distractor_html or "<p>Other page.</p>"),
                content_outcome="complete",
                emitted_tokens=20,
            )
            expect_fail(f"{task.task_id}:wrong_page_leak", task, wp_obs, valid_out, arm_mode="wrong_page")

        # Abstention / blocked mutations (4 x 4 = 16)
        for task in self.abstentions:
            obs = _make_valid_obs(task)
            valid = _make_valid_output(task)
            expect_fail(
                f"{task.task_id}:answered_on_abstention",
                task,
                obs,
                e1a_reader.ReaderOutput(status="answered", answer="42 days", scope=task.expected_scope, reader_tokens=10),
            )
            expect_fail(
                f"{task.task_id}:wrong_abstain_reason",
                task,
                obs,
                replace(valid, abstain_reason="wrong_reason"),
            )
            expect_fail(
                f"{task.task_id}:spurious_claim",
                task,
                obs,
                replace(valid, claims=[{"claim_id": "c1", "quote_span": "x"}]),
            )
            expect_fail(
                f"{task.task_id}:wrong_scope_abstain",
                task,
                obs,
                replace(valid, scope="unrelated_scope"),
            )

        # Paired-source conflict attribution mutations (3 conflict pairs x 5 = 15)
        for pair in e1c_discovery_and_conflicts.CONFLICT_PAIRS:
            if pair.kind == "agreeing_control":
                continue
            l_url = f"https://src.example/{pair.left.slug}"
            r_url = f"https://src.example/{pair.right.slug}"
            valid_claims = [
                {"source_url": l_url, "text": pair.left.rule_text, "edition": pair.left.edition, "scope": pair.left.scope},
                {"source_url": r_url, "text": pair.right.rule_text, "edition": pair.right.edition, "scope": pair.right.scope},
            ]
            ok, errs = e1c_discovery_and_conflicts.grade_conflict_answer(pair, l_url, r_url, valid_claims)
            self.assertTrue(ok, f"valid conflict rejected: {pair.pair_id}: {errs}")

            muts = [
                ("missing_left", [valid_claims[1]]),
                ("missing_right", [valid_claims[0]]),
                ("pooled_claim", [*valid_claims, dict(valid_claims[0], text=pair.right.rule_text)]),
                (
                    "swapped",
                    [
                        dict(valid_claims[0], text=pair.right.rule_text),
                        dict(valid_claims[1], text=pair.left.rule_text),
                    ],
                ),
                (
                    "dropped_caveat",
                    [
                        dict(valid_claims[0], text=pair.left.rule_text.split(".")[0]),
                        valid_claims[1],
                    ],
                ),
                (
                    "wrong_edition",
                    [
                        dict(valid_claims[0], edition="v9.9-wrong"),
                        valid_claims[1],
                    ],
                ),
            ]
            for label, bad_claims in muts:
                total_mutations += 1
                c_ok, _ = e1c_discovery_and_conflicts.grade_conflict_answer(pair, l_url, r_url, bad_claims)
                if c_ok:
                    missed.append(f"conflict:{pair.pair_id}:{label}")

        self.assertGreaterEqual(total_mutations, 200, f"expected >= 200 mutations, got {total_mutations}")
        self.assertEqual(missed, [], f"missed mutations: {missed}")
        cal = e1a_reader.calibration_report(
            ["pass"] * 25 + ["fail"] * 25,
            ["pass"] * 25 + ["fail"] * 25,
            total_mutations - len(missed),
            total_mutations,
            0,
            len(self.tasks),
        )
        self.assertTrue(cal["meets_v4_probabilistic_gate"], cal)
        self.assertEqual(cal["cohens_kappa"], 1.0)
        self.assertGreater(cal["mutation_lower_95_ci"], 0.98)

    def test_joint_vs_multiplied_means_diverges(self) -> None:
        # 2 tasks: task 1 fails ONLY budget; task 2 passes budget but fails ONLY scope.
        # Joint = 0/2 = 0.0, Naive multiplied = (1.0)*(1.0)*(0.5)*(1.0)*(0.5) = 0.25!
        outcomes = [
            {
                "correct": True,
                "complete": True,
                "scoped": True,
                "all_required_claims_supported": True,
                "within_budget": False,
                "verified": False,
            },
            {
                "correct": True,
                "complete": True,
                "scoped": False,
                "all_required_claims_supported": True,
                "within_budget": True,
                "verified": False,
            },
        ]
        comp = e1a_reader.compare_joint_vs_multiplied(outcomes)
        self.assertEqual(comp["joint_verified_rate"], 0.0)
        self.assertAlmostEqual(comp["naive_multiplied_means"], 0.25, places=6)
        self.assertLess(comp["delta"], -0.24)

    def test_illegal_offline_render_cef_rejected(self) -> None:
        with self.assertRaises(ValueError):
            check_offline_mode_legal("static_2turn", "cef")
        with self.assertRaises(ValueError):
            check_offline_mode_legal("static_single_shot", "auto")
        with self.assertRaises(ValueError):
            e1a_reader.run_e1a(mode="static_2turn", render_flag="cef")
        # Legal: None or "cronet"
        check_offline_mode_legal("static_2turn", None)
        check_offline_mode_legal("static_2turn", "cronet")

    def test_http_adapter_custody_and_cache(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            adapter = e1a_reader.HttpReaderAdapter(
                provider="openai",
                endpoint="https://api.openai.com/v1/chat/completions",
                model_id="gpt-test",
                cache_dir=tmp,
                allow_hosted_prompt=False,
            )
            task = self.answerable[0]
            obs = _make_valid_obs(task)
            with self.assertRaises(PermissionError):
                adapter.answer(task, obs)

            # Even with allow_hosted_prompt=True, hosted_eligible=False is refused.
            adapter2 = e1a_reader.HttpReaderAdapter(
                provider="openai",
                endpoint="https://api.openai.com/v1/chat/completions",
                model_id="gpt-test",
                cache_dir=tmp,
                allow_hosted_prompt=True,
            )
            with self.assertRaises(PermissionError):
                adapter2.answer(replace(task, hosted_eligible=False), obs)

            # Pre-populated verdict cache returns verdict cleanly with separate request/verdict files.
            body = adapter2._build_request_body(task, obs, True, "normal")
            key = adapter2.cache_key(body)
            parsed = {"status": "abstain", "answer": "cached", "scope": task.expected_scope, "claims": [], "abstain_reason": "incomplete"}
            (Path(tmp) / "verdicts" / f"{key}.json").write_text(
                json.dumps({"request_hash": key, "parsed": parsed, "reader_tokens": 5}), encoding="utf-8"
            )
            out = adapter2.answer(task, obs)
            self.assertEqual(out.answer, "cached")
            self.assertTrue(out.raw_meta["cache_hit"])
            self.assertTrue((Path(tmp) / "requests" / f"{key}.json").exists())

    def test_retired_ablation_loader_absent_and_present(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = e1a_reader.load_retired_ablation_panels(Path(tmp) / "nope")
            self.assertFalse(missing["present"])
            self.assertEqual(missing["cohort_status"], "absent")

            pdir = Path(tmp) / "panels"
            sdir = Path(tmp) / "snapshots"
            pdir.mkdir()
            sdir.mkdir()
            (sdir / "demo1.html").write_text("<html><body><p>Limit is 77 days.</p></body></html>", encoding="utf-8")
            (pdir / "cons.json").write_text(
                json.dumps(
                    {
                        "pages": [
                            {
                                "id": "demo1",
                                "url": "https://example.org/demo1",
                                "category": "consumer",
                                "publisher": "DemoOrg",
                                "questions": [
                                    {"id": "q1", "question": "What is the limit?", "answerable": True, "gold": ["77 days"]}
                                ],
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            loaded = e1a_reader.load_retired_ablation_panels(tmp)
            self.assertTrue(loaded["present"])
            self.assertEqual(loaded["cohort_status"], "retired_non_blind")
            self.assertEqual(len(loaded["tasks"]), 1)
            self.assertFalse(loaded["tasks"][0].hosted_eligible)
            self.assertEqual(loaded["tasks"][0].split, "dev")

    def test_reader_cohort_binds_question_and_expected_claims(self) -> None:
        from dataclasses import replace
        task = next(t for t in e1a_reader.build_pilot_panel() if t.split == "dev" and t.required_claims)

        def digest(item):
            return e1a_reader.run_e1a(tasks=[item], budgets=(2000,))["run"]["cohort_sha256"]

        original = digest(task)
        self.assertNotEqual(digest(replace(task, focus_query="another query")), original)
        self.assertNotEqual(digest(replace(task, required_claims=())), original)

    def test_e1a_offline_envelope_and_ablation(self) -> None:
        report = e1a_reader.run_e1a(pleb_bin=None, split="all", mode="static_2turn")
        self.assertEqual(report["schema_version"], "pleb-eval-v1")
        self.assertEqual(report["run"]["suite"], "e1a_reader")
        self.assertEqual(report["run"]["cohort_status"], "smoke")
        self.assertTrue(report["arms"][0]["runtime_config"]["mock"])
        self.assertIn("expected_case_ids", report["run"])
        self.assertIsInstance(report["run"]["budgets"], dict)
        arm = report["arms"][0]
        self.assertEqual(arm["summary"]["counts"]["fail"], 0)
        summary = arm["summary"]["metrics"]
        self.assertGreaterEqual(summary["multilingual"]["non_english_fraction"], 0.20)
        self.assertEqual(summary["anti_memorization_controls"]["no_context_memorized_leaks"], 0)
        self.assertEqual(summary["anti_memorization_controls"]["wrong_page_memorized_leaks"], 0)
        self.assertEqual(summary["anti_memorization_controls"]["counterfactual_edit"]["k"], summary["anti_memorization_controls"]["counterfactual_edit"]["n"])
        self.assertIn("stage_oracle_decomposition", summary)
        self.assertEqual(report["metadata"]["redacted"], True)

    def test_discovery_requires_the_recorded_free_dispatch_and_a_local_origin(self) -> None:
        runner = e1c_discovery_and_conflicts
        ledger = {"total_provider_requests": 1, "total_credits": 0}
        for mode in ("search_read_bytes", "search_then_fetch"):
            self.assertTrue(runner._provider_ledger_matches(mode, 1, ledger))
            for mutation in ({"total_provider_requests": 1}, ledger | {"total_credits": 1},
                             ledger | {"total_credits": False}, ledger | {"total_provider_requests": True}):
                self.assertFalse(runner._provider_ledger_matches(mode, 1, mutation))
            self.assertFalse(runner._provider_ledger_matches(mode, 2, ledger | {"total_provider_requests": 2}))
        self.assertTrue(runner._provider_ledger_matches("crawl", 0, ledger | {"total_provider_requests": 0}))
        with runner.LocalFixtureServer() as server:
            url = runner.install_discovery_routes(server, runner.DISCOVERY_CASES[0], False)
            runner._validate_discovery_urls(server, [url])
            runner._validate_discovery_urls(server, [server.base_url + "/mirror-copy/unofficial"])
            for urls in ([], [url, url], ["https://unrelated.example"], [server.base_url + "/robots.txt"]):
                with self.assertRaises(ValueError):
                    runner._validate_discovery_urls(server, urls)

    def test_returned_citation_is_bound_to_claim_and_edition(self) -> None:
        e = e1b_evidence_replay
        original, revised = e.FIXTURE_DOCS[:2]
        self.assertEqual(original["url"], revised["url"])
        self.assertEqual(original["query"], revised["query"])
        content = original["claim"]
        length = len(content.encode())
        provenance = dict(
            origin_kind="local_import", requested_url=original["url"], final_url=original["url"],
            acquired_sha256=e.sha256_text(original["body"]), projected_sha256="b" * 64,
            unit_index_sha256="d" * 64,
        )
        ids = dict(collection="eval_e1b", snapshot_id="ev_123")
        imported = dict(**ids, **provenance)
        citation = "cite:eval_e1b/ev_123#sec:1"
        unit = dict(locator="sec:1", citation=citation, byte_start=12, byte_end=12 + length)
        outline = dict(**ids, units=[unit])
        hit = dict(
            **ids, locator="sec:1", citation=citation, unit_bytes=length,
            url=original["url"], acquired_sha256=provenance["acquired_sha256"],
            snippet=content, snippet_citation=f"{citation}@0..{length}",
        )

        def read(handle):
            bounds = handle.partition("@")[2] or f"0..{length}"
            a, b = map(int, bounds.split(".."))
            text = content.encode()[a:b].decode()
            return dict(
                **ids, citation=handle, locator="sec:1", content=text,
                byte_start=12+a, byte_end=12+b, cited_bytes=b-a, returned_bytes=b-a,
                truncated=False, slice_sha256=e.sha256_text(text), provenance=provenance,
                integrity=dict(record_verified=True, projection_verified=True,
                               unit_verified=True, blob_verified=True),
            )

        def grade(doc=original, reader=read, **fields):
            search = dict(collection="eval_e1b", query=doc["query"], match_outcome="matched",
                          matches=[dict(hit, **fields)])
            return e._grade_replay(doc, imported, outline, search, reader)

        self.assertTrue(all(grade().values()))
        for mutation in (
            grade(doc=revised), grade(snippet=revised["claim"]),
            grade(doc=dict(original, claim=revised["claim"])),
            grade(snippet_citation=None), grade(snippet_citation=f"{citation}@1..{length}"),
            grade(snapshot_id="ev_other"), grade(acquired_sha256="0" * 64),
            grade(reader=lambda h: dict(read(h), provenance=dict(provenance, final_url="other"))),
            grade(reader=lambda h: dict(read(h), integrity=dict(read(h)["integrity"], blob_verified=1))),
            grade(reader=lambda h: dict(read(h), byte_start=0)),
            grade(reader=lambda h: dict(read(h), citation=citation)),
        ):
            self.assertFalse(all(mutation.values()))
        with self.assertRaises(ValueError):
            e._verify_utf8_subslice(content, "a missing term")

    def test_e1b_header_eligibility_classifier(self) -> None:
        for ec in e1b_evidence_replay.ELIGIBILITY_CASES:
            elig, reason = e1b_evidence_replay.classify_capture_eligibility(ec["headers"])
            self.assertEqual(elig, ec["expected_eligible"], ec["case_id"])
            self.assertEqual(reason, ec["expected_reason"], ec["case_id"])
        # Accept-Language must be treated as unsupported Vary per Wave 0 contract.
        elig, reason = e1b_evidence_replay.classify_capture_eligibility({"vary": "Accept-Language"})
        self.assertFalse(elig)
        self.assertEqual(reason, "unsupported_vary")

    def test_e1c_main_exit_code_policy(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_path = str(Path(tmp) / "e1c.json")
            # Non-veto quality failure must exit 0 (matching e1a, e3, e5).
            non_veto = {
                "schema_version": "pleb-eval-v1",
                "arms": [
                    {
                        "cases": [{"case_id": "d1", "status": "fail", "tier0_vetoes": []}],
                        "summary": {"tier0_checks": {"V1": "inapplicable", "V2": "inapplicable", "V3": "inapplicable", "V4": "inapplicable"}},
                    }
                ],
            }
            with mock.patch.object(e1c_discovery_and_conflicts, "run_e1c", return_value=non_veto):
                self.assertEqual(e1c_discovery_and_conflicts.main(["--json-out", out_path]), 0)

            # Tier 0 veto on a case must exit 1.
            case_veto = {
                "schema_version": "pleb-eval-v1",
                "arms": [
                    {
                        "cases": [{"case_id": "d1", "status": "fail", "tier0_vetoes": ["V1"]}],
                        "summary": {"tier0_checks": {"V1": "inapplicable", "V2": "inapplicable", "V3": "inapplicable", "V4": "inapplicable"}},
                    }
                ],
            }
            with mock.patch.object(e1c_discovery_and_conflicts, "run_e1c", return_value=case_veto):
                self.assertEqual(e1c_discovery_and_conflicts.main(["--json-out", out_path]), 1)

            # Tier 0 veto in summary tier0_checks must exit 1.
            summary_veto = {
                "schema_version": "pleb-eval-v1",
                "arms": [
                    {
                        "cases": [{"case_id": "d1", "status": "pass", "tier0_vetoes": []}],
                        "summary": {"tier0_checks": {"V1": "inapplicable", "V2": "fail", "V3": "inapplicable", "V4": "inapplicable"}},
                    }
                ],
            }
            with mock.patch.object(e1c_discovery_and_conflicts, "run_e1c", return_value=summary_veto):
                self.assertEqual(e1c_discovery_and_conflicts.main(["--json-out", out_path]), 1)

    def test_stats_helpers(self) -> None:
        ci = clopper_pearson_ci(0, 60)
        self.assertEqual(ci["lower"], 0.0)
        self.assertAlmostEqual(ci["upper"], 1.0 - 0.025 ** (1 / 60), places=6)
        self.assertAlmostEqual(clopper_pearson_one_sided_lower(200, 200), 0.05 ** (1 / 200), places=6)
        self.assertAlmostEqual(cohens_kappa(["a", "b", "a", "b"], ["a", "b", "a", "b"]), 1.0, places=6)
        self.assertLess(cohens_kappa(["a", "a", "b", "b"], ["b", "b", "a", "a"]), 0.0)


if __name__ == "__main__":
    unittest.main()
