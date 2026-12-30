# Open Shadow DOM Structural Fix, Stage D Mid-Tier & Firecrawl Core Ablation, and Blind Human Audit Pack (`docs/87`)

- **Date:** 2026-12-30
- **Commits:** `cd5ac77`, `e309e0d`, `a2bf561` (all linear on `main`, host binary + CEF `v6-meta`/`lifecycle-v2` synced)
- **Immutable Campaign Binary:** `research/ab-campaigns/bin/pleb-a2bf561` (`sha256: 20949fa6d374...`)
- **Campaign:** `c6d-midtier-and-fc-core-v1` (`128/128` compliant trials, `0` timeouts, `0` policy violations, `$16.11` total LLM + estimated API spend excluding blind judges, `frozen files unchanged`)
- **Human Audit Pack:** `research/ab-campaigns/human_audit/` (`n = 50` strictly blind stratified pack from `c5 + c6`, `0` blindness leaks, awaiting human grading)

---

## 1. Phase 1 — Structural Fix for Open Shadow DOM, `<slot>`, Shadow-ID Scoping, and Chrome-Only Custom-Element Shells

In Stage C (`docs/86`), a single custom-element site (`https://www.alaskaair.com/content/travel-info/baggage/checked-bags`) accounted for `100%` of Codex `pleb` concurrent repeats, `57%` of Codex `pleb` credits, and `29%` of Codex `pleb` wall time. Live DOM and CEF inspection uncovered a four-layer structural gap affecting any modern Web Components / Lit / Auro / Shoelace site:

1. **Chrome-only custom-element JS shell misclassification (`src/extract/dom/metrics.rs`, `src/classify.rs`):**
   - Static HTTP HTML (`545 KB`, `25` `<script>` tags, `> 400 KB` `__NEXT_DATA__`, `12` `<auro-skeleton>`, `2` `<borealis-json-gtr>`) had `3,275` chars of `<header>`/`<nav>`/`<footer>` text and **`0` bytes** of non-chrome prose, causing `classify_body` to short-circuit on `prose_bytes >= 600` and skip CEF auto-escalation.
   - **Fix:** Track `non_chrome_visible_text_len`, `empty_custom_element_count` (excluding decorative `*-icon`/`*-logo`/`*-svg`/`*-badge`/`*-divider`/`*-spacer`/`*-avatar`/`*-glyph`), and `has_custom_skeleton_element` (`*-skeleton`/`*-shimmer`) in the single-pass DOM scan. Classify static responses (`!rendered`, `js_script_count >= 3`, `non_chrome_visible_text_len < 120`) paired with a custom skeleton, empty SPA root, large hydration payload, or `>= 2` empty non-decorative custom elements (`non_chrome_visible_text_len == 0`) as `ResponseClassification::JavaScriptShell`, with inverse false-positive guards verified in unit tests.
2. **Open Shadow DOM capture and hydration settle (`cef/protocol.h`, `src/transport/cdp/session.rs`):**
   - `document.documentElement.outerHTML` and `DOM.getOuterHTML` drop JavaScript-attached `attachShadow({ mode: "open" })` trees (`114–116` open shadow roots on `alaskaair.com`), and CEF's `MutationObserver` / `body.innerText` poller ignored mutations inside shadow roots.
   - **Fix:** Added zero-overhead fast-path `hasOpenShadow()`, bounded `serializeHtml()` (depth cap `12`, shadow-root cap `512`, incremental `PLEB_MAX_HTML_BYTES` guard, emitting standard `<template shadowrootmode="open">` while dropping shadow-scoped `<style>` nodes), and `shadowTextLen()` hydration tracking in `cef/protocol.h`, mirrored in CDP (`src/transport/cdp/session.rs`) gated strictly to pages containing custom element tags so standard light-DOM CDP fetches add zero RPCs.
3. **WHATWG `<slot>` projection, shadow `<style>` isolation, and per-shadow-root ID scoping (`src/extract/dom/mod.rs`, `src/extract/html_tree.rs`):**
   - `unwrap_declarative_shadow_dom` previously hoisted shadow content ahead of light-DOM children without projecting named/default `<slot>` elements, leaked shadow-scoped `<style>` rules (such as `.panel { display: none }`) into the global `StaticStylesheet`, and flattened sibling component instances sharing internal IDs (e.g. `id="accordionContent-XXXX"` + `aria-controls="accordionContent-XXXX"`) into colliding duplicate IDs.
   - **Fix:** Detach shadow `<style>` nodes, scope shadow-internal `id` and `aria-controls`/`aria-labelledby`/`aria-describedby`/`for` references per shadow root before slotting, and project direct host light-DOM children into matching named/default `<slot>` nodes (dropping replaced fallback children while keeping unslotted fallback content).
4. **Active `aria-controls` `inert` disclosures beside non-blocking modals (`src/extract/dom/disclosures.rs`):**
   - On cold first-visit browser profiles (zero cookies), first-visit cookie consent bars with `role="dialog" aria-modal="true"` populated `state.open_modals` and caused `disclosures.rs` to hard-exclude every `inert="true"` accordion panel on the page.
   - **Fix:** Preserve collapsed `inert` panels directly referenced by a visible, non-inert `aria-controls` disclosure button (and allow ID-linked `inert` disclosure panels outside `<main>`/`<article>` landmarks), while preserving hard exclusion for true modal-inerted application backdrops and unlinked `inert` elements.

### Verification & Live `alaskaair.com` Before/After

- **Gates:** `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, full `cargo test --features cronet` (`1,046` unit tests + all integration, CEF ASan/UBSan/TSan, CDP, wave3, and doc-tests), `ratchet=236/236 (1.000)` (`229` on-disk fixtures + `7` inline cases, promoting `frontier_chrome_only_custom_element_shell.html` and `frontier_shadow_dom_slot_projection.html`), `check-contract-examples.py`, and `26/26` Python bench tests (`bench/offline_inventory.py` `PLAN_SHA256` repinned cleanly with `ORIGINAL_POPULATION` unchanged).
- **Cold Fresh-State Live Verification (`pleb-a2bf561`, `PLEB_NO_DAEMON=1`, fresh `--state-dir`, zero cookies/cache, cookie bar open):**
  - `pleb fetch --no-cache --reveal auto --max-bytes 65536 https://www.alaskaair.com/content/travel-info/baggage/checked-bags` -> `strategy=cef`, `37,527` bytes, `0` remaining UI gates, `9/9` target facts (`$45 USD`, `$55 USD`, `$30 USD`, `$40 USD`, `$100 USD`, `$200 USD`, `51-70`, `63-115`, `Overweight`) on the first call.
- **In-Campaign `c6` (`pleb-7f81eb0`) vs. `c6d` (`pleb-a2bf561`) on `c6_restricted_alaska_checked_bags`:**

| Campaign / Binary | Harness / Model | Wall Time | LLM Cost | Search Credits | History Ops | Rubric | Verified |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `c6` (`7f81eb0`, 3 reps) | `claude` (`opus-5-6`) | `63.2–79.8s` | `\$0.432–\$0.632` | `5.0–6.0` | `20–26` | `3/3` | `3/3` |
| **`c6d` (`a2bf561`, 1 rep)** | **`claude` (`sonnet-5-6`)** | **`37.3s`** | **`\$0.1303`** | **`1.0`** | **`4`** | **`1/1`** | **`1/1`** |
| `c6` (`7f81eb0`, 3 reps) | `codex` (`gpt-6.3-astra`) | `120.7–340.6s` | `\$0.479–\$0.905` | `7.0–12.0` | `30–115` | `3/3` | `2/3` |
| **`c6d` (`a2bf561`, 1 rep)** | **`codex` (`gpt-6.2-sol`)** | **`71.5s`** | **`\$0.0863`** | **`1.0`** | **`14`** | **`1/1`** | **`1/1`** |

On `c6d`, `pleb_mcp_core` had the **lowest LLM cost (`\$0.1303`) and lowest API cost (`\$0.0010`) of all 4 arms on Claude**, and achieved `rubric=True, verified=True` on Codex while both `parallel_mcp_core` (`5.0` cr) and `exa_mcp` (`8.0` cr) failed strict quote verification on Alaska on Codex.

---

## 2. Phase 2a — Local `firecrawl-mcp` Schema Audit & Stage D (`c6d-midtier-and-fc-core-v1`)

### Empirical Finding on Local `npx`/`bunx firecrawl-mcp@3.47.0`

Before running Stage D, we probed Firecrawl's official local stdio MCP package (`firecrawl-mcp@3.47.0`) directly:

- **Hosted official Firecrawl (`https://mcp.firecrawl.dev/.../v2/mcp`):** `41` tools, `204,806 B` JSON (`123.9 KiB` compact in `c6`).
- **Local official `firecrawl-mcp@3.47.0` (`bunx --bun firecrawl-mcp`):** **`41` tools, `174,729 B` wire JSON** — **no built-in core-only profile flag** exists in `firecrawl-mcp@3.47.0`.
- **Counterfactual 3-tool Firecrawl core subset (`firecrawl_scrape`, `firecrawl_search`, `firecrawl_map` verbatim schemas):** `27,240 B` (`11,637 B` + `12,803 B` + `2,794 B`) — still `6.7×` larger than `pleb_mcp_core` (`4,055 B`), but removing `~87%` of Firecrawl's 41-tool schema bloat.

To cleanly separate Firecrawl's 41-tool schema bloat from its scraper/credit engine, Stage D ran **`firecrawl_mcp_core`** (forwarding verbatim to Firecrawl's official MCP endpoint while projecting `tools/list` strictly to those 3 verbatim core web tools) alongside `pleb_mcp_core` (`pleb-a2bf561`), `parallel_mcp_core`, and `exa_mcp` on `c6_fresh_16` (`16` tasks × `1` replicate × `4` arms × `2` mid-tier `$2/$0.10/$10` models = `128` trials, `harness_v7`, keeping `c5` and `c6` bit-for-bit frozen).

### Stage D Headline Results (`128/128` Compliant, `$16.11` Total Run Spend)

#### Arm Summaries (`n = 16` tasks per arm per harness)

| Harness (Model) | Arm | Rubric | Verified | p50 / p95 Wall | Total LLM | Est. API Cash | 1× \$/Verif | 10× \$/Verif | 20× \$/Verif | `quote_missing` | `unverif_net_err` |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `claude` (`sonnet-5-6`) | **`pleb_mcp_core`** | 93.8% | **81.2%** | 31.5s / 135.7s* | \$2.617 | **\$0.013** | \$0.202 | **\$0.0211** | **\$0.0111** | 2 | **0** |
| `claude` (`sonnet-5-6`) | `parallel_mcp_core` | 93.8% | 68.8% | 28.4s / 56.1s | \$3.139 | \$0.059 | \$0.291 | \$0.0339 | \$0.0196 | 5 | 8 |
| `claude` (`sonnet-5-6`) | `exa_mcp` | 100.0% | 68.8% | **22.3s / 37.7s** | **\$1.899** | \$0.110 | **\$0.183** | \$0.0273 | \$0.0186 | 4 | 10 |
| `claude` (`sonnet-5-6`) | `firecrawl_mcp_core` | 93.8% | 68.8% | 29.4s / 39.4s | \$3.427 | \$0.060† | \$0.317 | \$0.0366 | \$0.0210 | **0** | 11 |
| `codex` (`gpt-6.2-sol`) | **`pleb_mcp_core`** | **100.0%** | **81.2%** | 48.9s / 93.4s | \$0.998 | **\$0.012** | **\$0.078** | **\$0.0086** | **\$0.0048** | **0** | **0** |
| `codex` (`gpt-6.2-sol`) | `parallel_mcp_core` | 100.0% | 68.8% | 49.1s / 72.2s | \$1.076 | \$0.121 | \$0.109 | \$0.0208 | \$0.0159 | 4 | 7 |
| `codex` (`gpt-6.2-sol`) | `exa_mcp` | 100.0% | 56.2% | **35.2s / 57.2s** | **\$0.820** | \$0.195 | \$0.113 | \$0.0308 | \$0.0262 | 10 | 7 |
| `codex` (`gpt-6.2-sol`) | `firecrawl_mcp_core` | 100.0% | **81.2%** | 49.9s / 106.0s | \$1.472 | \$0.093† | \$0.120 | \$0.0185 | \$0.0128 | **0** | 6 |

- \* `claude pleb_mcp_core` p95 (`135.7s`) was driven by a single live origin stall on `c6_spec_openssh_sshd_config` (`310.1s` on `man.openbsd.org`), where `pleb_mcp_core` was the **only arm of all 4 to achieve `verified=True`** while `exa`/`parallel`/`firecrawl` failed quote verification or hit `unverifiable_network_error`.
- † **Firecrawl live server credit discrepancy persists even with 3 core tools:** Checking `GET /v2/team/credit-usage` before (`787` remaining) and after (`310` remaining) Stage D shows **`477` server-billed credits burned across `32` `firecrawl_mcp_core` trials (`14.91` cr/trial)** versus `120` estimated (`3.75` cr/trial) — a **`3.98×`** under-estimate matching `c6` (`16.8` cr/trial). At Hobby-tier `\$0.00127/cr`, actual Firecrawl server-billed API cash was **`\$0.606`** across 32 trials (`\$0.0189/trial`) vs `pleb`'s **`\$0.025`** across 32 trials (`\$0.00078/trial`) — a **`~96%`** actual external API cash reduction for `pleb`!

#### Exact Paired Sign-Flip Tests Across All Cost Bands (`pleb_mcp_core` vs. Competitor, `n = 16` paired tasks)

| Harness | Competitor | 1× API Delta (`p`) | 5× Sub Delta (`p`) | 10× Sub Delta (`p`) | 20× Sub Delta (`p`) | API Cash Delta (`p`) | Pareto Frontier |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `claude` | `parallel_mcp_core` | -17.8% (`0.219`) | -21.9% (`0.076`) | **-26.3% (`0.0145`)** | **-33.4% (`0.00015`)** | **-78.0% (`0.00003`)** | **`pleb_mcp_core`** |
| `claude` | `exa_mcp` | +30.9% (`0.106`) | +9.5% (`0.586`) | -8.4% (`0.620`) | -29.8% (`0.089`) | **-88.2% (`0.00003`)** | `exa_mcp`, `pleb_mcp_core` |
| `claude` | `firecrawl_mcp_core` | **-24.6% (`0.0285`)** | **-28.0% (`0.0148`)** | **-31.7% (`0.0069`)** | **-37.7% (`0.0020`)** | **-78.2% (`0.00003`)** | **`pleb_mcp_core`** |
| `codex` | `parallel_mcp_core` | -15.6% (`0.140`) | **-37.1% (`0.0026`)** | **-51.1% (`0.00043`)** | **-64.6% (`0.00009`)** | **-90.1% (`0.00006`)** | **`pleb_mcp_core`** |
| `codex` | `exa_mcp` | -0.5% (`0.966`) | **-41.1% (`0.0037`)** | **-59.6% (`0.00024`)** | **-73.8% (`0.00006`)** | **-93.8% (`0.00003`)** | **`pleb_mcp_core`** |
| `codex` | `firecrawl_mcp_core` | **-35.4% (`0.0060`)** | **-45.3% (`0.0011`)** | **-53.4% (`0.00043`)** | **-62.8% (`0.00024`)** | **-87.1% (`0.00009`)** | **`pleb_mcp_core`** |

### Key Conclusions from Stage D

1. **Mid-tier (`\$2/\$0.10/\$10`) strengthens `pleb`'s total-cost advantage dramatically:** Because mid-tier LLM tokens are `2×–4×` cheaper than flagship (`Opus`/`Astra`), external search/fetch API billing dominates total cost even at modest `5×` subscription ratios. On `gpt-6.2-sol`, `pleb_mcp_core` was the **sole Pareto-optimal arm against all 3 competitors**, cutting `5×`/`10×`/`20×` effective cost by `37%–74%` (`p <= 0.0037` across all 9 comparisons). Across both mid-tier harnesses combined, `pleb_mcp_core` was **sole Pareto-optimal in `5/6` matchups**.
2. **Firecrawl's cost gap is NOT just 41-tool schema bloat:** Even after stripping 38 of Firecrawl's 41 tools (reducing schema bytes by `87%`), `pleb_mcp_core` still beat `firecrawl_mcp_core` significantly across **every single cost band (`1×`, `5×`, `10×`, `20×`, and API cash)** on both `claude-sonnet-5-6` and `gpt-6.2-sol`, while Firecrawl's server still burned `14.91` credits/trial (`477` credits across 32 trials).
3. **Speed vs. strict verbatim grounding remains a real Pareto trade-off against Exa:** Exa stays faster at median (`22.3s` vs `31.5s` Claude, `p = 0.0028`; `35.2s` vs `48.9s` Codex, `p = 0.0015`) because its pre-indexed retrieval avoids live origin fetches. The trade-off is `88%–94%` higher API cash (`\$0.110–\$0.195` vs `\$0.012–\$0.013`) and markedly higher strict verbatim quote misses (`10` `quote_missing` on Codex vs `0` for `pleb`; `56.2%` vs `81.2%` verified pass rate on Codex).

---

## 3. Phase 2b — Blind Stratified `n = 50` Human Grade Audit Pack

To validate automated judge calibration without ever fabricating human labels, we built a strictly blind stratified audit pack drawn across all `575` judged trials from `c5-confirmation-holdout-v1` (`192`) + `c6-hosted-competitors-v1` (`383`):

- **Generator:** `research/ab-campaigns/human_audit/build_human_audit_pack.py`
- **Blind review document:** `research/ab-campaigns/human_audit/human_audit_pack.md` (`141 KB`, `HA-01`..`HA-50`, verified `blindness_leak_hits: 0`)
- **Blank verdict sheet:** `research/ab-campaigns/human_audit/human_audit_verdicts_template.jsonl` (`50` blank rows)
- **Sealed key (do not open while grading):** `research/ab-campaigns/human_audit/sealed_human_audit_key.json`
- **Scorer:** `research/ab-campaigns/human_audit/score_human_audit.py` (refuses incomplete/null sheets; computes overall, per-arm, per-harness, and per-bucket raw agreement, Cohen's `κ` with 95% bootstrap CI, and signed human-minus-judge directional arm bias)

**Stratified Composition (`n = 50`):**
- `19/19` (`100%` census) of all judge disagreements / rubric failures across `c5 + c6` (`6` from `c5`, `13` from `c6`)
- `12` stratified `rubric_pass_quote_fail` edge cases (for auditing dynamic-page drift vs. true quote fabrication)
- `19` stratified `verified_pass` controls
- Balanced across all 4 arms (`pleb_mcp_core: 16`, `parallel_mcp_core: 17`, `firecrawl_mcp: 9`, `exa_mcp: 8`) and both harnesses (`claude: 31`, `codex: 19`).
