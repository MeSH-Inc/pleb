# 53 — SREP09 and Pre-GA Diagnostics (`v1.0.0-rc.7`)

Date: 2026-12-15 · Binary: `pleb 1.0.0-rc.7` (revision `7522a57`, build ID `b542f9f28d22622b`, SHA-256 `89ab85eaadbea46513c8c655a414b6ed6f5ea88659bfbf229fb16c09215ffd1d`) · [Dossiers](../bench/ergonomics/srep09/dossiers.json) · [Measurements](../bench/ergonomics/srep09/results.json)

This record executes the Priority 1 measurement and diagnostic sequence prescribed by [the meta-hillclimb protocol](45-meta-hillclimb-protocol.md#what-to-climb-next), [the WebMainBench protocol](36-webmainbench-hillclimb-protocol.md), [the Goodhart/blind-spot record](37-goodhart-risks-blind-spots-and-automated-climbing.md), and [the post-rc.5 roadmap](44-post-rc5-engineering-roadmap.md) during the passive 3-day `v1.0.0-rc.7` soak without modifying `src/` or host `~/.pleb` state.

---

## 1. SREP09 Blind-Reader Tool-Choice Evaluation

SREP09 repeated all **20 matched SREP08 tasks** (`fielda`, `fieldb`, `control`) plus the **4 SREP08 holdout tasks** (`J1–J4`, `holdout`) in one isolated state (`/tmp/pe-srep09`, `PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`) and ran a **separate 6-task fresh unseen panel** (`K1–K6`, `fresh`) in a second isolated state (`/tmp/pe-srep09-fresh`). Strict role separation was enforced: blind readers had no access to `src/`, `docs/`, rubric weights, or flag hints, and an independent `srep-auditor` verified every report byte-for-byte against raw captures (74/74 and 37/37 capture-to-trace matches, Gate B = `true`).

### Matched 20-task comparison (`A1–I2`)

| Measure | SREP08 Baseline (`b72386d`) | SREP08 Candidate (`4938753`) | **SREP09 (`v1.0.0-rc.7`)** |
| :--- | ---: | ---: | ---: |
| Verified tasks (Gate A) | 20/20 | 20/20 | **20/20** |
| Gate B hygiene & zero challenge retries | pass | pass | **pass** |
| Calls including discovery | 44 | 49 | 60 |
| Non-help calls (CLI + MCP) | 36 + 2 | 38 + 2 | 44 + 3 |
| First-try syntax/arg errors (D1) | 0 (`15.0/15`) | 0 (`15.0/15`) | **0 (`15.0/15`)** |
| Context blowups `> 40 KiB` (D3) | 0 | 1 | **0 (`15.0/15`)** |
| Median bytes / verified task (with prorated guides) | 8,666 | 5,184 | **7,176** |
| Total emitted tokens (`o200k_base`, incl. guides) | 45,724 | 53,439 | **42,004** |
| Two guide reads | 20,072 | 2,472 | 2,770 |
| Non-guide emitted tokens | 25,652 | 50,967 | 39,234 |
| **Verified tasks per 10,000 emitted tokens** | **4.374** | **3.743** | **4.761** (`+27.2%` vs. cand, `+8.8%` vs. base) |
| `I1` absence check (`Mutex::repair_panic`) tokens | 1,560 | 23,221 | **1,308** (`−94.4%` vs. cand) |
| Observed repeat cache hits (D6) | 9/13 (`9.33/10`) | 9/14 | **11/13 (`10.0/10`)** |
| Surface gaps CLI / MCP (D7) | 0.0 / 0.0 (`10.0/10`) | — | **0.0 / 0.0 (`10.0/10`)** |
| One-step blocker recovery (D5) | 7/8 (`12.19/15`) | 8/9 | 2/3 (`5.0/15`, 3 total blockers) |
| Mechanical friction ratio (D2) | 1/38 (`20.0/20`) | 3/40 | 4/47 (`17.66/20`) |
| Composite SEI (0–100) | 96.52 | 91.31 | 87.66 |

### Holdout (`J1–J4`) and Fresh Unseen Panel (`K1–K6`)

| Panel | Verified | Total tokens (incl. guide) | Non-guide tokens | Verified / 10k tok | Blowups `>40 KiB` | Absence checks via `--find` |
| :--- | ---: | ---: | ---: | ---: | ---: | :---: |
| SREP08 Candidate Holdout (`J1–J4`) | 4/4 | 28,846 | 27,610 | 1.387 | 1 (`J3` = 21,813 tok) | 0/1 |
| **SREP09 Holdout (`J1–J4`)** | **4/4** | **8,878** (`−69.2%`) | **7,493** | **4.506** (`3.25×`) | **0** (`J3` = 2,283 tok) | **1/1** (`J3`) |
| **SREP09 Fresh (`K1–K6`)** | **6/6** | **38,420** | **37,035** | **1.562** | **0** | **2/2** (`K1`, `K4`) |

### Key behavioral conclusions

1. **SREP08 efficiency loss recovered and exceeded baseline:** On the matched 20-task set, `verified_per_10k` rose from `3.743` (SREP08 candidate) and `4.374` (SREP08 baseline) to **`4.761`** (`42,004` total tokens, `−21.4%` vs. SREP08 candidate). On the `J1–J4` holdout, total tokens fell **`−69.2%`** (`28,846 → 8,878`).
2. **Spontaneous `--find` adoption across all absence checks:** Across all 5 blind workers, readers spontaneously invoked `--find` / MCP `find` **14 times** across **4 of 5 workers**, including **unguided MCP `control`** on `H4` (`pleb_fetch` with `find`, 4,240 B) and **4/4 absence checks** (`I1` 715 B, `J3` 1,699 B, `K1` 732 B, `K4` 749 B — all `certified_absent: true`). **Zero** readers piped full documents locally (`0/30` context blowups).
3. **Why composite SEI scored `87.66` despite better token economy:** Five of seven dimensions hit maximum score (`D1=15`, `D3=15`, `D4=15`, `D6=10`, `D7=10`). The delta came from `D5=5.0/15` on a tiny 3-event denominator (`2/3 = 66.7%`, with `D2` `quotes.toscrape.com/js/` needing `status` + two `--format html` reads) and `score_traces.py`'s mechanical repeat classifier penalizing cheap, productive `--find` follow-ups on the same cached URL (`holdout` scored `0.0/20` on mechanical D2 solely from 3 `< 4 KiB` `--find` calls on RFC 8259 and 2 on `pathlib.html`).
4. **Offline `retrieval.py` control (`pleb 1.0.0-rc.7`):** `absent_cli` 6/6 (6,723 tok), `absent_mcp` 6/6 (7,065 tok), `present_cli` 6/6 (2,911 tok), `present_mcp` 6/6 (3,173 tok), `default_original_cli/mcp` 9/9 (8,689 / 8,897 tok), `default_question_cli/mcp` 8/9 (11,230 / 11,331 tok), `outline_then_sections` 9/9 (11,666 tok).

---

## 2. Silent Extraction Defect & Ergonomic Findings Surfaced by SREP09

### High-priority Tier 1 defect: `micro_detach` deletes repeated inline cross-reference identifiers

Blind testing on the fresh unseen panel (`K2` RFC 9421, `K3` Python `sqlite3`, `K5` Python `dataclasses`) exposed silent inline data loss in default `clean` (and `article`) scope:

- **Observed symptom (`docs.python.org/3/library/sqlite3.html`, `scope=clean`):**
  > `The recommended way of controlling transaction behaviour is through the attribute, which should preferably be set using the *autocommit* parameter of .`
  (Both `` `Connection.autocommit` `` and `` `connect()` `` vanished; `--scope full` preserves both intact.)
- **Observed symptom (`rfc9421.html`, `dataclasses.html`):** `'using the algorithm defined in .'`, `'signature base creation algorithm ()'`, `'Use instead.'` (dropping `Section 2.5` and `fields()`).
- **Direct root cause:** In [`src/extract/dom.rs`](../src/extract/dom.rs#L3612-L3725), `prune_dom` groups short same-page fragment anchors (`<a href="#frag">` with `label.chars().count() <= MICRO_CONTROL_MAX_LABEL_CHARS`) into `anchor_groups` keyed by label text, and detaches **every** occurrence when `!distinct_frags && live_ids.len() >= MICRO_ANCHOR_MIN_REPEATS`. That rule was intended for repeated chrome anchors (e.g. `#top`, "Back to top", "Share"), but every repeated API or section cross-reference in technical docs (Sphinx `<a class="reference internal" href="#sqlite3.connect"><code>connect()</code></a>`, RFC `<a class="xref" href="#create-sig-input">Section 2.5</a>`) points to the same fragment and therefore gets silently detached straight out of running prose sentences (`<p>`, `<li>`, `<td>`). In `K3`, this directly caused `--focus 'Connection.autocommit ...'` to emit a false `missing_literal` warning.
- **Recommended fix (Tier 1 fixture-first after soak decision):** Never classify an anchor as a prunable micro-control when it sits inline inside running prose (`<p>`, `<li>`, `<td>`, `<dd>`, `<blockquote>`) with adjacent sibling text, or when it wraps `<code>`, or carries doc cross-reference classes (`xref`, `reference`), while retaining an inverse fixture for repeated standalone `#top` / "Back to top" / "Edit" chrome controls.

### Secondary ergonomic friction observed

1. **Legacy `<pre>` RFC HTML (`J2` RFC 8259, `K6` RFC 6585):** Pages rendered inside `<pre>` without HTML heading tags yield an empty `--outline` / single `#doc` unit in `evidence outline`, and `evidence search` returned the TOC hit (`@2179..2482`) ahead of the body section (`@4792..5978`).
2. **`--find` heading context (`K1` Rustdoc `HashMap`):** `--find reserve` expanded `#### fn extend_reserve` without surfacing its enclosing `### impl Extend` block heading.
3. **`evidence` help churn (`K6`):** The compact `SKILL.md` guide left the `fresh` reader issuing 8 separate `evidence <subcmd> --help` calls (totalling 7,223 bytes of help output) before completing the `init → capture (refused: set_cookie) → fetch --raw → import → read --verify-blob → verify` flow.

---

## 3. B4 Risk–Coverage Diagnostic: Dropped Sibling Prose vs. `article / clean` (Dev Only)

Evaluated offline on the fixed **1,497-page WebMainBench dev split** against retained `rc5-sub-dev` rows (`120` pages with `rec_art_renorm < 0.50`; zero holdout/vault access):

### Tail decomposition (`120` `rc5-sub-dev` tail pages)

| Category | Count | Share | Implication |
| :--- | ---: | ---: | :--- |
| `rec_clean < 0.50` as well (unrecoverable by escalating `article → clean`) | **82** | 68.3% | 40/82 also fail all 3 baselines; 26/82 have `magichtml >= 0.70` (51/82 are `table: with`, plus hidden/tabbed panels like `b730b366` deliberately withheld by `pleb`) |
| Renorm-only artifacts (`rec_art_direct >= 0.50`) | **3** | 2.5% | `eb828ee8`, `ea2ddeca`, `2bf8fd5e` — direct `pleb-article-md` already retains `>= 0.50` recall |
| True `article`-vs-`clean` drops (`rec_art_direct < 0.50` & `rec_clean >= 0.50`) | **35** | 29.2% | 43/1,497 total on direct `rec_art < 0.50 & rec_clean >= 0.50` (Wave 4 already cleared 5 of the 120 tails) |

### Signal ROC-AUC and matched operating points (`N = 1,497`)

| Signal (single-pass DOM unless noted) | AUC (all 120 tails) | AUC (38 renorm recoverable) | AUC (43 direct recoverable) | Caught / 120 @ 76 flags | Caught / 38 recov @ 76 flags |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `dev_risk.py` baseline: `1 - art_md / clean_md` (two-pass) | **0.6358** | **0.8500** | **0.8838** | **29/120** (fp 47) | **21/38** (fp 55) |
| `S4`: `1 - selected_nonlink / body_nonlink` (pre-prune DOM) | 0.6350 | 0.7264 | 0.7409 | 16/120 (fp 60) | 7/38 (fp 69) |
| `S2`: `dropped_sibling_prose_share` (pre-prune DOM) | 0.6216 | 0.6865 | 0.6904 | 24/120 (fp 52) | 13/38 (fp 63) |
| `S2 + 0.25 * dropped_h1` (`dropped_h1` alone flags 437/1,497) | 0.6198 | — | 0.7000 | — | — |
| `S1` / `S3`: raw `dropped_sib_bytes` / `max_dropped_sib_bytes` | 0.5554 / 0.5626 | 0.6319 / 0.6102 | — | 10/120 / 9/120 | 6/38 / 4/38 |

**Verdict:** Do **not** ship pre-prune `dropped_sibling_prose` or `dropped_h1` as a completeness warning or escalation trigger. Both underperform post-prune `art_md / clean_md` on recoverable drops (`0.69–0.74` vs. `0.85–0.88` AUC) because they miss article-only link-led pruning losses and trigger false alarms on header `<h1>`s and boilerplate siblings. Any future completeness signal should measure post-prune byte loss (and/or be paired with fixing the two wrong-root dev defects surfaced during inspection: `cf3936d2` footer `<div>` hijacking a 304 B song card, and `d9217c03` / `018e01c6` related-list/bio hijack).

---

## 4. Barrier 3 Dev Disagreement Audit (`docs/45` §7 #3)

Audited paired `pleb-article-md` (published) vs. `pleb-article-md-renorm` (climb) deltas across all 1,497 dev pages from A15 through Wave 4 (`03f751f`, zero holdout/vault looks):

| Transition | Mean `ΔPub` | Mean `ΔClimb` | `+Pub / −Climb (>0.01)` | `−Pub / +Climb (>0.01)` | Root cause |
| :--- | ---: | ---: | ---: | ---: | :--- |
| **A15** (`linkled-base → h1-final`) | `+0.00141` | `−0.00045` | **6** (worst `f92851ce` `+0.062 / −0.216`) | 0 | All 6 are MathJax `equation: with` pages; `python-markdown → html2text` strips TeX backslash delimiters (`\[` → `[`, `\(` → `(`) |
| **A16, A17, A18, A20, A22, A23** | positive | positive | **0** | **0** | Aligned |
| **A21 H3** (`rc5-hilla2 → rc5-hillb2`) | `+0.00119` | `−0.00033` | **8** (worst `86879f6e` `+0.010 / −0.278`) | 0 | All 8 are `table: with` pages; unwrapping 1-col layout tables into `\n\n` paragraphs improves direct F1 and `table_edit` (`+0.056`), while `renorm` breaks ROUGE-5 windows across short 2–4 word cells |
| **Wave 4** (`03f751f`, [docs/48](48-article-recovery.md)) | `+0.00102` | `+0.00110` | **0** | **0** | Same sign on all 15 moving pages |

**Verdict:** Every climb-vs-published disagreement is a benign `renorm` round-trip artifact on genuine structure improvements (math and layout tables), not a content regression. Keep Barrier 3 deferred until 3–6 extraction commits accumulate or 1 week elapses (`~2026-12-22`), with an independent verifier scoring holdout under [docs/36 §6 & §8](36-webmainbench-hillclimb-protocol.md).

---

## 5. Live Comparison, Unblock Canary, `L0` CEF `SIGKILL` Probe, and Fuzz Oracles

### Paired live-URL track (`evaluate.py --live-only --live-budget 4000`, `rc.7`)

| Strategy | Supported (≤4k tok) | Full Evidence | Mean Tok / Resp | Tok / Supported | p95 ms | Notes |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| `pleb_live_focus` | **4/4** | 4/4 | 1,768 | **1,768** | 525.9 | `markdown_mirror`, `cronet`, `raw_source` |
| `pleb_live_mcp_single_focus` | **4/4** | 4/4 | 1,715 | **1,715** | 525.0 | Identical routing to CLI |
| `pleb_live_mcp_batch_focus` | 3/4 | 3/4 | 3,168 | 1,056 | 1,197.4 | `live_rust_mutex` hit 2/4 markers under shared 4k cap (`http1` fallback on 2 URLs) |
| `pleb_live_clean` | 1/4 | 4/4 | 5,878 | 23,510 | 796.3 | Full docs exceed 4k cap except GitHub README |
| `accept_markdown_direct` | 0/4 | 3/4 | 28,010 | ∞ | 913.0 | 73,805 tok on GitHub HTML |
| `jina_reader` | 0/4 | 0/4 | 0 | ∞ | 153.2 | HTTP 401 `auth_required` (`JINA_API_KEY` unset) |
| `firecrawl_api` | 0/0 | 0/0 | 0 | ∞ | — | Skipped (`FIRECRAWL_API_KEY` unset) |

### No-evasion Cronet-only unblock canary (`tests/unblock_canary_tests.rs`, `rc.7`)

Hermetic run (`PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`, `use_daemon: false`): **5/6 `CompleteVerified`** (`developers.cloudflare.com` `markdown_mirror`, `github.com/rust-lang/rust` `raw_source`, `en.wikipedia.org`, `sqlite.org/wal.html`, `doc.rust-lang.org` `cronet`) + **1/6 honest `ChallengeClassified`** (`reddit.com/r/rust/`, `BotChallenge`, `184 ms`), **0** `incomplete_shell`, **0** `missing_evidence`, **0** `blocked_other`, **0** `errors`.

### `L0` macOS native CEF `SIGKILL` owner-death probe (`rc.7`, isolated `/tmp/pleb-l0*`)

Using `~/.pleb/cef/pleb-renderer.app/Contents/MacOS/pleb-renderer` read-only with `PLEB_HOME=/tmp/pleb-l0*`:

- **Test A — Warm idle daemon `SIGKILL`:** `pleb daemon` (`cef_renderers_alive=1`, 6 CEF processes: browser + GPU + 2 utility + 2 renderer helpers) killed with `SIGKILL`. **All 6 CEF processes self-terminated on stdin EOF by `t+0.27s` (`0` orphans).**
- **Test B — Active mid-render CLI (`--no-daemon`) `SIGKILL` while waiting on `--wait-for-selector`:**
  - With `--cef-timeout 20`: all 6 CEF processes remained alive (reparented to PID 1) through `t+10.0s` (cleanup killed them).
  - With `--cef-timeout 5` (1.0s elapsed before `SIGKILL`): all 6 CEF processes **exited cleanly at `t+4.10s`** once the in-flight request timeout expired and the main loop hit stdin EOF.
- **Verdict for [docs/44 §8 `L0`](44-post-rc5-engineering-roadmap.md):** **No indefinite CEF orphan exists on macOS.** Cleanup is sub-second when idle (`0.27s`) and strictly bounded by `--cef-timeout` when mid-render. A heavyweight parent-death watchdog is unnecessary unless sub-second mid-render abort on `SIGKILL` is desired (and Linux should be checked once in a container during post-GA `L0`).

### Semantic fuzzing oracle plan (post-GA, across all 7 [`fuzz/fuzz_targets/`](../fuzz/fuzz_targets/))

All 7 existing fuzz targets (`fuzz_http1_head`, `fuzz_ws_frame`, `fuzz_html_extract`, `fuzz_feed_and_sitemap`, `fuzz_citation_and_cache`, `fuzz_pdf_worker`, `fuzz_markdown_and_data`) are currently crash-only. Per [docs/44 §10](44-post-rc5-engineering-roadmap.md#L330-L338), the highest-value post-GA property oracles map cleanly to:
1. `fuzz_citation_and_cache`: round-trip `CitationHandle` / `SnippetCitation` format → parse equality and UTF-8 boundary resolution against generated docs (plus optional page-cache multi-hop monotonic metadata invariant).
2. `fuzz_markdown_and_data`: controlled zero-match `--find` completeness oracle (introducing any loss reason must never yield `certified_absent == true`; clipped excerpt must not mark source scan incomplete).
3. `fuzz_html_extract`: labeled positive/inverse pairs for `classify_response` and concealed-content suppression (no hidden marker leak into clean/article Markdown).
