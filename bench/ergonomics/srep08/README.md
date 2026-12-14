# SREP08 paired run

Use a fresh isolated directory and fixed executable for each arm. This protocol records **full outputs** for verification. Only use the public questions in `dossiers.json` and the two synthetic notes. Never supply credentials, personal files, browser profiles or private targets. The standard wrappers run with a clean environment.

```bash
PLEB_REAL=/absolute/path/to/pleb bash bench/ergonomics/setup_run.sh srep08
python3 -B bench/ergonomics/srep08/prepare.py srep08 --holdout
```

Use a different run ID without `--holdout` for the baseline. Do not share answers, scores, prompts containing selectors, or the source tree between researchers. Start three fresh readers in the run directory. All calls must set `PLEB_TRACE_WORKER` and `PLEB_TRACE_TASK`. Use only `./bin/pleb` for CLI work. Stop on a challenge, login or rate limit.

- `fielda` reads A1–2, B1–2, D1–2 and E1–2. `fieldb` reads C1–2, F1–2, G1–2 and I1–2. Each first calls `./bin/pleb skill print` once tagged `guide`.
- `control` uses only CLI help on H1–2 and only `./bin/mcp-call tools/list`, then `./bin/mcp-call pleb_fetch '{"url":"…"}'` on H3–4. No guide.
- On the candidate only, `holdout` gets J1–4 and its own guide read. Keep it separate from the matched score.

Write `reports/WORKER.json` keyed by task, with answer, source, literal evidence or observed failure, status and friction. Save the status and stop the isolated daemon, including a post-stop check. Keep raw artifacts local.

```bash
d=/tmp/pe-srep08
export PLEB_HOME="$(readlink "$d/state")" PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1
: "${PLEB_HOME:?missing test state}"
/absolute/path/to/pleb status --json > "$d/state-snapshot/final.json"
/absolute/path/to/pleb daemon stop
/absolute/path/to/pleb daemon status --json > "$d/state-snapshot/stopped.json"
```

An independent reader checks **every** report against the captures, checks hygiene and writes `audit.json` with `verified` (task IDs), `failed` (ID to reason), `gate_b` (boolean), and `recovery` (objects with `task`, `event`, `success` and `reason`). Count blocking responses including silent empty views, errors and cues requiring another call. Count a correct terminal diagnosis when the task asks for it. Ignore incidental notices after the answer is supported. One follow-up must resolve the blocker. Record a second blocker separately. Review any mechanical friction classifications separately from the raw score.

```bash
python3 -B bench/ergonomics/score_traces.py "$d" --json-out "$d/telemetry_summary.json" --md-out "$d/telemetry_summary.md"
uv run --with tiktoken python -B bench/ergonomics/srep08/scorecard.py "$d" > "$d/scorecard.json"
```

Use the same tokenizer in both arms. The scorecard reconciles capture byte lengths by worker, task and stream against the trace. It counts all emitted stdout and stderr before shell pipes or display truncation, including help, errors, MCP metadata and guides, using o200k_base. This measures output volume. Actual model input can be smaller after local processing. No prompts, internal reasoning, final prose, hidden protocol handshake or rereads of local captures are priced. The denominator includes failed attempts. Compare verified tasks per 10,000 tokens, with and without guide reads.

Use the three anchors in [the protocol](../../../docs/21-swarm-research-ergonomics-protocol.md) with piecewise linear interpolation. D1 and D2 exclude discovery from the call denominator. D3 prorates each guide across its tasks and scales blowup points by min(1, 24 KiB / median verified task bytes). D4 counts verified tasks on reachable sources, excluding the deliberate G1 404. D5 uses the independent recovery log. D6 assigns five points for daemon health plus up to five for observed repeat cache hits, capped at 80%. Repeat opportunities are successful observable single fetches per URL beyond the first, including concurrent and non-cacheable reads. This proxy cannot isolate eligible hits. D7 uses the larger absolute guided vs control gap on matched CLI and MCP pairs, comparing D1–D4 normalized to 100. Small paired samples and saturated dimensions limit interpretation. Historical SEI values from different tasks and rules are not comparable.

After scoring, confirm no process uses the run directory or the state path. Remove only the isolated temporary state and its symlink. Retain scorecards, reports and captures privately for audit.
