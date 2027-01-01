"""Measure decision cues and exercise the compact MCP fetch interface offline."""
from __future__ import annotations

import argparse
from copy import deepcopy
import json
from pathlib import Path
import re
from time import perf_counter_ns

from bench import eval_contract as ec
from bench.eval_e1._common import LocalFixtureServer

VERSION = "core-guidance-v1"
LIMIT = 4096
MAX_ID = "x" * 1022
# Compare only description fields. Preserve the actual schemas, tool names
# and annotations, including changes since the baseline revision.
BASELINE = {
    "pleb_fetch": {
        "description": "Fetch Markdown. Use find, focus, or outline then sections",
        "expected_sha256": "Expected SHA-256", "find": "Whole-doc literal phrases",
        "focus": "Known term", "outline": "Inspect before sections", "offset": "Resume byte",
        "structure": "Tables or TABLE:ROW (1-based)",
    },
    "pleb_search": {
        "description": "Web search. Pass read_bytes (e.g. 2000) or outline to read top public hits in one call",
        "read_bytes": "Read bytes per hit",
    },
}
CANDIDATE = {
    "pleb_fetch": {
        "description": "Fetch Markdown. Use find for literals, focus to rank, outline then sections.",
        "expected_sha256": "Pin acquired_sha256", "find": "Whole doc. Trust misses only if certified_absent",
        "focus": "Rank passages", "outline": "Headings", "offset": "Resume at next_offset",
        "structure": "tables then TABLE:ROW (1-based)",
    },
    "pleb_search": {
        "description": "Search. Use read_bytes or outline to read top public hits.",
        "read_bytes": "Bytes per hit (e.g. 2000)",
    },
}
# Every cue requires an advertised field plus a corresponding term in
# that field's description or the tool description. No behavioral inference.
RUBRIC = {
    "literal": ("pleb_fetch", "find", (r"literal|exact", r"whole[- ]doc")),
    "miss": ("pleb_fetch", "find", (r"certified_absent",)),
    "rank": ("pleb_fetch", "focus", (r"rank",)),
    "headings": ("pleb_fetch", "outline", (r"outline (?:\(\+find\) )?then sections|before sections",)),
    "selector": ("pleb_fetch", "sections", (r"heading", r"#index")),
    "pin": ("pleb_fetch", "expected_sha256", (r"acquired_sha256",)),
    "resume": ("pleb_fetch", "offset", (r"next_offset",)),
    "row": ("pleb_fetch", "structure", (r"tables", r"table:row", r"1-based")),
    "public_hits": ("pleb_search", "outline", (r"public hits", r"read_bytes", r"outline")),
    "allocation": ("pleb_search", "read_bytes", (r"per hit",)),
}
SOURCE = (
    "<main><h1>Manual</h1><h2>Refunds 2026</h2><p>Refunds expire within 14 days.</p>"
    + "".join(f"<p>File {n} with the request by case number and retain the receipt.</p>" for n in range(8))
    + "<p>Excludes gift cards.</p><h2>Plans</h2><table><tr><th>Plan</th><th>Limit</th></tr>"
    "<tr><td>Gold</td><td>77</td></tr></table></main>"
)


def encode(obj) -> bytes:
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode() + b"\n"


def measure_catalog(response: dict) -> int:
    wire = len(encode(response))
    if response.get("id") != MAX_ID or wire >= LIMIT:
        raise ec.ContractError("missing maximum ID or excessive compact catalog wire size")
    return wire


def tools_by_name(response: dict) -> dict:
    items = response["result"]["tools"]
    tools = {t["name"]: t for t in items}
    if len(items) != 3 or set(tools) != {"pleb_fetch", "pleb_search", "pleb_status"}:
        raise ec.ContractError("unexpected compact tool set")
    return tools


def proposal(actual: dict, descriptions: dict) -> dict:
    output = deepcopy(actual)
    tools = tools_by_name(output)
    for name, changes in descriptions.items():
        tool = tools[name]
        for field, text in changes.items():
            target = tool if field == "description" else tool["inputSchema"]["properties"][field]
            target["description"] = text
    return output


def cue_presence(response: dict) -> dict[str, bool]:
    tools = tools_by_name(response)
    scores = {}
    for cue, (name, field, patterns) in RUBRIC.items():
        tool = tools[name]
        fields = tool["inputSchema"]["properties"]
        text = " ".join([tool.get("description", ""), fields.get(field, {}).get("description", "")])
        scores[cue] = field in fields and all(re.search(pattern, text, re.I) for pattern in patterns)
    return scores


def decode(stdout: bytes, expected_ids: set) -> dict:
    replies = {}
    for line in stdout.splitlines(keepends=True):
        obj = json.loads(line)
        key = obj["id"]
        if (not line.endswith(b"\n") or obj["jsonrpc"] != "2.0" or key in replies
                or type(key) not in (str, int) or ("error" in obj) == ("result" in obj)):
            raise ec.ContractError("invalid or duplicate MCP reply")
        replies[key] = obj
    if replies.keys() != expected_ids:
        raise ec.ContractError("MCP did not echo the complete request ID set")
    return replies


def exchange(binary: Path, state: Path, requests: dict) -> tuple[dict, dict]:
    initialized = any(method == "tools/call" for method, _ in requests.values())
    if initialized:
        requests = {"init": ("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                            "clientInfo": {"name": "offline", "version": "1"}}), **requests}
    data = b"".join(encode({"jsonrpc": "2.0", "id": key, "method": method, "params": params})
                    for key, (method, params) in requests.items())
    start = perf_counter_ns()
    proc, peak = ec.run_child([str(binary), "mcp", "--no-daemon", "--profile", "core"],
                              state=state, env=ec.pleb_env(state), data=data)
    elapsed = (perf_counter_ns() - start) // 1000
    if proc.returncode:
        raise ec.ContractError(f"MCP exited with {proc.returncode}")
    replies = decode(proc.stdout, set(requests))
    if initialized and replies.pop("init")["result"]["protocolVersion"] != "2025-06-18":
        raise ec.ContractError("MCP protocol negotiation changed")
    return replies, {"wall_us": elapsed, "peak_rss_bytes": peak, "input_bytes": len(data),
                     "stdout_bytes": len(proc.stdout), "stderr_bytes": len(proc.stderr)}


def probe_cronet_enabled(binary: Path, state: Path) -> bool:
    proc, _ = ec.run_child([str(binary), "status", "--json"], state=state, env=ec.pleb_env(state), data=b"")
    if proc.returncode:
        raise ec.ContractError(f"pleb status --json exited with {proc.returncode}")
    status = json.loads(proc.stdout)
    cronet_enabled = status.get("cronet_enabled") if isinstance(status, dict) else None
    if type(cronet_enabled) is not bool:
        raise ec.ContractError("pleb status --json missing boolean cronet_enabled")
    return cronet_enabled


def expected_render_strategy(cronet_enabled: bool) -> str:
    return "cronet" if cronet_enabled else "http1"


def action_checks(binary: Path, *, cronet_enabled: bool | None = None) -> tuple[dict, list]:
    """Check real returned metadata, then pin the follow-ups to that observation."""
    with ec.isolated_state_dir() as state, LocalFixtureServer() as server:
        if cronet_enabled is None:
            cronet_enabled = probe_cronet_enabled(binary, state)
        expected_strategy = expected_render_strategy(cronet_enabled)
        server.set("/manual", SOURCE)
        url = server.base_url + "/manual"
        digest = ec.sha256_bytes(SOURCE.encode())

        def call(**options):
            return ("tools/call", {"name": "pleb_fetch", "arguments": {"url": url, **options}})

        def page(obj):
            result = obj["result"]
            meta, body = [part["text"] for part in result["content"]]
            meta = json.loads(meta)
            if (result.get("isError") is not False or meta.get("url") != url
                    or meta.get("acquired_sha256") != digest or meta.get("status_code") != 200):
                raise ec.ContractError("MCP fetch did not return the requested representation")
            return meta, body

        first, costs = exchange(binary, state, {
            "full": call(), "find": call(find="gift cards"), "miss": call(find="platinum"),
            "focus": call(focus="gift cards"), "outline": call(outline=True),
            "tables": call(structure="tables"), "clip": call(max_bytes=180),
            "render": call(render="cronet"),
        })
        initial = {key: page(obj) for key, obj in first.items()}
        outline, text = initial["outline"]
        found = initial["find"][0]["find_result"]
        miss = initial["miss"][0]["find_result"]
        clip, prefix = initial["clip"]
        inventory = initial["tables"][0]["structure"]
        pin = outline["acquired_sha256"]
        offset = clip["next_offset"]
        second, more_costs = exchange(binary, state, {
            "section": call(sections=["#2"], expected_sha256=pin),
            "resume": call(offset=offset, expected_sha256=pin),
            "row": call(structure="1:2", expected_sha256=pin),
            "changed": call(find="gift cards", expected_sha256="a" * 64),
            "invalid": call(structure="0:2"),
        })
        section, selected = page(second["section"])
        row = page(second["row"])[0]["structure"]
        cells = row["row"]["cells"]
        resumed = page(second["resume"])[1].encode()
        full = initial["full"][1].encode()
        error = second["changed"]["result"]
        checks = {
            "literal": (found["total_matches"] == 1 and found["certified_absent"] is False
                        and found["digest"] == digest and "gift cards" in found["matches"][0]["snippet"]),
            "miss": (miss["total_matches"] == 0 and miss["complete"] is True
                     and miss["certified_absent"] is True and miss["digest"] == digest),
            "rank": (initial["focus"][0]["focus_outcome"] == "ranked"
                     and "gift cards" in initial["focus"][1]),
            "headings": "Refunds 2026" in text and "[#2]" in text,
            "selector": (section["sections"][0]["selector"] == "#2" and section["sections"][0]["matched"] is True
                         and "gift cards" in selected and "Gold" not in selected),
            "pin": (error["isError"] is True and error["structuredContent"]["kind"] == "digest_mismatch"),
            "resume": (clip["truncated"] is True and 0 < offset <= len(prefix.encode()) <= 180
                       and prefix.encode()[:offset] + resumed == full),
            "row": (inventory["status"] == row["status"] == "available"
                    and inventory["structure_sha256"] == row["structure_sha256"]
                    and inventory["tables"][0]["rows"] == 2
                    and [(c["column"], c["text"]) for c in cells] == [(1, "Gold"), (2, "77")]
                    and all(full[c["byte_start"]:c["byte_end"]] == c["text"].encode() for c in cells)),
            "render_cronet": initial["render"][0]["strategy"] == expected_strategy,
            "invalid_selector": second["invalid"]["error"]["code"] == -32602,
        }
    return checks, [costs, more_costs]


def evaluate(binary: Path) -> dict:
    provenance = ec.collect_binary_provenance(binary, repo_dir=Path(__file__).parents[1])
    with ec.isolated_state_dir() as state:
        cronet_enabled = probe_cronet_enabled(binary, state)
        response, listing = exchange(binary, state, {1: ("tools/list", {}), MAX_ID: ("tools/list", {})})
    if ("cronet" in provenance["features"]) != cronet_enabled:
        raise ec.ContractError("cronet_enabled probe disagreed with binary provenance")
    actual = response[MAX_ID]
    if (response[1]["result"] != actual["result"] or
            sum(len(encode(item)) for item in response.values()) != listing["stdout_bytes"]):
        raise ec.ContractError("catalog serialization or identity changed")
    checks, actions = action_checks(binary, cronet_enabled=cronet_enabled)
    actual_tools = tools_by_name(actual)
    render_prop = actual_tools["pleb_fetch"]["inputSchema"]["properties"].get("render", {})
    checks["render_cef_guidance"] = (
        set(render_prop.get("enum", ())) in ({"auto", "cronet", "cef"}, {"auto", "cronet", "cef", "cdp"})
        and bool(re.search(r"\bcef\b", render_prop.get("description", ""), re.I))
    )
    limit_prop = actual_tools["pleb_search"]["inputSchema"]["properties"].get("limit", {})
    limit_desc = limit_prop.get("description", "").lower()
    checks["limit_credit_hint"] = "default 5" in limit_desc and "credit" in limit_desc
    if ec.sha256_file(binary) != provenance["binary_sha256"]:
        raise ec.ContractError("binary changed during guidance study")
    arms = []
    for name, catalog in [("actual", actual), ("baseline", proposal(actual, BASELINE)),
                          ("candidate", proposal(actual, CANDIDATE))]:
        wire = measure_catalog(catalog)
        cues = cue_presence(catalog)
        cases = [ec.make_case(key, "pass" if present else "fail",
                              failure_reason=None if present else "cue_not_explicit")
                 for key, present in cues.items()]
        arms.append(ec.make_arm(
            arm_id=name, **provenance, custody_class="local_zero_telemetry", cases=cases,
            runtime_config={"profile": "core", "descriptions_projected": name != "actual"},
            summary_metrics={"explicit_cues": sum(cues.values()), "wire_bytes_max_id": wire,
                             "catalog_sha256": ec.sha256_bytes(encode(catalog))},
        ))
    return ec.make_envelope(
        suite="w7_mcp_guidance", cohort_id=VERSION, scorer_version=VERSION,
        cohort_sha256=ec.sha256_json([RUBRIC, BASELINE, CANDIDATE, SOURCE]),
        tokenizer="none_bytes_only", split="synthetic", arms=arms,
        budgets={"exclusive_wire_limit": LIMIT, "encoded_id_bytes": 1024},
        expected_case_ids=list(RUBRIC),
        metadata={"redacted": True, "fetch_actions": checks, "cronet_enabled": cronet_enabled,
                  "render_strategy_expected": expected_render_strategy(cronet_enabled),
                  "actual_action_batch_costs": actions,
                  "actual_listing_costs": listing, "actual_single_digit_id_bytes": len(encode(response[1])),
                  "projection": "Description substitutions on the measured schema. Baseline text from d1f73ea.",
                  "scope": "Lexical cue coverage and local MCP behavior. Live search and reader utility unmeasured.",
                  "uncertainty": "Fixed checklist, single observed execution. No population inference."},
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    report = evaluate(args.pleb_bin.resolve())
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    return int(not all(report["metadata"]["fetch_actions"].values()))


if __name__ == "__main__":
    raise SystemExit(main())
