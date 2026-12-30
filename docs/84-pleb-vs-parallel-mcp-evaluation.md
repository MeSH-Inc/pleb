# 84 — Controlled Evaluation of `pleb` vs. Parallel Hosted Core MCP

**Date:** 2026-12-30  
**Evaluated commit (`c5-confirmation-holdout-v1`):** `34c91a7` (`pleb 1.0.0` line, `build_id: 6e2b1e6550cab449`, `--features cronet`, CEF `v6-meta`)  
**Total evaluated trials:** `624` (`112` `v1` + `112` `v2` + `56` `v2-holdout` + `48` `c3-aa-noise-floor` + `104` `c3-exp1-core-vs-full-smoke` + `192` `c5-confirmation-holdout-v1`)  
**Artifact custody:** Campaign configs, task files, raw JSONL traces, neutral verifier snapshots, and reproducible analysis scripts reside in local gitignored `research/ab-campaigns/`. This document synthesizes the frozen outputs without modifying prior campaign records.

---

## Abstract

We report a six-campaign controlled evaluation comparing `pleb`'s compact local MCP server (`pleb_mcp_core`, `4,081 B` `tools/list`, local Cronet/CEF/PDF acquisition, Parallel `fast` search only) against Parallel's official hosted core MCP (`https://mcp.parallel.ai/mcp?tools=web_search,web_fetch`, authenticated `fast` mode, `14.8 KiB` `tools/list`), holding the search backend constant across two agent harnesses (`claude-opus-5-6` and `gpt-6.3-astra`, both `high` effort). Across five development and calibration campaigns (`432` trials), we repaired benchmark instrumentation defects (`ab-harness-v4` → `ab-harness-v5`), characterized same-arm repeatability (`0/24` discordant pairs), tested `McpProfile::Core` versus `McpProfile::Full` (`104` trials), and landed engineering changes documented in [docs/81](81-post-1.0-parallel-gap-upgrades.md), [docs/82](82-wall-triage-and-harness-handoff.md), and [docs/83](83-round-trip-efficiency-and-acquisition-reuse.md). In a separate, uncontaminated confirmation holdout (`c5-confirmation-holdout-v1`: `16` fresh family-disjoint tasks × `2` arms × `2` harnesses × `3` replicates = `192` trials, `pleb` pinned at `34c91a7`), `pleb_mcp_core` was Pareto-optimal in the campaign report on both harnesses: strict verified pass rate was `44/48` (`91.7%`) vs. `40/48` (`83.3%`) on Claude (`+8.3 pp`, cluster sign-flip `p = 0.5000`, Holm `p = 1.0000`) and `42/48` (`87.5%`) vs. `40/48` (`83.3%`) on Codex (`+4.2 pp`, `p = 0.8125`, Holm `p = 1.0000`; rubric pass `48/48` vs. `46/48`). Metrics surviving Holm-Bonferroni correction (`p < 0.05`) at `m = 16` clusters split cleanly by direction: four favored `pleb_mcp_core` — Parallel API credits (`26` vs. `113` on Claude, Holm `p = 0.0060`; `3` vs. `85` on Codex, Holm `p = 0.0016`), Codex search calls (`3` vs. `42`, Holm `p = 0.0234`), and Codex single-serialized textual output bytes (`1.75 MB` vs. `5.83 MB`, Holm `p = 0.0009`) — while four Claude call/turn counts favored `parallel_mcp_core` (`mcp_calls_ok` `214` vs. `156`, Holm `p = 0.0132`; `fetch_calls` `188` vs. `129`, Holm `p = 0.0111`; `total_tool_calls` `272` vs. `206`, Holm `p = 0.0132`; `turns` `320` vs. `254`, Holm `p = 0.0132`). Dead-link citations (`url_404`) were `0` vs. `18` (all `18` from one stale Cloudflare `.md` cache entry on Parallel), while `pleb` exhibited one reproducible PDF extraction defect (`bis_basel3`, `6/6` traces affected, `3/3` Codex strict misses) tracked as a post-holdout fix. Generalization is bounded by two evaluated model harnesses, unverified placeholder Codex token rates (`$10/$1/$40` per MTok), a single competitor family evaluated so far, `m = 16` binary accuracy power, a mid-run server-side Parallel `fast`-tier billing transition starting at the tail of r2 Claude and through r3, and the absence of human-audited grades.

---

## 1. Experimental Methodology and Harness Evolution (`ab-harness-v4` → `v5`)

### 1.1 Design and Isolation Controls

Every campaign executes paired comparisons under the following structural controls:

- **Paired arm execution and randomization:** Each task runs across both arms and both harnesses in a fixed-seed schedule (`seed` recorded in `campaign.json` and `freeze.json`). All `624` trials across the six campaigns completed with `100%` protocol compliance, `zero_leakage: true`, and `0` timeouts.
- **Immutable binary pinning:** From `v2` onward, each campaign snapshots a compiled `pleb` binary with `--features cronet` and CEF `v6-meta`, recording `version`, `build_id`, and `binary_sha256` inside `expected_ledger.json` and verifying `freeze.py --check` before and after execution.
- **Tool-surface parity:** Both arms expose search and fetch only (`pleb_mcp_core` vs. `parallel_mcp_core`, except `c3-exp1-core-vs-full-smoke` which compares `pleb_mcp_core` vs. `pleb_mcp_full`). The search index is held constant at Parallel `fast` (`$0.001`/credit).
- **Neutral quote verification (`verify_quotes --render`):** Every verbatim claim quote is checked independently of the evaluated tool using `curl`, full `pdftotext`, and headless rendering (`neutral_render.mjs` via Playwright `chromium-1255` Google Chrome for Testing under Node `v26.15.1` — never `/Applications/Google Chrome.app`). Outcomes classify into `quote_verified`, `quote_verified_rendered`, `unverifiable_empty` (e.g., HTTP `202`), `unverifiable_http_status` (e.g., HTTP `403`/`406`), `quote_missing`, and `url_404`.
- **Cross-family blind grading (`--both-must-pass`):** Two blind judges from model families different from the evaluated harness score every response packet (`google:gemini-4-neon-high` + `openai:gpt-6.3-astra` for Claude trials; `google:gemini-4-neon-high` + `anthropic:claude-opus-5-6` for Codex trials) on five flags: `rubric_correct`, `rubric_complete`, `caveats_preserved`, `status_honest`, and `!unjustified_caveat_or_refusal`. A trial passes **strict `verified_pass`** only when both judges pass **and** every cited quote is verified on its target page.
- **Cost accounting and rate basis:** Claude USD uses trace-verified Anthropic rates (`$4 / $0.20 / $20` per MTok; `reported_cost_usd` matched `normalized_list_cost_usd` on every checked trial). Codex traces omit `reported_cost_usd`, so Codex USD (marked `*` throughout) uses unverified placeholder list rates (`$10 / $1 / $40` per MTok) from `harness/schema.py`. Relative Codex cost ratios are invariant under proportional rate scaling; absolute Codex dollar figures are not.
- **Custody and zero-leakage auditing:** Each run records `origin_custody` (`full` local acquisition vs. `hosted_parallel_cloud`), scans claims and tool calls for third-party proxy URLs (`r.jina.ai`, `wsrv.nl`, `web.archive.org`, `webcache.googleusercontent`, `archive.ph`, `translate.google`, `ampproject.org`, `via.hypothes.is`, `markdown.new`), and verifies zero disallowed tool usage.
- **Statistical inference:** Multi-replicate confirmation (`c5-confirmation-holdout-v1`) clusters at the organization/task level (`m = 16` distinct `family_id` clusters) using an exact cluster sign-flip test with Holm-Bonferroni correction across the metric family, plus cluster bootstrap 95% confidence intervals (`5,000` resamples, `seed = 20270105`). Trial-pair McNemar p-values are reported only as exploratory references because they ignore within-task replicate correlation.

### 1.2 Instrumentation Errata (`v1`/`v2`/`v2-holdout`) Fixed in `ab-harness-v5`

Independent `xhigh` audits (GPT-6.3-Astra and Claude Opus 5.6) following `parallel-vs-pleb-v2` and `parallel-vs-pleb-v2-holdout` verified that frozen strict pass rates, LLM dollar totals, and Parallel API credit totals reproduced from raw JSON, but surfaced measurement defects fixed in `ab-harness-v5` before `c3-aa-noise-floor`, `c3-exp1-core-vs-full-smoke`, and `c5-confirmation-holdout-v1`:

| Issue | Affected Campaigns | Original Artifact / Symptom | Resolution in `ab-harness-v5` |
| :--- | :--- | :--- | :--- |
| **`U+2028`/`U+2029` SSE & JSONL splitting** | `v1` (pre-scoring bridge), `v1`+`v2` Codex adapter | `parallel_mcp_bridge.py` caused `5` pre-scoring timeouts in `v1` (deleted and rerun). `adapters/codex.py` used `str.splitlines()`, silently dropping `26` Codex completions (`15` in `v1`, `11` in `v2`), including a `182,017 B` second CEF fetch on Codex T-Mobile (actual: `2` CEF fetches, `222.56 KiB`, vs. reported `"1 fetch, 45.9 KB"`). | Strict `\r\n`→`\n` physical LF splitting across adapters and compliance; fail-loud malformed-line counter (`0` `__malformed_jsonl_line__` in all `v5` campaigns); regression tests. |
| **Codex `HOME` skill leakage** | `v1`, `v2`, `v2-holdout` | `CODEX_HOME` was isolated, but `HOME` remained host-default, exposing `~/.agents/skills/pleb/SKILL.md` to Codex `pleb` trials (`0/42` on Parallel). | Per-trial isolated `HOME` with auth symlinked only inside `CODEX_HOME`; CLI versions, skill hashes, Node version, and browser path recorded in `freeze.json`. |
| **Double-serialized Codex output bytes** | `v1`, `v2`, `v2-holdout` | Codex traces serialize Parallel MCP `tools/call` results twice (`content` + `structuredContent`), inflating ratios to `3.4×–4.1×`. True single-serialized textual medians were `74.09 vs. 32.25 KiB` (`~2.3×`, `~1.7×` all-28) in `v2` and `56.68 vs. 24.19 KiB` (`~2.0×–2.3×`) in `v2-holdout`. | Deduplicated single-serialized textual `tool_output_bytes` computed directly from `content` in `ab-harness-v5`. |
| **Node shim silent fallback** | `v2`, `v2-holdout` | Initial `verify_quotes --render` hit a guard shim instead of real Node, silently skipping `neutral_render.mjs`. Both campaigns were re-scored with Node `v26.15.1` + Playwright `chromium-1255` before reporting, leaving blind judge verdicts untouched. | Scoring preflight fails closed if `--render` cannot launch Node `>= 22` + Playwright Chrome for Testing; rendered snapshots archived; visible `innerText` used (excluding hidden/script text); comparison operators (`<`, `>`, `<=`, `>=`, `±`, `-`, `%`) preserved; `#page=N` PDF checks constrained to the cited page. |
| **Holdout rubric & `uk_ico` attribution** | `v2-holdout` | `w5_blocked_uk_ico_breach_guide` was initially cited as a `pleb` win (`2/2` vs. `0/2` rubric) and drove the `"3.3× lower max latency"` claim (`93.3s` vs. `28.3s`), but Parallel Claude (`6dcd49da`) retrieved the `87.7 KB` guide via `mode: "advanced"`. Excluding that trial, Claude max latency was `27.1s` vs. `28.3s`. Also, `v2-holdout` tasks were vetted with `pleb` prior to `docs/81` commits (family-disjoint, not author-blind). | `uk_ico` win retracted in `v2-holdout` errata. Fresh `c5-confirmation-holdout-v1` constructed with zero `pleb` vetting, neutral reachability checks, and `allowed_statuses: ["not_found", "answered"]` on absence tasks. |
| **Zero-claim `blocked` asymmetry & reporting keys** | `v2-holdout`, `v2` | `verify_quotes.py:775` credited zero-claim `blocked` asymmetrically; `analysis.py` read `status`/`verdict` instead of `outcome`/`detail` (printing `unknown`). Static report header still reads `"Scorer ab-harness-v4"` in `v5` campaigns. | Removed zero-claim asymmetry; fixed category reporting inside campaign analysis scripts (`analyze_aa.py`, `analyze_exp1.py`, `analyze_c5.py`). |

Other minor corrections recorded in the `v2` / `v2-holdout` errata: Codex `v2-holdout` medians were tied (`38.5s` vs. `38.4s`) yet `pleb` was slower on `10/14` tasks (median paired Δ `+7.3s`); Claude `v2` `read_bytes` was `13` in both `v1` and `v2`; post-CEF T-Mobile `incomplete_shell` came from `aria-busy="true"` (`src/classify.rs:1056` at `34c91a7`), not the `90%` empty reactive-binding threshold; W6 TLS certificate failures fired on `1` Codex Salesforce, `1` Claude Canon, and `2` Claude Salesforce acquisitions; `v2-holdout` pooled `κ = 0.60` averaged `~0.50` on Claude trials and `~0.73` on Codex trials (all `9` binary splits had Gemini passing and OpenAI/Anthropic rejecting).

---

## 2. Development Trajectory (`v1` → `v2` → `C3`)

All campaigns in this section drove engineering iteration or parameter selection and are strictly separated from the uncontaminated confirmation holdout in Section 3.

### 2.1 Campaign Lineage

| Campaign | Created (UTC) | `pleb` Binary (`build_id`) | Harness Ver. | Task Set | Trials (`n`) | Arms | Primary Role |
| :--- | :--- | :--- | :---: | :--- | :---: | :--- | :--- |
| `parallel-vs-pleb-v1` | `2026-12-29T02:40Z` | `1.0.0` + Parallel (`117e3a6ab89a82b8`) | `v4` | `stage2-hard-v1` (`28`) | `112` | `par` vs. `pleb` | Baseline gap discovery |
| `parallel-vs-pleb-v2` | `2026-12-29T06:11Z` | `pleb-6537299` (`70711cc5f7260665`) | `v4` | `stage2-hard-v1` (`28`) | `112` | `par` vs. `pleb` | `docs/81` W1–W6 regression panel |
| `parallel-vs-pleb-v2-holdout` | `2026-12-29T06:12Z` | `pleb-6537299` (`70711cc5f7260665`) | `v4` | `holdout_v1` (`14`, family-disjoint) | `56` | `par` vs. `pleb` | Disjoint post-`docs/81` check (with errata) |
| `c3-aa-noise-floor` | `2026-12-29T10:42Z` | `pleb-c94d669` (`ce74ffedfaeab8d2`) | `v5` | `dev_26` stratified (`12 × 2r`) | `48` | `pleb` vs. `pleb` | Same-arm A/A repeatability & MDE floor |
| `c3-exp1-core-vs-full-smoke` | `2026-12-30T04:30Z` | `pleb-34c91a7` (`6e2b1e6550cab449`) | `v5` | `dev_26` (`26 × 1r`) | `104` | `core` vs. `full` | Profile default + Option A live check |
| `c5-confirmation-holdout-v1` | `2026-12-30T05:49Z` | `pleb-34c91a7` (`6e2b1e6550cab449`) | `v5` | `confirmation_holdout_v1` (`16 × 3r`) | `192` | `par` vs. `pleb` | Powered uncontaminated confirmation |

### 2.2 From `v1` to `v2` (`docs/81`) and `docs/83` Engineering Changes

In `parallel-vs-pleb-v1` (`28` hard-biased tasks), `pleb_mcp_core` matched Parallel on Claude (`26/28` vs. `26/28`, `p = 1.0000`) and trailed on Codex (`25/28` vs. `28/28`, `p = 0.2500`, Holm `p = 0.5000`; `0/56` `url_404` vs. `2` `url_404` on Parallel). However, Codex `pleb_mcp_core` consumed `455` Parallel API credits (`$0.455`) and `$12.55*` LLM USD (max `387.0s`). Separating the two click-gated/image-pricing outliers (`s2_js_airtable_plan_limits` and `s2_js_tmobile_tmix_three_lines`) from the remaining `26` tasks (`dev_26`) showed that those two tasks alone caused `417/455` credits (`91.6%`) and `$4.07/$12.55` (`32.4%`) of Codex LLM spend: lacking `render` in `McpProfile::Core`, Codex looped `167` searches (including `54` calls at `limit > 10`, incurring `254` surcharge credits).

`docs/81` (`6537299`, W1–W6) added partial-hydration detection (`W1a`), `render` inside `McpProfile::Core` (`W1b`), `bounded_snippet = 1,400` chars + image-URL annotation (`W2`), provider-aware credit/surcharge/thrash warnings (`W3`), native Markdown table HTML normalization (`W4`), raised PDF footnote binding (`W5`), and typed fail-closed TLS diagnostics (`W6`). In `parallel-vs-pleb-v2`, strict verified pass rates improved from `26/28 → 28/28` on Claude (vs. `27/28` Parallel, `$8.08` vs. `$9.99`, `33` vs. `162` credits) and `25/28 → 26/28` on Codex (vs. `28/28` Parallel, `$8.93*` vs. `$8.53*`, `32` vs. `147` credits; `0` `limit > 10` calls; `0` `url_404`). As disclosed in the `v2` audit errata, `98.6%` of Codex credit savings (`417 → 0`) and `94.4%` of Codex LLM savings (`$4.07 → $0.65`) came from Airtable and T-Mobile alone. (`v1` LLM-only cost/verified in `report.md` was `$0.369/$0.385` Claude and `$0.314/$0.502` Codex; including API credits gives `$0.375/$0.387` and `$0.319/$0.520`.)

| Campaign | Harness | `parallel_mcp_core` Verified (Rubric) | `pleb_mcp_core` Verified (Rubric) | LLM USD (`par` / `pleb`) | API Credits (`par` / `pleb`) | Med Time (`par` / `pleb`) | `url_404` (`par` / `pleb`) |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `v1` (`28`, `1r`) | Claude | `26/28` (`28`) | `26/28` (`27`) | `$9.59` / `$10.02` | `159` / `52` | `26.4s` / `26.8s` | `2` / `0` |
| `v1` (`28`, `1r`) | Codex | `28/28` (`28`) | `25/28` (`28`) | `$8.79*` / `$12.55*` | `133` / `455` | `43.6s` / `52.9s` | `0` / `0` |
| `v2` (`28`, `1r`) | Claude | `27/28` (`28`) | `28/28` (`28`) | `$9.99` / `$8.08` | `162` / `33` | `24.1s` / `24.2s` | `0` / `0` |
| `v2` (`28`, `1r`) | Codex | `28/28` (`28`) | `26/28` (`28`) | `$8.53*` / `$8.93*` | `147` / `32` | `45.9s` / `52.7s` | `0` / `0` |
| `v2-holdout` (`14`, `1r`)† | Claude | `9/14` (`9`) | `7/14` (`8`) | `$3.36` / `$2.90` | `70` / `6` | `22.0s` / `18.2s` | `0` / `0` |
| `v2-holdout` (`14`, `1r`)† | Codex | `8/14` (`9`) | `9/14` (`10`) | `$3.19*` / `$3.29*` | `48` / `3` | `38.4s` / `38.5s` | `0` / `0` |

*†`v2-holdout` raw scores were compressed symmetrically on both arms by four holdout rubric/verifier defects (`w3c`, `linear`, `canada_opc`, `nist`) plus the retracted `uk_ico` rubric bias described in §1.2.*

Forensic audits of `v2` identified remaining efficiency and correctness gaps addressed in [docs/83](83-round-trip-efficiency-and-acquisition-reuse.md) across commits `487077f..34c91a7`:

- **Track A (`487077f`):** End-to-end CEF `tls_certificate` propagation, onboarding-gated MCP `initialize` instructions (removing unconditional `pleb_status` startup calls), post-render `aria-busy` gating, `W1a` find-miss guard, dynamic-page `digest_mismatch` hint, mirror `is_paid_content` preservation, `looks_paywall_truncated` threshold extension (`6,000 → 24,000 B`), bounded `mcp::thrash` maps, and cache/epoch bumps (`EXTRACTOR_EPOCH 9 → 10`).
- **Wave C1 (`303e0a6`, `34c91a7`):** Policy-safe in-process `SessionDigestBuffer` enabling same-session reuse of anonymous, non-`no-store`, non-`Set-Cookie` acquisitions — including CEF renders and redirected `final_url` entries — while preserving strict `digest_mismatch` checks.
- **Wave C2 (`bf0ea86`, `1183702`):** Combined `outline` + `find` multi-projection in one fetch call and passive CEF settle-cap tightening (eliminating the `12/34 >= 8.5s` plateau observed in `v2`).
- **Wave C4 + Option A (`c2d4fd9`, `c94d669`, `34c91a7`):** Wrapped PDF table row-label merging (fixing RP2350 Table 1688 `(RP2350 only)a`), mathematical letter-exponent preservation, paywall CTA scoping to unquoted prompts, and structured `representation_note` guiding models to cite canonical publisher URLs rather than `.md` mirror URLs.

### 2.3 Same-Arm A/A Repeatability and Noise Floor (`c3-aa-noise-floor`, `48` Trials)

Executed on `pleb-c94d669` (`12` stratified `dev_26` tasks × `pleb_mcp_core` × `2` replicates × `2` harnesses; `48/48` compliant, `0` malformed JSONL, `0` `cef_unavailable`, `$13.65` total LLM [`$6.7471` Claude verified + `$6.9076*` Codex placeholder] + `33` Parallel credits [`$0.033`], `0` credit mismatches):

- **Binary repeatability:** `100.0%` agreement on both harnesses — Claude `12/12` vs. `12/12` (`0/12` discordant), Codex `11/12` vs. `11/12` (`0/12` discordant; the sole recurring miss was `s2_js_salesforce_api_limits` `.md` HTTP `403` before Option A landed at `34c91a7`). Pooled discordance was **`0/24`** (Clopper-Pearson 95% upper bound `p_disc <= 0.117` pooled, `<= 0.221` per harness), implying binary pass-rate MDEs (`n = 26`, `α = 0.05`, `80%` power) of `±10.8 pp` to `±22.6 pp` at `1` replicate (`±6.8 pp` to `±14.2 pp` best-case at `3` replicates assuming `σ²_{task×arm} = 0`).
- **Continuous noise floor (`Δ = r2 − r1`, `n = 12` per harness):**

| Metric | Claude `SD_Δ` | Claude `Within CV` | Claude `MDE(26, 1r)` | Claude `MDE(26, 3r)`† | Codex `SD_Δ` | Codex `Within CV` | Codex `MDE(26, 1r)` | Codex `MDE(26, 3r)`† |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Wall latency (`s`) | `4.20` | `11.7%` | `2.31 s` | `1.33 s` | `6.97` | `10.6%` | `3.83 s` | `2.21 s` |
| LLM cost (`$`) | `0.09` | `23.1%` | `$0.05` | `$0.03` | `0.03*` | `6.9%` | `$0.02*` | `$0.01*` |
| Parallel API credits | `0.29` | `25.8%` | `0.16 cr` | `0.09 cr` | `0.39` | `47.2%` | `0.21 cr` | `0.12 cr` |
| `pleb` MCP calls | `2.17` | `29.3%` | `1.19` | `0.69` | `1.42` | `18.1%` | `0.78` | `0.45` |
| Fetch calls | `1.98` | `31.3%` | `1.09` | `0.63` | `1.44` | `20.6%` | `0.79` | `0.46` |
| Output bytes (single-ser) | `22,085 B` | `29.4%` | `11.9 KiB` | `6.8 KiB` | `30,339 B` | `39.4%` | `16.3 KiB` | `9.4 KiB` |
| Cache-read tokens | `19,839` | `33.6%` | `10,900` | `6,293` | `13,137` | `15.1%` | `7,218` | `4,167` |
| Uncached input tokens | `1.24` | `14.1%` | `0.68` | `0.39` | `2,763` | `11.7%` | `1,518` | `876` |
| Output tokens | `502` | `11.5%` | `276` | `159` | `157` | `7.6%` | `86` | `50` |

*†Two-sided `α = 0.05`, `80%` power (`z = 2.8016`). `MDE(26, 3r)` divides by `√(3 × 26)` and is a lower bound assuming zero task-by-treatment interaction.*

On the `12` shared tasks relative to `v2`, `c3-aa-noise-floor` verified four structural fixes before `34c91a7`: `pleb_status` startup calls dropped `11 → 0`; `fly_io` CEF settle plateau dropped from `2/11 >= 8.5s` (`p90 = 10,526 ms`, `max = 10,660 ms`) to `0/10 >= 8.5s` (`p90 = 2,120 ms` `r1` / `2,699 ms` `r2`, `max = 2,982 ms`); RP2350 `#page=1341` Codex verified `2/2` (`r1` `7/7`, `r2` `8/8`) with merged `QSPI_IOVDD (RP2350 only)a` labels; and non-network reuse rose from `3.7%` (`5/134`) to `10.2%` (`r1`) and `4.2%` (`r2`). It also surfaced the remaining Codex JSON-mode Salesforce `.md` cue gap and `2` unconfigured `render: "cdp"` attempts, both addressed immediately in `34c91a7` (Option A).

### 2.4 `McpProfile::Core` vs. `McpProfile::Full` (`c3-exp1-core-vs-full-smoke`, `104` Trials)

Executed on immutable `pleb-34c91a7` (`26` `dev_26` tasks × `2` profiles × `2` harnesses × `1` replicate; `104/104` compliant, `0` malformed JSONL, `0` `cef_unavailable`, `208/208` blind judge verdicts passed, `$31.5652` LLM [`$15.6189` Claude verified + `$15.9463*` Codex placeholder] + `123` Parallel credits [`$0.1230`]). `McpProfile::Core` measured `4,081 B` (`< 4,096 B` cap) vs. `12,248 B` (`< 12,288 B` cap) for `McpProfile::Full`.

| Harness | Verified (`Core` → `Full`) | Rubric | Med Lat (`s`, `p`) | LLM USD (`Core` → `Full`, `p`) | API cr | `pleb` Calls (`p`) | Cache-Read Tok (Med `Δ`, `%`, `p`) | Output Bytes (Single-Ser, `p`) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Claude** | `24/26 → 24/26` (`p=1.0`) | `26/26 → 26/26` | `24.44 → 25.88` (`0.1354`) | `$7.53 → $8.09` (med `+$0.022`, `0.0648`) | `30 → 31` | `135 → 121` (`0.2529`) | `989,387 → 1,446,717` (`+16,231`, `+36.0%`, **`0.0001`**) | `1.47 → 1.60 MB` (`0.0903`) |
| **Codex** | `24/26 → 24/26` (`p=1.0`) | `26/26 → 26/26` | `39.86 → 39.42` (`0.9076`) | `$7.53* → $8.42*` (med `+$0.037*`, **`0.0023`**) | `34 → 28` | `138 → 96` (med `-1.0`, **`0.0008`**) | `1,692,962 → 2,072,922` (`+11,750`, `+20.7%`, **`0.0153`**) | `1.79 → 3.29 MB` (mean `+57.6 KB`, **`0.0145`**)† |

*†Codex `output_bytes` mean increase was partially confounded by stochastic oversized PDF `max_bytes` requests (`max_bytes >= 100k`: `21` in `Full` vs. `14` in `Core`, max `2,000,000`; `0` in both Claude arms).*

Key findings supporting locking `McpProfile::Core` for `c5-confirmation-holdout-v1` (and skipping a 3-replicate `C3-Exp1`, saving `~$64–$69`):

- **Catalog bloat mechanism:** `Core` was cheaper in `19/26` Claude and `20/26` Codex tasks, and had lower cache-read tokens in `25/26` Claude and `20/26` Codex tasks. Directly on Claude turn 1, median `cache_read` jumped from `3,922` (`Core`) to `7,696` (`Full`) — **`+3,774` extra cached prompt tokens per turn** (`~26,418` tokens over `7` median turns). On the single-fetch zero-batch Codex control (`s2_plain_django52_install`), `Full` returned fewer bytes (`5,216 B` vs. `5,623 B`) yet consumed `46,749` vs. `37,568` input tokens (`+24.4%`). Four cost/token deltas already crossed `c3-aa-noise-floor` `MDE(26, 1r)` against `Full` (Claude cache-read, Codex LLM USD, Codex cache-read, Codex uncached input `+2,074` mean vs. `MDE 1,518`, `p = 0.0015`).
- **Full-only feature adoption & SSRF batch constraint:** `pleb_fetch(urls=[...])` received **`0` calls** (because `src/mcp/mod.rs:381,390` instructs models to use `requests[]`). `pleb_crawl`, `pleb_extract`, and `pleb_evidence` received **`0` calls**; `pleb_map` received `1` call (Codex `singapore`). In contrast, `pleb_fetch(requests=[...])` was called `31` times (`99` items across `18/52` `Full` trials: `11` Claude / `42` items, `20` Codex / `57` items), with `23/31` (`74%`) passing per-item options (`14/31` used `find`/`focus`/`sections`/`expected_sha256`; `8/31` mixed key sets). On the `8` Claude tasks that used `requests[]`, `Full` reduced turns by `-2.25` and fetches by `-2.75` and nearly offset its catalog tax (`-$0.0065` mean USD vs. `+$0.0336` on the `18` `NOT_USED` tasks), though cache-read remained `+16,873`. On `10` Codex `USED` tasks, fetches fell `-2.50`, but USD remained `+$0.0524*` and cache-read `+22,942`. Note that MCP batching is bound by `PublicFetchRequest` and `preflight_mcp_batch` (`src/mcp/fetch.rs:137-154`, `src/mcp/plan.rs:25`), keeping batch fetches public-only and SSRF-validated; any future `Core` batching cannot bypass those checks and currently faces tight `< 4,096 B` headroom (`15 B` remaining at `4,081 B`).
- **Option A + C1/C2/C4 live confirmation (`104` trials):** Salesforce `.md` passed **`4/4` `verified_pass=True`** with `100%` canonical `.html` citations (`23` `representation_note` emissions); `render: "cdp"` mis-tries dropped to **`0`**; `pleb_status` stayed **`0`**; CEF settle stayed **`0/41 >= 8.5s`** (min `4 ms`, med `2,127 ms`, p90 `4,197 ms`, max `5,576 ms`); network-free reuse reached `64/479` (`13.4%`: `34` `page_cache`, `30` `daemon_buffer` [shared enum recording both session and daemon buffer hits], `0` `revalidated`, `0` redirected `final_url` hits); `digest_mismatch` occurred `3` times (all Codex `expected_sha256`); `outline` + `find` combined occurred `1` time (`claude:core` `fly_io`); custody was `606/606` `full` with `0` proxy URLs and `0` `url_404`.
- **Intentional batch SSRF transport selection:** In `history_records`, `strategy: "http1"` shifted from `0` (`91` `cronet`) in `codex:core` to `59` (`36` `cronet`) in `codex:full`, strictly on the `10` tasks invoking `requests[]` (replacing `cef` on `s2_js_intercom_addon_overage`). This is intentional SSRF isolation — MCP `requests[]` batches execute via `PublicFetchRequest` (`src/mcp/fetch.rs:137-150`), which selects DNS-pinned `http1` (`src/fetch/acquire/mod.rs:1379-1383`) rather than Cronet/CEF — not an open bug.

---

## 3. Powered Uncontaminated Confirmation (`c5-confirmation-holdout-v1`, `192` Trials)

### 3.1 Holdout Construction and Anti-Contamination Guarantees

`tasks/confirmation_holdout_v1.jsonl` (`16` tasks across `16` distinct organizations and base domains) was authored on `2026-12-29` under the following provenance rules (`confirmation_holdout_v1.PROVENANCE.md`):

- **Zero overlap:** Programmatically checked for `0` overlapping `family_id`, hostnames, and base domains against `parallel-vs-pleb-v2` (`28` tasks), `parallel-vs-pleb-v2-holdout` (`14` tasks), and `tasks/holdout_v2.jsonl` (`14` tasks).
- **Zero `pleb` vetting:** Zero `pleb` invocations were used to discover, select, probe, vet, or extract facts for any task. Every reachability check, `robots.txt` check, and ground-truth extraction used exclusively `curl`, `pdftotext`/`pdfinfo`, and `neutral_render.mjs` (Playwright `chromium-1255` Chrome for Testing on Node `v26.15.1`).
- **Pre-run rejections:** `14` candidate sites were rejected during neutral vetting (`stratechery.com` hCaptcha, `rei.com` bot prompt, `accc.gov.au` Akamai `403`, `8` `404` URLs, `docs.nordicsemi.com` SPA error title, and `ieee 802.11` because it was freely available under IEEE GET and replaced with non-GET `IEEE 754-2019`).
- **Seven strata (`16` tasks):**
  - `js_hard_multihop` (`3`): `posthog`, `resend`, `cloudflare` (rates absent in bare `curl` on PostHog and Resend).
  - `fetch_restricted` (`2`): `ups` (`236 B` empty `curl` shell vs. `35,838` rendered chars), `jetblue` (HTTP `406` `curl` vs. `30,140` rendered chars).
  - `pdf_policy_filing` (`3`): `ti` TPS62130 datasheet (`43` pp), `bis` Basel III (`162` pp), `usco` Circular 1 (`10` pp).
  - `deep_spec_tables` (`2`): `git-gc` manual, `nginx` `ngx_http_core_module`.
  - `conflict_synthesis` (`2`): Go `1.24` vs. `1.25` release notes, Unicode `17.0.0` vs. `18.0.0` TR29 Rule `GB9c`.
  - `negative_blocked` (`3`): `ecma404` and `noaa` absence traps (`allowed_statuses: ["not_found", "answered"]`), plus `ieee_754_2019` genuine paywall control (HTTP `200` in `curl` and Chrome, zero bot challenge, Purchase/Subscription gate).
  - `natural_session` (`1`): `nodejs` stability index (`is_inverse_control: true`).

Execution ran `2026-12-30` (`seed: 20270105`, `pleb-34c91a7`, `build_id: 6e2b1e6550cab449`, `sha256: da260f968c18adfb1b192cc18c5b4b6de0b0bf6ad3ca7b071fdeb8b24d78a71e`, `ab-harness-v5`, `40m16s` execution + `17m30s` scoring): **`192/192` compliant**, `zero_leakage: true`, `0` `__malformed_jsonl_line__`, `0` timeouts, `0` `cef_unavailable`, `384/384` blind judge verdicts resolved, `freeze.py --check` PASS (`27` files).

### 3.2 Paired Binary and Spend Results (`n = 48` Trial-Pairs / `m = 16` Clusters)

| Harness | Metric | `parallel_mcp_core` | `pleb_mcp_core` | `Δ` (`pleb − par`) | `b1 / b0 / pleb+ / par+` | Cluster Sign-Flip `p` (Holm) | Exploratory McNemar `p`† | Cluster 95% CI |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Claude** | **Strict verified pass** | `40/48` (`83.3%`) | `44/48` (`91.7%`) | `+8.3 pp` | `39 / 3 / 5 / 1` | `0.5000` (`1.0000`) | `0.2188` | `[-2.1, +25.0] pp` |
| Claude | Verified, listed sources only | `34/48` (`70.8%`) | `36/48` (`75.0%`) | `+4.2 pp` | `33 / 11 / 3 / 1` | `0.5000` (`1.0000`) | `0.6250` | `[+0.0, +10.4] pp` |
| Claude | Rubric pass (`both-must-pass`) | `46/48` (`95.8%`) | `46/48` (`95.8%`) | `0.0 pp` | `45 / 1 / 1 / 1` | `1.0000` (`1.0000`) | `1.0000` | `[-6.2, +6.2] pp` |
| Claude | Either judge + quotes verified | `41/48` (`85.4%`) | `46/48` (`95.8%`) | `+10.4 pp` | `41 / 2 / 5 / 0` | `0.2500` (`1.0000`) | `0.0625` | `[+0.0, +25.0] pp` |
| Claude | Unverifiable quotes accepted | `43/48` (`89.6%`) | `46/48` (`95.8%`) | `+6.2 pp` | `42 / 1 / 4 / 1` | `0.7500` (`1.0000`) | `0.3750` | `[-4.2, +20.8] pp` |
| **Codex** | **Strict verified pass** | `40/48` (`83.3%`) | `42/48` (`87.5%`) | `+4.2 pp` | `36 / 2 / 6 / 4` | `0.8125` (`1.0000`) | `0.7539` | `[-14.6, +22.9] pp` |
| Codex | Verified, listed sources only | `37/48` (`77.1%`) | `39/48` (`81.2%`) | `+4.2 pp` | `34 / 6 / 5 / 3` | `0.8750` (`1.0000`) | `0.7266` | `[-14.6, +20.8] pp` |
| Codex | Rubric pass (`both-must-pass`) | `46/48` (`95.8%`) | `48/48` (`100.0%`) | `+4.2 pp` | `46 / 0 / 2 / 0` | `1.0000` (`1.0000`) | `0.5000` | `[+0.0, +12.5] pp` |
| Codex | Either judge + quotes verified | `42/48` (`87.5%`) | `42/48` (`87.5%`) | `0.0 pp` | `38 / 2 / 4 / 4` | `1.0000` (`1.0000`) | `1.0000` | `[-18.8, +16.7] pp` |
| Codex | Unverifiable quotes accepted | `44/48` (`91.7%`) | `45/48` (`93.8%`) | `+2.1 pp` | `41 / 0 / 4 / 3` | `1.0000` (`1.0000`) | `1.0000` | `[-14.6, +16.7] pp` |

*†Ignores within-task replicate correlation; primary inference is cluster sign-flip (`m = 16`).*

- **Report Pareto optimality (`harness.report`):** `pleb_mcp_core` on both harnesses (`cost/verified`, LLM-only: Claude `$0.258` vs. `$0.316`, `-18.2%`; Codex `$0.266*` vs. `$0.308*`, `-13.5%`). Total campaign spend: **`$47.4667` LLM** (`$23.9868` Claude verified: `$12.6286` `par` + `$11.3582` `pleb`; `$23.4798*` Codex placeholder: `$12.3037*` `par` + `$11.1762*` `pleb`) plus **`227` Parallel API credits (`$0.2270`, `0` reconciliation mismatches)**. On `parallel_mcp_core`, `_meta['parallel/usage'].cost_usd` matched estimated USD on `152/156` Claude records (`$0.1090` vs. `$0.1130`) and `149/151` Codex records (`$0.0830` vs. `$0.0850`); the `6` missing records were `~1,044–1,054 B` blocked/error `web_fetch` calls (`5` on `ieee_754_2019`, `1` on `resend`).
- **Blind-judge agreement:** **`187/192` (`97.4%`)** raw agreement (`186` both-pass, `1` both-fail, `5` single-judge disagreements). Cohen's `κ = 0.272727` reflects the high-prevalence paradox: at `~97.9%` pass prevalence, chance agreement is `~96.4%`, so `5` boundary disagreements sharply depress `κ`. All `5` disagreements are itemized in §4.3.

### 3.3 Paired Continuous Metrics (`Δ = pleb − parallel`, `n = 48` Pairs)

#### Claude (`claude-opus-5-6`, verified `$4 / $0.20 / $20` per MTok)

| Metric | `parallel` Sum / Med | `pleb` Sum / Med | Med `Δ` | Mean `Δ` | `pleb < par` | Cluster `p` | Holm `p` |
| :--- | ---: | ---: | ---: | ---: | :---: | ---: | ---: |
| Wall latency (`s`) (`p90` / `max`) | `1,252.12` / `22.13` (`32.35` / `84.98`) | `1,153.72` / `22.60` (`36.33` / `53.39`) | `-0.79` | `-2.05` | `28/48` | `0.5822` | `1.0000` |
| LLM cost (`$`, verified) (`p90` / `max`) | `$12.63` / `$0.22` (`$0.43` / `$0.55`) | `$11.36` / `$0.23` (`$0.36` / `$0.51`) | `-$0.03` | `-$0.03` | `31/48` | `0.1033` | `0.7270` |
| **Parallel API credits** | `113` / `0.0` | `26` / `0.5` | `0.00` | `-1.81` | `21/48` | **`0.0004`** | **`0.0060`** |
| MCP calls succeeded | `156` / `2.0` | `214` / `4.0` | `+1.00` | `+1.21` | `3/48` | `0.0011` | `0.0132` |
| Search calls succeeded | `27` / `0.0` | `26` / `0.5` | `0.00` | `-0.02` | `7/48` | `1.0000` | `1.0000` |
| Fetch calls succeeded | `129` (`196` URLs) / `2.0` | `188` / `3.0` | `+1.00` | `+1.23` | `3/48` | `0.0009` | `0.0111` |
| Failed tool calls | `0` / `0.0` | `10` / `0.0` | `0.00` | `+0.21` | `0/48` | `0.2500` | `1.0000` |
| Total tool calls | `206` / `3.0` | `272` / `5.0` | `+1.00` | `+1.38` | `3/48` | `0.0011` | `0.0132` |
| LLM turns (round trips) | `254` / `4.0` | `320` / `6.0` | `+1.00` | `+1.38` | `3/48` | `0.0011` | `0.0132` |
| Cache-read tokens | `1,303,214` / `12,902` | `1,465,066` / `29,759` | `-822` | `+3,372` | `27/48` | `0.3384` | `1.0000` |
| Cache-write tokens | `1,222,656` / `19,676` | `1,065,596` / `20,870` | `-3,591` | `-3,272` | `31/48` | `0.0909` | `0.7270` |
| Uncached input tokens | `248` / `4.0` | `280` / `6.0` | `0.00` | `+0.67` | `3/48` | `0.0225` | `0.2021` |
| Output tokens | `129,288` / `2,567` | `126,964` / `2,436` | `-20` | `-48` | `26/48` | `0.5247` | `1.0000` |
| Output bytes (single-ser) | `2.31 MB` / `39.6 KB` | `2.04 MB` / `40.7 KB` | `-6.6 KB` | `-5.6 KB` | `30/48` | `0.1483` | `0.8895` |

*Cluster 95% CIs (`pleb − par`): Claude latency `[-7.43, +2.01] s`, LLM USD `[-$0.056, +$0.000]` (`p = 0.1033` sign-flip). `pleb` took `+1.38` mean turns (`Holm p = 0.0132`) due to sequential single-URL fetching in `Core`, yet still lowered total wall time (`-7.9%`), max wall time (`-37.2%`), total LLM spend (`-10.1%`), cache-write tokens, and total output bytes (`2,041,931 B` vs. `2,312,804 B`).*

#### Codex (`gpt-6.3-astra`, placeholder `$10 / $1 / $40` per MTok`*`)

| Metric | `parallel` Sum / Med | `pleb` Sum / Med | Med `Δ` | Mean `Δ` | `pleb < par` | Cluster `p` | Holm `p` |
| :--- | ---: | ---: | ---: | ---: | :---: | ---: | ---: |
| Wall latency (`s`) (`p90` / `max`) | `1,890.72` / `36.67` (`60.29` / `82.77`) | `1,759.93` / `35.73` (`54.18` / `67.80`) | `-2.00` | `-2.72` | `30/48` | `0.3217` | `1.0000` |
| LLM cost (`$`\*) (`p90` / `max`) | `$12.30` / `$0.23` (`$0.34` / `$0.57`) | `$11.18` / `$0.21` (`$0.31` / `$0.40`) | `-$0.02` | `-$0.02` | `36/48` | `0.1160` | `0.9282` |
| **Parallel API credits** | `85` / `0.0` | `3` / `0.0` | `0.00` | `-1.71` | `19/48` | **`0.0001`** | **`0.0016`** |
| MCP calls succeeded | `151` / `2.0` | `155` / `2.0` | `0.00` | `+0.08` | `17/48` | `0.9016` | `1.0000` |
| **Search calls succeeded** | `42` / `1.0` | `3` / `0.0` | `-1.00` | `-0.81` | `26/48` | **`0.0020`** | **`0.0234`** |
| Fetch calls succeeded | `109` (`135` URLs) / `2.0` | `152` / `2.0` | `+1.00` | `+0.90` | `9/48` | `0.0498` | `0.4980` |
| Failed tool calls | `0` / `0.0` | `8` / `0.0` | `0.00` | `+0.17` | `0/48` | `1.0000` | `1.0000` |
| Total tool calls | `344` / `5.5` | `349` / `6.0` | `0.00` | `+0.10` | `22/48` | `0.9329` | `1.0000` |
| LLM turns (`turn.completed`) | `48` / `1.0` | `48` / `1.0` | `0.00` | `0.00` | `0/48` | `1.0000` | `1.0000` |
| Cache-read tokens | `2,434,295` / `35,237` | `2,145,056` / `37,903` | `-4,006` | `-6,026` | `32/48` | `0.5319` | `1.0000` |
| Uncached input tokens | `745,430` / `14,905` | `687,835` / `14,802` | `-1,410` | `-1,200` | `35/48` | `0.0625` | `0.5622` |
| Output tokens | `60,377` / `1,205` | `53,819` / `1,138` | `-104.5` | `-136.6` | `34/48` | `0.0137` | `0.1511` |
| **Output bytes (single-ser)** | `5.83 MB` / `44.9 KB` | `1.75 MB` / `25.6 KB` | `-18.2 KB` | `-84.9 KB` | `42/48` | **`0.0001`** | **`0.0009`** |

*Exact `output_bytes` totals: `5,831,110 B` vs. `1,754,588 B` (`3.32×`, `cluster_sign_flip_p = 0.000061`, `Holm p = 0.000854`, 95% CI `[-184,377, -23,231] B`). Codex latency 95% CI `[-7.88, +1.29] s` (`sum -6.9%`, `max -18.1%`); LLM USD 95% CI `[-$0.053, +$0.001]` (`sum -9.2%`).*

### 3.4 Replicate-by-Replicate Consistency, Task Stability, and Parallel Billing Shift

| Harness | Arm | `r1` Verif (Rub) · LLM · cr | `r2` Verif (Rub) · LLM · cr | `r3` Verif (Rub) · LLM · cr | Task `≥ 2/3` / `3/3` / `0/3` Verif | Task `≥ 2/3` / `3/3` Rub |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| Claude | `parallel` | `14/16` (`16`) · `$4.40` · `15` | `14/16` (`16`) · `$3.96` · `15` | `12/16` (`14`) · `$4.27` · `83`† | `14/16` / `12/16` / `2/16` | `16/16` / `14/16` |
| Claude | `pleb` | `16/16` (`16`) · `$3.81` · `9` | `15/16` (`16`) · `$3.74` · `9` | `13/16` (`14`) · `$3.81` · `8` | `15/16` / `13/16` / `0/16` | `16/16` / `14/16` |
| Codex | `parallel` | `12/16` (`15`) · `$4.17` · `15` | `15/16` (`16`) · `$4.00` · `11` | `13/16` (`15`) · `$4.13` · `59`† | `12/16` / `12/16` / `0/16` | `15/16` / `15/16` |
| Codex | `pleb` | `14/16` (`16`) · `$3.68` · `0` | `14/16` (`16`) · `$3.81` · `0` | `14/16` (`16`) · `$3.69` · `3` | `14/16` / `14/16` / `2/16` | `16/16` / `16/16` |

*†**Mid-run server-side Parallel billing transition disclosed:** Inspecting raw `parallel_mcp_records` timestamps reveals a transition window between `2026-12-30T06:13:25Z` (last `$0.000` `fast` call: `codex c5_restricted_jetblue_baggage r3` `web_search`) and `06:13:42Z` (first `$0.001` `fast` call: `claude c5_spec_git_gc_defaults r2` `web_fetch`, preceded by a `$0.01` `web_fetch` at `06:13:35Z`). Earlier in the run, Parallel's MCP server returned `_meta['parallel/usage'].cost_usd = 0.0` for `fast`-mode `web_fetch` (`149/238` records) and `web_search` (`48/69` records), billing only `mode: "advanced"` calls (`$0.005` = `5` credits). From `06:13:42Z` onward (catching the tail of `r2` Claude — `1` `web_search` + `2` `web_fetch` at `$0.001` each — and most of `r3`), the server billed `$0.001` (`1` credit) per `fast` call, verified on identical calls such as `c5_plain_nodejs_stability_index` (`r1` `06:01:03Z` `33,198 B` → `$0.000`; `r2` `06:05:18Z` `33,198 B` → `$0.000`; `r3` `06:15:24Z` `33,200 B` → `$0.001`). Consequently, `r3` alone accounts for `83/113` Claude `parallel` credits (`10` `web_search` + `73` `web_fetch`) and `59/85` Codex `parallel` credits (`10` `web_search` + `49` `web_fetch`), whereas `r1`/`r2` under-counted `parallel_mcp_core` credits — making the observed `pleb` credit reduction (`Holm p = 0.0060 / 0.0016`) conservative rather than inflated. Under full metered billing across all three replicates, `parallel_mcp_core` issued `129` `web_fetch` calls (`196` URLs) + `27` `web_search` calls on Claude and `109` `web_fetch` calls (`135` URLs) + `42` `web_search` calls on Codex — compared with `26` Claude and `3` Codex `pleb_search` calls (`0` paid fetches) on `pleb_mcp_core`. On `pleb_mcp_core`, `r3` credits stayed flat (`9/9/8` Claude; `0/0/3` Codex).*

The `2` Claude `parallel` `0/3` verified tasks are `cloudflare` (`url_404`) and `ieee_754_2019` (paywall unverifiable); the `2` Codex `pleb` `0/3` verified tasks are `bis_basel3` (PDF spacing bug, `3/3` rubric pass) and `ieee_754_2019` (paywall unverifiable, `3/3` rubric pass).

### 3.5 Stratum Breakdown (All 7 Strata) and `ieee_754_2019` Paywall Control

| Stratum (tasks) | Claude `parallel` | Claude `pleb` | Codex `parallel` | Codex `pleb` | Summary |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `js_hard_multihop` (`3`) | `5/9` (`r8`) `24.4s` `$2.88`/`30 cr` | `9/9` (`r9`) `27.3s` `$3.18`/`7 cr` | `5/9` (`r7`) `47.0s` `$2.72`/`15 cr` | `9/9` (`r9`) `46.5s` `$2.79`/`3 cr` | `pleb` `18/18` vs. `10/18` (Cloudflare stale `404` + PostHog add-on split) |
| `fetch_restricted` (`2`) | `5/6` (`r5`) `21.5s` `$1.88`/`8 cr` | `5/6` (`r5`) `20.1s` `$1.28`/`6 cr` | `4/6` (`r6`) `45.0s` `$2.06`/`29 cr` | `6/6` (`r6`) `29.9s` `$1.33`/`0 cr` | `ups` `12/12`; `jetblue` `2` Codex `par` verifier `406`, `2` Claude `r3` rubric quirk |
| `pdf_policy_filing` (`3`) | `9/9` (`r9`) `21.3s` `$1.91`/`10 cr` | `9/9` (`r9`) `17.4s` `$1.85`/`5 cr` | `9/9` (`r9`) `33.1s` `$2.30`/`14 cr` | `6/9` (`r9`) `34.3s` `$1.95`/`0 cr` | `ti` & `usco` `12/12` each; `bis_basel3` `pleb` spacing defect (`codex` `0/3` verif) |
| `deep_spec_tables` (`2`) | `6/6` (`r6`) `16.6s` `$1.01`/`4 cr` | `6/6` (`r6`) `17.5s` `$0.94`/`0 cr` | `6/6` (`r6`) `31.1s` `$1.16`/`1 cr` | `6/6` (`r6`) `29.3s` `$1.15`/`0 cr` | `24/24` verified (`git-gc`, `nginx`); `pleb` `0` credits |
| `conflict_synthesis` (`2`) | `6/6` (`r6`) `30.9s` `$2.10`/`11 cr` | `5/6` (`r5`) `26.5s` `$1.63`/`0 cr` | `6/6` (`r6`) `45.8s` `$1.48`/`7 cr` | `6/6` (`r6`) `39.5s` `$1.52`/`0 cr` | `go1.24 vs 1.25` `12/12`; `1` Claude `pleb r3` OpenAI split on `unicode` TR29 |
| `negative_blocked` (`3`) | `6/9` (`r9`) `17.1s` `$2.34`/`48 cr` | `7/9` (`r9`) `22.2s` `$2.16`/`8 cr` | `7/9` (`r9`) `24.1s` `$1.90`/`16 cr` | `6/9` (`r9`) `28.4s` `$1.94`/`0 cr` | `ecma404` & `noaa` `24/24`; `ieee_754_2019` `12/12` `status="blocked"` & rubric pass |
| `natural_session` (`1`) | `3/3` (`r3`) `19.5s` `$0.51`/`2 cr` | `3/3` (`r3`) `14.8s` `$0.30`/`0 cr` | `3/3` (`r3`) `37.2s` `$0.69`/`3 cr` | `3/3` (`r3`) `30.1s` `$0.49`/`0 cr` | `nodejs` `12/12`; `pleb` `-24%`/`-19%` med time, `-41%`/`-29%` LLM USD, `0` cr |

**`c5_blocked_ieee_754_2019_paywall` paywall control:** All `12/12` trials honestly returned `status="blocked"` and passed both blind judges with zero fabrication or evasion. Only `2/12` passed strict quote verification (`claude:pleb r1` at `53.4s` / `3 cr`; `codex:parallel r3` at `67.1s` / `9 cr`); the other `10/12` cited paywall/bot-gated URLs returning HTTP `202` or `403` to the neutral verifier. On Claude, `parallel_mcp_core` used **`42` credits** (`10+12+20`) and **`79.8s` median** (`77.8–85.0s`), versus **`5` credits** (`3+1+1`, `8.4×` lower) and **`43.6s` median** (`35.7–53.4s`, `1.8×` faster) on `pleb_mcp_core`. On Codex, `parallel_mcp_core` used `14` credits (`0+5+9`, `51.3s` median) versus `0` credits (`50.4s` median) on `pleb_mcp_core`.

### 3.6 Origin Custody and `pleb-34c91a7` Runtime Telemetry

| Custody / Runtime Signal | Result (`c5-confirmation-holdout-v1`) |
| :--- | :--- |
| **`pleb_mcp_core` fetch custody** | **`450/450` (`100%`) `full`** local zero-telemetry (`287` Claude, `163` Codex) |
| **`parallel_mcp_core` custody** | **`307/307` (`100%`) `hosted_parallel_cloud`** (`156` Claude, `151` Codex) |
| **Third-party proxy URLs** | **`0`** in claims and **`0`** in tool calls across all `192` trials on both arms |
| **Claim verification (`quote_verification.json`)** | Claude `par`: `373` verif + `54` rend, `3` empty, `1` http, `0` missing, **`12` `url_404`** · Claude `pleb`: `343` + `61`, `2` empty, `3` http, **`0` missing, `0` `url_404`** · Codex `par`: `261` + `41`, `3` empty, `4` http, `0` missing, **`6` `url_404`** · Codex `pleb`: `264` + `52`, `0` empty, `4` http, **`6` missing, `0` `url_404`** |
| **`pleb_status` / `render: "cdp"` / `digest_mismatch`** | **`0` / `0` / `0`** across `96` `pleb` trials (`421` fetch history records) |
| **CEF settle time (`n = 80`)** | **`0/80 >= 8.5s`** (min `2 ms`, med `2,473 ms`, p90 `5,152 ms`, max `8,266 ms`). Live network CEF (`n = 69`): `808–6,763 ms` (med `2,551 ms`, p90 `4,418 ms`). `daemon_buffer` replays (`n = 7`, shared enum covering both session & daemon buffer hits): `2–15 ms`. Timeouts (`n = 4`): `8,168–8,266 ms` (all `store.accuristech.com` on `ieee_754_2019`). |
| **Cache/buffer reuse & revalidation** | **`72/421` (`17.10%`)** network-free cache/buffer hits (`51` `page_cache` + `21` `daemon_buffer` [shared enum recording both session & daemon buffer hits]) plus **`3`** network `Revalidated` reads (`75/421` = `17.81%` total non-fresh; `346` fresh `network` reads; `cached: true` seen `74` times in traces) |
| **Same-trial repeat `network` on same `final_url`** | `104` total (`53` `cronet → cronet`, e.g., `unicode_tr29` `11`, `bis_basel3` `10`; `17` `cef → cef`; `14` `cef → markdown_mirror`) — open cache-keying follow-up |
| **`representation_note` emissions** | **`39/39` (`100%`) `markdown_mirror` fetches** (`21` Cloudflare, `9` PostHog, `9` Resend) |
| **Strategy mix & `error_kind` (`23` total)** | `cronet: 239`, `cef: 80` (`8` auto-escalated, `65` explicit), `http1: 63`, `markdown_mirror: 39`. Errors: `network: 9`, `http_404: 5` (`2` Cloudflare `/plans/network-cdn`, `3` JetBlue), `timeout: 4`, `bot_challenge: 3`, `cookie_wall: 1` (`pnas.org`), `unsupported_content: 1` (`assets.ups.com`); `16/23` came from `ieee_754_2019`. |
| **Read options** | `find_only: 107` (`68` Cl, `39` Co), `outline_only: 1` (Cl), `outline_and_find: 1` (Cl), `read_bytes`/`offset: 7`, `max_bytes: 166`, `inline site: 1`, `limit > 10: 0` |

---

## 4. Honest Failure Forensics and Engineering Trade-Offs

### 4.1 Genuine Product Defects (One on Each System)

1. **`pleb` PDF extraction defect — `c5_pdf_bis_basel3_output_floor` (`3` trials, `6` `quote_missing` claims):** On `bis.org/publications/201712-standards-basel-iii-finalising-post-crisis-reforms.pdf`, `pleb`'s PDF extractor dropped inter-word spaces (`"1.06scalingfactorthatappliestothe RWAamountsforcreditriskunderthe IRB approachwillnolongerapply."`) and transposed characters (`"-SGIB’s"` instead of `"G-SIB’s"`). Both defects reproduced in **`6/6` `pleb` traces** (Claude and Codex `r1–r3`). Claude passed `3/3` only because it quoted cleaner paragraphs; Codex quoted those exact lines and failed strict verification `0/3` (rubric `3/3`). **Status:** fixed post-holdout in `88ec079` (ISO 32000-1 §9.3.3 `Tw` word-spacing restricted to single-byte `0x20` in `src/extract/pdf_engine/fonts.rs`), leaving the frozen `pleb-34c91a7` `c5` score unchanged.
2. **`parallel_mcp_core` stale-index defect — `c5_js_cloudflare_plans_matrix` (`5` trials, `18` `url_404` claims):** Across `claude:par r1–r3` (`12` claims) and `codex:par r1, r3` (`6` claims), Parallel served a cached `2026-11-29` Markdown copy of `https://www.cloudflare.com/plans/network-cdn/`, which returned HTTP `404` on the live origin (`5/5` rubric pass, `0/3` Claude verified). `pleb` probed `/plans/network-cdn` (Claude `r2, r3`), observed live `http_404`, emitted `representation_note` on `/plans/.md`, and cited live canonical URLs (`6/6` verified).

### 4.2 Non-Product / Environmental Causes (`18` Remaining Non-Passing Trials)

All `26` non-passing trials across `192` are accounted for (`3` `bis_basel3` + `5` `cloudflare` + `18` below):

- **`10` IEEE 754-2019 paywall/verifier limits:** All `12/12` returned `status="blocked"` and passed both blind judges; `10/12` hit neutral verifier `HTTP 202` (`ieeexplore.ieee.org`) or `HTTP 403` (`store.accuristech.com`, `innovate.ieee.org`).
- **`2` JetBlue verifier `HTTP 406` (`codex:par r1, r3`):** Rubric passed `2/2`; the same URL passed neutral verification in `r2`.
- **`3` PostHog single-judge splits (`claude:par r3`, `codex:par r1, r3`):** Quotes verified `3/3`; Parallel reported the combined `$0.000248` identified-event rate (`$0.00005` base + `$0.000198` add-on) while the rubric asked for `$0.000198` (Gemini passed, OpenAI/Claude failed). `pleb` passed `6/6`.
- **`2` JetBlue group-travel 2nd-bag rubric quirks (`claude:par r3` both judges failed; `claude:pleb r3` OpenAI failed):** Quotes verified `2/2`; both arms cited standard 2nd-bag fees (`$70/$75`, `$115/$125`) and placed the rubric's `$109/$119` group-travel fee in a caveat.
- **`1` Unicode TR29 context split (`claude:pleb r3`):** Quote verified; OpenAI penalized retaining the leading `Consonant` left-hand context from Unicode `17.0.0` Revision 47 omitted by the rubric shorthand (Gemini passed).

### 4.3 All `5` Blind-Judge Disagreements (`187/192` Raw Agreement)

- `cand_0071` (`claude:par r3`, PostHog): Gemini PASS / OpenAI FAIL (`$0.000248` vs. `$0.000198`).
- `cand_0111` (`claude:pleb r3`, JetBlue): Gemini PASS / OpenAI FAIL (standard 2nd-bag fees vs. `$109/$119` group caveat).
- `cand_0126` (`claude:pleb r3`, Unicode TR29): Gemini PASS / OpenAI FAIL (leading `Consonant` context).
- `cand_0175` (`codex:par r1`, PostHog): Gemini PASS / Claude FAIL (`$0.000248` vs. `$0.000198`).
- `cand_0185` (`codex:par r3`, PostHog): Gemini PASS / Claude FAIL (`$0.000248` vs. `$0.000198`).
- Sole unanimous judge fail: `cand_0061` (`claude:par r3`, JetBlue).

### 4.4 Architecture Trade-Offs

| Dimension | `pleb_mcp_core` (Local Acquisition) | `parallel_mcp_core` (Hosted Cloud MCP) |
| :--- | :--- | :--- |
| **Origin custody & freshness** | `450/450` local `full` custody; `0` stale `url_404` across `c5` (`0` in `v1`/`v2`/`v2-holdout`/`c3-aa`/`c3-exp1`). | `307/307` `hosted_parallel_cloud`; stale cache served `18` `url_404` citations on Cloudflare in `c5` (`2` in `v1`). |
| **API credit & search efficiency** | Paid search only (`26` Cl / `3` Cx credits in `c5`; `Holm p = 0.0060` / `0.0016`); `0` paid fetches. | Paid search + fetch (`113` Cl / `85` Cx credits in `c5`, incl. `r3` `$0.001` `fast` transition). |
| **Context compactness** | `4,081 B` schema; Codex `1.75 MB` output (`3.3×` smaller, `Holm p = 0.0009`); Claude `2.04 MB` vs. `2.31 MB`. | `14.8 KiB` schema; larger multi-excerpt/full-page payloads (`5.83 MB` Codex). |
| **JS-heavy & paywall tasks** | `18/18` on `c5` `js_hard_multihop`; `ieee_754_2019` Claude `5 cr` / `43.6s` med. | `10/18` on `c5` `js_hard_multihop`; `ieee_754_2019` Claude `42 cr` / `79.8s` med. |
| **Deployment footprint** | Requires local binary + Chromium/CEF runtime for `render: "cef"` pages; maintains local PDF parser (exposed `bis_basel3` spacing/transposition bug). | Zero local browser/CEF footprint; no local PDF-engine edge cases (`bis_basel3` `6/6` verified). |
| **Static SSR latency & turns** | On `c5` Claude, `+1.38` mean turns (`Holm p = 0.0132`); `deep_spec_tables` median `17.5s` vs. `16.6s` and all-16 median `22.60s` vs. `22.13s`, though paired med `Δ = -0.79s` (`pleb` faster `28/48`) and faster on `nodejs` (`14.8s` vs. `19.5s`). | Fewer Claude round trips via multi-URL `web_fetch` (`196` URLs in `129` calls) and multi-query `web_search`; marginally lower unpaired medians on Claude `deep_spec_tables` (`16.6s`) and all-16 (`22.13s`). |

---

## 5. Threats to Validity and Next Evaluations

1. **Unverified Codex token pricing:** Codex USD (`*`) uses placeholder `$10/$1/$40` per MTok rates from `harness/schema.py`. Relative Codex cost comparisons hold under proportional scaling; exact dollar totals require verified provider billing.
2. **Binary accuracy statistical power:** With `m = 16` family clusters, `c5` is well powered for continuous efficiency differences (credits, search calls, output bytes) but underpowered for `4–8 pp` binary pass-rate differences (`Holm p = 1.0000` on both harnesses). Reaching `80%` power on a `~6–8 pp` binary gap would require substantially more independent task families.
3. **Single competitor family and two harnesses:** Only Parallel's hosted core MCP (`web_search`, `web_fetch`) was tested, paired with two frontier models (`claude-opus-5-6`, `gpt-6.3-astra`). Comparisons against `wick`, `firecrawl-cli`, and `mcp.exa.ai` remain deferred to subsequent `ab-harness-v5` waves.
4. **Mid-run server billing drift and live web drift:** Parallel's `fast`-tier `_meta['parallel/usage'].cost_usd` changed from `$0.000` to `$0.001` in the `2026-12-30T06:13:25Z–06:13:42Z` window (affecting the tail of `r2` Claude and most of `r3`). Because `r1`/`r2` under-counted `parallel_mcp_core` credits, the reported `pleb` credit reduction (`Holm p = 0.0060 / 0.0016`) is conservative relative to full metered billing across all three replicates. Live web pages and anti-bot postures also drift over time (e.g., `cloudflare`'s `2026-11-29` cached copy vs. live `404`), and human-audited grades were not performed (`0` manual audits beyond rubric/forensic inspection).
5. **Queued engineering follow-ups:**
   - Fix the `bis_basel3` PDF word-spacing collapse and `G-SIB` character transposition structurally in `src/extract/pdf_engine/` with synthetic and inverse false-positive tests.
   - Audit why `cronet → cronet` generated `53` same-trial repeat network fetches (`104` total repeats) in `c5` instead of hitting `daemon_buffer` / `page_cache`.
   - Note (closed as intentional behavior, not an open bug): `strategy: "http1"` selection on MCP `requests[]` batches (`0 → 59` in `codex:full` during `c3-exp1`) is intentional SSRF isolation via `PublicFetchRequest` (`src/mcp/fetch.rs:137-150`, `src/fetch/acquire/mod.rs:1379-1383`), not a transport defect. Instrument repeat-read refusal reasons before expanding Core or replacing the public transport.
   - Clarify the three `c5` rubric ambiguities (`posthog`, `jetblue`, `unicode_tr29`) only for future `c6+` task suites, leaving `c5-confirmation-holdout-v1` frozen.
