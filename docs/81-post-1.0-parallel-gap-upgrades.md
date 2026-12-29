# 81 — Post-1.0 Upgrade Plan (`1.1.0`): Closing Empirical Gaps vs. Parallel MCP

**Status:** Audited & Revised (independent read-only audits by GPT-6.3-Astra `xhigh` and Claude Opus 5.6 `high` reconciled against source and traces; ready for Wave 0 evidence gate)  
**Date:** 2026-12-28  
**Baselines & Provenance:**
- **Published release (`v1.0.0`):** annotated tag `v1.0.0` (`2ee27e3` -> commit `f3e11ea`; qualification recorded at `1754983`, `Cargo.toml` `version = "1.0.0"`, `rust-version = "1.92"`). Does **not** include the Parallel search provider.
- **Current `main` tree (`5fe9916`):** adds `Add Parallel.ai search provider and credit budget support` (additive provider, auth, budget, and schema updates) on top of `1754983` while `Cargo.toml` still reads `1.0.0`.
- **Benchmarked binary:** installed `pleb` build compiled from `main` @ `5fe9916` (`PLEB_BUILD_ID` `117e3a6ab89a82b8`, `--features cronet`, CEF `v6-meta`).
- **Release target:** **`1.1.0`** cut from linear `main`. Because `main` (`5fe9916`) already carries additive Parallel provider and schema changes beyond `v1.0.0` (`f3e11ea`), a `1.0.1` patch cannot be cut from `main` under `STABILITY.md` §2. Every item below is classified individually as either *patch-eligible bug fix* (could be backported to a `v1.0.0` branch if ever required) or *`1.1.0` minor additive*.

**Empirical trigger:** Paired 28-task benchmark `parallel-vs-pleb-v1` (`research/ab-campaigns/campaigns/parallel-vs-pleb-v1/RESULTS.md`, 112/112 compliant, `zero_leakage: true`, scorer `ab-harness-v4`) comparing Parallel's official hosted core MCP (`https://mcp.parallel.ai/mcp?tools=web_search,web_fetch`, authenticated `fast` mode) against `pleb_mcp_core` (using Parallel `fast` search + local Cronet/CEF/PDF/slicing) on Claude Code (`claude-opus-5-6`, `high`) and Codex (`gpt-6.3-astra`, `high`). Five `parallel_mcp_core` trials were rerun pre-scoring after fixing a `U+2028`/`U+2029` SSE splitting bug in the local benchmark bridge (`harness/parallel_mcp_bridge.py`).

---

## 1. Empirical Baseline & Root-Cause Summary

Holding the underlying search index constant at Parallel Search (`fast`, `$0.001`/credit, `limit <= 10` = `1` credit):

### 1.1 All-28 Primary Cohort

| Harness | Arm | Verified (All 28) | LLM USD | Parallel API USD (cr) | Median Time (max) | Faster | Median Output | Calls Succeeded / Attempted (`search`; `fetch`) |
| :--- | :--- | :---: | ---: | ---: | ---: | :---: | ---: | :--- |
| Claude | `parallel_mcp_core` | 26/28 (92.9%) | `$9.59` | `$0.159` (159) | 26.4s (140.1s) | 10/28 | 44.5 KB | `30/30` search; `80/80` fetch (`117` URLs) |
| Claude | `pleb_mcp_core` | 26/28 (92.9%) | `$10.02` | **`$0.052` (52)** | 26.8s (**80.3s**) | **18/28** | **42.2 KB** | `52/52` search; `152/163` fetch |
| Codex | `parallel_mcp_core` | **28/28 (100.0%)** | **`$8.79`**\* | **`$0.133` (133)** | **43.6s (94.6s)** | **26/28** | 142.1 KB | `73/74` search; `39/47` fetch (`59` URLs) |
| Codex | `pleb_mcp_core` | 25/28 (89.3%) | `$12.55`\* | `$0.455` (455) | 52.9s (387.0s) | 2/28 | **51.3 KB** | `205/205` search; `172/198` fetch |

*\*Accounting note:* Claude USD uses trace-verified rates (`$4/$0.20/$20` per MTok). Codex USD uses unverified placeholder list rates (`$10/$1/$40` per MTok) in `harness/schema.py`; relative ratios hold under proportional shifts, while absolute Codex dollar targets are frozen to those rates.

### 1.2 Diagnostic Split: 26 Non-Pricing Tasks vs. 2 Pricing Outliers (`airtable`, `tmobile`)

Separating the two pricing-page outliers (`s2_js_airtable_plan_limits`, `s2_js_tmobile_tmix_three_lines`) from the remaining 26 tasks avoids conflating outlier thrash with steady-state behavior:

| Slice | Harness | Arm | Verified | LLM USD | API cr | Med Time (max) | Cache-Read Tokens | Succeeded / Attempted (`search`; `fetch`) |
| :--- | :--- | :--- | :---: | ---: | ---: | ---: | ---: | :--- |
| **26 non-pricing** | Claude | `parallel_mcp_core` | 24/26 (92.3%) | `$7.98` | 127 | 24.8s (79.7s) | 0.79M | `25/25` search; `69/69` fetch (`102` URLs) |
| **26 non-pricing** | Claude | `pleb_mcp_core` | **26/26 (100.0%)** | **`$7.72`** | **34** | 25.2s (**48.9s**) | 1.03M | `34/34` search; `116/124` fetch |
| **26 non-pricing** | Codex | `parallel_mcp_core` | **26/26 (100.0%)** | **`$7.72`**\* | 108 | **42.1s (92.4s)** | **1.58M** | `64/64` search; `32/32` fetch (`44` URLs) |
| **26 non-pricing** | Codex | `pleb_mcp_core` | 24/26 (92.3%) | `$8.48`\* | **38** | 51.8s (**92.1s**) | 2.27M | **`38/38`** search; `118/125` fetch |
| **2 pricing outliers** | Claude | `parallel_mcp_core` | **2/2** | **`$1.61`** | 32 | 101.7s (140.1s) | 0.36M | `5/5` search; `11/11` fetch (`15` URLs) |
| **2 pricing outliers** | Claude | `pleb_mcp_core` | 0/2 | `$2.30` | **18** | **71.6s (80.3s)** | 0.87M | `18/18` search; `36/39` fetch |
| **2 pricing outliers** | Codex | `parallel_mcp_core` | **2/2** | **`$1.06`**\* | **25** | **81.0s (94.6s)** | **0.35M** | `9/10` search; `7/15` fetch (`15` URLs) |
| **2 pricing outliers** | Codex | `pleb_mcp_core` | 1/2 | `$4.07`\* | 417 | 272.9s (387.0s) | 2.48M | `167/167` search; `54/73` fetch |

### 1.3 Verified Forensic Mechanisms

Factual and caveat accuracy was `112/112` (`100%`) across both tools (`claude` `pleb` Airtable had all 5 facts and caveats right, failing one blind judge on `status="partial"`). Trace and source inspection isolated six verified mechanisms:

1. **False-complete partial-hydration classification + missing `render` escape hatch in `McpProfile::Core` (Airtable & T-Mobile):**
   - Under `--render auto`, static Cronet HTML contained `> 600 B` of hero/FAQ/plan-header prose, so `src/classify.rs` classified both pages as `content_outcome: "complete"` and `--find` returned `certified_absent: true` for missing pricing terms (`"127.50"`, `"125,000"`, `"200"`).
   - **Corrected HTML diagnosis:** Live inspection showed **T-Mobile** uses Alpine.js (`444` empty `x-text` bindings plus `<div aria-busy="true">` shimmer containers), and `pleb` already checks `is_aria_busy_true` (`src/extract/dom/metrics.rs:400-406`), but restricts it to landmarks/tables/grids/SPA roots (excluding plain `<div>`). **Airtable's** static HTML does **not** contain React Suspense `<!--$?-->` or `<template id="B:">` markers; its missing pricing data lives in client-hydrated/interactive state without those explicit pending-boundary tokens.
   - Because `CORE_FETCH` (`src/mcp/catalog.rs:77`) omits `render` (unlike `McpProfile::Full`, which is `pleb setup`'s default and already exposes `render`, `urls`, and `extra_snippets`, but was not tested), agents could not escalate to CEF. Codex looped `167` searches (`417/455` credits = `91.6%`, `$4.07` LLM = `32.4%`, `545.8s`) across those two tasks alone, and Claude cited an unreadable PNG image URL on T-Mobile.
   - **Open verification requirement:** Spot checks recovered key passages via passive `--render cef`, but full-rubric verification across exact URL variants (static vs. auto vs. passive CEF vs. existing bounded scroll/reveal) is required in Wave 0 before claiming zero interaction is needed for every fact.
2. **Steady-state Codex search snippet clamp & unutilized read ergonomics (26-task slice):**
   - Outside the 2 pricing outliers, Codex `pleb` issued **fewer** searches (`38` vs. Parallel's `64`) and spent **`2.8×` fewer** API credits (`38` vs. `108`), but `3.7×` more succeeded fetches (`118` vs. `32`; `2.7×` more URLs than Parallel's `44`) and `1.44×` more cache-read tokens (`2.27M` vs. `1.58M`).
   - **Corrected payload ratio & root cause:** Codex traces serialize Parallel MCP `tools/call` results twice (`content` text + `structuredContent`), so the actual single-payload ratio is **`~5×`** (`14.4 KB` median vs. `3.66 KB` `pleb_search`), not `10×`. More importantly, all `640` inspected Parallel MCP Codex hits on the 26 tasks returned **exactly 1 excerpt** (median `925` chars), whereas `pleb` clamps every primary snippet to **`500` chars** in `bounded_snippet` (`src/search/mod.rs:1520,1891` — clamping ~81% of Parallel hits), defaults to **`limit = 5`** (`src/surface.rs:192`, not `8`) vs. Parallel's median 10 hits, and Codex made **`0/38`** uses of `pleb_search`'s existing `read_bytes`/`outline` options.
   - **Batching ceiling check:** Parallel used multi-URL `web_fetch` on only `8/39` Codex fetches (`44` URLs in `32` fetches on the 26-task slice), so `urls` batching has a modest ceiling compared to snippet bounds and `render` access.
3. **Silent search credit-cliff surcharge (`limit > 10`) & inline `site:` repeat thrashing:**
   - Codex issued `43` searches at `limit=15` (`6` Parallel credits each) and `11` at `limit=14` (**`5`** Parallel credits each — not `6`). Total surcharge was **`254`** of `455` credits (`T-Mobile`: `42×6 + 8×1 + 1 cached = 260`; `Airtable`: `11×5 + 102×1 + 3 cached = 157`).
   - Eliminating surcharge alone still leaves **`201` credits** (`163` on the two outliers + `38` on the other 26); reaching `< 60` credits requires cutting search volume via `W1` + `W3` together. Additionally, `45/51` T-Mobile queries used inline `site:` inside `query` rather than the typed `site` parameter.
4. **Two isolated Codex extraction & verification findings on the 26-task slice:**
   - **Salesforce (`s2_js_salesforce_api_limits`):** Codex `pleb` failed neutral verification with `unverifiable_http_status` (neutral `curl` received HTTP 403 on the cited URL) — not proven solely caused by table markup. Separately, `src/extract/native_markdown.rs:33` leaves raw inline HTML (`<ul><li>Unlimited Edition</li>...</ul>`) inside GFM pipe-table cells on Salesforce's `.md` mirror, which is a genuine extraction-quality defect.
   - **RP2350 datasheet (`s2_pdf_rp2350_datasheet`):** `bind_exponents` (`src/extract/pdf_engine/layout.rs:230`) handles mathematical digit exponents (`10^-3`) but detaches alphabetic footnote superscripts (`a`) in Table 1688 on page 1,341. Replaying frozen `verify_quotes.py` showed `a\nIOVDD` already verified; the failing marker in the quote was the **second** raised `a` before `(RP2350 only)`.
5. **Cronet missing-intermediate TLS chain failure (`resources.docs.salesforce.com`):**
   - `openssl s_client` confirmed the origin omits its `DigiCert Global G2 TLS RSA SHA256 2020 CA1` intermediate (`Verify return code: 21`). Static Cronet failed with `net::ERR_CERT_AUTHORITY_INVALID` (`net_error=-202`), which `pleb` currently maps into generic `TransportErrorKind::Network` rather than a typed TLS error, nudging Codex from the canonical PDF to the `.md` mirror.
   - **Corrected transport architecture:** `pleb`'s built-in `http1` transport (`src/transport/mod.rs:393-407`) uses `rustls` + `rustls-native-certs` (NOT `rustls-platform-verifier`, which is absent from `Cargo.lock`) and does not perform OS AIA intermediate fetching.

### 1.4 Strengths & Invariants to Preserve (Zero Regressions)

- **Origin-verified citations (`0/56` `url_404`):** `pleb` had zero dead-link citations. Parallel MCP had `2` `url_404` failures on Claude (`eur-lex.europa.eu`, `sso.agc.gov.sg`) where URLs returned by Parallel failed neutral verification with HTTP 404 (without overclaiming cache age as the sole mechanism).
- **Claude steady-state advantage (26 non-pricing tasks):** `26/26` (`100%`) vs. `24/26` (`92.3%`) at lower LLM spend (`$7.72` vs. `$7.98`), `3.7×` fewer API credits (`34` vs. `127`), lower tail latency (**`48.9s` vs. `79.7s`**; `80.3s` vs. `140.1s` across all 28), faster on `18/28` tasks overall, and compact schema (`4,087 B` vs. `14.8 KiB`).
- **Custody precision:** `pleb` executes page fetches locally with zero telemetry and `5/5` on `fetch_restricted` without anti-bot evasion. Note accurately that benchmark `zero_leakage: true` enforces permitted-tool compliance, not publisher-direct URL choice — on `s2_js_airtable_plan_limits`, `pleb_mcp_core` agents explicitly asked `pleb_fetch` to fetch third-party proxy URLs (`r.jina.ai` 7× Codex / 2× Claude, `wsrv.nl` 12× Codex, `web.archive.org` 2× Claude).
- **Permanent `STABILITY.md` invariants:** zero telemetry, zero anti-bot evasion, fail-closed DNS-pinned public-only custody, no silent local-context egress, frozen CLI/MCP defaults (`limit = 5`, `extra_snippets = false`), closed `FindCaution` compatibility, `< 4,096 B` core / `< 12,288 B` full max-ID MCP wire caps (including all `bench/mcp_guidance.py` overlays), `ratchet == 1.000`, `untyped_error_matches == 0`, immutable archived evidence replay, MSRV `1.92`.

---

## 2. Compatibility & Release Classification (`STABILITY.md` §2)

All changes land on linear `main` targeting **`1.1.0`** (with `Cargo.toml` bumped to `1.1.0` prior to release). Individual workstreams carry explicit `STABILITY.md` classifications:

| Workstream | Contract Class (`STABILITY.md` §2) | Schema / Default / Replay Impact |
| :--- | :--- | :--- |
| **W0** (Diagnostic evidence gate) | Offline research / pretest (no `src/` change) | None |
| **W1a** (Partial-hydration detection & honest `find` completeness) | Patch-eligible bug fix (`1.1.0` delivery) | Preserves closed `FindCaution` enum; uses existing `source_complete` / `warnings` (or additive optional field if needed in `1.1.0`) |
| **W1b** (`McpProfile::Core` `render` escape hatch; `urls` deferred) | `1.1.0` Minor additive | Additive optional core parameter; strictly `< 4,096 B` across live + `BASELINE` + `CANDIDATE` guidance overlays |
| **W2** (Primary snippet bound, image-URL hit annotation, `read_bytes` guidance; optional `objective` / `queries` gated) | `1.1.0` Minor additive / quality-improving | Preserves `extra_snippets: false` & `limit = 5` defaults; `focus` stays strictly local (zero third-party egress) |
| **W3** (Provider-aware `estimated_credits`, `surcharge_warning`, repeat-query warning, `limit` hint) | `1.1.0` Minor additive | Additive optional search output fields; cached hits report `0` credits; explicit `limit` never silently clamped |
| **W4** (Native Markdown inline-HTML table-cell normalization) | Patch-eligible quality-improving (`1.1.0` delivery) | Live `Clean`/`Article` projection only; `ExtractionScope::Full` & archived evidence replay byte-identical; evaluate `EXTRACTOR_EPOCH` |
| **W5** (PDF Table 1688 footnote superscript geometry) | Patch-eligible quality-improving (`1.1.0` delivery) | Preserves `pdf_engine_tests.rs:316` (`10x`) & literal footnote guards; archived evidence replay byte-identical |
| **W6** (Typed fail-closed TLS cert error + optional zero-egress bundled-intermediate gate) | Patch-eligible bug fix / `1.1.0` Minor additive error kind | Preserves strict TLS verification & DNS-pinned public-only custody; zero hidden AIA egress; never escalates cert rejects to CEF |

---

## 3. Workstreams

### W0 — Pre-Implementation Diagnostic Evidence Gate (Blocks W1b & W2 Scope)

Execute three cheap, decisive checks before modifying MCP schemas or search defaults:

1. **`pleb_mcp_full` pretest (4 trials):** Run `s2_js_airtable_plan_limits` and `s2_js_tmobile_tmix_three_lines` on Claude + Codex using existing `McpProfile::Full` (`pleb setup`'s default, which already exposes `render`, `urls`, `extra_snippets`, `read_bytes`, `outline`). Measure whether `Full` already eliminates search thrash and recovers verified passes — gating whether `McpProfile::Core` changes are strictly necessary and which fields drive actual lift.
2. **Matched pricing-page capture ladder:** Capture exact Airtable and T-Mobile URL variants across the ordered coverage ladder:
   - (1) static Cronet + stream reconstruction,
   - (2) `--render auto`,
   - (3) passive `--render cef`,
   - (4) existing bounded scroll & reveal (`src/arguments/fetch.rs:90-109`, `src/transport/reveal.rs:15-21`),
   - (5) controlled benign interaction oracle (evaluation only).
   Score *every* required rubric fact at each rung before claiming passive CEF suffices.
3. **Raw pre-parse Parallel `/v1/search` replay corpus:** Capture raw JSON responses from 20–30 representative `parallel-vs-pleb-v1` queries *before* `parse_parallel_json` and `bounded_snippet`, so W2 cleanly isolates primary snippet cap, hit count, multi-excerpt availability, and `read_bytes`/`outline` utility.

---

### W1 — Partial-Hydration Completeness & `McpProfile::Core` Escape Hatch

**Target files:** `src/classify.rs`, `src/extract/dom/metrics.rs`, `src/extract/dom/`, `src/fetch/acquire/mod.rs`, `src/extract/find.rs`, `src/mcp/catalog.rs`, `src/mcp/plan.rs`, `bench/mcp_guidance.py`, `tests/corpus/`, `tests/corpus_evaluation/ratchet.txt`.

#### W1a. Post-Reconstruction Partial-Hydration Detection & Honest `find` Completeness
- **Problem:** `classify_body` (`src/classify.rs`) marks pages with `prose_bytes >= 600` as `complete` even when primary content containers are unhydrated skeletons (e.g., T-Mobile's Alpine.js `444` empty `x-text` bindings + `<div aria-busy="true">` shimmer) or script-backed static pages whose dynamic pricing state is absent (Airtable). `--find` then emits `certified_absent: true` on unrendered HTML.
- **Revised design:**
  1. **Fixture first (Tier 1 protocol):** Add sanitized `.html` fixtures to `tests/corpus/` covering:
     - `frontier_partial_ssr_aria_busy_alpine_skeleton.html` (T-Mobile-class plain `<div aria-busy="true">` shimmer + empty `x-text` / template binding slots beside `> 600 B` static prose),
     - `frontier_partial_ssr_post_recon_unresolved.html` (genuinely unresolved placeholder remaining *after* `pleb`'s existing React `$RC`/`$RS` stream reconstruction),
     - inverse false-positive guards (`frontier_static_docs_heavy_scripts_complete.html`, `frontier_static_faq_complete.html`) confirming ordinary JS-heavy static docs/FAQ pages stay `complete` with `0%` CEF escalation.
     Track promotions in `tests/corpus_evaluation/ratchet.txt`.
  2. **Post-reconstruction structural checks (no brittle React-Suspense guesswork):**
     - Run all unhydrated-shell checks **after** DOM stream reconstruction so resolved React streaming pages are never misclassified.
     - Generalize `is_aria_busy_true` (`src/extract/dom/metrics.rs:400-406`) beyond landmarks/tables/grids/SPA roots to detect repeated/substantive plain `<div>`/`<section>` `aria-busy="true"` loading containers and empty reactive-binding value slots (`x-text`, `v-text`, empty shimmer cards alongside non-empty plan headings).
     - Classify definitive unhydrated shells as `ResponseClassification::JavaScriptShell` so `--render auto` escalates to CEF when ready, or degrades cleanly to `ContentOutcome::IncompleteShell`.
  3. **Query-driven escalation / completeness for Airtable-class scripted pages:**
     - Where static HTML contains no explicit loading skeleton (Airtable), avoid blanket CEF escalation on default fetches. Instead, evaluate **query-driven escalation on `--find` miss** over heavy client-scripted static HTML (or withholding `certified_absent` + emitting a structured `render: "cef"` suggestion when `find` misses on unrendered scripted pages). Reserve `data/site-rules.json` strictly for structural cases where response-byte inference is impossible (`AGENTS.md`).
  4. **Hard schema invariant (`FindCaution` stays closed):**
     - `FindCaution` (`src/extract/find.rs:81`, `tests/golden/schema_all.json:7216`) is a **closed** enum (`pattern_syntax` | `outside_scope`). Do **NOT** add a new enum variant in a patch or break existing enum consumers.
     - Propagate uncertain static coverage through existing `source_complete: false` (which already suppresses `certified_absent: true`) and existing `warnings[]`. If a machine-readable hint field is needed in `1.1.0`, add a separate additive optional output field rather than mutating `FindCaution`.
- **Verification:** `ratchet == 1.000`, `0%` false-positive CEF escalation across the full ratchet corpus and WebMainBench static panel, plus Wave 0 capture-ladder pass on Airtable and T-Mobile.

#### W1b. `McpProfile::Core` Escape Hatch (`render`-First; `urls` Deferred)
- **Gated on W0:** Proceed only if W0 confirms `McpProfile::Core` remains an important deployment surface (e.g., compact-budget MCP clients and `parallel-vs-pleb` parity) and `render` demonstrably rescues pricing tasks.
- **Exact wire-budget accounting:**
  - Live `McpProfile::Core` max-ID `tools/list` is currently `4,087 B` (`8` usable bytes below the strict `< 4,096 B` cap).
  - Adding both `render` (`+90 B`) + `urls` (`+157 B`) − `required:["url"]` (`-19 B`) + W3 limit hint (`+22 B`) reaches `4,337 B` (`+242 B` over cap).
  - Crucially, `bench/mcp_guidance.py:65-72` overlays **two** fixed description maps (`BASELINE` and `CANDIDATE`) onto the live catalog and enforces `< 4,096 B` on **all three projections** (actual, baseline overlay, candidate overlay) while asserting all 10 `RUBRIC` lexical cues.
- **Revised phased design:**
  1. **Phase 1 (`render`-first + W3 limit hint in `CORE_FETCH` / `CORE_SEARCH`):** Add `render` (`auto|cronet|cef|cdp`, matching `FetchArguments`) to `CORE_FETCH` (`src/mcp/catalog.rs:77`) and the compact W3 `limit` hint to `CORE_SEARCH`, compacting non-rubric wording so all three projections fit strictly `< 4,096 B` (demonstrated achievable at `4,044 B` actual / `4,054 B` candidate / `4,078 B` baseline while retaining all 10 `RUBRIC` cues). Keep `bench/mcp_guidance.py` aligned and add a positive guidance test for `render: "cef"`.
  2. **Phase 2 (`urls` in `CORE_FETCH` — deferred unless measured lift justifies budget):** Because Parallel used multi-URL fetch on only `8/39` Codex fetches and `MAX_MCP_BATCH_URLS` is `10` (`src/mcp/plan.rs:367`), keep `urls` in `McpProfile::Full` initially. Only promote `urls` into `CORE_FETCH` if post-W1/W2 replay shows a clear turn/latency benefit AND `src/mcp/plan.rs:327-409` is audited so core validation errors never reference hidden `Full`-only parameters (`requests`, `no_navigate`) and preserve `public_batch_exclusions()` / `check_public_options()` custody rules.

---

### W2 — Search Snippet Bound, Provenance & Utilization (`1.1.0`)

**Target files:** `src/search/mod.rs`, `src/search/providers.rs`, `src/search/cache.rs`, `src/mcp/explore.rs`, `src/arguments/search.rs`.

- **Hard Security & Cache Invariant (P0 fix — NO `focus` -> `objective` forwarding):**
  - `options.focus` (`src/arguments/search.rs:91-96,130`) is a **strictly local** read-ranking topic (requires `read_bytes`, conflicts with `outline`, omitted from `src/search/cache.rs:89`). Forwarding `focus` to Parallel's remote `objective` would silently disclose local user/agent context to a third-party API and poison `search-cache/`.
  - **Rule:** Keep `focus` 100% local and add an explicit negative unit test confirming `focus` is never serialized into any outbound provider HTTP request.
  - If remote semantic steering is shown valuable in W0 replay, introduce a separate, explicitly documented, opt-in `objective` parameter in `1.1.0` and include it in the `src/search/cache.rs` cache key.
- **Replay-gated interventions (ordered by measured causal evidence):**
  1. **Primary snippet bound (`src/search/mod.rs:1520,1891`):** Evaluate raising `bounded_snippet`'s `const LIMIT: usize = 500` (testing `500` vs. `1,000` vs. `1,400` chars on the W0 raw Parallel corpus). Because `81%` of single-excerpt Parallel hits (median `925` chars) are currently truncated at `500` chars, raising the primary snippet cap directly addresses the measured gap at `$0` extra API cost while **preserving the frozen `extra_snippets: false` default (`STABILITY.md` §2)**. Guard against Claude context bloat (target: Claude median output stays near `<= 55 KB`).
  2. **Unlock existing `pleb_search` read-and-outline features (0/38 Codex uses):** Test compact guidance improvements and offline replay for `read_bytes` / `outline` (which already fetch and focus-rank top public hits in one round trip) before adding new search parameters. Preserve the frozen default `limit = 5` (`src/surface.rs:192`).
  3. **Image-URL hit labeling (direct T-Mobile PNG-citation guard):** Annotate search hits whose URL clearly targets a raster/vector image asset (`.png`, `.jpg`, `.jpeg`, `.webp`, `.gif`, `.svg`) in rendered search output / metadata as an image URL not readable as prose by `pleb_fetch`, steering agents toward HTML/PDF pages instead of citing image URLs from snippets.
  4. **Zero-surcharge multi-excerpt evaluation (opt-in or replay-proven only):** On the W0 raw corpus, measure how often Parallel/Exa even return `excerpts.len() > 1` and whether `extra_snippets: true` (opt-in) adds verified facts beyond a larger primary snippet. Never enable paid `extra_snippets` (e.g., Tavily) by default, and never break the frozen `extra_snippets: false` contract.
  5. **Additive `queries: Vec<NonblankString>` (strictly gated & deferred):** Only consider if W0/W4 replay demonstrates a material residual turn gap after items 1–2. If ever added, non-Parallel single-query providers MUST return typed `invalid_input` (exit code `6`) rather than silently fanning out and multiplying provider credits.
  6. **Provenance separation:** Keep provider-indexed snippet metadata clearly distinct from origin-verified `pleb_fetch` reads (`origin_verified: false` semantics), preserving `pleb`'s `0` `url_404` discipline.

---

### W3 — Search Credit-Cliff Protection & Thrash Guardrails (`1.1.0`)

**Target files:** `src/search/budget.rs`, `src/search/mod.rs`, `src/mcp/explore.rs`, `src/arguments/search.rs`, `src/mcp/catalog.rs`.

- **Problem:** Codex spent `254` surcharge credits on `limit=14..=15` (`limit=14` = `5` Parallel credits, `limit=15` = `6` credits; `limit <= 10` = `1` credit) and looped `167` searches across Airtable (`116`) and T-Mobile (`51`, `45/51` using inline `site:` inside `query`).
- **Revised design:**
  1. **Provider-aware additive credit metadata:** Emit `estimated_credits` (integer) on search responses using provider-specific pricing math (`Parallel`: `1` for `limit <= 10`, `1 + (limit - 10)` for `limit > 10`; **cached responses report `estimated_credits: 0`** with no surcharge warning). When an uncached call crosses a multi-credit surcharge tier (`Parallel` / `Serper` / `Firecrawl` `limit > 10`), emit an additive `surcharge_warning` (e.g., `"limit=15 charged 6 Parallel credits (limit<=10 costs 1)"`). Verify interaction with existing budget reservation/accounting (`src/search/budget.rs`).
  2. **Accurate `CORE_SEARCH` schema hint:** Match `src/surface.rs:192` exactly: `"Hits (default 5; >10 adds credits)"`.
  3. **Inline-`site:`-aware in-session thrash warning (read-only, never hard-blocking):** Normalize both typed `site` arguments and inline `site:<host>` operators inside `query` into a per-MCP-session in-memory counter of uncached searches per host/stem. Empirically compare warning thresholds (`3`, `5`, `10` uncached searches) on replay traces before freezing the trigger, emitting a concise additive `warning` recommending `pleb_fetch` (`render: "cef"` / `find` / `outline`) rather than repeating searches.
  4. **No silent `limit` clamping:** Respect explicit `limit > 10` arguments per `STABILITY.md` §2; warn instead of mutating caller intent.

---

### W4 — Native Markdown Mirror Inline-HTML Table Normalization (`1.1.0`, Patch-Eligible)

**Target files:** `src/extract/native_markdown.rs`, `src/extract/mod.rs`, `tests/corpus/`, `tests/corpus_evaluation/ratchet.txt`.

- **Problem:** Markdown mirrors (e.g., Salesforce's `.md` docs) embed inline HTML list/break tags (`<ul><li>...</li></ul>`, `<br>`) inside GFM pipe-table cells, which `extract_native_markdown_with_bases` (`src/extract/native_markdown.rs:33`) passes through verbatim. *(Note: Codex's Salesforce benchmark miss was `unverifiable_http_status` from a 403 on neutral `curl`; this workstream fixes the independent extraction-quality defect cleanly.)*
- **Revised design:**
  1. **Fixture first (using the actual corpus loader contract):** Because `tests/corpus_evaluation.rs:1024-1027` loads **only `.html` files**, add `tests/corpus/frontier_native_md_table_html_lists.html` and inverse guard `tests/corpus/frontier_native_md_code_html_preserved.html` with `"content_type": "text/markdown"` in the line-1 `<!-- pleb-fixture: ... -->` metadata (verifying `corpus_evaluation` routes them through `extract_native_markdown_with_bases`), and register promotions in `tests/corpus_evaluation/ratchet.txt` (`tests/corpus_evaluation.rs:1244-1251`).
  2. **Scoped transformation (`ExtractionScope != Full`):** Using existing `pulldown_cmark` + `cmark::code_block_ranges` / inline-code tracking in `src/extract/native_markdown.rs`, normalize only safe formatting tags (`<ul>`, `</ul>`, `<ol>`, `</ol>`, `<li>`, `</li>`, `<br>`, `<br/>`, `<p>`, `</p>`) inside GFM pipe-table rows outside code spans into `; `-separated text (` ` for `<br>`), escaping any literal `|` inside item text to preserve column count.
  3. **Immutability & epoch check:** Keep `ExtractionScope::Full` raw and archived evidence replay byte-identical (`STABILITY.md` §2). Evaluate whether `EXTRACTOR_EPOCH` (`src/extract/mod.rs:52`, currently `9`) and `tests/golden/contracts-v2.json` require an epoch bump or remain invariant.

---

### W5 — PDF Table Footnote Superscript Geometry (`1.1.0`, Patch-Eligible)

**Target files:** `src/extract/pdf_engine/layout.rs`, `src/extract/pdf_engine_tests.rs`, `tests/corpus/`.

- **Problem:** On page 1,341 (Table 1688) of the RP2350 datasheet, `bind_exponents` (`src/extract/pdf_engine/layout.rs:230`) detaches alphabetic footnote superscripts (`a`) into orphan preceding lines. Replaying frozen `verify_quotes.py` showed `a\nIOVDD` already verified, whereas the **second** detached `a` before `(RP2350 only)` caused the quote mismatch.
- **Revised design:**
  1. **Full Table 1688 geometry fixture + spacing guard:** Capture a minimal synthetic PDF unit fixture modeling *both* the `IOVDD` + raised `a` cell and the `(RP2350 only)` trailing footnote marker, paired with inverse fixtures ensuring:
     - `src/extract/pdf_engine_tests.rs:316` (`("10", 7, 4, 0, "x", "10x")` — **unspaced** adjacent raised-letter binding) and `raised_footnotes_and_split_fences_are_literal` (`pdf_engine_tests.rs:326+`) remain strictly green,
     - genuine small-font column subheaders / centered captions above a row are never pulled downward,
     - mathematical exponents (`10^6`, `2^-1`) keep identical formatting.
  2. **Deterministic raised-footnote binding:** Bind trailing 1–2 char raised footnote markers onto their preceding baseline token without inserting a conflicting space that breaks `10x`, and verify directly against: (a) the full `30-PDF` panel, (b) all `pdf_engine_tests`, and (c) direct replay of frozen `verify_quotes.py` on RP2350 page 1,341. Treat this honestly as a PDF table reading-quality upgrade; confirm via replay whether frozen quote verification also resolves cleanly.

---

### W6 — Fail-Closed Missing-Intermediate TLS Diagnostics & Trust-Equivalence Gate (`1.1.0`)

**Target files:** `src/transport/mod.rs`, `src/transport/cronet.rs`, `src/fetch/acquire/mod.rs`.

- **Problem:** `resources.docs.salesforce.com` omits its `DigiCert Global G2 TLS RSA SHA256 2020 CA1` intermediate (`openssl s_client` exit `21`). Static Cronet rejects with `net::ERR_CERT_AUTHORITY_INVALID` (`net_error=-202`), which `pleb` collapses into generic `TransportErrorKind::Network`.
- **Hard Security & Custody Invariants (P0 constraints — ZERO compromise):**
  - **No `http1` / `rustls-platform-verifier` AIA fallback:** `src/transport/mod.rs:393-407` uses `rustls` + `rustls-native-certs` (no `rustls-platform-verifier`), so retrying on `http1` cannot fetch AIA intermediates; adding OS AIA would trigger hidden secondary network egress outside DNS-pinned public-only custody (`src/transport/mod.rs:361-363`, `STABILITY.md` §1.3).
  - **No browser escalation on TLS rejection:** A certificate validation failure MUST fail closed immediately and never retry or escalate into CEF.
  - **Zero string sniffing (`untyped_error_matches == 0`):** Classify Cronet certificate failures (`net_error=-202` and peer cert errors) into a dedicated typed `TransportErrorKind` variant (or structured typed field) at the transport boundary rather than matching error message text.
- **Revised two-step plan:**
  1. **Mandatory baseline (always land):** Add typed TLS certificate error classification (`untyped_error_matches == 0`), enforce zero CEF/retry escalation on TLS cert errors, and surface a clear, honest diagnostic hint (`"TLS certificate validation failed; origin may omit an intermediate CA certificate"`).
  2. **Optional zero-egress intermediate remediation (strictly gated):** Only if reproducing `resources.docs.salesforce.com` proves worthwhile, evaluate a **strictly offline** bundled set of well-known public CA intermediates used solely for chain building against the existing OS/root trust store with **zero secondary network requests**, gated behind comprehensive negative TLS tests (expired cert, hostname mismatch, self-signed, untrusted root, tampered intermediate, and zero outbound side-channel egress verified). If trust equivalence or maintenance cost fails inspection, stop at Step 1.

---

## 4. Execution Waves & Mandatory Qualification Gates

Every code wave (`Waves 1–4`) must pass **all standing repository gates** before landing on `main`:
- Fixture-first Tier 1 protocol (`frontier_` -> `ratchet` in `tests/corpus_evaluation/ratchet.txt`, `ratchet == 1.000`),
- `untyped_error_matches == 0`,
- Hermetic tests only (`/tmp/pleb-t-<pid>-<seq>`, `PLEB_NO_HOME_CEF=1`, never touching `~/.pleb`),
- `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, `cargo test --features cronet`, **and** default-features (`http1`-only) `cargo check --all-targets` / `cargo test --lib`,
- Contract & doc parity when public interfaces touch: `tests/cli_tests/schema.rs`, `tests/cli_tests/mcp_and_setup.rs`, `tests/mcp_density.rs`, `bench/mcp_guidance.py` (all 3 projections `< 4,096 B`), `scripts/check-contract-examples.py`, `bench/offline_qualification.py`, `README.md` / `README-FULL.md` / `skills/pleb/SKILL.md`, `cargo deny check`, MSRV `1.92`.

| Wave | Scope | Release Target | Pre-Code Gate | Wave-Specific Gates |
| :--- | :--- | :---: | :--- | :--- |
| **Wave 0** | **Diagnostic Evidence Gate (`W0`)** | Pre-code | Freeze `parallel-vs-pleb-v1` traces | 4-trial `pleb_mcp_full` pretest (Airtable + T-Mobile); matched capture ladder (static -> auto -> passive CEF -> scroll/reveal -> oracle); 20–30 raw pre-parse Parallel `/v1/search` captures |
| **Wave 1** | `W4` (MD table HTML) + `W5` (PDF footnote geometry) + `W6` (typed fail-closed TLS error & optional offline-intermediate gate) | `1.1.0` | `.html` Markdown corpus fixtures + RP2350 Table 1688 unit fixture + negative TLS test cases | `ratchet == 1.000`, `30-PDF` panel, `pdf_engine_tests.rs:316`, RP2350 frozen-quote replay, `EXTRACTOR_EPOCH` / archive replay check, zero cert->CEF escalation, `untyped_error_matches == 0` |
| **Wave 2** | `W1a` (Post-reconstruction partial-hydration detection & honest `find` completeness) | `1.1.0` | Wave 0 capture ladder + sanitized `.html` skeleton & inverse static-doc fixtures | `ratchet == 1.000`, `0%` false-positive CEF escalation on ratchet + WebMainBench static corpus, closed `FindCaution` schema preserved, Airtable + T-Mobile `--render auto` verification |
| **Wave 3** | `W1b` (`render`-first in `McpProfile::Core`, gated on W0) + `W3` (provider-aware credit metadata, cached=0, inline-`site:` thrash warning, accurate `limit` hint) | `1.1.0` | W0 `pleb_mcp_full` pretest + exact 3-projection byte accounting (`< 4,096 B`) | `tests/mcp_density.rs`, `bench/mcp_guidance.py` (live + `BASELINE` + `CANDIDATE` `< 4,096 B` & all 10 cues), `tests/cli_tests/schema.rs`, `tests/cli_tests/mcp_and_setup.rs`, `scripts/check-contract-examples.py` |
| **Wave 4** | `W2` (Primary `bounded_snippet` calibration, image-URL hit annotation, `read_bytes`/`outline` guidance; optional `objective`/`queries` strictly gated) | `1.1.0` | W0 raw pre-parse Parallel replay measuring snippet cap, hit count, and Claude context budget | Negative test proving `focus` never leaves local machine; `extra_snippets: false` & `limit = 5` defaults preserved; zero silent credit fan-out; Claude median output non-regression |
| **Wave 5** | **Pre-Release Empirical Re-Qualification (`parallel-vs-pleb-v2`) + Fresh Unseen Holdout** | **Before `1.1.0` competitive claims** | Frozen harness revision, trial rules, catalog identities, model versions, and accounting rates | **Regression panel (28 tasks):** predeclared product targets `>= 27/28` verified on both harnesses, Codex credits `< 60`, Codex frozen-rate LLM `<= $9.50`, `0` `url_404`s. **Unseen holdout (separate denominator):** independent paired run required before general competitive claims. Subsequent waves: `wick`, `firecrawl-cli`, `mcp.exa.ai` |

---

## 5. Permanent Non-Goals vs. Reversible Deferrals

### 5.1 Permanent Non-Goals (Hard Invariants — Zero Tolerance)
1. **No silent local-context egress:** Local parameters (`focus`) never leave the machine to third-party search APIs; all network egress stays explicitly attributable to user/agent intent (`STABILITY.md` §1.1).
2. **No weakened TLS or hidden AIA side-channel egress:** Never relax certificate verification, escalate TLS cert rejections into CEF, or bypass DNS-pinned public-only custody (`STABILITY.md` §1.3).
3. **No anti-bot stealth or CAPTCHA interaction:** Permanent `STABILITY.md` §1.2 invariant (`pleb` already scored `5/5` on `fetch_restricted` across both harnesses without evasion).
4. **No conflating hosted index caches with origin-verified reads:** Provider snippets remain explicitly non-origin-verified (`origin_verified: false`), preserving honest `404` reporting and zero dead-link citations.
5. **No silent argument mutation or frozen-contract breaks:** Never silently clamp explicit `limit > 10`, flip `extra_snippets` / `limit` defaults, or mutate closed `FindCaution` variants incompatibly in `1.x`.

### 5.2 Reversible Engineering Deferrals (Open Avenues with Decisive Gates)
1. **General browser interaction beyond passive CEF + bounded reveal:** Deferred unless the Wave 0 capture ladder (static -> auto -> passive CEF -> existing bounded scroll/reveal -> selector wait -> controlled benign oracle) leaves a meaningful residual gap on benign non-challenge pages. Dedicated browser CLIs (`agent-browser`, `playwright-cli`) or passive `--cdp-url` cover full multi-step UI workflows meanwhile.
2. **Opt-in local, sandboxed image-evidence reading (OCR / local VLM):** Distribution size, sandbox hardening, and runtime cost are reversible engineering tradeoffs — not a zero-telemetry impossibility. Keep deferred unless text/table extraction and image-URL hit annotation leave material image-only failures; if ever revisited, require an opt-in local sandboxed reader evaluated on a separately versioned image-aware verifier (leaving historical `ab-harness-v4` unchanged).
3. **`McpProfile::Core` `urls` batching and `queries[]` multi-query search:** Open pending Wave 0 `pleb_mcp_full` pretest and Wave 4 raw-replay utility measurements inside the strict `< 4,096 B` three-projection core wire cap.
