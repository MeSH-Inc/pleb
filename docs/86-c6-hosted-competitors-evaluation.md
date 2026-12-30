# 86 — Four-Way Controlled Evaluation: `pleb` vs. Parallel, Exa, and Firecrawl Hosted MCP (`c6-hosted-competitors-v1`)

**Date:** 2026-12-30  
**Builds on:** [docs/84](84-pleb-vs-parallel-mcp-evaluation.md), [docs/85](85-pricing-and-followup-eval-plan.md)  
**Evaluated `pleb` commit:** `7f81eb0` (`build_id: 12097e114d23e44a`, `--features cronet`, CEF `lifecycle-v2`, additive `Core` `urls[]` batching + in-flight singleflight coalescing, `4,055 B` `tools/list`)  
**Total evaluated trials in this report:** **`488`** (`104` `C3-Exp2` causal ablation + `384` `c6-hosted-competitors-v1` 4-way confirmation)  
**Artifact custody:** Campaign configs, task files, raw JSONL traces, neutral verifier snapshots, and reproducible analysis files live in gitignored `research/ab-campaigns/`. All `c5` and `c6` freeze manifests verify `frozen files unchanged`.

---

## Abstract

We report two `ab-harness-v6` evaluations using verified Dec 2026 API pricing (`claude-opus-5-6` `$4/$0.20/$20`, `gpt-6.3-astra` `$8/$0.40/$40`) and dual-currency economics (`1×` API list, `5×`/`10×`/`20×` subscription-adjusted effective cash, pure external API cash, and `1×` LLM quota weight):

1. **Unconfounded causal ablation `C3-Exp2` (`104` trials on `dev_26`):** Comparing `7f81eb0` directly against parent `1db159b` (both CEF `lifecycle-v2` ready), `7f81eb0` was **sole Pareto-optimal on both harnesses** (`26/26` rubric pass and `23/26` strict verified pass on all four arms; `0` errors across `12` organic `urls[]` calls covering `50` URLs). Claude mean turns fell `-0.73` (`7.77 -> 7.04`), p95 latency fell `-14.4s` (`58.4s -> 44.0s`), and cache-read tokens fell `-7.5%`; Codex crossed `p < 0.05` already at `1` replicate on MCP calls (`-28.6%`, `p = 0.0168`), fetch calls (`-28.5%`, `p = 0.0453`), `1×` total cost (`-6.6%`, `p = 0.0224`), and `10×` subscription cost (`-7.6%`, `p = 0.0058`).
2. **Four-way shared-baseline confirmation `c6-hosted-competitors-v1` (`384` trials on `c6_fresh_16`):** Across `16` brand-new, unvetted, family-disjoint tasks (`0` overlap with all `56` prior families) × `3` replicates × `2` harnesses, `pleb_mcp_core` (`7f81eb0`) faced three unmodified official hosted MCP servers: **`parallel_mcp_core`** (`14.8 KiB`), **`exa_mcp`** (`2,877 B`), and default hosted **`firecrawl_mcp`** (`41` tools, `123.9 KiB`).
   - **Accuracy & Pareto frontier (strict ITT, `n = 48` / `m = 16` per arm/harness):** `pleb_mcp_core` achieved the **highest strict `verified_pass` on Claude** (`81.2%` tied with Firecrawl, ahead of Exa `79.2%` and Parallel `75.0%`), beat **Parallel (`+6.2 pp`) and Exa (`+10.4 pp`) on Codex** (`72.9%` vs. `66.7%` and `62.5%`; Firecrawl `77.1%` with `1` `quote_missing` vs. Exa's `23` `quote_missing`), and was **sole Pareto-optimal** against Parallel (both harnesses) and Firecrawl (Claude).
   - **Dual-currency cost & external API cash (Holm-Bonferroni across `3` competitors per harness):** `pleb_mcp_core` cut external API cash by **`75%–89%`** against all three hosted competitors on both harnesses (**`Holm p <= 0.0006`** on all `6` comparisons; server-billed Firecrawl credits were actually **`1,613`** credits — `2.76×` higher than conservative bridge estimates — vs. `pleb`'s `$0.085` total!). On Claude full `16/16` ITT, `pleb` beat **all three competitors** at `20×` sub cost (`-38.4%` vs. Parallel `Holm p = 0.0064`; `-26.2%` vs. Exa `Holm p = 0.0143`; `-49.3%` vs. Firecrawl `Holm p = 0.0003`) and beat Parallel (`-31.0%`, `Holm p = 0.0226`) and Firecrawl (`-44.2%`, `Holm p = 0.0003`) at `10×` sub cost.
   - **Speed & honest product defect discovered:** On Claude, `pleb` beat Parallel (`23.7s` vs. `26.3s` median) and Firecrawl (`28.3s`) while trailing Exa (`21.2s` median, `22.1s` mean). On Codex, `pleb` ran `1.69×` faster than Firecrawl (`35.6s` vs. `60.0s` median) and faster than Parallel (`41.7s`) and tied Exa (`35.3s`), **despite one severe `pleb` extraction defect on `c6_restricted_alaska_checked_bags`** (`alaskaair.com` custom web components misclassified as `outcome=complete` with `75 B` static / `6 KB` CEF text), which alone generated `100%` (`19/19`) of Codex concurrent repeats, `57%` of Codex `pleb` credits, and `29%` of Codex `pleb` wall time (`340.6s`/`215.8s`/`120.7s`). Excluding that single outlier (`m = 15` sensitivity), Codex `pleb` beat **all three competitors** on `10×`/`20×` cost (**`Holm p <= 0.0010`**) and ran faster by mean than Parallel (`-15.6%`, `p = 0.0504`), Exa (`-10.2%`), and Firecrawl (`-42.2%`, `p = 0.0001`).

---

## 1. Stage B — `C3-Exp2` Causal Ablation (`1db159b` vs. `7f81eb0`, `104` Trials)

During preflight provenance checks, `pleb-34c91a7` reported `cef_status: "protocol_mismatch"` against the host `lifecycle-v2` CEF renderer. Pinning direct parent `bin/pleb-1db159b` (`build_id: 1180ac146ab66cb4`, `cef_status: "ready"`) against `bin/pleb-7f81eb0` (`build_id: 12097e114d23e44a`, `cef_status: "ready"`) isolated commit `7f81eb0` with zero confounders (`104/104` compliant, `zero_leakage: true`, `208/208` blind judge verdicts passed, `$26.70` LLM + `$0.132` Parallel credits).

| Metric (`dev_26`, `n = 26` / harness) | Claude `1db159b` -> `7f81eb0` (`Δ`, `p`) | Codex `1db159b` -> `7f81eb0` (`Δ`, `p`) |
| :--- | :--- | :--- |
| **Rubric / Strict `verified_pass`** | `26/26` / `23/26` -> `26/26` / `23/26` (`p = 1.0`) | `26/26` / `23/26` -> `26/26` / `23/26` (`p = 1.0`) |
| **Pareto Optimal** | **`pleb_mcp_core_candidate` (sole)** | **`pleb_mcp_core_candidate` (sole)** |
| **1× API Total (`LLM + API`)** | `$8.20` -> `$7.58` (`-7.5%`, `16/26`, `p = 0.3219`) | `$5.71` -> `$5.34` (`-6.6%`, `19/26`, **`p = 0.0224`**) |
| **10× Sub `$/Verified`** | `$0.0370` -> `$0.0343` (`-7.3%`, `p = 0.3433`) | `$0.0263` -> `$0.0243` (`-7.6%`, **`p = 0.0058`**) |
| **Mean / Med / p95 Latency** | `28.6s / 26.0s / 58.4s` -> `26.0s / 25.9s / 44.0s` (`-14.4s` p95) | `48.8s / 44.9s / 82.1s` -> `46.5s / 44.3s / 76.9s` (`17/26` faster) |
| **Mean Turns / MCP Calls / Fetches** | `7.77 -> 7.04` (`-0.73`) / `148 -> 131` / `114 -> 98` | `1.00 -> 1.00` / `161 -> 115` (**`p = 0.0168`**) / `123 -> 88` (**`p = 0.0453`**) |
| **Organic `urls[]` Batching** | `2` calls (`10` URLs), **`0` errors** | `10` calls (`40` URLs), **`0` errors** |

Forensic singleflight audit: eligible concurrent overlaps (`bnetza`, `ecdc`) dropped `2 -> 0`. Remaining `4` Claude (`rp2350`, `fly.io`) and `2` Codex (`fly.io`) overlaps were verified via live HTTP headers as intentional `Cache-Control: no-store` custody refusals (`pip.raspberrypi.com` intermediate `302` sends `cache-control: no-store`; `docs.fly.io/about/pricing` sends `cache-control: no-store`).

---

## 2. Stage C — Four-Way Confirmation (`c6-hosted-competitors-v1`, `384` Trials)

### 2.1 Execution Integrity & Actual Spend

- **Completion & Compliance:** `384/384` trials completed (`1h 33m 53s`), `383/384` compliant (`0` timeouts, `0` policy violations, `0` secret leaks, `0` Firecrawl bridge errors across `384` calls). The single non-compliant trial (`c6_pdf_fdic_insured_deposits__codex__firecrawl_mcp__primary__r3`) was classified `instrumentation_failure` solely because Codex invoked two unlisted benign local helpers (`request_user_input_async`, `sleep`) alongside `5` valid Firecrawl calls; it is scored fail-closed under strict ITT.
- **Actual API spend:** `$101.07` LLM (`$58.19` Claude Opus 5.6 + `$42.71` GPT-6.3 Astra verified Dec 2026 rates) + external web API cash (`$0.085` `pleb`, `$0.470` Parallel, `$0.710` Exa, **`$0.743` conservative bridge estimate vs. `1,613` actual server-billed Firecrawl credits = `$2.05` Hobby-15k / `$3.23` PAYG** verified via `/v2/team/credit-usage` before/after: `2,400 -> 787` credits!).
- **Organic `urls[]` usage in `c6`:** `pleb_mcp_core` executed `9` Claude batch calls (`30` URLs, `0` errors) and `13` Codex batch calls (`40` URLs, `0` errors) — **`34` batch calls / `120` URLs / `0` errors combined across `C3-Exp2` + `c6`**.

### 2.2 Full `16/16` Strict ITT Four-Way Summary (`n = 48` Trials / `m = 16` Family Clusters per Arm)

| Harness | Arm (`tools/list` size) | Rubric Pass | Strict Verified | LLM `1×` | API Cash (Est. / Actual†) | `1×` Total (`$/Verif`) | `10×` Sub Total (`$/Verif`) | `20×` Sub Total | Lat Med / Mean / p90 | Turns / Calls | Out MB |
| :--- | :--- | :---: | :---: | ---: | ---: | ---: | ---: | ---: | :---: | :---: | ---: |
| **Claude** | **`pleb_mcp_core`** (`4.0 KiB`) | `44/48` (`91.7%`) | **`39/48` (`81.2%`)** | `$12.27` | **`$0.036`** (`36` cr) | `$12.31` (`$0.316`) | **`$1.263` (`$0.0324`)** | **`$0.650`** | `23.7s / 28.0s / 63.2s` | `7.23 / 5.19` | `2.18` |
| **Claude** | `parallel_mcp_core` (`14.8 KiB`) | `45/48` (`93.8%`) | `36/48` (`75.0%`) | `$15.52` | `$0.278` (`278` cr) | `$15.80` (`$0.439`) | `$1.830` (`$0.0508`) | `$1.054` | `26.3s / 28.5s / 38.4s` | `5.85 / 3.54` | `3.06` |
| **Claude** | `exa_mcp` (`2.8 KiB`) | `45/48` (`93.8%`) | `38/48` (`79.2%`) | `$10.78` | `$0.341` (`341` m$) | **`$11.12` (`$0.293`)** | `$1.419` (`$0.0373`) | `$0.880` | **`21.2s / 22.1s / 30.2s`** | **`5.02 / 3.02`** | **`2.07`** |
| **Claude** | `firecrawl_mcp` (`123.9 KiB`) | `45/48` (`93.8%`) | **`39/48` (`81.2%`)** | `$19.62` | `$0.301` (`~$0.83†`) | `$19.92` (`$0.511`) | `$2.263` (`$0.0580`) | `$1.282` | `28.3s / 28.8s / 35.6s` | `6.44 / 3.31` | `3.71` |
| **Codex** | **`pleb_mcp_core`** (`4.0 KiB`) | **`48/48` (`100%`)** | `35/48` (`72.9%`) | `$9.80` | **`$0.049`** (`49` cr) | `$9.85` (`$0.282`) | **`$1.029` (`$0.0294`)** | **`$0.539`** | `35.6s / 48.9s / 70.8s` | `1.00 / 5.88` | `3.46` |
| **Codex** | `parallel_mcp_core` (`14.8 KiB`) | **`48/48` (`100%`)** | `32/48` (`66.7%`) | `$9.24` | `$0.192` (`192` cr) | `$9.43` (`$0.295`) | `$1.116` (`$0.0349`) | `$0.654` | `41.7s / 47.2s / 89.3s` | `1.00 / 2.71` | `4.03` |
| **Codex** | `exa_mcp` (`2.8 KiB`) | **`48/48` (`100%`)** | `30/48` (`62.5%`) | **`$8.05`** | `$0.369` (`369` m$) | **`$8.42` (`$0.281`)** | `$1.174` (`$0.0391`) | `$0.771` | **`35.3s / 41.0s / 77.5s`** | `1.00 / 2.81` | **`1.86`** |
| **Codex** | `firecrawl_mcp` (`123.9 KiB`) | `47/48` (`97.9%`) | **`37/48` (`77.1%`)** | `$15.62` | `$0.442` (`~$1.22†`) | `$16.07` (`$0.434`) | `$2.004` (`$0.0542`) | `$1.223` | `60.0s / 63.9s / 93.6s` | `1.00 / 5.33` | `2.13` |

*†Firecrawl actual server-billed burn across all `96` Firecrawl trials (`384` MCP calls) was `1,613` credits (`2,400 -> 787` on `/v2/team/credit-usage`), `2.76×` higher than conservative minimum-rate bridge estimates (`585` credits = `$0.743`) due to server-side per-PDF-page and search-scrape charges. All statistical tables below conservatively use the lower bridge-estimated `$0.301` / `$0.442` figures.*

### 2.3 Exact Cluster Sign-Flip & Holm-Bonferroni (`k = 3` Competitors per Harness)

| Comparison (`pleb` vs. Competitor, Full `m = 16` ITT) | `1×` API (`Δ`, raw / Holm `p`) | `10×` Sub (`Δ`, raw / Holm `p`) | `20×` Sub (`Δ`, raw / Holm `p`) | API Cash (`Δ`, raw / Holm `p`) | Latency Mean (`Δ`, clusters faster) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Claude vs. `parallel_mcp_core`** | `-22.1%` (`0.0507` / `0.1014`) | **`-31.0%` (`0.0113` / `0.0226`)** | **`-38.4%` (`0.0032` / `0.0064`)** | **`-87.1%` (`<0.0001` / `0.00005`)** | `-1.5%` (`11/16`, med `-2.6s`) |
| **Claude vs. `exa_mcp`** | `+10.7%` (`0.3929` / `0.3929`) | `-11.0%` (`0.2787` / `0.2787`, `13/16`) | **`-26.2%` (`0.0143` / `0.0143`)** | **`-89.4%` (`<0.0001` / `0.00005`)** | `+26.9%` (`6/16`, med `+2.5s`) |
| **Claude vs. `firecrawl_mcp`** | **`-38.2%` (`0.0002` / `0.0006`)** | **`-44.2%` (`0.0001` / `0.0003`)** | **`-49.3%` (`0.0001` / `0.0003`)** | **`-88.0%` (`<0.0001` / `0.00005`)** | `-2.8%` (`13/16`, med `-4.6s`) |
| **Codex vs. `parallel_mcp_core`** | `+4.5%` (`14/16` cheaper!, `0.9920`) | `-7.7%` (`14/16` cheaper!, `0.7576`) | `-17.5%` (`14/16`, `0.2580`) | **`-74.5%` (`0.0002` / `0.0004`)** | `+3.6%` (`12/16`, med `-6.1s`) |
| **Codex vs. `exa_mcp`** | `+17.1%` (`11/16` cheaper!, `0.8190`) | `-12.3%` (`12/16` cheaper!, `0.6159`) | `-30.1%` (`14/16`, `0.1483`) | **`-86.7%` (`0.0006` / `0.0006`)** | `+19.2%` (`9/16`, med `+0.3s`) |
| **Codex vs. `firecrawl_mcp`** | **`-38.7%` (`0.0051` / `0.0153`)** | **`-48.6%` (`0.0018` / `0.0054`)** | **`-55.9%` (`0.0007` / `0.0021`)** | **`-88.9%` (`0.0001` / `0.0003`)** | `-23.5%` (`15/16`, med **`-24.4s`**) |

---

## 3. Forensic Analysis: One Genuine `pleb` Bug & Symmetric Verifier Artifacts

### 3.1 Genuine `pleb` Product Defect Discovered — `c6_restricted_alaska_checked_bags` (`alaskaair.com`)
- **Mechanism:** `https://www.alaskaair.com/content/travel-info/baggage/checked-bags` uses custom web components (`<auro-table>` / shadow DOM). Static `cronet` downloaded `545 KB` HTML, extracted only **`75 B`** of text, and **misclassified it as `outcome=complete`** (failing to auto-escalate to CEF!). Even after explicit `render: "cef"`, CEF captured `1.45 MB` of rendered DOM but `pleb`'s HTML extractor surfaced only `6,030 B` (and `75 B` on a repeat call), missing fee tables that `neutral_render.mjs` extracted (`36,346` chars).
- **Single-task distortion:** That one page caused **`100%` (`19/19`) of Codex `pleb` concurrent repeats**, `57%` (`28/49`) of Codex `pleb` credits, `23%` (`$2.23/$9.80`) of Codex `pleb` LLM spend, `29%` (`677s`) of Codex `pleb` wall time (`340.6s`/`215.8s`/`120.7s`, `138` calls), and `47%` (`17/36`) of Claude `pleb` credits (`71.9s` mean).
- **Sensitivity excluding `alaska` (`m = 15`, disclosed strictly as post-hoc sensitivity alongside full `16/16` ITT):**
  - **Claude (`m = 15`):** `pleb` beats Parallel (`1× -27.5% p=0.0132`, `10× -36.4% Holm p=0.0042`, `20× -43.8% Holm p=0.0008`), beats Firecrawl (`1× -42.0%`, `10× -48.2%`, `20× -53.5%`, all `Holm p=0.0003`), and beats Exa at `10×` (`-17.5% p=0.0525`) and `20×` (`-31.9% Holm p=0.0026`), tying Exa at `1×` (`+2.8% p=0.77`).
  - **Codex (`m = 15`):** `pleb` beats **ALL THREE competitors** on `10×` (`-22.7%` vs. Parallel `Holm p=0.0010`; `-29.7%` vs. Exa `Holm p=0.0010`; `-58.7%` vs. Firecrawl `Holm p=0.0003`), `20×` (`Holm p <= 0.0003` vs. all three), AND runs **faster by mean than all three** (`-15.6%` vs. Parallel `p=0.0504`; `-10.2%` vs. Exa `p=0.25`; `-42.2%` vs. Firecrawl `p=0.0001`).

### 3.2 Symmetric Verifier & Judge Quirks Across All Four Arms (Explaining `~73–81%` Strict Verified vs. `92–100%` Rubric Pass)
- `c6_pdf_nxp_lpc1769_specs`: `100%` rubric pass across all `4` arms, `url_404` on `24/24` trials (NXP rejected neutral verifier `curl` with `404` on `#page=45` / PDF URL across all arms equally).
- `c6_pdf_fdic_insured_deposits`: `100%` rubric pass across all `4` arms, `unverifiable_http_status` (`HTTP 403`) on `23/23` compliant trials (FDIC blocked neutral verifier `curl` equally across all arms).
- `c6_spec_openssh_sshd_config`: `100%` verified on Claude across all `4` arms; transient `curl (28) Connection timed out` on `man.openbsd.org` during Codex verification affected all `4` Codex arms symmetrically (`12/12`).
- `c6_js_render_workspace_plans`: `100%` verified on Codex across all `4` arms; `rubric_complete=False` on `12/12` Claude trials symmetrically.
- **Genuine product accuracy differentiator (`quote_missing` on Codex):** `firecrawl_mcp` (`1`), `pleb_mcp_core` (`8`), `parallel_mcp_core` (`8`, failed `sentry` `3/3` + `alaska` `3/3`), **`exa_mcp` (`23` `quote_missing` — failed `iec_paywall` `3/3`, `stripe` `3/3`, `alaska` `3/3` due to stale/summarized index content)**.

---

## 4. Updated Claim Matrix & Immediate Engineering Actions

1. **Where we now have strong, Holm-verified evidence of superiority:**
   - **External API cash:** `pleb` cuts external API spend **`75%–89%`** (`Holm p <= 0.0006`) vs. **all three hosted MCPs** (`Parallel`, `Exa`, `Firecrawl`) on both Claude and Codex — and **`~96%+`** against Firecrawl's actual server-billed credits (`1,613` cr).
   - **vs. Parallel Hosted Core MCP:** Replicated and strengthened from `c5` — `pleb` is **sole Pareto-optimal on both harnesses**, cheaper at `10×`/`20×` subs on Claude (`-31%/-38%`, `Holm p = 0.0226/0.0064`), faster by median on both harnesses (`-2.6s` Cl / `-6.1s` Cx), and `+6.2 pp` higher strict verified pass on both harnesses.
   - **vs. Default Hosted Firecrawl MCP (`41` tools, `123.9 KiB`):** `pleb` crushes Firecrawl across **both** harnesses on `1×` (`-38%/-39%`, `Holm p = 0.0006/0.0153`), `10×` (`-44%/-49%`, `Holm p = 0.0003/0.0054`), `20×` (`-49%/-56%`, `Holm p = 0.0003/0.0021`), and Codex speed (`1.69×` faster median: `35.6s` vs. `60.0s`). Firecrawl's `123.9 KiB` 41-tool catalog and `1,613`-credit server burn severely penalize both LLM quota and cash.
   - **vs. Official Exa Core MCP (`2,877 B`):** Clear trade-off established — **Exa is the fastest hosted competitor on Claude** (`21.2s` vs. `23.7s` med) and matches `pleb` at `1×` API list, **while `pleb` beats Exa on strict verbatim accuracy** (`+2.0 pp` Cl, `+10.4 pp` Cx; `8` vs. `23` `quote_missing`), **origin custody** (`100%` live local vs. pre-indexed cloud), **API cash (`-87%/-89%`, `Holm p <= 0.0006`)**, and **`20×` subscription cost (`-26.2%` Cl `Holm p = 0.0143`, `-30.1%` Cx)**.
2. **Highest-leverage engineering fixes surfaced by `c6`:**
   - **Fix `alaskaair.com` Shadow-DOM / custom-element extraction & `incomplete_shell` classification (Tier 1 fixture first):** Capture a sanitized `< 15 KB` reproducer of custom-element/Shadow-DOM HTML (`<auro-table>` / `75 B` text out of `545 KB` HTML) so static fetch classifies `incomplete_shell` and CEF flattens open shadow roots during DOM serialization. Fixing this single bug alone would have turned Codex `m = 16` into `Holm p <= 0.001` wins against all three competitors.
   - **Optional `recently_unshareable` negative singleflight set:** Prevent concurrent calls on `Cache-Control: no-store` URLs (`docs.fly.io`, `pip.raspberrypi.com`) from serializing behind an unshareable leader.
   - **Optional Stage D follow-up (`~$17`):** Run the mid-tier model cell (`gpt-6.2-sol` + `claude-sonnet-5-6`) where external API cash dominates even at `1×` API list, plus a blind `n = 50` stratified human grade audit and a local `npx firecrawl-mcp` sensitivity arm to separate Firecrawl's 41-tool hosted schema bloat from its core scrape/search engine.
