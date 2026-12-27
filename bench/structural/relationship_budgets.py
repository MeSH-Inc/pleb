"""Price each W7 row reader at matched call, serialized-byte and token limits.

This is a supplemental developer study. Keep tokenizer downloads and raw
responses out of measurement. The full CLI and the reader input have distinct
costs. A limit buys either a complete observed message or no answer.
"""
from __future__ import annotations

import argparse
from dataclasses import asdict
from importlib.metadata import version
import json
from pathlib import Path
import re
from time import perf_counter_ns

from bench import eval_contract as ec
from bench.structural import relationship_study as rows
from bench.task_eval.research.client import token_counter


VERSION = "w7-relationship-budgets-v1"
# Repeat byte ceilings with different token ceilings to identify the binding constraint.
LIMITS = ((128, 64), (200, 48), (200, 96), (512, 128), (512, 192),
          (1024, 256), (2048, 512), (2048, 768), (4096, 1024), (8192, 2048))
CAP = 8192


def encode(value) -> bytes:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


def price(streams: tuple[bytes, ...], count) -> dict:
    return {"bytes": sum(map(len, streams)), "tokens": sum(count(s.decode("utf-8")) for s in streams)}


def material(case, arm, reply):
    """Return the exact reader input and both CLI streams. Repeat only the named rendering."""
    if reply.streams is None:
        raise ec.ContractError(f"missing measured streams for {case.case_id}")
    stdout, stderr = reply.streams
    payload = reply.payload
    if (reply.error or reply.wire_bytes != len(stdout) + len(stderr)
            or stdout != encode(payload) + b"\n" or payload.get("truncated") is not False
            or payload.get("acquired_sha256") != ec.sha256_bytes(case.source.encode())
            or payload.get("url") != url(case)):
        raise ec.ContractError(f"unpriced, clipped or misbound CLI response for {case.case_id}")
    body = payload["content"]
    if arm == "source-repeated":
        body = rows.render_repeated(case.source, body)
        stdout = encode({**payload, "content": body, "content_bytes": len(body.encode())}) + b"\n"
    elif arm == "structure":
        body = payload["structure"]
    return encode(body), (stdout, stderr)


def plain(binary, state, case, selected):
    args = rows.extract_command(binary, case.source, CAP, "1:3" if selected else None, url(case), None, as_json=False)
    start = perf_counter_ns()
    proc, rss = ec.run_child(args, state=state, data=case.source.encode(), env=ec.pleb_env(state))
    if proc.returncode:
        raise ec.ContractError(f"plain CLI exited {proc.returncode}")
    return proc.stdout, proc.stderr, (perf_counter_ns() - start) // 1000, rss


def plain_cost(observed, arm, reply, body, count):
    out, err, micros, rss = observed
    if out != reply.payload["content"].encode():
        raise ec.ContractError("plain text differs from the verified rendering")
    pins = re.findall(rb"(?<!\S)--expect-sha256 (\S+)", err)
    if arm == "structure-text" and pins != [reply.payload["acquired_sha256"].encode()]:
        raise ec.ContractError("missing or stale plain structure pin")
    info = {"plain_wall_us": micros, "plain_peak_rss_bytes": rss, "plain_observed": price((out, err), count)}
    if arm == "source-repeated":
        before = f"Bytes: {len(out)} |".encode()
        if err.count(before) != 1:
            raise ec.ContractError("missing plain byte count")
        out = json.loads(body).encode()
        err = err.replace(before, f"Bytes: {len(out)} |".encode())
    return {**info, "plain": price((out, err), count)}


def coverage(records, stream, max_bytes, max_tokens):
    result = {"eligible": len(records), "fits": 0, "correct": 0, "verified_origin": 0,
              "wrong": 0, "only_byte_limit": 0, "only_token_limit": 0, "both_limits": 0}
    for record in records:
        metrics = record["metrics"]
        cost = metrics[stream]
        size, tokens = cost["bytes"] > max_bytes, cost["tokens"] > max_tokens
        if size or tokens:
            reason = "both_limits" if size and tokens else "only_byte_limit" if size else "only_token_limit"
            result[reason] += 1
        else:
            result["fits"] += 1
            if record["status"] == "pass":
                result["correct"] += 1
                result["verified_origin"] += int(metrics["relationship_correct"] is True)
            else:
                result["wrong"] += 1
    return result


def url(case):
    # Each family has nine different editions at its own single URL.
    return "https://docs.example/" + case.family


def evaluate(binary: Path, count):
    root = Path(__file__).resolve().parents[2]
    provenance = ec.collect_binary_provenance(binary, repo_dir=root)
    panel = rows.panel()
    records = {arm: [] for arm in rows.ARMS}
    with ec.isolated_state_dir() as state:
        for i, case in enumerate(panel):
            # Each reader gets one CLI response. Plain and JSON are separate trials.
            # Verify that both actually deliver exactly the same text to the reader.
            pair = {selected: rows.invoke(binary, state, case.source, CAP, "1:3" if selected else None,
                                          url=url(case), keep_streams=True)
                    for selected in ((False, True) if i % 2 == 0 else (True, False))}
            texts = {flag: plain(binary, state, case, flag)
                     for flag in ((True, False) if i % 2 == 0 else (False, True))}
            for arm in rows.ARMS:
                reply = pair[arm in ("structure", "structure-text")]
                body, streams = material(case, arm, reply)
                record = rows.score(case, arm, pair[False], pair[True], CAP)
                if record["status"] == "unknown" or not record["metrics"]["answered"]:
                    raise ec.ContractError(f"missing full-budget observation for {case.case_id}/{arm}")
                record["metrics"].update(
                    reader=price((body,), count), wire=price(streams, count), observed=price(reply.streams, count),
                    reader_sha256=ec.sha256_bytes(body), stdout_sha256=ec.sha256_bytes(reply.streams[0]),
                    source_sha256=reply.payload["acquired_sha256"],
                )
                if arm != "structure":
                    record["metrics"].update(plain_cost(texts[arm == "structure-text"], arm, reply, body, count))
                records[arm].append(record)

    rows.check_index_identity(records["structure"], panel)
    if len({r["metrics"]["source_sha256"] for r in records["markdown"]}) != len(panel):
        raise ec.ContractError("duplicate edition observations")
    after = ec.collect_binary_provenance(binary, repo_dir=root)
    if any(after[k] != value for k, value in provenance.items() if k != "recorded_at_utc"):
        raise ec.ContractError("binary or checkout changed during study")
    arms = []
    for arm, cases in records.items():
        streams = ("reader", "wire") if arm == "structure" else ("reader", "wire", "plain")
        curves = {stream: {f"{b}B/{t}t": coverage(cases, stream, b, t) for b, t in LIMITS}
                  for stream in streams}
        arms.append(ec.make_arm(
            arm_id=arm, **provenance, custody_class="local_zero_telemetry", cases=cases,
            runtime_config={"scope": "clean", "selector": "1:3" if arm.startswith("structure") else None,
                            "projected_wire": arm == "source-repeated"},
            summary_metrics=curves,
        ))
    return ec.make_envelope(
        suite="e2_w7_relationship_budgets", cohort_id=VERSION, scorer_version=VERSION,
        cohort_sha256=ec.sha256_json([{**asdict(c), "url": url(c)} for c in panel]),
        tokenizer="tiktoken:o200k_base", split="synthetic", arms=arms,
        budgets={"calls": 1, "max_bytes": CAP, "byte_token_caps": [list(lim) for lim in LIMITS]},
        expected_case_ids=[c.case_id for c in panel],
        metadata={
            "redacted": True, "tiktoken_version": version("tiktoken"),
            "reader": "One serialized JSON string or compact structure object, charged before decoding.",
            "wire": "Both emitted CLI streams, including line endings. Repetition changes only content and length "
                    "in a projected response. Its original measured costs are kept separately.",
            "plain": "Both plain CLI streams with the same verified text and any digest guidance. "
                     "Repetition projects the text and byte total. The index requires JSON.",
            "scope": "Deterministic readers, one complete message or abstention. No partial-message guesses.",
            "uncertainty": "Two families at nine editions each. Overlapping caps and shared calls are dependent.",
        },
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    report = evaluate(args.pleb_bin.resolve(), token_counter())
    ec.assert_valid_envelope(report, require_pleb_binary=True)
    with args.out.open("x", encoding="utf-8") as handle:
        json.dump(report, handle, ensure_ascii=False, indent=2, allow_nan=False)
        handle.write("\n")


if __name__ == "__main__":
    main()
