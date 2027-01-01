# Benchmarks and Competitor Evaluation

This document summarizes `pleb`'s reproducible offline extraction benchmarks alongside **`704` controlled live AI agent A/B trials** (`c5`, `c6`, `c6d`, plus `104` `C3-Exp2` causal-ablation trials) comparing `pleb mcp --profile core` against official hosted MCP servers from **Parallel**, **Exa**, and **Firecrawl**, **`288` controlled confirmation trials** comparing `pleb` against upstream **Wick** (`c7-wick-confirm-v1`), and **`312` paired internal ablation trials** (`Docs 89 Wave 4`) across four models (`claude-opus-5-6`, `gpt-6.3-astra`, `claude-sonnet-5-6`, `gpt-6.2-sol`) and two harnesses (`Claude Code`, `Codex`).

Detailed chronological logs and raw per-campaign breakdowns live in:
- [docs/84-pleb-vs-parallel-mcp-evaluation.md](docs/84-pleb-vs-parallel-mcp-evaluation.md) — `c5` holdout (`192` trials, `pleb` vs. Parallel MCP)
- [docs/85-pricing-and-followup-eval-plan.md](docs/85-pricing-and-followup-eval-plan.md) — Dec 2026 API & subscription-adjusted pricing analysis
- [docs/86-c6-hosted-competitors-evaluation.md](docs/86-c6-hosted-competitors-evaluation.md) — `C3-Exp2` ablation (`104` trials) + `c6` flagship 4-way (`384` trials)
- [docs/87-shadow-dom-and-stage-d-evaluation.md](docs/87-shadow-dom-and-stage-d-evaluation.md) — Open Shadow DOM structural fix + `c6d` mid-tier 4-way & Firecrawl 3-tool counterfactual (`128` trials) + blind human audit pack
- [docs/90-docs89-wave4-ablation-evaluation.md](docs/90-docs89-wave4-ablation-evaluation.md) — `Docs 89 Wave 4` paired ablations & Stage 2 confirmation (`312` trials + `8`-site live docs-index probes)

---

## Executive Summary

- **External API cash (`-75%` to `-96%`):** Across every model tier and harness, `pleb` cut external web API cash spend by **`75%–94%`** against Parallel, Exa, and conservative Firecrawl estimates (`p <= 0.0006` on all comparisons) — and by **`~96%`** against Firecrawl's actual server-billed credit burn (`1,613` credits in `c6`, `477` credits in `c6d`).
- **Subscription-adjusted & mid-tier total cost:** Most coding-agent users run on fixed-price subscriptions (`5×–20×` cheaper per effective token than 1× API list rates) or mid-tier `$2/$0.10/$10` models (`Sonnet` / `Sol`), where external search/fetch fees dominate total cash cost.
  - On **mid-tier models (`c6d`, `128` trials)**, `pleb_mcp_core` (`a2bf561`) was **sole Pareto-optimal in `5/6` matchups**, cutting `10×` subscription cost by **`26%–32%`** vs. Parallel and Firecrawl on Claude Sonnet (`p <= 0.0145`) and by **`51%–60%`** across **all three competitors** on GPT-6.2 Sol (`p <= 0.00043`).
  - On **flagship models (`c5` + `c6`, `576` trials)**, `pleb_mcp_core` was **sole Pareto-optimal** against Parallel on both harnesses in both `c5` and `c6`, and beat default hosted Firecrawl across every cost band (`1×` `-38%/-39%`, `10×` `-44%/-49%`, `20×` `-49%/-56%`, `Holm p <= 0.0153`).
- **Firecrawl cost gap is structural, not just schema bloat:** Both hosted Firecrawl (`41` tools, `123.9–204.8 KiB`) and official local `npx firecrawl-mcp@3.47.0` (`41` tools, `174.7 KiB`) expose 41 tools with no built-in core-only flag. Even in a charitable 3-tool counterfactual (`firecrawl_scrape`, `firecrawl_search`, `firecrawl_map` = `27.2 KiB`), `pleb` still beat Firecrawl across every cost band (`1×`, `5×`, `10×`, `20×`, API cash) on both Sonnet and Sol (`p <= 0.0285`), while Firecrawl's server still billed `14.91` credits/trial (`3.98×` above minimum published per-call estimates).
- **Real trade-off vs. Exa (speed vs. verbatim grounding & API cash):** **Exa MCP is consistently faster at median wall time** (`21.2s` vs. `23.7s` Opus; `22.3s` vs. `31.5s` Sonnet; `35.2s` vs. `48.9s` Sol) because pre-indexed cloud retrieval avoids live origin fetches. The trade-off is **`87%–94%` higher API cash** and higher strict verbatim quote misses (`23` vs. `8` `quote_missing` on Astra; `10` vs. `0` on Sol) when pages change or require exact live table/spec text.

---

## 1. MCP Wire Footprint and Architecture

| Surface | Tools | `tools/list` Wire Size | Execution Model | Billing Model |
| :--- | ---: | ---: | :--- | :--- |
| **`pleb mcp --profile core`** | 3 | **`4,055 B`** (`< 4 KiB` cap) | Local Cronet (`Chromium 154`) + warm CEF + sandboxed PDF + BYO search | `$0` for fetch/render/PDF; BYO search only (`$0.001`/Parallel fast query) |
| **`exa_mcp`** (hosted) | 3 | `2,877 B` | Hosted semantic index + cloud crawl | Metered per search + crawl (`$0.007–$0.012`/trial typical) |
| **`parallel_mcp_core`** (hosted) | 2 | `14.8 KiB` | Hosted search + hosted extract | Metered search + extract credits |
| **`firecrawl_mcp`** (default hosted) | 41 | `123.9–204.8 KiB` | Hosted cloud scraper + search + vertical tools | Metered credits (`16.8` actual server cr/trial in `c6`) |
| **`firecrawl-mcp@3.47.0`** (local stdio) | 41 | `174.7 KiB` | Local stdio bridge to Firecrawl Cloud API (no core flag) | Same metered Firecrawl Cloud credits |
| **`firecrawl_mcp_core`** *(Stage D ablation)* | 3 | `27.2 KiB` | Official Firecrawl server filtered to `scrape`/`search`/`map` | Same metered credits (`14.91` actual server cr/trial in `c6d`) |

---

## 2. Live End-to-End Agent A/B Results (`704` Controlled Trials)

### Protocol Highlights
- **Blinding & verification:** Every trial runs in an isolated workspace and isolated state directory with randomized arm order inside paired task blocks. Ground-truth verification combines (1) a neutral Playwright+HTTP quote verifier (`--render`) checking every cited verbatim quote against live origin text, and (2) dual cross-family blind judges (`both-must-pass` adjudication; zero arm/model/tool labels).
- **Dual-currency cost:** Reports `1×` API list (`LLM/1 + API cash`), subscription-adjusted `5×`, `10×`, and `20×` effective cost (`LLM/k + API cash`), and pure external `API cash`. All statistical tests use exact paired cluster sign-flip permutation tests over independent task families (`m = 16`), with Holm-Bonferroni correction across the `3` competitors per harness where noted.
- **Fair search baseline:** In all three campaigns below, `pleb` was configured with `Parallel` fast search (`PARALLEL_API_KEY` only), giving `pleb` and `parallel_mcp_core` the same underlying search index while isolating local acquisition/extraction/caching vs. hosted cloud extraction.

### 2.1 Mid-Tier Models (`c6d`, `$2/$0.10/$10` Band, Post-Shadow-DOM Fix `a2bf561`, `128` Trials)

`c6_fresh_16` (`16` family-disjoint tasks × `1` rep × `4` arms × `2` harnesses = `128/128` compliant). `firecrawl_mcp_core` is the 3-tool schema-bloat counterfactual (`27.2 KiB`).

| Harness (`Model`) | Arm | Rubric | Verified | Med Wall | Total LLM | Est. API Cash | `1×` \$/Verif | `10×` \$/Verif | `20×` \$/Verif | `quote_missing` |
| :--- | :--- | :---: | :---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `claude` (`sonnet-5-6`) | **`pleb_mcp_core`** | 93.8% | **81.2%** | 31.5s | \$2.617 | **\$0.013** | \$0.202 | **\$0.0211** | **\$0.0111** | 2 |
| `claude` (`sonnet-5-6`) | `parallel_mcp_core` | 93.8% | 68.8% | 28.4s | \$3.139 | \$0.059 | \$0.291 | \$0.0339 | \$0.0196 | 5 |
| `claude` (`sonnet-5-6`) | `exa_mcp` | 100.0% | 68.8% | **22.3s** | **\$1.899** | \$0.110 | **\$0.183** | \$0.0273 | \$0.0186 | 4 |
| `claude` (`sonnet-5-6`) | `firecrawl_mcp_core` | 93.8% | 68.8% | 29.4s | \$3.427 | \$0.060† | \$0.317 | \$0.0366 | \$0.0210 | **0** |
| `codex` (`gpt-6.2-sol`) | **`pleb_mcp_core`** | **100.0%** | **81.2%** | 48.9s | \$0.998 | **\$0.012** | **\$0.078** | **\$0.0086** | **\$0.0048** | **0** |
| `codex` (`gpt-6.2-sol`) | `parallel_mcp_core` | **100.0%** | 68.8% | 49.1s | \$1.076 | \$0.121 | \$0.109 | \$0.0208 | \$0.0159 | 4 |
| `codex` (`gpt-6.2-sol`) | `exa_mcp` | **100.0%** | 56.2% | **35.2s** | **\$0.820** | \$0.195 | \$0.113 | \$0.0308 | \$0.0262 | 10 |
| `codex` (`gpt-6.2-sol`) | `firecrawl_mcp_core` | **100.0%** | **81.2%** | 49.9s | \$1.472 | \$0.093† | \$0.120 | \$0.0185 | \$0.0128 | **0** |

**Exact paired cost deltas (`pleb_mcp_core` vs. competitor, `n = 16` tasks/harness):**

| Harness | Competitor | `1×` API (`p`) | `5×` Sub (`p`) | `10×` Sub (`p`) | `20×` Sub (`p`) | API Cash (`p`) | Pareto Winner |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `claude` | `parallel_mcp_core` | -17.8% (`0.219`) | -21.9% (`0.076`) | **-26.3% (`0.0145`)** | **-33.4% (`0.00015`)** | **-78.0% (`0.00003`)** | **`pleb_mcp_core`** |
| `claude` | `exa_mcp` | +30.9% (`0.106`) | +9.5% (`0.586`) | -8.4% (`0.620`) | -29.8% (`0.089`) | **-88.2% (`0.00003`)** | `exa_mcp`, `pleb_mcp_core` |
| `claude` | `firecrawl_mcp_core` | **-24.6% (`0.0285`)** | **-28.0% (`0.0148`)** | **-31.7% (`0.0069`)** | **-37.7% (`0.0020`)** | **-78.2% (`0.00003`)** | **`pleb_mcp_core`** |
| `codex` | `parallel_mcp_core` | -15.6% (`0.140`) | **-37.1% (`0.0026`)** | **-51.1% (`0.00043`)** | **-64.6% (`0.00009`)** | **-90.1% (`0.00006`)** | **`pleb_mcp_core`** |
| `codex` | `exa_mcp` | -0.5% (`0.966`) | **-41.1% (`0.0037`)** | **-59.6% (`0.00024`)** | **-73.8% (`0.00006`)** | **-93.8% (`0.00003`)** | **`pleb_mcp_core`** |
| `codex` | `firecrawl_mcp_core` | **-35.4% (`0.0060`)** | **-45.3% (`0.0011`)** | **-53.4% (`0.00043`)** | **-62.8% (`0.00024`)** | **-87.1% (`0.00009`)** | **`pleb_mcp_core`** |

*†Actual Firecrawl server-billed burn verified via `GET /v2/team/credit-usage` (`787 -> 310` remaining): `477` credits across `32` trials (`\$0.606` at Hobby `\$0.00127/cr`, `3.98×` above conservative bridge estimates `\$0.152`). All p-values conservatively use the lower bridge estimates.*

### 2.2 Flagship Models (`c6`, `384` Trials & `c5` Holdout, `192` Trials)

**`c6-hosted-competitors-v1`** (`claude-opus-5-6` `$4/$0.20/$20` + `gpt-6.3-astra` `$8/$0.40/$40`, `16` fresh tasks × `3` reps × `4` arms = `383/384` compliant, pre-Shadow-DOM fix `7f81eb0`):

| Harness (`Model`) | Arm (`tools/list`) | Rubric | Verified | Med Wall | Total LLM | Est. API Cash (Actual†) | `1×` \$/Verif | `10×` \$/Verif | `20×` Total | Pareto vs. `pleb` |
| :--- | :--- | :---: | :---: | :---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `claude` (`opus-5-6`) | **`pleb_mcp_core`** (`4.0 KiB`) | 91.7% | **81.2%** | 23.7s | \$12.27 | **\$0.036** | \$0.316 | **\$0.0324** | **\$0.650** | — |
| `claude` (`opus-5-6`) | `parallel_mcp_core` (`14.8 KiB`) | 93.8% | 75.0% | 26.3s | \$15.52 | \$0.278 | \$0.439 | \$0.0508 | \$1.054 | **`pleb` (sole)** |
| `claude` (`opus-5-6`) | `exa_mcp` (`2.8 KiB`) | 93.8% | 79.2% | **21.2s** | **\$10.78** | \$0.341 | **\$0.293** | \$0.0373 | \$0.880 | Tie (`exa`, `pleb`) |
| `claude` (`opus-5-6`) | `firecrawl_mcp` (`123.9 KiB`) | 93.8% | **81.2%** | 28.3s | \$19.62 | \$0.301 (`~\$0.83†`) | \$0.511 | \$0.0580 | \$1.282 | **`pleb` (sole)** |
| `codex` (`gpt-6.3-astra`) | **`pleb_mcp_core`** (`4.0 KiB`) | **100.0%** | 72.9% | 35.6s | \$9.80 | **\$0.049** | \$0.282 | **\$0.0294** | **\$0.539** | — |
| `codex` (`gpt-6.3-astra`) | `parallel_mcp_core` (`14.8 KiB`) | **100.0%** | 66.7% | 41.7s | \$9.24 | \$0.192 | \$0.295 | \$0.0349 | \$0.654 | **`pleb` (sole)** |
| `codex` (`gpt-6.3-astra`) | `exa_mcp` (`2.8 KiB`) | **100.0%** | 62.5% | **35.3s** | **\$8.05** | \$0.369 | **\$0.281** | \$0.0391 | \$0.771 | Tie (`exa`, `pleb`) |
| `codex` (`gpt-6.3-astra`) | `firecrawl_mcp` (`123.9 KiB`) | 97.9% | **77.1%** | 60.0s | \$15.62 | \$0.442 (`~\$1.22†`) | \$0.434 | \$0.0542 | \$1.223 | Tie (`fc`, `pleb`) |

*†Actual Firecrawl server burn across `96` `c6` trials was `1,613` credits (`2,400 -> 787` = `\$2.05` Hobby / `\$3.23` PAYG, `2.76×` above bridge estimates). On Claude `c6` full ITT, `pleb` beat all three competitors at `20×` (`Holm p <= 0.0143`) and cut API cash `75%–89%` (`Holm p <= 0.0006`) across all 6 comparisons. On Codex `c6`, one Shadow DOM defect (`alaskaair.com`, fixed in `a2bf561`) caused `29%` of `pleb` wall time and `57%` of `pleb` credits; excluding that single outlier (`m = 15`), Codex `pleb` beat all three competitors at `10×`/`20×` (`Holm p <= 0.0010`) and ran faster by mean than all three.*

**`c5-confirmation-holdout-v1`** (`16` separate holdout tasks × `3` reps × `2` arms × `2` harnesses = `192` trials, `pleb-34c91a7` vs. `parallel_mcp_core`):
- **Claude Opus 5.6:** `pleb` was **sole Pareto-optimal** — `91.7%` vs. `83.3%` verified (`95.8%` vs. `95.8%` rubric), `22.2s` vs. `23.1s` median (`37.0s` vs. `47.1s` p95), `\$0.258` vs. `\$0.316` 1× \$/verif (`-18.2%`), and `26` vs. `113` search credits (`-77.0%`).
- **Codex GPT-6.3 Astra:** `pleb` was **sole Pareto-optimal** — `87.5%` vs. `83.3%` verified (`100.0%` vs. `95.8%` rubric), `36.0s` vs. `37.1s` median (`52.3s` vs. `60.2s` p95), `\$0.266` vs. `\$0.308` 1× \$/verif (`-13.5%`), and `3` vs. `85` search credits (`-96.5%`).

### 2.3 Before/After Case Study: Open Shadow DOM Fix (`alaskaair.com`)

Fixing open Shadow DOM capture, `<slot>` projection, shadow-root ID scoping, active `aria-controls` `inert` disclosure rescue beside cookie dialogs, and chrome-only custom-element JS-shell detection (`cd5ac77`..`a2bf561`) eliminated the `c6` Alaska outlier completely:
- **Claude:** `5–6` search credits / `20–26` ops / `63.2–79.8s` (`c6`, `7f81eb0`) → **`1.0` credit / `4` ops / `37.3s` (`c6d`, `a2bf561`, lowest LLM + API cost of all 4 arms, `verified=True`)**.
- **Codex:** `7–12` search credits / `30–115` ops / `120.7–340.6s` (`c6`, `7f81eb0`) → **`1.0` credit / `14` ops / `71.5s` (`c6d`, `a2bf561`, `verified=True`, while both Parallel and Exa failed quote verification on Alaska on Codex)**.

### 2.4 Upstream Wick Confirmation (`c7-wick-confirm-v1`, `288` Trials, Dec 31 2026)

`c7_fresh_16` (`16` fresh zero-overlap task families × `3` reps × `3` arms × `2` mid-tier harnesses = `288/288` compliant under `ab-harness-v9`, comparing upstream `wick 0.13.18` + DDG, `pleb 1.1.0` + DDG, and `pleb 1.1.0` + Parallel fast search):

| Harness (`Model`) | Arm | Rubric | Verified | Med Wall | `1×` \$/Verif | `10×` \$/Verif | API Cash | Tool Output |
| :--- | :--- | :---: | :---: | :---: | ---: | ---: | ---: | ---: |
| `claude` (`sonnet-5-6`) | `wick_mcp_core` (DDG) | 100.0% | 85.4% | 25.4s | \$0.241 | \$0.0241 | \$0.000 | `4,332 KB` |
| `claude` (`sonnet-5-6`) | **`pleb_mcp_core_ddg`** | 97.9% | 83.3% | **23.6s** | \$0.144 | \$0.0144 | \$0.000 | `1,616 KB` |
| `claude` (`sonnet-5-6`) | **`pleb_mcp_core`** (Parallel) | **100.0%** | **91.7%** | 23.8s | **\$0.131** | **\$0.0138** | \$0.031 | **`1,580 KB`** |
| `codex` (`gpt-6.2-sol`) | `wick_mcp_core` (DDG) | 100.0% | 85.4% | 38.3s | \$0.057 | **\$0.0057** | \$0.000 | `26,229 KB` |
| `codex` (`gpt-6.2-sol`) | **`pleb_mcp_core_ddg`** | 100.0% | 85.4% | **38.0s** | **\$0.057** | **\$0.0057** | \$0.000 | **`1,555 KB`** |
| `codex` (`gpt-6.2-sol`) | **`pleb_mcp_core`** (Parallel) | **100.0%** | **91.7%** | 38.4s | \$0.058 | \$0.0067 | \$0.043 | `2,543 KB` |

- **Primary (`wick` vs. `pleb` + DDG, verified pass):** Not separated on either harness (`85.4%` vs. `83.3%` Claude, `p = 1.0`; `85.4%` vs. `85.4%` Codex, `p = 1.0`), while `pleb` + DDG cut Claude `1×`/`10×` `$/verif` by **`~40%`** (`p = 0.0157`) and cut tool payload bytes **`63%`** on Claude and **`94%` (`17×`)** on Codex.
- **Secondary (`pleb` + Parallel):** Reached `91.7%` verified on both harnesses (`+6.2 pp` over Wick, Holm `p = 1.0` at `16` clusters) and was sole Pareto-optimal vs. Wick on Claude (`\$0.131` vs. `\$0.241` `1× $/verif`).
- **Post-`c7` fixes (`1.2.1`):** `c7` exposed two `pleb 1.1.0` bugs — daemon-dropped CEF cache custody (`digest_mismatch` on pinned follow-ups) and refusal of passwordless encrypted PDFs (Bosch BME280) — both fixed in `pleb 1.2.1` (`69e290c`, `61d4997`, `6626e50`, `eec76f2`), not yet re-run against Wick.

### 2.5 Internal `1.1.0 → 1.2.0` Ablation (`Docs 89 Wave 4`, `312` Trials, Dec 31 2026)

Per-track paired ablations (`96` trials) + Stage 2 confirmation & regression (`216` trials) across `claude-opus-5-6` and `gpt-6.3-astra` ([docs/90](docs/90-docs89-wave4-ablation-evaluation.md)):
- Candidate `pleb` strictly Pareto-dominated in **`10/12`** harness×campaign cells (`6/6` Claude, `4/6` Codex) with `312/312` compliant trials and `0 B` growth on `McpProfile::Core`.
- Track 1 (anchor/`#page=N`/`#L10-L20` window-starts) cut Claude `10×` cost **`-19.2%`** (`p = 0.0078`) and median latency **`-13.6%`** (`p = 0.0313`).
- Track 2 (deep-object JSON distillation + escalation-only SPA APIs + Stack Overflow feeds) lifted strict verified pass **`87.5% → 100.0%`** on both harnesses and cut baseline CEF escalations **`5 → 0`**.
- Track 3 (site-native docs indexes + passive fetch flywheel + cached-only RRF search) raised live `pleb map --focus` hit rate to **`8/8` (`100%`)** after the `ee0a488` `/llms.txt` ranking fix.

---

## 3. Offline Deterministic Extraction Benchmark

Reproducible via `cargo run --release --example corpus_benchmark` across `49` compact benchmark fixtures from [tests/corpus_evaluation.rs](tests/corpus_evaluation.rs) (`43` extractable documents in `Clean` -> `Markdown` + `6` non-extractable challenge/login/JS-shell gates; full suite verifies `238` contracts across `231` on-disk fixtures and `7` inline cases at `ratchet == 1.000`):

- **Byte reduction:** `70.2%` overall (`48,578` → `14,480` bytes; `75.3%` on HTML pages)
- **Throughput:** `53.6 us` mean release latency (`20.11 MiB/s` on Apple Silicon)
- **Gate classification:** `6/6` challenge, login-wall, and JS-shell gates classified before extraction

See [README-FULL.md#benchmarks](README-FULL.md#benchmarks) for the per-category table.

---

## 4. Honest Trade-Offs and Methodological Caveats

1. **Where hosted competitors win:**
   - **Exa MCP** is consistently faster at median wall time (`2.5s–13.7s` faster across Claude and Sol) because it serves pre-indexed content without live origin fetches. If latency matters more than strict verbatim origin verification or API cash, Exa sits on the Pareto frontier alongside `pleb`.
   - **Firecrawl** provides managed cloud anti-bot unblocking, browser click/form actions (`/interact`), and cloud LLM `/extract` pipelines. `pleb` intentionally fails closed on active CAPTCHAs and bot challenges (exit `2`, zero evasion).
   - **Parallel MCP** requires zero local binary or Chromium/CEF install and exposes a turnkey hosted endpoint.
2. **Methodological boundaries to keep in mind:**
   - **Point-in-time live web (Dec 2026):** Live pages, origin latency (e.g., `man.openbsd.org` during `c6`/`c6d`), and third-party API pricing evolve over time.
   - **Shared search index:** `pleb` used `Parallel` fast search (`PARALLEL_API_KEY`) across `c5`/`c6`/`c6d`. Users pairing `pleb` with keyless DuckDuckGo, self-hosted SearXNG, Brave, or Serper will see different search recall/cost profiles.
   - **Mid-tier sample size:** `c6d` ran `1` replicate per task (`n = 16` paired tasks per harness, `32` pooled across both mid-tier models), whereas `c5` and `c6` ran `3` replicates per task (`48` trials per arm/harness).
   - **Human calibration pending:** All `704` trials used neutral Playwright quote verification + dual blind cross-family LLM judges; a strictly blind stratified `n = 50` human audit pack (`research/ab-campaigns/human_audit/`) has been generated covering all `19/19` `c5 + c6` judge disagreements plus `31` stratified quote-fail/pass controls and awaits human grading to report human–judge Cohen's `κ`.
