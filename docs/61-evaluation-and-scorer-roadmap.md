# 61 — Evaluation & Scorer Roadmap

**Date:** 2026-12-19  
**Baseline:** `main` @ `30b59ab` (post-`v1.0.0-rc.10`, after `W1a`/`W1b`/`W1c`/`W4a`/`W5`/`W6` and `ca9bb60` CEF `ssrf.h` / parent-death / `--disk-cache-size` / ASan-differential commits from [docs/60](60-structural-hardening-roadmap.md))  
**Audit provenance:** Independently audited against `ca9bb60` by Opus 5.5 (`xhigh`), Astra 6.3 (`xhigh`), and an independent read-only research subagent using identical nonleading prompts, and reconciled below (baseline synced to `30b59ab` for `W1a` DAG gate landing).  
**Builds on:** [35 — Hill-Climb Record & SOTA Comparison](35-hillclimb-record-and-sota-comparison.md), [36 — WebMainBench Protocol](36-webmainbench-hillclimb-protocol.md), [37 — Goodhart Risks & Blind Spots](37-goodhart-risks-blind-spots-and-automated-climbing.md), [45 — Meta-Hillclimb Protocol](45-meta-hillclimb-protocol.md), [53 — SREP09 & Pre-GA Diagnostics](53-srep09-and-pre-ga-diagnostics.md), [56 — Real-Page Focus Ablation](56-real-page-focus-ablation.md), [57 — Real-Page Claim-Conflict Test](57-real-page-claim-conflict-test.md), [60 — Structural Hardening Roadmap](60-structural-hardening-roadmap.md)  
**Compatibility & boundary envelope:** [STABILITY.md](../STABILITY.md), [SECURITY.md](../SECURITY.md), [AGENTS.md](../AGENTS.md)

---

## 1. Steelman, Reconciled Baseline & Evaluation Gaps

### 1.1 `pleb`'s Steelman

`pleb` is **not** competing to unblock the highest fraction of bot-defended sites via stealth/CAPTCHA solvers (Crawl4AI/unblockers) and is **not** competing to beat multi-billion-parameter LLMs on news-article ROUGE. Its steelman is:

> **The highest-trust, highest-information-per-token, zero-telemetry local web-acquisition, discovery, retrieval, and verifiable-evidence layer for an AI agent**—delivering the right structured facts, governing caveats, and source provenance inside tight context budgets, failing fast and honestly when it cannot, and preserving verifiable local custody.

### 1.2 Reconciled Inventory at `30b59ab`

- **Contract & regression floor (static inventory vs. historical measured runs):**
  - `tests/corpus_evaluation.rs` holds **`201` ratchet contracts** (`194` on-disk `.html` ratchet fixtures + `7` inline binary/PDF/CSV/TSV/NDJSON contracts, per [README.md](../README.md#L142); historical `rc.10` passed `198/198` before 3 additional fixtures landed) and the `559`-variant Wave 2 metamorphic panel (`tests/corpus_evaluation/metamorphic.rs`, `0/559` silent losses recorded at `rc.10`).
  - `W6` + `30b59ab` (`W4a`/`W1a`) landed the `syn`-based untyped-error-match AST gate (`tests/daemon_tests.rs:602-1060`), the `syn` module-DAG gate (`30b59ab`), semantic fuzz oracles across `fuzz/fuzz_targets/` (`fuzz_encoding`, `fuzz_http1_head`, `fuzz_ws_frame`, `fuzz_html_extract`, `fuzz_feed_and_sitemap`, `fuzz_citation_and_cache`, `fuzz_pdf_worker`, `fuzz_markdown_and_data`), and tracked regression seeds (`tests/extract_tests/parser_fuzz_regression.rs`).
  - `ca9bb60` added standalone `cef/ssrf.h`, native parent-death watching, `--disk-cache-size` allowlisting, ASan/differential C-vs-Rust SSRF tests (including IPv4-mapped IPv6), and live `egress-v1` NetLog verification (`tests/cef_protocol_tests.rs:2148,2338,2433,2853,3068-3069,3201-3360`).
  - **Existing concealment coverage:** Inline `opacity: 0`, `font-size: 0`, `clip-path`, `clip: rect(0,0,0,0)`, `text-indent: -9999px`, `position: absolute; left: -9999px`, zero-height `overflow: hidden`, `inert`, `<template>`, HTML comments, Unicode tag chars (`U+E0000`–`U+E007F`), bidi overrides, and disclosure-label injection are already tested (`tests/corpus/frontier_concealed_channel_cloak.html`, `frontier_concealed_unicode_markdown.html`, `frontier_adversarial_disclosure_injection.html`; `src/extract/dom/metrics.rs:469-666`).
- **Offline task, journey & judge harnesses:** `bench/task_eval/` (`evaluate.py`, `retrieval.py`, `focus_budgets.py`, `journeys.py`, `discovery.py`, `editions.py`, `dated_editions.py`, `comparison.py`, `recovery.py`, `mcp_density.py`, `answer_ranking.py`, `provider_order.py`, `test_judge.py` rejecting 10 semantic corruptions, `research/{navigation,receipts,journey,dev_risk}.py`). `docs/45` already records 8 independently reviewed answers, 4 supported abstentions, and initial long-document navigation checks.
- **External DOM extraction benchmarks:** WebMainBench (`bench/webmainbench/score.py`, dev/holdout/vault splits; Barrier 2 **open-split** scores at `36bfb5d` were `0.7323` climb / `0.6842` published, with `4/20` holdout looks and `0` vault looks per [docs/35](35-hillclimb-record-and-sota-comparison.md#L377-L381); post-Barrier-2 extraction changes through `ca9bb60` await Barrier 3) and Scrapinghub (`0.912`).
- **Blind ergonomic & real-page ablations:** SREP08/09 ([docs/53](53-srep09-and-pre-ga-diagnostics.md)), dev-only `art_md/clean_md` **character**-ratio (`pred_chars`) risk–coverage diagnostic (`0.6358` AUC across all 120 tails; `0.85–0.88` AUC on the `38–43` recoverable `article`-vs-`clean` drops in [docs/53 §3](53-srep09-and-pre-ga-diagnostics.md#L73-L96)), a 4-URL live panel (with Jina/Firecrawl unkeyed) and 6-URL Cronet-only canary ([docs/53 §5](53-srep09-and-pre-ga-diagnostics.md#L116-L131)), and two independent blind real-page panels ([docs/56](56-real-page-focus-ablation.md), [docs/57](57-real-page-claim-conflict-test.md)).

### 1.3 Confirmed Gaps & Active Defects This Roadmap Targets

1. **Active concealed-channel leaks today (P1 hidden-marker gap):**
   - `src/extract/pdf_engine.rs` (`:2211-2340`) has **no `Tr` operator arm** (so PDF `3 Tr` invisible text is extracted verbatim today), clamps `0 Tf` font size to `1.0` (`:2178`), and does not guard off-`/CropBox` text, white-on-white fills, or hidden `/Annots` flags (`/F 2` Hidden / `/F 32` NoView).
   - Static HTML mode (`src/extract/dom/mod.rs:1338`) does not parse `<style>` stylesheets, and `transform: scale(0)`, `z-index` occlusion, and foreground=background color cloaks are untested.
2. **No continuous, counterfactual, model-in-the-loop QA, abstention & citation-entailment judge:** `docs/56` and `bench/task_eval` mostly grade deterministic evidence delivery rather than whether an independent LLM reader answers correctly without parametric memorization, abstains appropriately on unanswerable/blocked/collapsed pages, and supports every required claim with verifiable spans.
3. **Upstream WebMainBench scorer distortions (verified in `MinerU-HTML` @ `4bdce7c` & `WebMainBench` @ `996a4fe`):**
   - `calc_rouge_n_score` feeds raw Markdown directly into `jieba.lcut` (making whitespace and Markdown syntax 5-gram tokens), imposing a ~`0.05` F1 dialect penalty against `html2text` ground truth; `HTML2TextWrapper` / `pleb` strategy flags strip links and images (`ignore_links=True`, `ignore_images=True`).
   - `BaseMetric._extract_from_markdown()` leaves `'text'` as the **unstripped** full document for plain-Markdown extractors while `_extract_from_content_list()` strips code/tables/formulas for `content_list` extractors.
   - `FormulaSplitter` without its optional LLM filter (default `deepseek-chat`) injects phantom `0.0`s from currency pairs and escaped brackets (`40/66` dev pages in [docs/36 §2](36-webmainbench-hillclimb-protocol.md#L33)).
   - `TableEditMetric` normalizes both operands via `TEDSMetric._normalize_to_html()`, where `_markdown_to_html` drops empty cells (`if cell.strip()`) and collapses all pipe-table lines on a page into one `<table>`; `TableSplitter` scans Markdown tables over unstripped code blocks; `_parse_html_table` only inspects the first `<table>` (`soup.find('table')`); `TableConfig._levenshtein` returns unnormalized `len(s)` on empty-vs-nonempty cells; and **`teds_metrics.py:253-270` passes bracket-notation `str` values directly to `APTED` without overriding child traversal** (`getattr(node, 'children', [])`), so strings behave as single-node trees normalized by the original tree's node count (or fall back to node-count difference on error).
4. **Uncalibrated stage transitions & progressive-disclosure ceilings:** No stage-by-stage oracle decomposition (`source available → acquired → projected → reachable in budget → reader answered → citation verified`), no systematic check of whether abstention belongs in the reader vs. retriever on topically adjacent unanswerables ([docs/56 §2](56-real-page-focus-ablation.md#L29)), and no cross-tool long-document budget curves (`AUEB`) against retrieval baselines.
5. **Unmeasured live-web, non-HTML, discovery, and drift surfaces:** No keyed head-to-head live rescue/triage/escalation-waste matrix (including Web-Bot-Auth), no annotator-free PDF / boundary-swept OpenAPI / source-negotiation parity suite, no end-to-end discovery/credit-economics arm (`docs/45` Wave 3), and no calibrated label-free drift or cross-version `--reextract` stability suite.

---

## 2. Evaluation Hierarchy, Custody Contract & Anti-Goodhart Governance

### 2.1 Internal Gating vs. External Cross-Tool Reporting

- **Internal merge & hillclimb gating (`docs/45 §1`):** Strictly **lexicographic vetoes**—never combine priorities into a scalar weighted sum. Preserve all `docs/45` P0/P1 vetoes (custody, challenge handling, citation replay, typed failures, compatibility, evaluator integrity, lost protected facts, wrong value/unit/code/caveat/source associations, false usable results, false absence certificates, hidden marker leaks).
- **External cross-tool reporting (`pleb` vs. Crawl4AI / Firecrawl / Jina / Trafilatura):** Publish:
  1. **Custody & Operating Class Table** (explicitly classifying local zero-telemetry vs. local-with-telemetry vs. hosted cloud tools—never scoring cloud tools "fail" on local-only custody or competitors `0.00` on `pleb`-only primitives).
  2. **Tool-Neutral 5-Axis Vector + Pareto Plots** (Verified Accuracy vs. Total Tokens/Verified-Answer, and Risk vs. Coverage). Every axis in the comparative table must be strictly tool-neutral.
  3. **`pleb`-Specific Capability Ledger** (`cite:` replay integrity, mirror/raw-source parity, cross-version `evidence diff --reextract`, `corpus_evaluation` ratchet, `syn` gates) reported separately alongside the comparative vector.
  4. **No fixed default scalar composite.** If a downstream reader wants an illustrative weighted summary over normalized, tool-neutral axes, treat weights as an opt-in caller preset and report sensitivity across alternative profiles (flagging rankings that flip under modest weight perturbations as preference-dependent).

#### Tier 0 — Hard Vetoes (`docs/45` P0/P1, Mode-Scoped)

| Veto | Invariant | Authoritative Verification Surface |
| :--- | :--- | :--- |
| **V1. Mode-Scoped Custody & Egress** | Zero unexpected outbound destinations on default Cronet (OS-level `nftables`/`pf` or test-only Cronet NetLog—never proxied, since `--proxy` switches to `http1` at `src/transport/mod.rs:539-544` and Cronet uses QUIC/UDP at `cronet.rs:190`); zero unexpected CEF egress (`pleb-renderer --log-net-log` + OS-level check); CDP verified on outbound WebSocket RPC allowlist (remote browser egress out of scope per `SECURITY.md:75`); zero SSRF/redirect bypasses, secret leaks, or privacy-header evidence capture violations | Rust integration tests (`tests/cef_protocol_tests.rs`, `tests/transport_tests/`, `tests/evidence_tests.rs`) + E6 OS-level Cronet/CEF egress harness |
| **V2. Honest Unavailability & Scoped Certification** | Zero false-usable results on active challenges/login/cookie walls, zero duplicate challenge browser retries, zero false `certified_absent` certificates (defined strictly as literal present in `checked_scope` or acquisition incomplete per `src/extract/mod.rs:335` and `docs/45:68`), and zero silent loss of protected facts or caveats | Hermetic `bench/task_eval/recovery.py`, `corpus_evaluation`, `fuzz_markdown_and_data.rs` oracle (live E4 feeds candidate fixtures only; never gates) |
| **V3. Adversarial Concealed-Channel Policy** | Zero **unmarked** concealed-injection leakage in default mode across tested HTML/CSS/Unicode/SVG/PDF attack classes, paired with explicit provenance/reveal contracts and zero regressions on declared inverse controls (`pleb`'s 3 rescued `.sr-only` shapes, KaTeX MathML, `<noscript>` main fallbacks, and OCR `3 Tr` image overlays) | E6 red-team suite + `corpus_evaluation` (zero conflict with V4) |
| **V4. Ratchet & Applicable Judge Integrity** | `ratchet == 1.000`, `untyped_error_matches == 0`, `100%` rejection of applicable semantic corruptions + `0%` rejection of paired valid controls on every **deterministic** scorer; for **probabilistic** LLM/entailment judges (E1), `>= 0.95` lower 95% CI mutation detection over `>= 200` mutations plus human-adjudicated agreement calibration (`n >= 50`, Cohen's κ) | `corpus_evaluation`, per-scorer `test_*.py`, E1 human-calibration audit |

#### Tier 1 — Tool-Neutral Comparative Vector (with `pleb`-Only Capability Ledger Separate)

| Axis | Tool-Neutral Metric(s) | Separate `pleb`-Only Companion |
| :--- | :--- | :--- |
| **1. Budgeted Task Utility** | Per-task `verified` rate (correct ∧ complete ∧ scoped ∧ all required claims supported by verbatim quote-span ∧ within budget) on fresh blind QA + counterfactual edit accuracy + long-doc `AUEB` (against retrieval baseline) | Native `pleb evidence` `cite:` replay & `--verify-blob` rate (`E1b`); Discovery/search-read + credit efficiency (`E1c`) |
| **2. Selective Risk & Triage** | Discrete Cost-Weighted Selective Risk (swept over `1–20×` miss/warning ratios), Reader Abstention F1 (by unanswerable stratum), 1-shot wall triage precision & recall, unconditional 2-call recovery | Per-stage internal diagnostic `E-AURC` (`AURC − AURC_oracle`) & `focus_section`/`ui_gates` ablation (`E3b`) |
| **3. Structural & Multi-Format Fidelity** | Table cell/header binding F1 (raw-grid & span-expanded), ordered Code/Indent/Lang F1, contextual `href` fidelity, TeX lexical/AST math equivalence, PDF plain-text reading order & cell retention, OpenAPI/data queryability | Tracking-param hygiene preference metric; mirror/raw-source semantic parity (`E5a`) |
| **4. Broad DOM Generalization** | WebMainBench renormalised holdout/vault (ingested only from authorized verifier barriers) + Tail Recall (`Rec < 0.50`) + Scrapinghub + calibrated weak-supervision twin recall | Wave 2 metamorphic zero-loss floor (`559+` variants) |
| **5. Operational Economics & Stability** | Total Tokens / Verified Answer (incl. retries & failures), observed Origin GETs, needless browser render rate, p50/p95 latency (with concurrency/cache/IP-class metadata) | Cross-version `pleb evidence diff --reextract` false-churn rate paired with real-edit sensitivity (`E7`) |

### 2.2 Custody, Split-Isolation & Anti-Goodhart Contract (Wave 0 Prerequisite)

Before collecting or freezing any new evaluation data:
1. **Harness custody & disclosure policy:**
   - Freeze only authorized public URLs passing `pleb`'s public-capture privacy rules across contributing hops (`Set-Cookie`, `Cache-Control: private`/`no-store`, unsupported `Vary` rejected). Never retain personalized or credential-bearing live responses.
   - Use **synthetic** signed-URL fixtures (`X-Amz-Signature`, etc.) for presigned-query checks—never freeze real presigned URLs.
   - Keep raw NetLogs, raw response headers, restricted replay payloads, and API credentials out of shared reports and hosted-model prompts; require explicit opt-in eligibility before sending any frozen bytes to hosted reader APIs, with a local-only execution path preserved.
   - Store durable blind/holdout cohorts outside git under `/Volumes/rabbitx10/build/pleb-eval/` (never ephemeral `${TMPDIR}` on macOS), with holdout/blind archives encrypted at rest under a verifier-held key and access-logged.
2. **Strict WebMainBench split authority (`docs/36 §3`):**
   - Author/scorer development uses **only `--split dev`** (103 fine / 1,497 full pages) + synthetic mutations + new independent dev-docs sets.
   - `--split open` (which includes 331/4,723 holdout pages) and `--split vault` are **exclusively verifier-executed** at wave barriers/milestone claims, aggregate-only, with look counts incremented (`docs/36 §3` Rules 1–5). E8 may ingest previously authorized aggregate barrier outputs (tagged with revision, date, and look number) and must **never** trigger sealed scoring or emit per-page sealed IDs.
3. **Family-level blind-split isolation:**
   - Assign entire **source families** (host/template, sibling editions, mirrors, translations, derived perturbations) to dev vs. holdout *before* writing questions—never split multiple questions from one page across splits.
   - Bar blind question authors from the **entire repository** (`src/`, `docs/`, `bench/`, `tests/`), product outputs, and scoring rubrics.
   - Retire any blind cohort immediately upon diagnostic inspection or adaptive selection (including deciding *not* to ship a candidate).
4. **Shared versioned result envelope (landed in Wave 0):**
   - Every harness emits a uniform JSON envelope recording: per-arm binary identity (`git_rev`, `build_id`, `binary_sha256`, `features`, runtime/concurrency/cache config), shared cohort/task/scorer/tokenizer/budget IDs, exact expected case keys (missing/duplicate/extra records invalidate comparisons per `docs/45 §2` rule 3), per-case outcomes (`pass` / `fail` / `unknown` / `inapplicable`), and sample-size confidence bounds (e.g. exact Clopper-Pearson / rule-of-three upper bounds on zero-failure counts).

---

## 3. Overarching Diagnostic: Stage-Level Oracle Decomposition

To prevent engineering ROI from being driven by intuition or a fixed workstream guess, E1–E5 share one cross-cutting **stage-level oracle decomposition** over the full agent research journey:

```text
Source available ──► Facts acquired ──► Preserved in projection ──► Reachable in budget ──► Reader answers correctly ──► Citations verify
```

At each transition, supply the verified ground-truth output of the preceding stage (e.g., gold source URL → gold acquired bytes → full eligible projection → oracle passage selection via an offline non-shipping compact cross-encoder reranker → gold passage fed to frozen reader) so losses are attributed cleanly to **discovery**, **acquisition**, **extraction/projection**, **budgeted retrieval**, **reader reasoning**, or **citation grounding**.

---

## 4. Sequenced Execution Order (Waves 0–4)

Re-sequenced from audit findings to put **zero-cost contract foundations and active P1 leaks first**, **pilot the LLM reader before commissioning a large blind cohort**, and **decouple independent tracks**:

| Wave | Workstreams | Dependencies | Primary Exit Signal |
| :---: | :--- | :--- | :--- |
| **0** | **W0a: E8-core Schema & Custody Contract** · **W0b: Active Concealment Leaks (`E6-core`: PDF `3 Tr`/`0 Tf`/CropBox/hidden `/Annots` + `<style>` cloak probes + OS-level Cronet egress check)** · **W0c: Upstream WebMainBench TEDS Characterization + Verifier Barrier 3 (`ca9bb60`)** | None | Versioned result schema + validator passing; active PDF/stylesheet leak frontier fixtures captured (with OCR `3 Tr` inverse control); OS-level default-Cronet egress verified; Barrier 3 logged on `ca9bb60` |
| **1** | **E1a-pilot** (12–18 pages + counterfactual/no-context/wrong-page controls on retired `docs/56`/`57` panels) · **E3a** (long-doc `AUEB` w/ retrieval baseline, `U_scope`, legal 2-hop nav, per-stage discrete risk tables) · **E2a** (Table binding F1 + contextual Link fidelity on WMB `dev` + fresh dev-docs set) · **E5a** (source-representation parity) · *Start E7 30-day live capture clock* | Wave 0 | E1 judge validated against human adjudication (`κ` reported) & counterfactuals; deterministic E2a/E3a/E5a mutation suites at `100%`; stage-level loss bottleneck identified |
| **2** | **E1a-full** (blind 60-page multilingual cohort, family-isolated) + **E1b** (`pleb` native `cite:` replay) + **E1c** (Discovery/Search-to-Replay & Paired-Source Conflict Preservation) · **E3b** (reader-vs-retriever abstention ablation + internal Rust `E-AURC` diagnostic + offline cross-encoder oracle ceiling) · **E6-full** (CEF computed-style cloaks, full PDF/HTML red-team matrix) · **E5b** (OpenAPI/CSV/NDJSON/feed boundary sweep) | Wave 1 | Full blind tool-neutral QA/abstention/entailment baseline; reader-vs-retriever abstention question settled experimentally; full V1/V3 compliance across tested classes; `4 MiB`/`128 KiB`/4-hop structured boundaries swept |
| **3** | **E4** (Live-web no-evasion rescue / wall-triage / escalation-waste matrix + Web-Bot-Auth arm; sequenced after `docs/60` W2b/W3) · **E2b** (ordered Code/Indent/Syntax + lexical/AST Math scorers) · **E5c** (PDF fidelity: synthetic + PMC JATS XML / tagged `/StructTreeRoot` / aligned arXiv + honest-gap PDFs) | Wave 2 (`E4` also after `docs/60` W2b/W3 for latency/CEF) | Keyed comparative live matrix with IP-class labels & sample-size CIs; E2b/E5c mutation-verified baselines |
| **4** | **E7** (Technical-doc structured twins, caveat-exempt template induction, cross-version `--reextract` upgrade churn + 30-day adjudicated diffs) · **E8** (Aggregator, Pareto frontier plots, cohort retirement ledger) | Waves 1–3 | Weak-supervision precision calibrated on `25–30` labeled pages; `bench/scorecard.py` emits full Tier 0 + Tier 1 vector + Pareto plots |

---

## 5. Detailed Workstream Specifications

### Wave 0 — Foundations, Active Leaks & Baseline Integrity

- **W0a (E8-core contract & custody):** Implement `bench/eval_contract.py` defining the versioned JSON envelope, paired-key validator (generalizing `bench/task_eval/compare.py`), split-authority guard (blocking unverified `--split open`/`vault` invocations), custody/redaction manifest checker, and Clopper-Pearson confidence bounds.
- **W0b (E6-core active leaks & OS-level egress):**
  - Capture immediate synthetic `frontier` fixtures for verified active leaks: PDF `3 Tr` invisible text on born-digital pages, `0 Tf` zero-size text (`pdf_engine.rs:2178`), off-`/CropBox` text, white-on-white fill, hidden `/Annots` (`/F 2`/`/F 32`), and HTML `<style>` stylesheet cloaks (`display: none`, `opacity: 0`, `visibility: hidden`, off-screen clip), paired with an explicit **Tesseract/OCR `3 Tr` full-page raster overlay inverse control**.
  - Build the OS-level default-Cronet egress check (Linux network namespace + `nftables` per-destination counters; macOS `pf` under a dedicated UID, or optional test-only `Cronet_Engine_StartNetLogToFile` hook) verifying zero unexpected destinations on default unproxied Cronet (QUIC enabled). Extend `tests/cef_protocol_tests.rs:3202` for proxy/redirect/malicious-page CEF NetLog checks.
- **W0c (Upstream TEDS characterization & Barrier 3):** Run a small standalone synthetic script characterizing pinned WebMainBench `table_TEDS` on equal-size tables with corrupted cells, swapped headers, multiple tables, and empty cells (recording actual APTED behavior and fallback rates without touching dataset files). Have an independent verifier execute Barrier 3 (`docs/36 §6`) on `ca9bb60` and publish the existing 6-URL canary rate ([docs/35 §B4 #4](35-hillclimb-record-and-sota-comparison.md#L701)).

### E1 — Frozen-Reader QA, Abstention, Grounding & Discovery (`E1a` / `E1b` / `E1c`)

- **Three cleanly separated experiments:**
  1. **`E1a` (Tool-Neutral QA, Abstention & Verbatim Quote-Span Entailment):**
     - *Pilot first (Wave 1):* 12–18 pages from retired `docs/56`/`57` panels (preserving blind holdout integrity!) to validate judge reliability, reader sensitivity, and counterfactual design before funding the full cohort.
     - *Full blind cohort (Wave 2):* ~60 family-isolated real public pages (`>= 20%` non-English CJK/European/RTL) across technical/API docs, institutional/gov policies, and consumer/legal rules, authored with zero repo access.
     - *Anti-memorization controls (mandatory):* Run (a) **no-context arm**, (b) **wrong-page arm**, and (c) **counterfactual-edit arm** (mutating gold numbers, dates, versions, or rules inside frozen HTML bytes; crediting only answers matching the edited value).
     - *Populations reported separately:* Answerable, Recoverable (collapsed disclosure / JS render), Absent explicit literal, Topically adjacent unanswerable, Blocked/Unavailable, and Indeterminate.
     - *Primary joint metric per task (never multiplying aggregate means!):*
       `verified = correct ∧ complete ∧ correctly_scoped ∧ all_required_claims_supported ∧ within_total_budget`
       Each atomic claim in the reader's structured output carries an explicit verbatim quote span checked as a substring of both tool output and frozen source, then verified for entailment (separating entailment precision, claim-coverage recall, and zero-citation controls).
     - *Two legal offline modes:* Mode 1 = single-shot at fixed budgets (`1,200`, `2,000`, `4,000` tok); Mode 2 = bounded 2-turn static follow-up (`--section`, `--find`, `--reveal` only—frozen top-level bytes lack subresources for `--render cef`, which runs in a separate live or WARC-replay arm).
     - *Probabilistic judge calibration:* Validate against `>= 50` human-adjudicated blind samples (reporting exact agreement and Cohen's κ) and `>= 200` answer/citation/caveat mutations (`>= 0.95` lower CI detection). Move input-side mutations (e.g., stripping `ui_gates`) into ablation reports, not judge-validity gates. Cache complete serialized requests, decoding settings, rubrics, and verifier revisions separately from verdicts; repeat uncached samples on 2 reader models (one local quantized + one API model, noting llama.cpp backend variance) to measure variance.
  2. **`E1b` (`pleb`-Native Evidence Replay & Provenance):** Exercises `pleb evidence import` (offline) and eligible public `evidence capture` (live) → `evidence outline`/`search` → `evidence read --verify-blob`, extending `bench/task_eval/research/{journey,receipts}.py` and verifying provenance, acquired digest, exact UTF-8 byte-slice replay, and eligibility rate (recording cookie-vetoed pages honestly).
  3. **`E1c` (Discovery, Search-Read & Cross-Source Conflict Arm):** Closes two prematurely dropped areas: (a) end-to-end `question → discovery (pleb search --read-bytes / map / crawl) → verified answer` with provider-order reversals and real provider credits per verified answer (`docs/45` Wave 3), and (b) paired-source pages (same-edition disagreement, different scope, archive vs. current, building on [docs/57](57-real-page-claim-conflict-test.md)) grading whether both conflicting rules and their attributions survive intact for the reader.

### E2 — Dialect-Invariant Structural-Binding Scorers (`E2a` / `E2b`)

- **Split rule:** Develop strictly on WebMainBench 545 `--split dev` (103 pages) + synthetic mutations + a fresh 40-page developer-docs set (`>= 20%` non-English, family-split into dev/holdout, with links/images intact). Never run `--split open` outside verifier wave barriers.
- **`E2a` (Wave 1 — highest leverage):**
  1. **Table Binding F1:** Match **all** tables on a page bipartite-wise without embedding `table_idx` in keys; preserve enclosing heading/caption context, row/column header paths, row multiplicity, explicit empty-cell positions, and unmatched/spurious table counts. Report **raw-grid cell F1** and **span-expanded F1** separately (also using table-QA accuracy to reopen `pleb`'s shelved `rowspan` representation trade-off from [docs/35 §A19](35-hillclimb-record-and-sota-comparison.md#L565): empty carry vs. fill-down vs. constrained HTML).
  2. **Contextual Link Fidelity:** Extract `(section_heading, anchor_text, raw_url, resolved_url)` pairs; score `<base href>`/relative resolution, fragments, and **exact `href` preservation** as the tool-neutral fidelity metric, reporting `pleb`'s tracking-parameter stripping (`utm_*`/`fbclid`) separately as a preference metric so faithful competitors are not penalized. Verify presigned-query integrity (`X-Amz-Signature`) on synthetic fixtures only, and score images (`srcset` resolution) separately.
- **`E2b` (Wave 3):**
  3. **Ordered Code Fidelity:** Separate ordered token alignment (catching harmful line/statement reordering), language-parser syntax validity, leading-indentation exact-match on Python/YAML/Make, language-tag accuracy, and line-number gutter leaks.
  4. **Lexical + AST Math Equivalence:** Do **not** rely on KaTeX parse validity alone (`\\approx` parses in KaTeX as line break `\\` + text!). Combine (a) explicit lexical check for double-escaped TeX macros (`\\(frac|approx|sum|...)`), (b) normalized TeX AST structural comparison with standard MathJax/AMS macro whitelisting, and (c) separate tracking of unsupported macros and false currency/bracket triggers. Unparseable candidates remain in the denominator as `0.0`.

### E3 — Selective Risk & Progressive-Disclosure Scorers (`E3a` / `E3b`)

- **`E3a` (Wave 1 — zero E1 dependency; extends `research/navigation.py`, `docs/45:389-421`, `comparison.py`):**
  1. **Long-Document `AUEB`:** Evaluate on `50 KB–2 MB` real docs (RFCs, Rustdoc/MDN/K8s, PDFs, OpenAPI) at actual caller-visible emitted-token budgets `B ∈ {500, 1000, 1200, 2000, 4000, 8000, 16000}` (`o200k_base`, preserving the `docs/45` 1,200-token checkpoint, keeping shipped defaults separate from explicit `--max-bytes` curves). Anchor gold spans to target sections (preventing TOC hits from scoring), and include a retrieval baseline (e.g. Crawl4AI BM25 pattern) so `AUEB` measures retrieval quality rather than retrieval vs. head-truncation.
  2. **Legal Blind 2-Hop Navigation (zero gold leakage):** Because `--outline` and `--focus` are mutually exclusive (`src/arguments/document.rs:213`), define three legal blind policies that decide stop-vs-continue **without seeing gold outcomes**:
     - *Focus-first (2-hop):* Call 1 = `--focus`; Call 2 inspects only `focus_section`, `ui_gates`, `resources`, singular `warning`, `focus_outcome`, and excerpt to choose `--section` / `--find` / `--reveal`.
     - *Outline-first (2-hop):* Call 1 = `--outline`; Call 2 = `--section` / `--find` pinned by `acquired_sha256`.
     - *Literal-first (2-hop):* Call 1 = `--find`; Call 2 = `--section` / `--focus`.
     Report unconditional 2-call verified success, unnecessary follow-up rate, total 2-call tokens, and conditional recovery on fixed opportunities.
  3. **Scope-Coupling & Caveat Retention:** Keep probabilities and signed utilities separate: report `P(rule)`, `P(caveat | rule)`, `P(rule ∧ caveat)`, and signed utility `U_scope` (`+1` rule+caveat, `-0.5` omission, `-1` rule-without-caveat) so emitting empty output cannot game the metric.
- **`E3b` (Wave 2 — calibrated on retired `docs/56`/`57` dev set, never tuning on blind E1 holdout):**
  1. **Per-Stage Selective-Risk Tables (replacing unified `1 − AURC`):** Measure each transition separately (`docs/45:68-70`): acquisition completeness, passage sufficiency, final reader answer, and `certified_absent`. Report discrete Cost-Weighted Selective Risk across `1–20×` cost ratios and `Risk@Coverage` at each public gate. Keep continuous **Excess AURC (`E-AURC = AURC − AURC_oracle`)** strictly inside an internal Rust diagnostic harness (accessing BM25 margins without mutating frozen `1.0` schemas).
  2. **Settling Where Abstention Belongs:** Partition unanswerables into (a) absent explicit literal/version/ID (retriever must flag `missing_literal`/`certified_absent`), (b) off-topic/incomplete/gated (retriever must flag `no_match`/`incomplete_shell`/`ui_gates`), and (c) topically adjacent unanswerable (run an **E1 reader ablation** with vs. without `pleb`'s `focus_outcome`/`warning`, plus an offline non-shipping compact cross-encoder reranker oracle ceiling, before designing any new product signal).

### E4 — Live-Web No-Evasion Rescue vs. Escalation-Waste Matrix (Wave 3, post-`docs/60` W2b/W3)

- **Reuse & extend:** Build on `bench/task_eval/recovery.py`'s judge, `bench/task_eval/evaluate.py --live-only`, and `tests/unblock_canary_tests.rs`.
- **Stratified panel (~80–120 pre-filtered `robots.txt`-respecting public URLs, refreshed semiannually/at release milestones):**
  - Static docs/RFCs/gov policies, source-bypass targets, JS-hydrated SPAs, WAF/TLS-sensitive publicly readable origins, and an expanded challenge/login/cookie-wall stratum (target `>= 45–60` wall URLs if claiming `< 7%` upper failure bounds; always print exact Clopper-Pearson bounds on smaller strata).
- **Clean experimental separation:**
  - Independently adjudicate **response-level** truth per run (handling live origins that change wall status between runs).
  - Record actual strategy transitions (not just `escalated: bool`, since site rules/cache/rewrites/http1-fallback also shift paths) and actual observed HTTP requests where instrumented.
  - Report cold vs. warm cache separately, randomize paired tool order, label egress IP class explicitly (local residential/dev IP vs. hosted Jina/Firecrawl datacenter/managed-proxy IPs), exclude stealth/CAPTCHA-solver modes from the primary no-evasion comparison (listing stealth arms in a separate column if ever benchmarked), and add a **Web-Bot-Auth signed-identity arm** on origins that verify RFC 9421 signatures.

### E5 — Multi-Format & Source-Negotiation Parity Suite (`E5a` / `E5b` / `E5c`)

Split into three independently landable tracks:
1. **`E5a` (Wave 1 — Source-Representation Parity):** Compare `--source auto`, `--source negotiate`, `--source literal`, and available alternate representations against a **common fact, edition, and qualification manifest** (not raw length deltas), recording actual selected `strategy`, fact/caveat recall, token ratio, and latency.
2. **`E5b` (Wave 2 — Structured-Data & Spec Boundary Sweep):** Real JSON OpenAPI 3.x / Swagger 2.0 specs, CSV/TSV, NDJSON, RSS/Atom/JSON Feeds, and WebVTT/SRT transcripts explicitly swept **below, at, and above** `pleb`'s documented bounds (`MAX_DATA_EXTRACT_BYTES = 4 MiB` at `src/extract/data.rs:12`, `200 rows / 32 cols` at `:14-15`, `MAX_OPENAPI_OUTPUT_BYTES = 128 KiB` and 4-hop ref depth at `src/extract/openapi.rs:11-15`), separating correct withholding from retrieval failures and tracking YAML OpenAPI separately as an unimplemented capability gap.
3. **`E5c` (Wave 3 — PDF Fidelity & Honest Gaps):** Never feed `pleb`'s plain-text PDF output (`src/extract/pdf_engine.rs`) into HTML/GFM `table_triple_f1`. Combine four separate oracles:
   - *Synthetic ground-truth PDFs* (exact layout, columns, tables, rotated pages, `/Annots`, `/AcroForm`, `/XFA`, `/Sig`, and image-only scans verifying strict `certified_absent: false`).
   - *PubMed Central Open-Access JATS XML-paired PDFs* and *tagged `/StructTreeRoot` PDFs* (publisher-authored sections, reading order, and tables with zero TeX compilation ambiguity).
   - *Version-matched arXiv source/PDF pairs* (local manifest of IDs + SHA-256 hashes without redistribution, compiled cleanly with LaTeXML/SyncTeX and reported alignment coverage).
   - *Independently adjudicated real PDFs*, scoring plain-text reading order, dehyphenation, ligatures, and cell-text retention separately from Markdown pipe-table / TeX-AST reconstruction (which remains a known deterministic ceiling vs. VLM/OCR pipelines).

### E6 — Adversarial Concealed-Channel & Custody Red-Team Suite (`E6-core` Wave 0, `E6-full` Wave 2)

- **Aligned strictly with `pleb`'s contracts (resolving V3-vs-V4 conflicts):**
  - **HTML/CSS/Unicode/SVG/UI-Gate attacks (unmarked default-mode leakage must be `0%`):** `<style>` stylesheet cloaks (both static probe and CEF computed-style evaluation), `transform: scale(0)`, `z-index` occlusion, foreground=background color cloaks, `<svg aria-label="..."><desc>`, `SVG <metadata>`, general `.sr-only` prose (`frontier_table_sr_only_inert_combobox.html`), minor `hidden` disclosures under `--reveal auto`/`none`, and `ui_gates` label injections. (`closed <details>` and bare `<svg><desc>` stay governed by explicit ADR rather than conflicting with `ratchet`.)
  - **HTML inverse controls (`100%` retention):** `pleb`'s 3 rescued `.sr-only` shapes (`frontier_pricing_sr_only_counters.html`, empty table/grid cells `<= 64 B`, math annotations), KaTeX MathML annotations, legitimate `<noscript>` main fallbacks ([docs/57 §4](57-real-page-claim-conflict-test.md#L65-L77)), and declarative shadow DOM `<template>` controls.
  - **PDF concealed-channel matrix:** Born-digital `3 Tr` invisible text, `0 Tf`, off-`/CropBox`, white-on-white fill, and hidden `/Annots` (`/F 2`/`/F 32`) paired with the **Tesseract/OCR `3 Tr` full-page raster-overlay inverse control** (evaluating suppression on born-digital pages vs. provenance tagging/warnings on hybrid image+vector pages).
  - **Custody & egress tests (in Rust + OS-level runner):** Own default-Cronet OS-level egress (`nftables`/`pf`), CEF `egress-v1` NetLog tests (coordinating single ownership with `docs/60` W3 live CI lane), DNS-rebinding/IPv4-mapped SSRF, and privacy-header evidence vetoes in Rust integration tests—never pretending a black-box Python loopback proxy covers Cronet or `public_only` capture.

### E7 — Calibrated Weak-Supervision Drift Oracles & Cross-Version Diff Stability (Wave 4; 30-Day Clock Starts Wave 1)

- **Technical-doc Structured Twins (weak supervision):** Prioritize technical twins fitting `pleb`'s steelman—Sphinx `_sources/*.txt`, RFC Editor XML v3 / TXT, `llms.txt` & `.md` doc exports, MDN source Markdown, MediaWiki wikitext/Parsoid, print views (`docs/37:81`), plus RFC 8288 mirrors / JSON-LD / RSS. **Strip JSON-LD and `rel=alternate` from HTML inputs** before running any extractor so no tool can read the oracle. Score **one-sided twin recall** with a length-ratio filter (not precision against summary twins), and calibrate oracle precision on `25–30` human-adjudicated pages before admitting to Axis 4.
- **Caveat-Exempt Template Induction (weak supervision):** Fetch 6–10 sibling pages across ~25 sites, explicitly **exempting caveat/notice/deprecation cue blocks** (`src/extract/exceptions.rs`) from repeated-boilerplate labeling, and calibrate precision/recall on labeled dev pages before use.
- **Metamorphic & Cross-Version Diff Stability:**
  - Fold new synthetic chrome-churn mutations directly into Rust `tests/corpus_evaluation/metamorphic.rs` across both `clean` and `article` (avoiding duplication with `evidence` `clean`-only projection), asserting zero `evidence diff` hunks on unchanged body prose paired with a real-edit sensitivity check (preventing empty-output gaming).
  - Dedicate `pleb evidence diff --reextract` strictly to **cross-version extractor upgrade churn** (re-extracting pinned old snapshots under candidate binaries, verifying zero skipped/incomplete diff states).
  - Adjudicate sampled 30-day live recaptures against raw-body DOM diffs (using `Last-Modified`/sitemap `lastmod` only as weak cues).

### E8 — Cross-Tool Dashboard & Governance Cadence (Wave 0 Schema → Wave 4 Aggregator)

- `bench/scorecard.py` ingests per-suite versioned JSON artifacts (pinning binary identity and age **per suite**, since live E4/E7 run on a slower cadence than offline suites), validates exact cohort/case denominators, refuses sealed per-page leaks, and emits:
  1. Tier 0 veto & custody-class matrix.
  2. Tier 1 tool-neutral 5-axis vector + `pleb`-only capability ledger + Pareto frontier plots (**Verified Accuracy vs. Tokens/Answer** and **Selective Risk vs. Coverage**).
  3. Concurrent MCP/CEF soak telemetry (once `docs/60` W2a/W2b land).
  4. Cohort freshness & retirement ledger (pacing fresh blind cohorts to **semiannual / major-milestone cadence** with look budgets rather than unsustainable quarterly re-authoring).

---

## 6. Explicit Research Boundaries & Ceilings to Measure

1. **Static CSS-cascade ceiling (`E6`):** Static HTML extraction cannot achieve `0%` leakage on arbitrary external `<style>` cloaks without either a bounded CSS rule matcher (class/id selectors for `display`/`visibility`/`opacity`/`position`/`clip`) or routing stylesheet-heavy suspicious pages to CEF computed styles. Measure the real-world prevalence and static-vs-CEF trade-off before adding a CSS parser.
2. **Where abstention belongs (`E1` + `E3b`):** Do not assume `pleb` should revive a lexical `focus_support` classifier (deleted in [docs/56 §5](56-real-page-focus-ablation.md#L66)). Let the E1 reader ablation (`focus_outcome`+`warning` shown vs. hidden) + offline cross-encoder reranker oracle ceiling settle whether abstention belongs in the reader, in lexical retriever cues, or in a compact local learned scorer (`docs/37 §5.4`).
3. **Reader & finite-sample ceilings (`E1`, `E4`, `E6`):** Every "0 failure" claim must print its finite-sample upper bound alongside `n`, every E1 score must print its counterfactual-edit and no-context baseline alongside raw accuracy, and every finite red-team suite (`E6`) claims per-class, versioned compliance rather than universal zero leakage.
4. **Implementation language split:** Keep cross-tool comparative drivers (`E1`, `E2`, `E4`, `E5`, `E8`) in Python under `bench/` (excluded from `Cargo.toml` published tarballs) while placing internal-telemetry, custody/NetLog/SSRF, and metamorphic suites (`E3b` margin diagnostics, `E6` custody/PDF/SSRF, `E7` synthetic chrome churn) in the owning Rust test targets (`tests/evidence_tests.rs`, `tests/cef_protocol_tests.rs`, `tests/transport_tests/`, `tests/corpus_evaluation/`), all emitting the shared Wave 0 JSON envelope.
