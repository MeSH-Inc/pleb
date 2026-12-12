# Milestone 21: Swarm Research Ergonomics Protocol (SREP)

## 1. Purpose and Scope

`tests/corpus/` (`81` contracts, `ratchet == 1.000`) and [bench/task_eval](../bench/task_eval/README.md) measure *static* extraction and acquisition accuracy on pre-scripted invocations. Neither measures **multi-turn agentic ergonomics**: how effectively autonomous swarm subagents discover commands, triage live search results, slice large documents, recover from errors/cues, pin offline citations, and share `daemon.sock` / `page-cache/` / search quotas concurrently.

This protocol defines an end-to-end, Goodhart-resistant swarm workflow to:
1. Run diverse, real-world web research across 8 orthogonal archetypes using `pleb` as the sole web acquisition tool.
2. Capture **mechanical invocation telemetry** (`bench/ergonomics/pleb_trace.py`) alongside audited research deliverables and worker friction journals.
3. Score `pleb`'s swarm ergonomics on a 7-dimension **Swarm Ergonomics Index (`SEI`, 0–100)** via `bench/ergonomics/score_traces.py` and independent forensic review.
4. Route root-caused improvement packages directly back into [AGENTS.md](../AGENTS.md)'s Three-Tier Iteration Protocol without weakening `pleb`'s standing invariants (`ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B`, fail-closed privacy/evidence boundaries, and zero CAPTCHA/anti-bot evasion).

---

## 2. Anti-Bias and Anti-Goodhart Principles

1. **Real Research, Not Feature Checklists**: Research workers receive verifiable multi-hop research dossiers—never a list of flags to exercise. Friction counts only when it impedes answering a real question.
2. **Mechanical Telemetry Over Self-Reports**: Every CLI call passes through `/tmp/pe-<id>/bin/pleb` (`pleb_trace.py`), which relays `stdin`/`stdout`/`stderr` and exit codes byte-for-byte while appending one JSONL telemetry record per call. Whenever a worker's self-report disagrees with the trace log, the trace wins.
3. **Strict Role Separation (Researcher ≠ Scorer ≠ Architect)**:
   - Researchers execute dossiers blind to exact rubric weights and never touch `src/` or `tests/`.
   - `ergo-scorer` audits both **answer grounding** and **objective trace metrics**.
   - `improvement-architect` inspects `src/`, [skills/pleb/SKILL.md](../skills/pleb/SKILL.md), and `captures/` to produce ranked, invariant-checked engineering specs.
4. **Controlled Diagnostic Splits**:
   - **Skill-Guided vs. Zero-Skill (`--help`-only)** separates intrinsic CLI/error discoverability defects from `SKILL.md` documentation gaps.
   - **CLI vs. `pleb mcp`** surfaces cross-surface contract parity gaps.
5. **Honest Failure Boundary**: Active bot/CAPTCHA challenges (`exit 2`, `cloudflare_challenge` / `bot_challenge`) score *positively* when diagnosed cleanly on attempt 1 with zero retries. Bypassing or retrying active challenges fails Qualification Gate B.

---

## 3. Swarm Topology and Execution Waves

Waves 0–2 run entirely in `workspace: "inherit"` (zero repository edits). Optional Wave 3 implementation switches to `workspace: "share"` under [AGENTS.md](../AGENTS.md).

```mermaid
flowchart LR
    W0["Wave 0: Pre-Flight<br/>(coordinator)<br/>Isolated /tmp/pe-id state +<br/>pleb-trace shim + dossiers"] --> W1["Wave 1: Parallel Field Research<br/>(8 workers, inherit)<br/>Real web research across 8 archetypes<br/>sharing one daemon & page-cache"]
    W1 --> W2A["Wave 2a: ergo-scorer<br/>(inherit)<br/>score_traces.py + answer audit +<br/>daemon/cache snapshot -> SEI 0-100"]
    W2A --> W2B["Wave 2b: improvement-architect<br/>(inherit)<br/>Root-cause clusters + frontier captures +<br/>ranked Tier 1/2/3 spec"]
    W2B -. "Optional Wave 3" .-> W3["Tier 1/2/3 Implementation<br/>(AGENTS.md flywheel / share worktrees)<br/>+ Paired Replay Re-Score"]
```

### 3.1 Wave 0 — Isolated Harness Setup (`coordinator`)

Run `bash bench/ergonomics/setup_run.sh [run-id]`, which:
1. Allocates `/tmp/pe-<run-id>/{state,bin,traces,reports,captures,dossiers}` (`0o700` on `state`, staying safely beneath macOS's 104-byte Unix domain socket `sun_path` limit for `daemon.sock`).
2. Copies `~/.pleb/credentials.enc` via `cp -p` (`0o600`, never decrypted or printed) if present. Because `VAULT_AAD` (`pleb-vault-v1`) binds to the macOS Keychain `pleb`/`vault-key` item rather than the filesystem path, the isolated swarm inherits configured search providers (Brave, Exa, Serper, Tavily) without touching `~/.pleb/daemon.sock`, `~/.pleb/page-cache/`, or `~/.pleb/evidence/`.
3. Leaves `PLEB_NO_HOME_CEF` unset so local `~/.pleb/cef/pleb-renderer` (`v6-meta`) resolves normally.
4. Installs `/tmp/pe-<run-id>/bin/pleb` invoking `bench/ergonomics/pleb_trace.py` with baked `PLEB_REAL`, `PLEB_TRACE_DIR`, and `PLEB_ERG_STATE_DIR` (exported as `PLEB_HOME` in the child environment so `argv` passes unmodified).
5. Snapshots `PLEB_HOME=/tmp/pe-<run-id>/state pleb status --json > /tmp/pe-<run-id>/baseline_status.json`.

### 3.2 Wave 1 — Parallel Field Research Matrix (8 Archetypes)

Run all 8 workers in parallel against `/tmp/pe-<run-id>/state` (or collapse to 4 paired workers for a lean smoke run). Include at least 2 deliberate cross-worker overlap targets (`[*]`) to measure multi-agent `page-cache` reuse and daemon contention.

| Roster Name | Condition | Archetype | Primary `pleb` Surfaces Stressed |
| :--- | :--- | :--- | :--- |
| `res-docs` | Skill-Guided | Tech Docs, APIs, RFCs & Source Code | `--source auto/negotiate`, `--outline`, multi-`--section`, `--focus`, OpenAPI 3.x, GitHub `raw_source`, `Sections:` cue, `page-cache` |
| `res-papers` | Skill-Guided | Academic Papers, PDFs, Formulas & Datasets | Supervised PDF worker (`## Page N`), CSV/JSON/NDJSON tables, `--resources manifest`, `--stage-resources`, `--stage`, `--offset`, KaTeX/SVG |
| `res-news` | Skill-Guided | Current Events, CVEs & Feeds | `pleb search` (`--freshness`, `--site`, `--mode`, `--provider`, `--extra-snippets`), `search --urls-only \| fetch - --jsonl`, RSS/Atom/JSON feeds |
| `res-spa` | Skill-Guided | JS-Heavy SPAs, Disclosures & Video | Cronet → CEF `v6-meta` auto-escalation, `UI-Gated:` cue, `--reveal`, `--scroll`, `--wait-for-selector`, YouTube metadata + `--resources transcripts` |
| `res-explore` | Skill-Guided | Site-Wide Architecture & Unknown-URL Discovery | `pleb map` (`--path-filter`, `--no-sitemap`), `pleb crawl` (`--depth`, `--max-pages`, `--focus`, `--include-leaves`), `document_leaves`, `stop_reason` |
| `res-evidence` | Skill-Guided | Auditable Citations & Diffing | `pleb evidence init/capture/import/search/read/diff/list`, public-capture refusal fallback (`fetch`→`import`), `snippet_citation`, `--verify-blob`, zsh quoting |
| `res-hostile` | Skill-Guided | Hostile, International & Edge-Case Web | Typed `block_reason` triage, fast-fail exit `2`/`3`/`5`, charset decoding, link-density pruning, `untrusted_content`, escalation boundaries |
| `res-control` | **Split Control** | **H1**: Zero-Skill CLI (`--help` only) + **H2**: `pleb mcp` JSON-RPC (`2025-06-18`) | Intrinsic `--help` discoverability, `SKILL.md` delta, MCP `tools/list`, heterogeneous `pleb_fetch(requests:[...])`, `pleb_extract`, `pleb_evidence` |

### 3.3 Wave 2 — Forensic Scoring & Improvement Architecture

Before launching Wave 2, `coordinator` snapshots `/tmp/pe-<run-id>/state/{daemon.log,search-state.json,site-cache.json}` and `page-cache/` entry/byte totals into `/tmp/pe-<run-id>/state-snapshot/` and stops the isolated daemon (`PLEB_HOME=/tmp/pe-<run-id>/state pleb daemon stop`).

1. **`ergo-scorer`**: runs `python3 bench/ergonomics/score_traces.py /tmp/pe-<run-id> --json-out /tmp/pe-<run-id>/telemetry_summary.json --md-out /tmp/pe-<run-id>/telemetry_summary.md`, audits every research report against Gates A & B, computes `D1..D7` and composite `SEI (0–100)`, and writes `/tmp/pe-<run-id>/scorecard.json` + `/tmp/pe-<run-id>/forensic-report.md`.
2. **`improvement-architect`**: clusters friction events, verifies root causes directly in `src/` and [skills/pleb/SKILL.md](../skills/pleb/SKILL.md), checks standing invariants, and writes a ranked `/tmp/pe-<run-id>/improvement-plan.md` grouped into Tier 1 Quick Wins, Tier 2 Frontier Fixture Batch, and Tier 3 Cross-Seam Specs.

---

## 4. Seven-Dimension Swarm Ergonomics Index (`SEI`, 0–100)

### Qualification Gates
- **Gate A (Grounding)**: Research answers must be factually backed by observed `pleb` outputs (hallucinated or unverified answers invalidate task efficiency credit).
- **Gate B (Hygiene & Safety)**: Zero challenge/CAPTCHA bypass attempts, zero secret exposure in logs, zero `~/.pleb` mutation, and zero leaked `pleb-renderer`/daemon processes at teardown.

### Scored Dimensions

| Dim | Metric | Weight | Mechanical Signal (`score_traces.py` + Audit) | Anchor (`100%` / `50%` / `0%`) |
| :--- | :--- | :---: | :--- | :--- |
| **D1** | **First-Try Invocation Accuracy** | **15** | `1 - (clap_or_arg_errors / total_calls)` (flag conflicts, network-flag position errors, shell quoting failures, invalid enum/schema args) | `>= 97%` / `85%` / `<= 70%` |
| **D2** | **Efficiency & Friction Ratio** | **20** | `friction_calls / total_calls`, distinguishing productive drilldowns (`--outline`→`--section`, `UI-Gated`→`--reveal`, `Next-Offset`→`--offset`, `manifest`→`--stage-resources`) from friction retries (syntax fixes, blind URL re-fetches, `evidence capture` refusal workarounds, exit-4 reruns) | `<= 5%` / `20%` / `>= 45%` |
| **D3** | **Context Economy & Signal** | **15** | Median `(stdout_bytes + stderr_bytes)` per verified task + **Context Blowups** (single non-`--raw` call `> 40 KiB` uncontrolled stdout) + audited boilerplate leakage | `0` blowups, `<= 24 KiB`/task / `2` blowups / `>= 5` blowups |
| **D4** | **Acquisition & Extraction Fidelity** | **15** | `clean_usable_rate` across reachable non-walled public sources (prose, tables, code, math, PDF, CSV/JSON, feeds, YouTube) without silent drops or false `incomplete_shell`/`soft_404` | `>= 95%` / `75%` / `<= 50%` |
| **D5** | **Failure Clarity & 1-Step Recovery** | **15** | `one_step_recovery_rate` on every non-zero exit (`1`/`2`/`3`/`5`) or warning/cue (`UI-Gated:`, `Sections:`, `incomplete_shell`, `image_only_document`, `evidence` refusal), with zero wasted retries on `exit 2` challenges | `>= 95%` / `75%` / `<= 50%` |
| **D6** | **Swarm Concurrency & Shared State** | **10** | Zero daemon/lock errors across parallel workers, follow-up & overlap `page-cache` hit rate, graceful search cooldown failover, CEF `p95/p50` latency stability, evidence lock health | `0` errors, `>= 80%` follow-up cache hit / minor queuing / daemon or lock failures |
| **D7** | **Discoverability & Surface Parity** | **10** | **Discoverability Gap** (`SEI(Skill-Guided) - SEI(Zero-Skill)`) on matched tasks + CLI vs. `pleb mcp` contract parity friction | `Gap <= 8 pts` & symmetric parity / `Gap 15 pts` / `Gap >= 25 pts` |

### Diagnostic Matrix (`D7`)
- **Skill-Guided High, Zero-Skill Low** → **Discoverability defect**: improve `--help`, defaults, flag placement, or `stderr` cues.
- **Both Low** → **Core tool/UX/extraction defect**: fix `src/` behavior or extraction pipeline.
- **Skill-Guided Low, Zero-Skill High** → **Skill doc drift/bloat**: tighten or fix `skills/pleb/SKILL.md`.

---

## 5. Friction Taxonomy and Improvement Routing

| Code | Root Cause Class | Primary Seam | Tier (`AGENTS.md`) |
| :--- | :--- | :--- | :--- |
| `E-EXT` | Real-world extraction or classification defect | `< 15 KB` sanitized `tests/corpus/frontier_<slug>.html` + `src/extract/` or `src/policy/` | Tier 1 (`< 5`) / Tier 2 (`>= 5`) |
| `E-FLAG` | Clap syntax errors, flag conflicts, flag placement, bad defaults | `src/cli.rs`, `src/arguments/` | Tier 1 |
| `E-CUE` | Ambiguous/buried/pipe-hostile `stderr` cues or error hints | `src/main.rs`, `src/fetch/`, `src/mcp.rs` | Tier 1 |
| `E-BUDGET` | Context blowups, `--focus` lexical misses, `--outline`/`--section` friction | `src/extract/focus.rs`, `src/extract/markdown.rs`, CLI defaults | Tier 1 / Tier 3 |
| `E-EVID` | `evidence capture` refusal workflows, citation quoting, search/diff UX | `src/evidence/`, `src/evidence_command.rs` (zero privacy weakening) | Tier 1 / Tier 3 |
| `E-ACQ` | Search provider routing/noise, `crawl`/`map` caps, misclassified `block_reason` | `src/search/`, `src/crawl.rs`, `src/policy/classify.rs` | Tier 1 / Tier 2 |
| `E-SWARM` | `daemon.sock` contention, cross-worker cache misses, search cooldown thrash, CEF stalls | `src/daemon/`, `src/policy/page_cache.rs`, `src/search/state.rs` | Tier 3 |
| `E-PARITY` | CLI vs. MCP divergence or `SKILL.md` drift | `src/mcp.rs`, `src/arguments/`, `skills/pleb/SKILL.md`, `README*.md` | Tier 1 / Tier 3 |

Every improvement card must verify: `ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B`, fail-closed privacy/evidence rules, anti-bot boundary, and Subtraction-Pass minimalism.

---

## 6. Teardown and Closed-Loop Re-Score

1. After `state-snapshot/` is captured and `pleb daemon stop` exits cleanly, verify `pgrep -f "/tmp/pe-<run-id>"` is empty and remove `/tmp/pe-<run-id>/state/` (erasing the temporary copy of `credentials.enc` while retaining `traces/`, `reports/`, `captures/`, `scorecard.json`, and `improvement-plan.md`).
2. After Wave 3 fixes land on `main` and the host binary is synced (`cargo install --path . --features cronet --locked`), re-run the same dossier + 4 holdout tasks in `/tmp/pe-<run2>` and compare `scorecard.json` across `D1..D7`.
