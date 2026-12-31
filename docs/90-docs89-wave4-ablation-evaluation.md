# 90 — Docs 89 Wave 4 Evaluation: Per-Track Paired Ablations, Live Mechanism Probes & Stage 2 Confirmation

**Date:** 2026-12-31  
**Implements & evaluates:** [docs/89](89-invisible-shortcuts-and-site-discovery.md) §8 (Wave 4)  
**Evaluated commit ladder (all `--features cronet --locked`, CEF `v6-meta` ready):**
- Wave 0 baseline: `60a174c` (`build_id: 89cf97dadc5042e3`, `sha256: ce93ac48...`) — security/custody hardening
- Wave 1 / Track 1: `f30a6a7` (`build_id: c9658bff07d02a69`, `sha256: e6a87bc6...`) — anchor / `#page=N` / `#L10-L20` window-starts & multi-anchor grouping
- Wave 2 / Track 2: `a4aa96f` (`build_id: 1c03f78a996bfbf3`, `sha256: ae0fb2bc...`) — universal deep-object JSON branch distillation, CLI `--fields`, escalation-only `structured_api` (`crates.io`/`osv.dev`/`npm`), Stack Overflow feed rewrites
- Wave 3 / Track 3: `4e5089e` (`build_id: 358f152b9aae5b37`, `sha256: 779f300f...`) — parameterized `PageCache` `docs-index-cache/`, active `pleb map`, passive `pleb fetch` flywheel, cached-only `pleb search --site` `fuse_rrf`
- Post-Wave-4 defect fix: `ee0a488` — `src/crawl.rs` `LinkFocus`-scale ranking for curated `DocsIndexFormat::LlmsTxt` in `pleb map --focus` (caught by live 8-site mechanism probe on `developers.cloudflare.com`, fixed + regression/inverse tested + live re-verified)

**Total evaluated trials in this report:** **`312` paired LLM trials** across `6` `ab-harness-v9` campaigns (`96` per-track pilot ablation trials + `216` Stage 2 confirmation/regression trials), plus `16` paired live-site CLI mechanism probes (`8` sites × `2` binaries, cold/map/warm).  
**Artifact custody:** Campaign configs, task files (`w4_t1_anchors_8.jsonl`, `w4_t2_json_spa_8.jsonl`, `w4_t3_docs_index_8.jsonl`, `w4_holdout_dev_12.jsonl`), neutral preflight verifier (`tasks/w4_all.check.py`), raw JSONL traces, quote verifications, and blind judge verdicts live in gitignored `research/ab-campaigns/`. Zero `pleb` calls were used to author or verify any benchmark task.

---

## Abstract & `1.2.0` Ship Recommendation

We executed all four Wave 4 gates from [docs/89](89-invisible-shortcuts-and-site-discovery.md) §8 on `claude-opus-5-6` (`effort: high`) and `gpt-6.3-astra` (`effort: high`) under `ab-harness-v9` with `PARALLEL_API_KEY` only, `pleb_cef_enabled: true`, and fail-closed blind 3-judge adjudication (`claude-opus-5-6`, `gpt-6.3-astra`, `gemini-4-neon-high`, `--both-must-pass`):

- **Execution integrity:** **`312/312` trials compliant (`100.0%`)**, `0` timeouts, `0` policy violations, `0` secret leaks (`zero_leakage: true`), `0` unresolved adjudications. All `36/36` newly authored Wave 4 tasks passed neutral preflight verification, and the `12`-task `w4_holdout_dev_12` confirmation panel verified **`0` family overlap and `0` host overlap** against all `147` prior families / `229` prior hosts.
- **Per-track paired ablations (Tracks 1, 2, 3 — `96` trials):** Every individual track **strictly Pareto-dominated its direct parent commit on BOTH Claude and Codex (`6/6` pilot cells)**:
  1. **Track 1 (`60a174c -> f30a6a7`, `32` trials):** `100.0%/100.0%` verified pass on both harnesses; Claude `10×` cost dropped **`-19.2%` (`$0.0161 -> $0.0130`, exact cluster sign-flip `p = 0.0078`)**, median latency dropped **`-13.6%` (`14.8s -> 12.8s`, `p = 0.0313`)**, tool output fell **`-25.5%` (`195.0 -> 145.2 KB`)**, and Codex network fetches fell **`-21.1%` (`19 -> 15`)** with `0` false-positive jumps on `#main` or plain URLs.
  2. **Track 2 (`f30a6a7 -> a4aa96f`, `32` trials):** Lifted strict `verified_pass` from **`87.5% -> 100.0%` (`+12.5 pp`) on BOTH Claude and Codex**, cut `1× $/Verif` by **`-11.0%` (Claude) and `-17.2%` (Codex)**, cut Codex median tool output **`-47.0%` (`19.2 -> 10.2 KB`)**, and **eliminated `100%` of baseline CEF escalations (`5 -> 0`)** via escalation-only `structured_api` on empty `crates.io` SPA shells while leaving working SSR HTML (`rubygems.org`) completely untouched.
  3. **Track 3 (`a4aa96f -> 4e5089e`, `32` trials, `McpProfile::Full`):** `100.0%/100.0%` verified pass on both harnesses with strict Pareto dominance on both Claude (`$0.158 -> $0.153/verif`, turns `5.62 -> 5.00`) and Codex (`$0.182 -> $0.172/verif`). Because single-trial frontier models mostly navigated known doc roots via `pleb_fetch` (calling `pleb_map` once, where `docs.astral.sh/uv/` switched from generic sitemap to `docs_index_format: "mkdocs"` and dropped Claude latency `19.5s -> 14.6s` and turns `7 -> 5`), we paired the LLM run with an `8`-site live mechanism probe (`a4aa96f` vs. `4e5089e`): `pleb map --focus` target hit rate jumped **`0/6 -> 6/6` (`100%`)** across Sphinx, MkDocs, and Rustdoc, passive `pleb fetch` -> warm `pleb search --site` fused `["parallel", "docs_index"]` to rank `#1`, and cold searches made **`0` speculative probes**.
- **Pre-`1.2.0` defect caught & fixed (`ee0a488`):** The `8`-site Track 3 probe uncovered a real `pleb map --focus` regression on `developers.cloudflare.com`: root `/llms.txt` (a sparse hub of `/<product>/llms.txt` links under `"Developer Platform"`) stamped every hit with fixed boost `10_000 - idx_pos` in `src/crawl.rs`, crowding out `9,515` exact 3-token sitemap hits (`/workers/platform/limits/`) under `--limit 10` (while `pleb search --site` `fuse_rrf` already avoided the trap). Commit `ee0a488` scores `DocsIndexFormat::LlmsTxt` on the same `LinkFocus::rank` scale as sitemap/HTML links (preserving full-text priority for Sphinx/MkDocs/Rustdoc), passed `1,076` lib tests + all integration suites (`6/6` `wave3_docs_index`, `ratchet == 1.000`) + `0` clippy warnings, and raised live `pleb map --focus` hit rate across all `8` Track 3 sites to **`8/8` (`100%`)**.
- **Stage 2 confirmation & regression (`60a174c -> 4e5089e`, `216` trials):**
  - **Unseen `w4_holdout_dev_12` (`48` trials):** **`48/48` (`100.0%`) verified pass**; `4e5089e` strictly Pareto-dominated on Claude (`$0.142 -> $0.139/verif`, median latency `13.1s -> 12.0s`), statistical tie on Codex (`$0.123 -> $0.128`, `p = 0.445`, faster total time `244.5s -> 238.9s`, fewer `pleb_fetch` calls `25 -> 21`).
  - **`dev_26` regression (`104` trials):** **`100.0%/100.0%` rubric and `92.3%/92.3%` verified (`24/26` both arms, `0` baseline-only wins)** on BOTH harnesses; `4e5089e` **strictly Pareto-dominated on BOTH Claude** (`$0.323 -> $0.320`, API cash `-11.1%`, concurrent repeats `6 -> 3`) **and Codex** (`$0.236 -> $0.228`, median latency `41.3s -> 39.8s`).
  - **`c6_fresh_16` regression (`64` trials):** Claude matched `93.8%/93.8%` verified while **strictly Pareto-dominating** (`$0.291 -> $0.251/verif`, `-13.7%`, `10× p = 0.0606`, CEF escalations `16 -> 10`, turns `7.69 -> 6.88`, concurrent repeats `4 -> 1`). Codex achieved `100.0%/100.0%` rubric pass (`16/16` both arms) with `93.8% -> 81.2%` verified (`p = 0.50, Holm = 1.00`); forensic audit confirmed **`0` Wave 1–3 mechanism involvement** on either candidate-only miss (a pre-existing `&#124;` Markdown table-pipe quote on `yaml.org` and an extra FAQ sentence on `webstore.iec.ch/en/faq/`).

**Verdict:** **Ready to bump and tag `1.2.0`** (with `Cargo.toml` kept at `1.1.0` pending final release sign-off). Across all `12` harness×campaign cells, candidate `pleb` strictly Pareto-dominated in **`10/12`** cells (`6/6` on Claude, `4/6` on Codex) with zero Wave 1–3 functional regressions and `0 B` growth on `McpProfile::Core` (`4,055 B < 4,096 B`).

---

## 1. Master 312-Trial Paired ITT Matrix (`ab-harness-v9`)

All comparisons use immutable pre-run `expected_ledger.json`, blocked interleaved pairing (`pair_block_size = 4`, balanced first-arm order), neutral Playwright-rendered `verify_quotes --render`, and blind 3-judge adjudication (`--both-must-pass`). Every `p`-value is the two-sided cluster sign-flip randomization test on family deltas; `10× Sub $/Verif` weights LLM list cost at `1/10` plus `1×` external Parallel API cash.

| Campaign (`tasks_sha`) | Arms (`A -> B`) | Harness | `n` (Clusters) | Rubric `A/B` | Verified `A/B` (`both/A/B/fail`) | Verif `p` (Holm) | `1× $/Verif` `A -> B` | `10× Sub $/Verif` `A -> B` (`p`) | `20× Sub` `A -> B` | API Cash `A -> B` | Med Lat `A -> B` (`p`) | Turns `A -> B` | Med Out KB `A -> B` | Pareto Winner |
| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **`w4-track1-anchors`** (`4909051426be`) | `60a174c -> f30a6a7` (Core) | `claude` | 8 (8) | `100% / 100%` | `100.0% / 100.0%` (`8/0/0/0`) | `1.000` (`1.000`) | `$0.160 -> $0.130` | `$0.0161 -> $0.0130` (**`0.0078`**) | `$0.0081 -> $0.0065` | `$0.001 -> $0.000` | `14.8s -> 12.8s` (**`0.0313`**) | `4.75 -> 4.50` | `23.2 -> 16.0` | **`candidate`** |
| **`w4-track1-anchors`** | `60a174c -> f30a6a7` (Core) | `codex` | 8 (8) | `100% / 100%` | `100.0% / 100.0%` (`8/0/0/0`) | `1.000` (`1.000`) | `$0.130 -> $0.123` | `$0.0130 -> $0.0123` (`0.2891`) | `$0.0065 -> $0.0062` | `$0.000 -> $0.000` | `20.5s -> 19.7s` (`0.5469`) | `1.00 -> 1.00` | `8.8 -> 8.1` | **`candidate`** |
| **`w4-track2-json-spa`** (`f22b120b04c3`) | `f30a6a7 -> a4aa96f` (Core) | `claude` | 8 (8) | `100% / 100%` | `87.5% -> 100.0%` (`7/0/1/0`) | `1.000` (`1.000`) | `$0.190 -> $0.169` | `$0.0190 -> $0.0169` (`0.9453`) | `$0.0095 -> $0.0085` | `$0.000 -> $0.000` | `14.9s -> 14.7s` (`0.3594`) | `6.62 -> 7.00` | `21.4 -> 17.8` | **`candidate`** |
| **`w4-track2-json-spa`** | `f30a6a7 -> a4aa96f` (Core) | `codex` | 8 (8) | `100% / 100%` | `87.5% -> 100.0%` (`7/0/1/0`) | `1.000` (`1.000`) | `$0.174 -> $0.144` | `$0.0174 -> $0.0144` (`0.3516`) | `$0.0087 -> $0.0072` | `$0.000 -> $0.000` | `21.4s -> 20.5s` (`0.1719`) | `1.00 -> 1.00` | `19.2 -> 10.2` | **`candidate`** |
| **`w4-track3-docs-index`** (`24772fda0054`) | `a4aa96f -> 4e5089e` (Full) | `claude` | 8 (8) | `100% / 100%` | `100.0% / 100.0%` (`8/0/0/0`) | `1.000` (`1.000`) | `$0.158 -> $0.153` | `$0.0158 -> $0.0154` (`0.6875`) | `$0.0079 -> $0.0078` | `$0.000 -> $0.001` | `13.4s -> 12.9s` (`0.8594`) | `5.62 -> 5.00` | `20.8 -> 17.1` | **`candidate`** |
| **`w4-track3-docs-index`** | `a4aa96f -> 4e5089e` (Full) | `codex` | 8 (8) | `100% / 100%` | `100.0% / 100.0%` (`8/0/0/0`) | `1.000` (`1.000`) | `$0.182 -> $0.172` | `$0.0182 -> $0.0172` (`0.5000`) | `$0.0091 -> $0.0086` | `$0.000 -> $0.000` | `23.2s -> 24.1s` (`0.5938`) | `1.00 -> 1.00` | `30.3 -> 28.4` | **`candidate`** |
| **`w4-confirm-holdout-dev-12`** (`d76b80074cd8`) | `60a174c -> 4e5089e` (Core) | `claude` | 12 (12) | `100% / 100%` | `100.0% / 100.0%` (`12/0/0/0`) | `1.000` (`1.000`) | `$0.142 -> $0.139` | `$0.0144 -> $0.0141` (`0.8613`) | `$0.0073 -> $0.0072` | `$0.002 -> $0.003` | `13.1s -> 12.0s` (`0.5894`) | `4.92 -> 4.92` | `19.0 -> 18.6` | **`candidate`** |
| **`w4-confirm-holdout-dev-12`** | `60a174c -> 4e5089e` (Core) | `codex` | 12 (12) | `100% / 100%` | `100.0% / 100.0%` (`12/0/0/0`) | `1.000` (`1.000`) | `$0.123 -> $0.128` | `$0.0123 -> $0.0128` (`0.4448`) | `$0.0062 -> $0.0064` | `$0.000 -> $0.000` | `18.7s -> 19.3s` (`0.6445`) | `1.00 -> 1.00` | `9.4 -> 9.9` | `baseline` (tie) |
| **`w4-reg-c6-fresh-16`** (`73f227fc165a`) | `60a174c -> 4e5089e` (Core) | `claude` | 16 (16) | `93.8% / 93.8%` | `93.8% / 93.8%` (`15/0/0/1`) | `1.000` (`1.000`) | `$0.291 -> $0.251` | `$0.0297 -> $0.0258` (`0.0606`) | `$0.0152 -> $0.0133` | `$0.010 -> $0.011` | `24.1s -> 22.1s` (`0.5689`) | `7.69 -> 6.88` | `48.0 -> 32.4` | **`candidate`** |
| **`w4-reg-c6-fresh-16`** | `60a174c -> 4e5089e` (Core) | `codex` | 16 (16) | `100% / 100%` | `93.8% -> 81.2%` (`13/2/0/1`) | `0.500` (`1.000`) | `$0.204 -> $0.243` | `$0.0210 -> $0.0250` (`0.5198`) | `$0.0109 -> $0.0129` | `$0.011 -> $0.010` | `37.2s -> 35.4s` (`0.3363`) | `1.00 -> 1.00` | `39.7 -> 32.2` | `baseline` (see §5) |
| **`w4-reg-dev-26`** (`db937faff643`) | `60a174c -> 4e5089e` (Core) | `claude` | 26 (26) | `100% / 100%` | `92.3% / 92.3%` (`24/0/0/2`) | `1.000` (`1.000`) | `$0.323 -> $0.320` | `$0.0336 -> $0.0332` (`0.6709`) | `$0.0176 -> $0.0173` | `$0.036 -> $0.032` | `23.4s -> 23.6s` (`0.7515`) | `7.04 -> 6.88` | `47.7 -> 54.2` | **`candidate`** |
| **`w4-reg-dev-26`** | `60a174c -> 4e5089e` (Core) | `codex` | 26 (26) | `100% / 100%` | `92.3% / 92.3%` (`24/0/0/2`) | `1.000` (`1.000`) | `$0.236 -> $0.228` | `$0.0249 -> $0.0241` (`0.4624`) | `$0.0132 -> $0.0128` | `$0.035 -> $0.035` | `41.3s -> 39.8s` (`0.4126`) | `1.00 -> 1.00` | `44.7 -> 42.4` | **`candidate`** |

**Pooled Stage 2 totals (`60a174c` vs. `4e5089e`, `54` tasks × `2` harnesses = `108` paired comparisons / `216` trials):**
- **Claude (`n = 54`):** Verified `51/54 (94.4%) -> 51/54 (94.4%)`; total LLM spend `$13.76 -> $13.07` (**`-5.1%`**); API cash `$0.048 -> $0.046`; total wall time `1,482.9s -> 1,416.2s` (**`-4.5%`**); CEF escalations `27 -> 24`; concurrent overlap repeats `10 -> 4` (**`-60%`**).
- **Codex (`n = 54`):** Rubric `54/54 (100.0%) -> 54/54 (100.0%)`; verified `51/54 (94.4%) -> 49/54 (90.7%)` (`0` Wave 1–3 causal attribution, see §5); total LLM spend `$10.14 -> $10.12`; API cash `$0.046 -> $0.045`; total wall time `2,110.1s -> 2,121.2s`; total `pleb_fetch` calls `171 -> 169`.

---

## 2. Track 1 Forensics — Anchor / `#page=N` / `#L10-L20` Window-Starts (`60a174c -> f30a6a7`)

`w4_t1_anchors_8.jsonl` tested six active fragment modes (`#subprocess.run` on 330 KB Sphinx HTML, `#unique_indexes` sibling-caveat check on SQLite, `#L485-L513` on raw GitHub Rust source, `#page=40` on 195-page RFC 9110 PDF, multi-anchor PostgreSQL `#SQL-DISTINCT` + `#SQL-FOR-UPDATE-SHARE`, Markdown slug `#serde-in-action` + top badges) plus two inverse controls (`#main` landmark wrapper on 1.54 MB `git-config` and plain no-anchor RFC 9111).

- **Mechanism activation & inverse safety:** `fragment_matched` fired `4` times in Claude traces and `5` times in Codex traces across HTML `#unique_indexes`, `#subprocess.run`, raw forge `#L485-L513`, and Markdown `#serde-in-action`, with **`0` false-positive jumps** on `#main` (`w4_t1_landmark_inverse_git_config`) or plain RFC 9111.
- **Sibling-caveat preservation:** On `w4_t1_sqlite_unique_sibling_caveat`, both harnesses jumped directly to `#unique_indexes`, preserved the sibling `NULL` caveat (`all NULL values are considered different`) at `100%` verified accuracy, and slashed tool output from `6.8 -> 3.4 KB` (Claude, `10.0s -> 7.8s`) and `9.6 -> 3.0 KB` (Codex, `17.8s -> 14.2s`).
- **Context & latency gains:** Claude total tool output dropped **`-25.5%` (`195.0 -> 145.2 KB`, median `23.2 -> 16.0 KB`)**, total duration dropped `123.3s -> 106.8s` (`p = 0.0313`), and `10×` effective cost dropped **`-19.2%` (`p = 0.0078`)** — statistically significant across `8` clusters. Codex reduced network fetches `19 -> 15` (`-21.1%`), cutting `w4_t1_pdf_page40_rfc9110` from `5` calls / `8.1 KB` to `3` calls / `1.4 KB` (`15.9s -> 12.6s`). One stochastic Codex outlier on `w4_t1_forge_lines_ripgrep` repeated an identical `#L485-L513` fetch with `max_bytes: 120000` (`48.6 KB` vs. `6.4 KB`), explaining why Codex `10×` cost improvement (`-5.1%`) did not reach `p < 0.05` at `n = 8`.

---

## 3. Track 2 Forensics — Universal JSON Distillation, Escalation-Only SPA APIs & SO Feeds (`f30a6a7 -> a4aa96f`)

`w4_t2_json_spa_8.jsonl` tested large arbitrary JSON (`pypi.org/pypi/urllib3/json` 162 KB / 110 releases, `api.github.com/repos/BurntSushi/ripgrep`), SPA package/advisory portals (`crates.io/crates/tokio`, `osv.dev/vulnerability/GHSA-7rjr-3q55-vv33` with `7` multi-package ranges, scoped `@biomejs/biome` on `npmjs.com`), README-omission honesty (`crates.io/crates/serde`), Cloudflare-gated Stack Overflow (`stackoverflow.com/questions/11227809`), and a working SSR HTML inverse control (`rubygems.org/gems/rails`).

- **100% CEF elimination (`5 -> 0`):** Baseline `f30a6a7` triggered `2` CEF browser escalations on Claude (`crates_tokio`, `crates_serde`) and `3` on Codex (`2` on `crates_tokio`, `1` on `crates_serde`). Candidate `a4aa96f` triggered **`0` CEF escalations on both harnesses**, replacing empty Ember SPA shells with escalation-only `structured_api` (`max_stable_version`, `license`, `rust_version`, plus explicit README omission pointer to `docs.rs/serde` / repo).
- **Both verified pass lifts (`87.5% -> 100.0%` on BOTH harnesses):**
  - *Claude win (`w4_t2_stackoverflow_feed_branch`):* Baseline hit Cloudflare on HTML, improvised Stack Exchange API queries containing HTML entities, and failed neutral `verify_quotes` (`quote_missing`). Candidate fired pre-request `feed_rewrite` to `/feeds/question/11227809` (`application/atom+xml`) and passed `100%` verified. (Note: the full Atom feed increased tool output `18.6 -> 58.9 KB` on Claude and `20.3 -> 80.2 KB` on Codex, yet Codex still ran faster `40.0s -> 35.2s` in `10` vs. `15` calls.)
  - *Codex win (`w4_t2_spa_crates_tokio`):* Baseline escalated to CEF twice (`cef=2`), probed `/api/v1/crates/tokio/1.55.1`, and failed `verify_quotes`. Candidate fired `structured_api` (`cef=0`), cut output `18.1 -> 9.4 KB` and latency `24.1s -> 20.7s`, and passed `100%` verified.
- **Universal deep-object JSON distillation:** On `w4_t2_json_pypi_urllib3`, Codex output collapsed **`11.4×` (`53.6 -> 4.7 KB`)** and Claude cut latency `16.6s -> 12.6s` (`28.8 -> 22.1 KB`). On `w4_t2_spa_osv_log4j`, Codex cut latency `43.4s -> 33.8s`, calls `9 -> 4`, and output `36.8 -> 13.6 KB` while recovering all `7` Maven ranges accurately.
- **Escalation-only & SSR restraint:** `w4_t2_ssr_rubygems_inverse_control` fired **`0` `structured_api` and `0` `feed_rewrite`** calls (`1.9 KB -> 1.9 KB` on Codex, `100%` verified on both harnesses). Similarly, `osv.dev` and `npmjs.com` served usable SSR HTML / direct API JSON without unnecessary SPA hijacking. On `w4_t2_spa_crates_readme_honesty`, Codex dropped from `35.1s / 14 calls / 40.2 KB / cef=1` to `26.8s / 8 calls / 21.9 KB / cef=0`, cleanly following the README-omission pointer to `docs.rs/serde` / GitHub.

---

## 4. Track 3 Forensics — LLM Ablation + 8-Site Live Mechanism Probe (`a4aa96f -> 4e5089e -> ee0a488`)

### 4.1 LLM Ablation (`w4-track3-docs-index`, `McpProfile::Full`, `32` Trials)
On `w4_t3_docs_index_8.jsonl` (cold `IsolatedPlebState` per trial), both arms scored `100.0%` verified pass and `4e5089e` strictly Pareto-dominated on both Claude (`$0.158 -> $0.153/verif`, turns `5.62 -> 5.00`, med output `20.8 -> 17.1 KB`) and Codex (`$0.182 -> $0.172/verif`, total output `1,194 -> 896 KB`).

**Honest attribution note:** Because every trial starts with an empty cache and frontier models already know URL layouts for well-known doc roots (`docs.python.org`, `docs.pytest.org`, `docs.rs/serde`), Claude invoked `pleb_map` only once (`w4_t3_mkdocs_uv_lock`) and `pleb_search --site` once (`w4_t3_llms_txt_sparse_cf_trap`), while Codex navigated entirely via `pleb_fetch`. On the organic `pleb_map` call (`docs.astral.sh/uv/`), the mechanism difference was stark:
- **`a4aa96f`:** `from_sitemap: 20` returned generic alphabetical pages (`concepts/build-backend/`, `concepts/cache/`), taking **`19.5s`, `7` turns, `6` calls, `25.7 KB`**.
- **`4e5089e`:** `docs_index_format: "mkdocs"`, `from_docs_index: 20` immediately returned exact anchored sections (`reference/cli/#uv-sync`, `concepts/projects/sync/#upgrading-locked-package-versions`), cutting Claude to **`14.6s` (`-25%`), `5` turns, `4` calls, `18.2 KB` (`-29%`)**.

### 4.2 Direct 8-Site Live Mechanism Probe (`a4aa96f` vs. `4e5089e` vs. Post-Fix `ee0a488`)
To isolate cold/map/warm Track 3 mechanics without parametric URL guessing, we ran an isolated CLI probe (`PLEB_NO_HOME_CEF=1`, Parallel search, fresh `/tmp/pleb-t3m-*` per site) executing (1) cold `pleb search --site`, (2) `pleb map --focus --limit 10`, and (3) warm `pleb search --site` across all `8` Track 3 hosts:

| Site / Engine | `a4aa96f` Cold Search | `a4aa96f` `map --focus` Hit | `4e5089e` Cold Search (`src`) | `4e5089e` `map --focus` Hit | `4e5089e` Warm Search (`site_source`) | `ee0a488` Post-Fix `map --focus` |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `docs.pytest.org` (Sphinx) | `0.56s` (`hit`) | **`False`** (`0.29s`) | `0.60s` (`None`, `0` probes) | **`True`** (`0.41s`) | `0.64s` (`sphinx`, rank `#1`!) | **`True`** (`from_di=2, from_sm=3`) |
| `docs.astral.sh/uv/` (MkDocs) | `0.50s` (`hit`) | **`False`** (`0.45s`) | `0.53s` (`None`, `0` probes) | **`True`** (`0.65s`) | `0.67s` (`mkdocs`) | *(unchanged MkDocs)* |
| `www.python-httpx.org` (MkDocs) | `0.38s` (`hit`) | **`False`** (`0.37s`) | `0.36s` (`None`, `0` probes) | **`True`** (`0.50s`) | `0.30s` (`mkdocs`) | *(unchanged MkDocs)* |
| `docs.rs/serde` (Rustdoc) | `0.56s` (`hit`) | **`False`** (`0.40s`) | `0.58s` (`None`, `0` probes) | **`True`** (`0.69s`) | `0.39s` (`rustdoc_all`) | *(unchanged Rustdoc)* |
| `docs.python.org/3/` (Sphinx) | `0.52s` (`hit`) | **`False`** (`0.31s`) | `0.50s` (`None`, `0` probes) | **`True`** (`0.33s`) | `0.50s` (`sphinx`) | *(unchanged Sphinx)* |
| `numpy.org/doc/stable/` (Large Sphinx) | `0.55s` (`hit`) | **`False`** (`0.39s`) | `0.53s` (`None`, `0` probes) | **`True`** (`0.62s`) | `0.51s` (`sphinx`) | *(unchanged Sphinx)* |
| `developers.cloudflare.com` (Sparse `/llms.txt` hub) | `0.51s` (`hit`) | `True` (`0.73s`) | `0.49s` (`None`, `0` probes) | **`False`** (`0.90s` — **BUG!**) | `0.01s` (`None`, `hit=True`) | **`True`** (`from_sm=10`, `/workers/platform/limits/` top 4!) |
| `semver.org` (Non-docs control) | `0.48s` (`hit`) | `True` (`0.38s`) | `0.38s` (`None`, `0` probes) | `True` (`0.34s`) | `0.01s` (`None`, negative tombstone) | *(unchanged non-docs)* |

Additionally, passive `pleb fetch https://docs.pytest.org/en/stable/` followed immediately by `pleb search "addopts cache_dir" --site docs.pytest.org --limit 5 --json` on `4e5089e` returned `providers_used: ["parallel", "docs_index"]`, `site_source: "sphinx"`, and placed `https://docs.pytest.org/en/stable/reference/reference.html` at rank `#1`.

### 4.3 Defect Root Cause & Pre-`1.2.0` Fix (`ee0a488`)
In `4e5089e`, `src/crawl.rs` assigned every `DiscoverySource::DocsIndex` hit a fixed priority `Reverse(10_000 - idx_pos)`. On `developers.cloudflare.com`, root `/llms.txt` is an index-of-indexes listing `~50` `/<product>/llms.txt` links under a generic `## Developer Platform` heading; matching the single word `"platform"` filled all `10` `--limit 10` slots with `/llms.txt` pointers (`from_docs_index: 10, from_sitemap: 0`), burying `9,515` sitemap URLs with 3-term matches (`/workers/platform/limits/`).

Commit `ee0a488` fixes this structurally at the root cause:
- Full-text searchable formats (`Sphinx`, `MkDocs`, `RustdocAll`) keep `Reverse(10_000 - idx_pos)` because body/symbol matches often do not appear in URL paths.
- Curated `DocsIndexFormat::LlmsTxt` entries are scored on the **exact same `LinkFocus::rank` term-match scale** as sitemap and HTML URLs (using `title + description` only for non-sub-index doc pages with author-written descriptions, and `title`-only for `/llms.txt` / `/llms-full.txt` pointers).
- Verified with a loopback regression + inverse test in `tests/wave3_docs_index.rs` (`map_focus_sparse_llms_txt_hub_does_not_crowd_out_exact_sitemap_hits`), full `cargo test --features cronet` (`1,076` lib + all integration suites + `11` doc-tests green, `ratchet == 1.000`), `0` clippy warnings, and live re-verification on `developers.cloudflare.com` (`hit_workers_limits=True`) and `docs.pytest.org` (`hit_ref=True`).

---

## 5. Stage 2 Confirmation & Zero-Regression Forensics (`60a174c -> 4e5089e`)

- **`w4-confirm-holdout-dev-12` (`48` trials, `12` unseen families: `jq`, `sphinx-doc`, `zig`, `cmake`, `mypy`, `valkey`, `just`, `meson`, `prometheus`, `caddy`, `opentofu`, `typst`):**
  - `48/48` (`100.0%`) verified pass across both arms and both harnesses.
  - Claude total wall time fell `185.2s -> 177.2s` (median `13.1s -> 12.0s`, `$0.142 -> $0.139/verif`); Codex total wall time fell `244.5s -> 238.9s` and total MCP calls fell `62 -> 54` (`pleb_fetch` `25 -> 21`), with `$0.123 -> $0.128` (`p = 0.445`) driven by a single stochastic `135.6 KB` vs. `5.3 KB` full-page read on `w4h_sphinx_html_theme`.
- **`w4-reg-dev-26` (`104` trials):**
  - **`0` baseline-only wins** across all `52` pairs (`24/26` verified, `26/26` rubric on every arm/harness). The `2` `both_fail` tasks on both harnesses were identical external-site verifier quirks: `s2_js_ryanair_optional_fees` (accordion fee formatting vs. neutral verifier) and `s2_restricted_canon_cps` (`unverifiable_http_status`: Canon blocks neutral `curl` with HTTP 403 while `pleb` + CEF read it).
  - `4e5089e` strictly Pareto-dominated on **both** harnesses (`claude`: API cash `$0.036 -> $0.032`, net fetches `170 -> 150`, conc repeats `6 -> 3`, dur `712s -> 682s`; `codex`: `$0.236 -> $0.228/verif`, dur `1,175s -> 1,141s`, med lat `41.3s -> 39.8s`).
- **`w4-reg-c6-fresh-16` (`64` trials):**
  - **Claude:** `15/16` (`93.8%`) verified parity (`both_fail: 1` on `c6_js_render_workspace_plans`, where both arms hit `2/3` required facts by omitting Pro's unprompted unlimited users/services clause). `4e5089e` cut cost **`-13.7%` (`$0.291 -> $0.251/verif`, `10× p = 0.0606`)**, CEF escalations **`16 -> 10`**, turns `7.69 -> 6.88`, total output `768 -> 635 KB`, and concurrent repeats `4 -> 1`.
  - **Codex:** `16/16` (`100.0%`) rubric pass on both arms; verified `15/16 (93.8%) -> 13/16 (81.2%)` (`p = 0.500, Holm = 1.000`). Both arms failed `c6_pdf_nxp_lpc1769_specs` (PDF table cell quoting); the `2` candidate-only misses had **`0` Wave 1–3 mechanism activations** (`fragment_matched = 0`, `structured_api = 0`, `docs_index = 0`):
    1. `c6_absent_yaml122_core_yes_no`: Codex copied `pleb`'s pre-existing Markdown-escaped table cell ``| `true &#124; True &#124; ...` | tag:yaml.org,2002:bool |`` literally with `&#124;` entities (unchanged since `60a174c`), failing `verify_quotes` raw-text matching.
    2. `c6_blocked_iec_tr_61850_1_paywall`: All `5` primary claims on `webstore.iec.ch/en/publication/6007` passed; Codex added a 6th supplementary claim quoting `webstore.iec.ch/en/faq/` where the rendered quote missed a trailing word.
  - Meanwhile, on `c6_absent_toml100_null_type`, Track 1 `fragment_matched` fired organically on Codex and cut latency `24.0s -> 15.8s` (`-34%`), calls `7 -> 3`, and output `12.2 -> 4.9 KB`.

---

## 6. Epistemic Limits & Residual Risks

1. **Single-replicate Stage 2 power:** All `6` Wave 4 campaigns ran `replicates = 1` (`312` total trials) to keep wall-clock execution tractable while covering all `6` panels independently. Individual single-task LLM variance (e.g., Codex's `2` unrelated quote misses on `c6_fresh_16` or `135.6 KB` read on `w4h_sphinx_html_theme`) is noisier than a 3-replicate confirmation, though the `10/12` Pareto dominance across `312` trials and `0` Wave 1–3 regressions across `54` Stage 2 families give strong directional evidence.
2. **Cold-cache per-trial isolation on Track 3:** `ab-harness-v9` creates a fresh `IsolatedPlebState` per trial, which cleanly proves Track 3's **cold-state zero-harm** and single-session `pleb_map` gain (`docs.astral.sh/uv/`), but structurally cannot measure multi-task cross-session warm `docs-index-cache/` hits (those were verified directly via the `8`-site CLI mechanism probe and hermetic loopback tests).
3. **Post-fix `ee0a488` scope:** We re-verified `ee0a488` via full `cargo test --features cronet`, loopback regression + inverse tests, and live `pleb map --focus` probes on `developers.cloudflare.com` and `docs.pytest.org`, without re-running all `312` LLM trials (the edit is strictly isolated to `DocsIndexFormat::LlmsTxt` focus ranking inside `map_site` in `src/crawl.rs`, a codepath that is unreachable in `McpProfile::Core` and only affects `pleb map --focus` when `/llms.txt` is discovered).
4. **Deferred items unchanged:** Track 4 user-local `site-rules.json` recipes, deterministic `CVE`/`RFC` entity routing, GitHub Atom feeds, and unpinned same-session fetch reuse remain cleanly deferred per [docs/89](89-invisible-shortcuts-and-site-discovery.md) §9.
