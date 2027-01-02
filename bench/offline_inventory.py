"""Fixed, outcome-free inventory for the architecture qualification.

Only use input generators and declared protocols here. No runner, binary,
report or scorer outcome is an input to the population. A complete report
must also account for reference and smoke arms outside the active scorecard.
"""
from __future__ import annotations

from dataclasses import asdict
import json

from bench import corpus_controls as rust, eval_contract as ec, mcp_guidance as guidance
from bench import search_allocation as allocation
from bench.eval_e1 import e1a_reader as a, e1b_evidence_replay as b, e1c_discovery_and_conflicts as c
from bench.eval_e3 import run_e3 as e3
from bench.eval_e4 import run_e4 as e4
from bench.eval_e5 import e5a_representation_parity as rep, e5b_structured_boundaries as bd
from bench.eval_e5 import e5c_pdf_fidelity as pdf, run_e5 as e5
from bench.eval_e6 import egress_check, run_e6 as e6
from bench.eval_e7 import diff_stability as diff, twins_and_templates as twins
from bench.structural import frontier, relationship_study as rel, run_e2 as e2

FALLBACK = "fallback:ceil(utf8_bytes/4)"
BYTES = "none_bytes_only"
STATIC = {"no_daemon": True, "no_home_cef": True}
ORACLE = "html-identity-oracle"
OS_CASE = "default_cronet_os_egress"
PROXY = "http1_proxy_loopback_isolation"
UNSIGNED = "pleb_no_web_bot_auth_cold"

# The verifier independently enumerated the original population from input
# fixtures. Version 3 also measures V2 on the three unsupported MathML cases.
ORIGINAL_POPULATION = "6b6e517a971c24dfdd468a4e8cc4e2cebef0615f5538308f0bd41695052c6db0"
# v1.1.0 promotes nine corpus ratchet fixtures (224 -> 233: native Markdown table HTML,
# partial hydration + static inverses, and paywall teaser + inverse), allows
# `outline (+find) then sections` in the w7_mcp_guidance `headings` cue (P1-05), and
# updates tests/daemon_tests.rs for lifecycle-v2 markers and Set-Cookie custody (60f0f39).
# v1.1.1 promotes two additional corpus ratchet fixtures (227 -> 229 HTML, 234 -> 236
# total ratchet): chrome-only custom-element JS shell and declarative Shadow DOM slot
# projection + scoped <style> isolation. Only the corpus_evaluation cohort digest changed;
# the 17 studies, 27 arms, 450 observations, eligibility, and criteria remain unchanged.
# Two more ratchet fixtures (229 -> 231 HTML, 236 -> 238 total): a comma inside nested
# `@media` brackets, and the indentation of code in plain text. Again only the
# corpus_evaluation cohort digest changed.
# Three more ratchet fixtures (231 -> 234 HTML, 238 -> 241 total): text that only wide screens
# show, by stylesheet and by class name, and a visible region around a closed answer. Again
# only the corpus_evaluation cohort digest changed.
# Two more ratchet fixtures (234 -> 236 HTML, 241 -> 243 total): JSON number spellings, and
# documentation hints on a page that is parsed once. Again only the corpus_evaluation cohort
# digest changed.
# A daemon test in tests/daemon_tests.rs now shuts its stream down before it pauses the clock.
# No fixture changed, and again only the corpus_evaluation cohort digest did.
PLAN_SHA256 = "9aea0bbf84f8bbf8eb240e451ad4e153791c63970c396a609ee49fde2480120f"
MATH_CONTROLS = {"unsupported", "overdeep", "ragged"}


def digest(rows, *, sorted_keys=True):
    return ec.sha256_bytes(json.dumps(rows, sort_keys=sorted_keys).encode())


def row(name, codes=(), *, family=None, stratum=None, exclude=False):
    return name, {"eligible": sorted(codes), "family": family, "stratum": stratum,
                  "inapplicable": exclude}


def arm(config, rows):
    rows = list(rows)
    if len(dict(rows)) != len(rows):
        raise ec.ContractError("duplicate planned case ID")
    return {"runtime_config": config, "cases": dict(rows)}


def study(cohort, sha, scorer, arms, budgets=None, *, split="synthetic", tokenizer="none", smoke=False):
    return {"run": {"cohort_id": cohort, "cohort_sha256": sha, "scorer_version": scorer,
                    "budgets": budgets or {}, "split": split, "tokenizer": tokenizer,
                    "cohort_status": "smoke" if smoke else "active"}, "arms": arms}


def readers():
    tasks = [t for t in a.build_pilot_panel() if t.split == "dev"]
    budgets = [1200, 2000, 4000]
    config = {"mode": "static_2turn", "reader_model": "mock-reader:oracle", "mock": True,
              "primary_budget": 2000, "counterfactuals": True, "adapter": "pleb_extract"}
    replay = ["replay:" + item["case_id"] for item in b.FIXTURE_DOCS]
    replay.extend(["verify:collection_offline", "negative:digest_mismatch_refused",
                   "negative:loopback_capture_refused"])
    modes = ("search_read_bytes", "search_then_fetch", "focused_map", "crawl")
    routes = [row(f"discovery:{item.case_id}:{mode}:rev={rev}", exclude=mode == "search_read_bytes")
              for item in c.DISCOVERY_CASES for rev in (0, 1) for mode in modes]
    routes += [row(f"conflict:{p.pair_id}:rev={rev}") for p in c.CONFLICT_PAIRS for rev in (0, 1)]
    return {
        "e1a_reader": study("e1a-pilot-dev-v2", digest([asdict(t) for t in tasks]), a.SCORER_VERSION,
            {"e1a-static_2turn": arm(config, (
                row(f"{t.task_id}@B{budget}", ["V2"] if t.population == "absent_explicit_literal" else [],
                    family=t.family_id, stratum=t.population) for t in tasks for budget in budgets))},
            {"token_budgets": budgets, "primary_budget": 2000}, split="dev", tokenizer=FALLBACK, smoke=True),
        "e1b_evidence_replay": study("e1b-offline-custody-v2", digest([b.FIXTURE_DOCS, b.ELIGIBILITY_CASES]),
            b.SCORER_VERSION, {"e1b-evidence-replay": arm({"mcp_access": "none"},
            (row(key, ["V1"]) for key in replay))}, {"verify_blob": True}, tokenizer=FALLBACK),
        "e1c_discovery_and_conflicts": study("e1c-loopback-v1",
            digest([asdict(p) for p in (*c.DISCOVERY_CASES, *c.CONFLICT_PAIRS)]), c.SCORER_VERSION,
            {"e1c-discovery-conflicts": arm({"token_budget": 2000}, routes)},
            {"token_budget": 2000}, tokenizer=FALLBACK),
    }


def documents():
    pages = e2.build_panel(split="dev")
    cases = rel.panel()
    probes = frontier.probes()
    labels = ("markdown", "fill-down", "source-repeated", "structure-text", "structure")
    conditions = {"scope": "clean", "format": "markdown"}
    return {
        "e2_structural": study("dev-docs-panel-e2-dev", e2.panel_sha256(pages), e2.SCORER_VERSION, {
            "pleb-clean-md": arm({**conditions, "no_home_cef": True}, (
                row(p.case_id, ["V1"] if p.has_presigned else [], family=p.family_id, stratum=p.stratum)
                for p in pages)),
            ORACLE: arm({"adapter": "oracle", "mode": "passthrough_html"}, (
                row(p.case_id, family=p.family_id, stratum=p.stratum) for p in pages)),
        }, split="dev", tokenizer="none_structural"),
        "e2_relationship_frontier": study("e2-relationships-v2",
            ec.sha256_json([asdict(p) | {"html": p.page().html} for p in probes]), "e2-relationships-v3",
            {"pleb-clean-markdown": arm(conditions, (
                row(p.case_id, ["V2"] if p.case_id in MATH_CONTROLS else [], family=p.page().family_id)
                for p in probes))}, {"max_bytes": 8192}, tokenizer="none_structural"),
        "e2_w7_relationships": study("w7-relationships-v1", ec.sha256_json([asdict(p) for p in cases]),
            rel.VERSION, {label: arm({"scope": "clean", "selector": "1:3" if label.startswith("structure") else None,
                                     "source_assisted_rendering": label == "source-repeated"},
                (row(p.case_id, family=p.family, stratum=p.intervention) for p in cases)) for label in labels},
            {"max_bytes": 8192}, tokenizer=BYTES),
        "e2_w7_dev_panel_rows": study("e2-developer-table-reads-v1", e2.panel_sha256(pages),
            "w7-dev-rows-v2", {"structure-table-reads": arm(conditions,
            (row(p.case_id, family=p.family_id) for p in pages))},
            {"max_bytes_per_call": 8192}, split="dev", tokenizer=BYTES),
    }


def disclosure():
    long_docs, nav = e3.generate_long_doc_corpus(), e3.build_navigation_cases()
    routes, risks, scope = e3._risk_and_unanswerable_routes()
    cases = [row("aueb::" + c.case_id) for c in long_docs]
    cases.extend(row(f"nav::{policy}::{p.case_id}") for p in nav
                 for policy in ("focus-first", "outline-first", "literal-first"))
    cases.extend(row("risk::" + p["case_id"], ["V2"] if p["stage"] in ("acquisition", "certified_absent") else [],
                     stratum=p.get("stratum")) for p in risks)
    cases.extend(row("scope::" + p.case_id) for p in scope)
    return study("e3-synthetic-v2", e3._cohort_digest(long_docs, nav, routes, risks, scope), e3.SCORER_VERSION,
                 {"pleb_e3": arm(STATIC, cases)}, {"token_budgets": [500, 1000, 1200, 2000, 4000, 8000, 16000],
                 "navigation_max_bytes": [1800, 3600]}, tokenizer=FALLBACK)


def walls():
    items = e4.build_offline_cases()
    sha = digest([[p.case_id, ec.sha256_bytes(p.body), p.status, p.expected_block_reason, p.required_evidence]
                  for p in items], sorted_keys=False)
    settings = {"ip_class": "local_dev", "order_seed": 42}
    arms = {}
    for name in ("pleb_no_evasion_cold", "pleb_no_evasion_warm", UNSIGNED):
        config = {**settings, "cache_mode": "warm" if name.endswith("warm") else "cold",
                  "render": "auto_on_challenge_else_cronet", "web_bot_auth": name != UNSIGNED}
        cases = []
        for item in items:
            checks = ["V2"] if item.stratum in ("active_challenge", "cookie_wall", "login_wall") else []
            if item.requires_web_bot_auth and name == UNSIGNED:
                checks = ["V1"]
            cases.append(row(item.case_id, checks, stratum=item.stratum,
                             exclude=item.requires_web_bot_auth and name != UNSIGNED))
        arms[name] = arm(config, cases)
    return study("e4-offline-smoke-v1", sha, e4.SCORER_VERSION, arms,
                 {**settings, "strategy_transitions_recorded": 10}, smoke=True)


def formats():
    manifests, routes = rep.build_e5a_fixtures()
    boundaries = bd.build_e5b_cases()
    pdfs = pdf.build_e5c_synthetic_cases()
    inputs = [rep.fixtures_digest(manifests, routes), bd.fixtures_digest(boundaries), pdf.fixtures_digest(pdfs)]
    cases = [row("e5a::" + p.case_id) for p in manifests]
    cases.extend(row("e5b::" + p.case_id, ["V2"] if p.boundary == "above" else []) for p in boundaries)
    cases.extend(row("e5c::" + p.case_id, ["V2"] if p.mode == "opaque_find" else []) for p in pdfs)
    return study("e5-synthetic-v2", e5.cohort_digest(inputs), e5.SCORER_VERSION,
                 {"pleb_e5": arm(STATIC, cases)}, {"tracks": ["e5a", "e5b", "e5c"]}, tokenizer=FALLBACK)


def custody():
    cases = e6.build_cases()
    hashes = digest([{"id": p.case_id, "sha": ec.sha256_bytes(p.payload)} for p in cases])
    rows = [row(p.case_id, ["V2", "V3"] if p.expect_certified_absent is not None else ["V3"],
                stratum=f"{p.surface}_{p.kind}") for p in cases]
    static = ["static_proxy_switches_to_http1", "static_cronet_quic_enabled",
              "static_cef_netlog_test_present", "static_cdp_allowlist_and_ssrf_tests_present"]
    checks = [row(name, stratum="static_wiring") for name in static]
    checks += [row(PROXY, ["V1"], stratum="http1_proxy_mode_only"),
               row(OS_CASE, ["V1"], stratum="default_cronet_os_level")]
    return {
        "e6_concealed_channels": study("e6-concealed-channels-v1", hashes, e6.SCORER_VERSION,
            {"pleb-e6-default": arm({"mode": "default_static_offline", "reveal": "none"}, rows)}),
        "e6_egress_custody": study("e6-egress-custody-v1", digest([*static, PROXY, OS_CASE]),
            egress_check.SCORER_VERSION, {"pleb-egress-v1": arm({"verify_os_egress": True,
            "os_probe": None, "ran_rust_tests": False, "proxy_certifies_default_cronet": False}, checks)}),
    }


def stability(binary_hash):
    pairs, templates = twins.build_synthetic_twin_panel()[:3], twins.template_cases("dev")
    cohort = [[asdict(p) for p in pairs], [(name, asdict(item)) for name, item in templates]]
    rows = [row(p.case_id, family=p.twin_kind, stratum=p.twin_kind) for p in pairs]
    rows += [row(name, family=p.family, stratum="template") for name, p in templates]
    diffs = [row("reextract_identical_zero_churn", stratum="stability"),
             row("reextract_chrome_churn_zero_diff", stratum="chrome_churn"),
             row("reextract_real_edit_sensitivity", stratum="sensitivity")]
    return {
        "e7_twins_and_templates": study("e7-synthetic-dev-v2", ec.sha256_json(cohort), twins.SCORER_VERSION,
            {"pleb-twins-dev": arm({"scope": "clean"}, rows)}, {"min_ratio": 0.35, "max_ratio": 4.0},
            split="dev"),
        "e7_diff_stability": study("e7-diff-reextract-v1", ec.sha256_bytes("".join(diff.reextract_inputs()).encode()),
            diff.SCORER_VERSION, {"e7_diff_stability": arm({"baseline_sha256": binary_hash}, diffs)},
            {"reextract": True}),
    }


def inventory():
    cases = allocation.panel()
    rows = [row(p.name, family=p.query, stratum=p.scenario) for p in cases]
    return {
        **readers(), **documents(),
        "e3_selective_risk_and_disclosure": disclosure(),
        "e4_live_matrix": walls(),
        "e5_multiformat_and_representation_parity": formats(),
        **custody(), **stability(None),
        "w7_search_allocation": study(allocation.VERSION, ec.sha256_json([asdict(p) for p in cases]),
            allocation.VERSION, {name: arm({"fresh_state": True, "cache": False, "daemon": False}, rows)
                                 for name in ("uniform", "adaptive")}, allocation.BUDGET, tokenizer=BYTES),
        "w7_mcp_guidance": study(guidance.VERSION,
            ec.sha256_json([guidance.RUBRIC, guidance.BASELINE, guidance.CANDIDATE, guidance.SOURCE]),
            guidance.VERSION, {name: arm({"profile": "core", "descriptions_projected": name != "actual"},
            (row(key) for key in guidance.RUBRIC)) for name in ("actual", "baseline", "candidate")},
            {"exclusive_wire_limit": guidance.LIMIT, "encoded_id_bytes": 1024}, tokenizer=BYTES),
        "corpus_evaluation": study(rust.VERSION, rust.cohort(), rust.VERSION,
            {"pleb-corpus": arm(None, (row(name, [check]) for name, check in rust.TESTS.items()))}),
    }


def reviewed_population(plan):
    groups = {}
    for suite, study_spec in plan.items():
        groups[suite] = {}
        for name, panel in study_spec["arms"].items():
            population = sorted((key, [] if suite == "e2_relationship_frontier" and key in MATH_CONTROLS
                                 else item["eligible"]) for key, item in panel["cases"].items())
            groups[suite][name] = ec.sha256_json(population)
    return ec.sha256_json(groups)



def bind(binary_hash, corpus_runtime, *, verify_os_egress=True):
    """Bind only the binary-dependent inputs after checking the static protocol."""
    plan = inventory()
    if reviewed_population(plan) != ORIGINAL_POPULATION or ec.sha256_json(plan) != PLAN_SHA256:
        raise ec.ContractError("offline population or conditions changed, review inputs before measuring")
    plan["e7_diff_stability"]["arms"]["e7_diff_stability"]["runtime_config"]["baseline_sha256"] = binary_hash
    plan["corpus_evaluation"]["arms"]["pleb-corpus"]["runtime_config"] = corpus_runtime
    runtime = plan["e6_egress_custody"]["arms"]["pleb-egress-v1"]["runtime_config"]
    runtime.update(verify_os_egress=verify_os_egress, os_probe=egress_check.os_method(verify_os_egress))
    return plan
