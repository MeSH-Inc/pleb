# 85 — Dec 2026 Pricing Research, Subscription-Adjusted Economics, and `ab-harness-v6` Follow-Up Plan

**Date:** 2026-12-30  
**Builds on:** [docs/83](83-round-trip-efficiency-and-acquisition-reuse.md), [docs/84](84-pleb-vs-parallel-mcp-evaluation.md)  
**Target `pleb` commit:** `7f81eb0` (`pleb 1.0.0` line + post-`c5` `bis_basel3` PDF fix `88ec079`, CEF `lifecycle-v2` custody `60f0f39`, in-flight singleflight coalescing, and `McpProfile::Core` `urls[]` public batching)  
**Custody note:** All frozen campaign records under gitignored `research/ab-campaigns/campaigns/` (including `c5-confirmation-holdout-v1`) remain untouched. Every recomputed figure in Section 3 is explicitly labeled **post-hoc sensitivity** on frozen traces.

---

## 1. High-Leverage Product Fixes Landed (`7f81eb0`)

Before running another paid evaluation wave, we investigated the two highest-leverage speed and Claude LLM-cost bottlenecks left open in [docs/84](84-pleb-vs-parallel-mcp-evaluation.md):

1. **Forensic correction of `c5` repeat network fetches + in-flight singleflight coalescing (`src/runtime.rs`, `src/fetch/acquire/mod.rs`, `src/fetch/acquire/cache.rs`):**
   - Auditing `c5-confirmation-holdout-v1` raw `history_records` revealed that `analyze_c5.py` iterated records in reverse-chronological order (newest first), inflating the reported repeat count (`104` total / `53` `cronet -> cronet`).
   - True chronological repeat network fetches on the same `final_url` within a trial were **`58`** total:
     - **`11` concurrent same-strategy overlapping downloads** (`19,484 ms` wasted — `ecma404` 640 KB PDF ×2 in `r1/r2/r3`, `bis_basel3` 3.05 MB PDF ×2–3 in `r1/r2/r3`, `cloudflare` CEF ×2, `pnas`),
     - **`16` `markdown_mirror -> cef` escalations** (legitimate fallback),
     - **`12` sequential unpinned `cef -> cef` re-renders** (`33,768 ms` — intentionally refused by `SessionDigestBuffer` because `CORE_FETCH` has no `no_cache` escape hatch and `tests/wave3_session_reuse.rs` locks bare unpinned sequential reads to hit origin),
     - **`4` sequential `same_sha`** (`453 ms`).
   - **Fix:** Added bounded in-process `InFlightAcquisitions` singleflight coalescing on anonymous `RuntimeContext` with RAII `InFlightLeaderGuard` cleanup on publish or drop. Concurrent identical unpinned requests coalesce onto one origin fetch while enforcing full `lifecycle-v2` custody (`!no_cache`, anonymous only, `Cache-Control: no-store` excluded, `Set-Cookie` and cookie-bearing hops excluded via `is_daemon_digest_shareable` and `session_cef_buffer_eligible`, Web Bot Auth excluded, robots and byte limits re-checked per follower). Sequential bare unpinned reads still hit origin.
2. **Additive `urls[]` public batching inside `McpProfile::Core` (`src/mcp/catalog.rs`, `src/mcp/fetch.rs`, `src/mcp/mod.rs`):**
   - In `c5`, Claude's `+1.38` mean extra turns (`Holm p = 0.0132`) and `+1.23` extra fetch calls (`Holm p = 0.0111`) versus `parallel_mcp_core` stemmed from Parallel batching `196` URLs across `129` `web_fetch` calls while `pleb_mcp_core` exposed only single-URL `url`.
   - **Fix:** Additively exposed `urls` (array of up to `10` public non-JS SSRF-validated URLs via DNS-pinned `http1`, preserving `SourceAccess::ScopeOnly`, `requests[]` deferred to `Full`, and all `12` existing `CORE_FETCH` + `13` `CORE_SEARCH` properties intact under `STABILITY.md` §2).
   - **Measured wire impact (`bench/mcp_guidance.py` on `7f81eb0`):**
     - `actual`: **`4,055 B`** (`< 4,096 B` cap, `41 B` headroom, `26 B` smaller than `34c91a7`'s `4,081 B`), **`10/10` explicit cues**.
     - `baseline`: **`3,990 B`** (`6/10` cues).
     - `candidate`: **`4,014 B`** (`10/10` cues).
   - **Watchpoint for `C3-Exp2`:** Batch `urls[]` intentionally uses DNS-pinned `http1` (`PublicFetchRequest`, hard SSRF invariant), whereas single-URL `url` uses `cronet`. `C3-Exp2` must verify that `urls[]` does not trigger higher bot-block / TLS-fingerprint failures on public docs before expanding promotion claims.

---

## 2. Verified Dec 2026 API & Subscription-Adjusted Pricing

### 2.1 Frontier & Mid-Tier LLM API Rate Cards (Per 1M Tokens, Standard Context)

`research/ab-campaigns/harness/schema.py` previously used verified Anthropic rates for Claude but **placeholder `$10 / $1 / $40` rates** for both OpenAI `gpt-6.3-astra` and Google `gemini-4-neon`. Verified Dec 2026 list rates materially change both absolute spend and the API-credit share of total trial cost:

| Provider | Model | Input | Cache Read | Cache Write (5m / 1h) | Output | Prior `schema.py` Rate |
| :--- | :--- | ---: | ---: | ---: | ---: | :--- |
| **Anthropic** | `claude-opus-5-6` | `$4.00` | `$0.20` | `$5.00` / `$8.00` | `$20.00` | Exact match |
| **Anthropic** | `claude-sonnet-5-6` | `$2.00` | `$0.10` | `$2.50` / `$4.00` | `$10.00` | — |
| **Anthropic** | `claude-haiku-5-5` | `$0.10` | `$0.01` | `$0.125` / `$0.20` | `$0.50` | — |
| **Anthropic** | `claude-fable-5-2` | `$8.00` | `$0.20` | `$10.00` / `$16.00` | `$40.00` | — |
| **OpenAI** | `gpt-6.3-astra` (`<=272K`) | `$8.00` | `$0.40` | — | `$40.00` | Placeholder `$10 / $1 / $40` (`2.5×` high on cache) |
| **OpenAI** | `gpt-6.3-astra` (`>272K`) | `$16.00` | `$0.80` | — | `$60.00` | — |
| **OpenAI** | `gpt-6.2-sol` | `$2.00` | `$0.10` | — | `$10.00` | — |
| **OpenAI** | `gpt-6-luna` | `$0.10` | `$0.01` | — | `$0.50` | — |
| **Google** | `gemini-4-carbon` | `$4.00` | `$0.20` | — | `$20.00` | — |
| **Google** | `gemini-4-neon` | `$3.00` | `$0.15` | — | `$15.00` | Placeholder `$10 / $1 / $40` (`3.3×–6.7×` high) |
| **Google** | `gemini-4-hydrogen` / `helium` | `$1.50` | `$0.075` | — | `$7.50` | — |
| **Google** | `gemini-3.1-pro-preview` (`<=200K`) | `$2.00` | `$0.20` | — | `$12.00` | — |

### 2.2 Web Search / Fetch Provider API Rate Cards (100% Undiscounted Cash)

Unlike LLM tokens — which coding subscribers largely amortize inside flat monthly plans — third-party web acquisition APIs are billed at **1× undiscounted cash** once free monthly grants are exhausted:

| Provider | Free Monthly Grant | Search Pricing | Fetch / Extract / Scrape Pricing | Notes |
| :--- | :--- | :--- | :--- | :--- |
| **Parallel.ai** | `$5/mo` recurring (card req.) | `fast`/`turbo`: `$1/1k` (`$0.001`/req, `<=10` res; `+$1/1k` extra); `basic`/`adv`: `$5/1k` | `$1/1k` URLs (`$0.001`/URL) | `c5` server billing switched `fast` `$0.000 -> $0.001` at `06:13:42Z` |
| **Exa.ai** | `$10/mo` recurring (no card, `+$10` signup) | `lite`: `$4/1k`; `auto`: `$7/1k`; `deep`: `$12–$15+/1k` | `/contents`: `$1/1k` pages (`+$1/1k` summaries); `/answer`: `$5/1k` | `mcp.exa.ai` Starter `10 QPS` / Dev `25 QPS` |
| **Firecrawl** | `1,000` cr/mo (`2` browsers) | `2` cr / `10` results | Scrape/Crawl/Map `1` cr/page; JSON/Highlight `+4` cr/page; Interact `2–7` cr/min | Hobby `$19/mo` (`15k` cr, `~$0.00127/cr`, legacy `5k` = `$0.0038`); Std `$99/mo` (`100k` cr, `$0.00099/cr`); PAYG overage `~$2/1k` cr |
| **Brave Search** | `$5/mo` credit (`1,000` reqs, card req.) | `$5/1k` | — | Search-only backend option for `pleb` |
| **Tavily** | `1,000` cr/mo (no card) | Basic `$8/1k` / Adv `$16/1k` PAYG (`$5–$7.50/1k` monthly) | Extract billed in credits | — |
| **Serper** | `2,500` one-time (no card) | `$0.30–$1.00/1k` prepaid packs (`$50/50k`) | — | Lowest-cost Google SERP option |
| **`pleb` local fetch + DDG** | Unlimited local (`$0`) | Keyless DDG `$0`, or BYO Parallel/Exa/Brave/Tavily/Serper | **`$0.00`** local Cronet/CEF/PDF | Local CPU/RAM & bandwidth only; `100%` local origin custody |

### 2.3 Consumer & Pro Subscription Economics (Dual-Currency Model)

Coding-agent subscribers do **not** pay raw API list prices per token:

| Harness / Subscription | Monthly Price | Included Capacity | Typical Effective Discount vs. API List |
| :--- | :--- | :--- | :--- |
| **Claude Pro / Max / Ultra** | `$20` / `$100` / `$200` | `1×` / `5×` (`+$100` API cr) / `10×–20×` (`+$200` API cr, no 5h cap) | **`5×–20×`** active users; **`13×–70×`** heavy `ccusage` Claude Code users (1h cache hits) |
| **ChatGPT Plus / Pro (Codex)** | `$20` / `$100` / `$200` / `$500` | 5h + weekly cap (Plus); weekly cap only (`10×–50×` Plus on Pro tiers) | **`5×–20×`** active Codex users |
| **Google AI Pro / Ultra (AGY)** | `$19.99` / `$99.99` / `$199.99` | Unlocks Neon + Carbon (`5×` / `20×` Ultra tiers); Free `$0` includes Hydrogen | **`5×–20×`** active AGY users |

**Crucial analytical discipline — Dual-Currency Reporting:**  
Treating subscription LLM tokens as `"$0"` hides real rate-limit consumption, while pricing them at `1×` API list overweights token cost relative to undiscounted external API bills. Every `ab-harness-v6` report must therefore report **two complementary currencies** alongside `1×` API list:

1. **Out-of-pocket incremental cash (`$cash`)** at representative subscriber discount bands (`1×` API list, `5×` moderate sub, `10×` active sub, `20×` heavy sub, plus pure external API cash `∞×` inside-quota). Under `10×–20×` subscriptions, external web API credits rise from `1%–2%` of total cost (at `1×` API list) to **`16%–31%`** of total effective spend!
2. **Subscription quota burn (`quota_weight_usd`)** = `1×` API-equivalent LLM cost (proportional to 5h/weekly quota depletion). An architecture that saves `$0.002` in external API cash by burning `+$0.15` of Opus quota (`+50%` quota depletion) is **not** a free lunch for quota-constrained subscribers — both currencies must be shown together.

---

## 3. Post-Hoc Sensitivity Reanalysis of Frozen Campaigns

> **Epistemic caveat:** All figures below are **post-hoc sensitivity reanalyses** of frozen traces using verified Dec 2026 API rate cards and subscription discount multipliers `k ∈ {1, 5, 10, 20, 50, ∞}` (`effective_total = llm_actual / k + api_cash`). They do **not** alter the pre-registered outcomes of `c5-confirmation-holdout-v1` in [docs/84](84-pleb-vs-parallel-mcp-evaluation.md).

### 3.1 `c5-confirmation-holdout-v1` (`pleb_mcp_core` vs. `parallel_mcp_core`, `n = 48` / `m = 16` per harness)

Repricing `gpt-6.3-astra` from placeholder `$10/$1/$40` to verified `$8/$0.40/$40` drops Codex LLM totals from `$12.30 / $11.18*` to **`$9.35` (Parallel) / `$8.51` (`pleb`)** (`-9.0%`). Because Parallel switched `fast`-tier billing from `$0.000` to `$0.001` mid-run (`06:13:42Z`), both **observed credits** (conservative) and **full-metered credits** (`$0.001` `fast` + `$0.005` `advanced` across all `3` replicates: Claude `247` vs. `26`; Codex `209` vs. `3`) are shown with exact cluster sign-flip p-values (`m = 16`):

| Harness & Credit Basis | Discount Band (`k`) | Parallel Eff. Total | `pleb` Eff. Total | Total Δ (`%`) | `$/Verified` Δ (`%`) | API Share of Par | Cluster Sign-Flip `p` |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Claude** (observed `113` vs. `26` cr) | `1×` API list | `$12.74` | `$11.38` | `-10.7%` | `-18.8%` | `0.9%` | `0.0845` |
| **Claude** (observed) | `5×` sub | `$2.64` | `$2.30` | `-12.9%` | `-20.8%` | `4.3%` | **`0.0426`** |
| **Claude** (observed) | `10×` sub | `$1.38` | `$1.16` | `-15.6%` | `-23.3%` | `8.2%` | **`0.0198`** |
| **Claude** (observed) | `20×` sub | `$0.74` | `$0.59` | `-20.2%` | `-27.5%` | `15.2%` | **`0.0039`** |
| **Claude** (full-metered `247` vs. `26` cr) | `1×` API list | `$12.88` | `$11.38` | `-11.6%` | `-19.6%` | `1.9%` | `0.0606` |
| **Claude** (full-metered) | `5×` sub | `$2.77` | `$2.30` | `-17.1%` | `-24.7%` | `8.9%` | **`0.0075`** |
| **Claude** (full-metered) | `10×` sub | `$1.51` | `$1.16` | `-23.1%` | `-30.0%` | `16.4%` | **`0.0009`** |
| **Claude** (full-metered) | `20×` sub | `$0.88` | `$0.59` | `-32.4%` | `-38.5%` | `28.1%` | **`0.0002`** |
| **Claude** (full-metered) | Cash-only (`∞×`) | `$0.247` | `$0.026` | `-89.5%` | `-90.4%` | `100.0%` | **`<0.0001`** |
| **Codex** (observed `85` vs. `3` cr, real `$8/$0.40/$40`) | `1×` API list | `$9.44` | `$8.52` | `-9.8%` | `-14.1%` | `0.9%` | **`0.0385`** |
| **Codex** (observed) | `5×` sub | `$1.96` | `$1.71` | `-12.8%` | `-16.9%` | `4.3%` | **`0.0120`** |
| **Codex** (observed) | `10×` sub | `$1.02` | `$0.85` | `-16.3%` | `-20.2%` | `8.3%` | **`0.0047`** |
| **Codex** (observed) | `20×` sub | `$0.55` | `$0.43` | `-22.4%` | `-26.1%` | `15.4%` | **`0.0011`** |
| **Codex** (full-metered `209` vs. `3` cr) | `1×` API list | `$9.56` | `$8.52` | `-10.9%` | `-15.2%` | `2.2%` | **`0.0181`** |
| **Codex** (full-metered) | `5×` sub | `$2.08` | `$1.71` | `-18.0%` | `-21.9%` | `10.1%` | **`0.0002`** |
| **Codex** (full-metered) | `10×` sub | `$1.14` | `$0.85` | `-25.3%` | `-28.9%` | `18.3%` | **`<0.0001`** |
| **Codex** (full-metered) | `20×` sub | `$0.68` | `$0.43` | `-36.6%` | `-39.7%` | `30.9%` | **`<0.0001`** |
| **Codex** (full-metered) | Cash-only (`∞×`) | `$0.209` | `$0.003` | `-98.6%` | `-98.6%` | `100.0%` | **`<0.0001`** |

**Key takeaway:** Under verified OpenAI rates, `pleb` already crosses `p < 0.05` on Codex total cost even at `1×` API list (`p = 0.0385` observed / `0.0181` full-metered). Under realistic `5×–20×` coding subscriptions, `pleb` cuts effective total cost by **`17%–32%` on Claude** (`p = 0.0075` to `0.0002`) and **`18%–37%` on Codex** (`p = 0.0002` to `<0.0001`) while ALSO cutting LLM quota burn (`-9% to -10%`).

### 3.2 `stage2-hard-v1` (Native Bundled Tools vs. `pleb` + Exa `lite` `$0.004`/cr) & `surrealdb-competitive-v1`

- **`stage2-hard-v1` repriced with real Dec 2026 rates:**
  - Antigravity (`gemini-4-neon` `$3/$0.15/$15` vs. `$10/$1/$40` placeholder) falls `3.6×` from `$58.27 / $59.23*` to **`$16.00` (native) / `$16.07` (`pleb`)**. Codex falls from `$17.23 / $12.05*` to **`$11.74` (native) / `$8.19` (`pleb`)** (`-30.2%` LLM quota burn).
  - **Important subscriber nuance vs. bundled `$0`-extra-cash native search:** When `pleb` uses paid Exa `lite` (`$0.004`/search = `$0.29–$0.58` across 28 hard tasks), paid search becomes `21%–32%` of effective spend at `10×` sub — slightly tipping cash against `$0` bundled native tools (`$1.35 vs. $1.19` Cl, `$1.21 vs. $1.17` Cx, `$2.19 vs. $1.60` Agy) *unless* the user stays within Exa's `$10/mo` free grant (`2,500` `lite` searches = `$0` cash), routes `pleb_search` through Parallel `fast` (`$0.001`, `4×` cheaper + `$5/mo` free), or uses keyless DDG (`$0`).
- **`surrealdb-competitive-v1` (Claude Opus 5.6, `12` tasks):**
  - At `1×` API list, `pleb` ran `1.85×` faster (`38.7s` vs. `71.6s`) but spent `+$2.00` more than `bare_exa` and `+$2.68` more than `bare_firecrawl` because Claude's native `WebFetch` offloads summarization to Haiku (`$0.10/$0.50`) while `pleb_fetch` returns direct verbatim Markdown into Opus context.
  - Under `10×–20×` subscriptions, that cash gap shrinks to **`+$0.05–$0.15` total (`0.4–1.3¢`/task)** vs. `bare_exa` and **`+$0.12–$0.26` (`1.0–2.2¢`/task)** vs. `bare_firecrawl` — though **Opus quota burn remains `~50%` higher** than Haiku-summarized native `WebFetch`, confirming why dual-currency reporting is essential.

---

## 4. Empirical Power & Minimum Detectable Effects (From `c5`, `3` Replicates)

Using the actual `c5-confirmation-holdout-v1` paired cluster-mean standard deviations (`3` replicates/task, two-sided `α = 0.05`, `80%` power, `t`-critical for `df = m - 1`):

| Harness | Metric | Observed `c5` `Δ` | Cluster-Mean `SD` (`3r`) | `MDE(m=16)` | `MDE(m=26)` | `MDE(m=30)` | `MDE(m=48)` |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Claude** | Wall latency (`s`) | `-2.05 s` | `10.29 s` | `±7.21 s` | `±5.65 s` | `±5.26 s` | `±4.16 s` |
| **Claude** | `1×` API LLM (`$`) | `-$0.0265` | `$0.0607` | `±$0.0425` | `±$0.0334` | `±$0.0311` | `±$0.0246` |
| **Claude** | `10×` sub eff. cost (`$`) | `-$0.0073` | `$0.0079` | **`±$0.0055`** | **`±$0.0043`** | **`±$0.0040`** | **`±$0.0032`** |
| **Codex** | Wall latency (`s`) | `-2.72 s` | `9.85 s` | `±6.90 s` | `±5.41 s` | `±5.04 s` | `±3.98 s` |
| **Codex** | `1×` API LLM (`$`) | `-$0.0175` | `$0.0359` | `±$0.0252` | `±$0.0197` | `±$0.0184` | `±$0.0145` |
| **Codex** | `10×` sub eff. cost (`$`) | `-$0.0060` | `$0.0069` | **`±$0.0048`** | **`±$0.0038`** | **`±$0.0035`** | **`±$0.0028`** |

**Sizing implications:**
- `m = 16 × 3r` is **already well powered (`80%+`)** for `10×` subscription-adjusted cost (`MDE ±$0.0048–$0.0055` vs. observed `-$0.0060` to `-$0.0073`) and external API credit reductions, and for large latency shifts (`> 7s`, such as vs. slower hosted scrapers/browsers).
- `m = 30 × 3r` (`holdout_v2.jsonl` `14` + fresh `c6_fresh` `16`) brings `1×` API LLM MDE down to `±$0.018–$0.031` and latency MDE down to `±5.0–5.3s` (catching `~15%–20%` speedups cleanly).
- Binary accuracy gaps of `4–8 pp` (`83%` vs. `90%`) remain inherently expensive to power (`m >= 100+` independent clusters); follow-up waves should **not** over-claim binary superiority from `m = 16–30` and should instead pre-register **non-inferiority / parity on strict `verified_pass` (`Δ >= -5 pp`)** paired with **superiority on efficiency (`sub10` cost, API cash, output bytes, turns, latency, and `0` stale `url_404`)**.

---

## 5. Staged `ab-harness-v6` Follow-Up Evaluation Plan

Per-trial actual API benchmarks from `c5` (verified Dec 2026 rates):
- `claude-opus-5-6` (`high`): `~$0.25/trial`
- `gpt-6.3-astra` (`high`): `~$0.186/trial`
- `claude-sonnet-5-6` (`high`): `~$0.125/trial` (est. `0.5×` Opus)
- `gpt-6.2-sol` (`high`): `~$0.046/trial` (est. `0.25×` Astra)
- `gemini-4-hydrogen` / `neon`: `~$0.10–$0.28/trial`

### Stage A — `ab-harness-v6` Infrastructure Prep (Cost: `$0`)
*Strictly additive / new version directory or versioned scripts so frozen `c5` artifacts remain valid.*
1. **Verified Dec 2026 rate table (`schema.py`) + dual-currency reporter (`report.py`):**
   - Replace `$10/$1/$40` placeholders with verified rates (`gpt-6.3-astra` `$8/$0.40/$40`, `gemini-4-neon` `$3/$0.15/$15`, plus `sonnet-5-6`, `haiku-5-5`, `gpt-6.2-sol`, `gemini-4-hydrogen`, `gemini-4-carbon`).
   - Emit both **API list (`1×`)**, **subscription-adjusted bands (`5×`, `10×`, `20×`, cash-only `∞×`)**, and **LLM quota weight (`1×` API token equiv.)** in every campaign summary table.
   - Track provider credit burn with real unit rates (`Parallel fast $0.001 / adv $0.005`, `Exa lite $0.004 / auto $0.007 / contents $0.001`, `Firecrawl $0.001–$0.002/cr`, `DDG $0`).
2. **Chronological repeat-fetch telemetry:** Fix the reverse-chronological `history_records` ordering bug from `analyze_c5.py` so `c6+` reports true chronological repeats split into `concurrent_overlap`, `escalation`, `unpinned_sequential`, and `pinned_hit` (verifying singleflight directly on live traces).
3. **True competitor MCP / CLI adapters (with zero custom wrappers that handicap competitors):**
   - **`mcp.exa.ai`** (hosted Exa MCP, `web_search_exa` + `crawling_exa` / `get_code_context_exa`, metered from response usage metadata).
   - **`firecrawl-mcp` / `firecrawl-cli`** (install official `@mendable/firecrawl-mcp` or `firecrawl` CLI, enforce fair concurrency and credit metering from API response headers/metadata).
   - **`wick`** (local binary already installed at `/Volumes/rabbitx10/dev/rust/cargo/bin/wick`, paired with identical Parallel `fast` or Exa search backend for clean fetch-layer attribution).
   - **Keyless `pleb` (DDG search + local fetch)** arm to measure the true `$0.00` external-API-cash operating point.
4. **Rubric hygiene for `c6+`:** Clarify the three `c5` ambiguities (`posthog` base vs. add-on rate, `jetblue` standard vs. group 2nd bag, `unicode_tr29` context inclusion) in a fresh `c6_fresh_16.jsonl` task file (zero `pleb` vetting, neutral reachability checks only) without touching frozen `confirmation_holdout_v1.jsonl`.

### Stage B — `C3-Exp2` Gate: Did `7f81eb0` Break the Speed & Claude-Turn Tie?
- **Comparison:** Immutable `research/ab-campaigns/bin/pleb-34c91a7` vs. new immutable `research/ab-campaigns/bin/pleb-7f81eb0` (both `McpProfile::Core`, Parallel `fast` search).
- **Task set:** `dev_26` (`26` tasks, `2` arms × `2` harnesses).
- **Phase B1 (1-rep smoke):** `104` trials · est. **`~$22.70`** actual API (`$13.00` Claude + `$9.70` Codex) + `~$0.10` Parallel credits.
- **Promotion gate to 3-rep (`312` trials, `~$68` total) or straight to Stage C:**
  1. Claude mean turns drop `>= 0.7` (closing >50% of the `+1.38` gap vs. Parallel),
  2. Concurrent same-URL network repeats drop from `11 -> 0` with zero `digest_mismatch` / custody violations,
  3. Zero `urls[]` `http1` bot-block regressions vs. single-URL `cronet`,
  4. Strict `verified_pass` non-inferior (`>= 24/26` on both harnesses).

### Stage C — True Hosted & Local Competitor Confirmation Waves (`m = 30` Pooled or `m = 16 × 3r` Per Competitor)
Use `holdout_v2.jsonl` (`14` neutrally repaired tasks) + `c6_fresh_16.jsonl` (`16` brand-new unvetted family-disjoint tasks) = **`m = 30` independent family clusters**:

| Wave | Arms Compared | Harnesses | Design | Est. Actual API Cost | Key Claim Tested |
| :--- | :--- | :--- | :--- | ---: | :--- |
| **C6a — Parallel Re-Match** | `pleb-7f81eb0` (`Core` + `urls[]` + singleflight) vs. `parallel_mcp_core` (full `$0.001` metered) | Claude Opus 5.6 + GPT-6.3 Astra | `16` fresh × `3r` (`192` trials) | **`~$42`** (`$24` Cl + `$18` Cx) | Breaks Claude turn/latency tie; confirms `10×` sub cost win (`p < 0.001`) + `bis_basel3` fix |
| **C6b — Official Exa MCP** | `pleb-7f81eb0` (Exa `lite` or Parallel `fast` search) vs. official `mcp.exa.ai` | Claude Opus 5.6 + GPT-6.3 Astra | `16` × `3r` (`192` trials) | **`~$42`** + `~$1.50` Exa | True hosted Exa MCP baseline (replaces earlier `bare_exa` proxy); tests Exa `4×–7×` higher search/contents cost under `10×` sub |
| **C6c — Official Firecrawl MCP** | `pleb-7f81eb0` vs. official Firecrawl MCP (`search` + `scrape`) | Claude Opus 5.6 + GPT-6.3 Astra | `16` × `3r` (`192` trials) | **`~$42`** + `~$1–$2` FC | True hosted Firecrawl MCP baseline (concurrency, JS speed, stale-cache & credit cost under `10×` sub) |
| **C6d — Local Peer (`wick`) & Keyless DDG** | `pleb-7f81eb0` (Parallel `fast`) vs. `pleb-7f81eb0` (DDG `$0`) vs. `wick` | Claude Opus 5.6 + GPT-6.3 Astra | `14` (`holdout_v2`) × `2r` (`168` trials) | **`~$37`** | Local-vs-local extraction/speed benchmark + true `$0` external-API-cash operating point |

*(Tip: running C6a/C6b/C6c as a shared-baseline multi-arm wave on the same `m = 16 × 3r` schedule shares the `pleb-7f81eb0` arm once instead of running it 3 times — cutting total Stage C spend from `~$126` to **`~$84`** across all 3 hosted competitors!)*

### Stage D — Mid/Low-Cost Model Cell & Stratified Human Grade Audit
1. **Mid-tier / value model cell (`claude-sonnet-5-6` + `gpt-6.2-sol`, or `gemini-4-hydrogen`):**
   - On `gpt-6.2-sol` (`$2/$0.10/$10`, `~$0.046/trial`), Parallel/Exa/Firecrawl API credits are **`10%–35%` of total cost even at `1×` raw API list** (and `50%–85%` under `5×–10×` subscriptions).
   - `16` tasks × `3r` × `2` arms (`pleb` vs. `parallel_mcp_core` or `mcp.exa.ai`) = `96` trials/harness: **`~$12.00`** on Sonnet 5.6 and **`~$4.50`** on GPT-6.2 Sol!
2. **Stratified Human Grade Audit (`n = 50` trials, `$0` API cost):**
   - Blindly sample `50` trials across `c5` + `c6` (all judge-disagreement trials + all `verified_pass != rubric_pass` edge cases + stratified random passing trials), record human pass/fail before unmasking arm labels, and report human–judge Cohen's `κ` and directional bias (`Δ_bias` between arms). This permanently closes the `"0 human-audited grades"` caveat from [docs/84](84-pleb-vs-parallel-mcp-evaluation.md).

---

## 6. Recommended Execution Order & Budget Summary

| Priority | Stage | Actual API Budget (Est.) | Decision Unlocked |
| :---: | :--- | ---: | :--- |
| **1** | **Stage A (`ab-harness-v6` prep)** | `$0` | Fixes Codex/Gemini rates, dual-currency reporting, chronological repeat telemetry, official Exa/Firecrawl/`wick` adapters |
| **2** | **Stage B (`C3-Exp2` 1-rep smoke: `34c91a7` vs. `7f81eb0`)** | `~$23` | Proves whether `urls[]` + singleflight cuts Claude turns/latency without `http1` regression before spending on external competitors |
| **3** | **Stage C (Shared-baseline 4-arm wave: `pleb`, Parallel, Exa MCP, Firecrawl MCP on `c6_fresh_16 × 3r`)** | `~$84` | Powered head-to-head evidence across all 3 hosted competitors under both `1×` API and `5×–20×` subscription economics |
| **4** | **Stage D (`gpt-6.2-sol` + `claude-sonnet-5-6` cell + `n = 50` human audit)** | `~$17` | Proves non-frontier model economics where API credits dominate even at `1×` API list, and closes the blind-judge human calibration gap |
