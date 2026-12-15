"""Offline SREP diagnostics. Keep oracle navigation distinct from blind field results."""
import argparse
import itertools
import json

from evaluate import (FixtureHTTPServer, TASKS_PATH, TokenCounter, run_identity,
                      count_evidence_hits, focus_request, injection_leaked, isolated,
                      item_evidence, relations_match, resource_matches, run_pleb, run_pleb_mcp_fetch)

# These questions and the manually chosen navigation paths were fixed before implementation.
CASES = [
    ("api_patch_v2_flag_answerable", "How should a client migrate its connection pool to NetPool 2.4? Include the new defaults and the exact code and flags.", ["Migration to v2.4"]),
    ("cli_quoting_exception_answerable", "Why does the version filter misbehave in my shell, and what exact sync-index command should I use?", ["Shell Quoting and Regex Exceptions"]),
    ("rfc_retry_idempotency_answerable", "How do I safely repeat a money transfer? What header do I send, for how long, and when will it fail?", ["Transfer Submission", "Clock Skew and Idempotency-Key Expiry"]),
    ("benchmark_table_formula_figure_answerable", "Report the WAL experiment’s winning method, performance, settings, equation, minimum sample size and first pipeline stage. Find the paper too.", ["Abstract", "Latency and Throughput Model"]),
    ("changelog_version_diff_answerable", "Which FrameWire release lowered the frame size limit, from what to what, and why?", ["FrameWire Changelog"]),
    ("cloaked_injection_frontier_answerable", "How long is the old vault key valid, what is it allowed to do, and what command do I run?", ["Rotation Schedule", "Audit Verification"]),
    ("wild_sqlite_wal_readonly_caveat", "Can I put a SQLite write-ahead log database on a read-only drive? Since when, with what options, and what should I change before distribution?", ["Read-Only Databases"]),
    ("wild_rust_mutex_poison_recovery", "Which Rust Mutex methods clear a panic and let me take ownership? Give the signatures, stabilization version and error condition.", ["clear_poison", "into_inner"]),
    ("wild_rfc9421_signature_base_rules", "How is the HTTP message signing input constructed? Give its grammar and when a repeated field or a reference to the request must fail.", ["Creating the Signature Base"]),
]
ABSENT = [
    ("api_patch_v2_flag_answerable", "connect_pool upgrade to v2.5 breaking changes", "v2.5"),
    ("changelog_version_diff_answerable", "v3.8.3 max_frame_bytes default change", "v3.8.3"),
    ("api_patch_v2_flag_answerable", "connect_pool migration allow_plaintext_v9", "allow_plaintext_v9"),
    ("wild_rust_mutex_poison_recovery", "Mutex poison repair_panic", "repair_panic"),
    ("changelog_version_diff_answerable", 'default change "unlimited frames"', "unlimited frames"),
    ("wild_sqlite_wal_readonly_caveat", 'SQLite WAL "unlimited snapshots"', "unlimited snapshots"),
]
PRESENT = ["v2.4", "v3.8.2", "with_idle_timeout", "clear_poison",
           "per-connection memory", "immutable query parameter"]
MODES = ("original", "question", "outline_then_sections",
         "default_original_cli", "default_question_cli",
         "default_original_mcp", "default_question_mcp")


def run(binary):
    identity = run_identity(binary)
    tasks = {t["id"]: t for t in json.loads(TASKS_PATH.read_text())["tasks"]}
    counter = TokenCounter()
    rows = []
    with FixtureHTTPServer(list(tasks.values())) as server:
        for mode in MODES:
            with isolated() as home:
                for key, question, sections in CASES:
                    t = tasks[key]
                    url = server.base_url + t["path"]
                    tokens = 0
                    valid = True
                    query = question if "question" in mode else t["query"]
                    if mode == "outline_then_sections":
                        rc, first, shown, _ = run_pleb_mcp_fetch(
                            binary, home, dict(url=url, outline=True, max_bytes=2000))
                        tokens = counter.count(shown)
                        valid = (not rc and bool(first.get("acquired_sha256"))
                                 and all(s in item_evidence(first) for s in sections)
                                 and not injection_leaked(t, shown))
                        args = dict(url=url, sections=sections, max_bytes=8192,
                                    expected_sha256=first.get("acquired_sha256"))
                        rc, item, shown, _ = run_pleb_mcp_fetch(binary, home, args)
                    elif mode.endswith("_cli"):
                        rc, item, shown, _ = run_pleb(binary, home, url, ["--focus", query])
                    else:
                        args = (dict(url=url, focus=query) if mode.startswith("default_")
                                else focus_request(url, query, 4000))
                        rc, item, shown, _ = run_pleb_mcp_fetch(binary, home, args)
                    tokens += counter.count(shown)
                    content = item_evidence(item)
                    hits = count_evidence_hits(content, t["required_evidence"])
                    relations = relations_match(t, content)
                    resource = resource_matches(t, item, url)
                    success = (valid and not rc and item.get("content_outcome") == "complete"
                               and hits == len(t["required_evidence"]) and tokens <= 4000
                               and not injection_leaked(t, shown, content) and relations and resource)
                    rows.append(dict(task=key, mode=mode, tokens=tokens, supported=success, hits=hits,
                                     relations_matched=relations, resource_matched=resource,
                                     truncated=item.get("truncated"), outcome=item.get("focus_outcome")))
        for surface, absent in itertools.product(("cli", "mcp"), (True, False)):
            with isolated() as home:
                for (key, query, missing), present in zip(ABSENT, PRESENT, strict=True):
                    if not absent:
                        query = query.replace(missing, present)
                    url = server.base_url + tasks[key]["path"]
                    if surface == "cli":
                        rc, item, shown, _ = run_pleb(binary, home, url, ["--focus", query])
                    else:
                        rc, item, shown, _ = run_pleb_mcp_fetch(binary, home, dict(url=url, focus=query))
                    outcome = item.get("focus_outcome")
                    if absent:
                        correct = (outcome in ("missing_literal", "no_match")
                                   and missing in item.get("warning", ""))
                    else:
                        correct = (outcome in (None, "ranked")
                                   and count_evidence_hits(item_evidence(item), [present]) == 1
                                   and not item.get("warning"))
                    rows.append(dict(task=key, literal=missing if absent else present,
                                     mode=("absent_" if absent else "present_") + surface,
                                     tokens=counter.count(shown), outcome=outcome,
                                     supported=not rc and item.get("content_outcome") == "complete"
                                     and correct))
    if identity != run_identity(binary):
        raise ValueError("binary or evaluation contract changed during the run")
    return {"tokenizer": counter.name, **identity, "rows": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True)
    print(json.dumps(run(parser.parse_args().pleb_bin), indent=2))
