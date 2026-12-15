# 35 — Hill-Climb Record and SOTA Comparison

Status: record as of 2026-12-13 (`main` at `d72ad44`, `pleb 1.0.0-rc.3`; measurements in A10 used a release binary built at `dedcac7`, `1.0.0-rc.2`; A13 used a clean build of `a0a1672`, `1.0.0-rc.3`).

This document records every hill `pleb` has climbed since the fork reset, the metric each climb moved, and where the result stands against the current field of agent web-acquisition tools. Part A is drawn from git history, `docs/01`–`docs/34`, and commands re-run on 2026-12-13. Part B is drawn from public sources fetched on 2026-12-13; each claim there carries its source and vendor-run numbers are labelled as such.

---

## Part A — Hills Climbed

### A1. How the climbing works

Every climb in this repository uses the same four mechanisms. They are what make the numbers below comparable across time.

| Mechanism | What it does | Defined in |
| :--- | :--- | :--- |
| Two-tier corpus (`frontier` → `ratchet`) | A defect is first captured as a sanitized fixture that fails (`frontier`). The fix is structural, paired with an inverse false-positive test, and the fixture is then promoted to `ratchet`, which must pass at `1.000` forever. | `docs/02`, `AGENTS.md` |
| Lexicographic Pareto gate | A commit must keep `ratchet == 1.000` and strictly improve one target metric. Byte reduction alone or recall alone never qualifies, which blocks the two obvious ways to game the score. | `docs/02` §2.3 |
| Generator–verifier separation and subtraction passes | Authors never edit `tests/corpus/`; a separate verifier adds a counterexample test to every accepted change. Each wave closes with a whole-repo pass that must delete code without losing any metric. | `docs/02` §3–4 |
| Field measurement (SREP) and sealed holdouts | Real research tasks run through a tracing shim and are scored on a 7-dimension Swarm Ergonomics Index (SEI, 0–100). Each round adds unseen holdout tasks, and 1.0 was qualified on 15 tasks that had no `src/` tuning. | `docs/21`, `docs/33` §4 |

### A2. Timeline

| Dates (2026) | Phase | Commits | Outcome |
| :--- | :--- | ---: | :--- |
| Mar 19 – Aug 8 | Upstream `wick` (Go prototype → Rust rewrite, Pro tier, telemetry, CAPTCHA solving, stealth patches, hosted worker, Apify actor) | 171 | Inherited base: Cronet fetch, CEF render, DuckDuckGo search, crawl/map. |
| Nov 25 | Fork reset (`a4c1dc3`) | 1 | Crate promoted to root, MIT license, telemetry and hosted pieces deleted: 139 files changed, 871 insertions, 16,531 deletions. |
| Nov 25 – 26 | Milestones 1–2 and convergence Waves 0–2 | ~60 | Transport daemon, batch fetch, typed errors, corpus harness, first 13 frontier fixtures promoted. CAPTCHA auto-clicker and stealth patches removed (`19ff698`). |
| Nov 26 – Dec 1 | Milestones 3–17 (`v0.1.0` → `v0.8.1`) | ~230 | Source negotiation, resources, multi-provider search, Web Bot Auth, WebMCP, CDP, UI-gated reveal, storage-state handoff, PDF/data, page cache, crawl/map, prebuilt distribution, OpenAPI, machine contracts, evidence store. |
| Dec 2 – 8 | Milestones 18–20 (`v0.9.0` → `v0.10.0`) | ~55 | Security boundaries, native CEF sandboxing, egress parity, parser hardening, dependency ownership. |
| Dec 11 – 12 | SREP01–07 (Waves A–I) | ~30 | SEI `42.27 → 93.20` on the paired 16-task cohort. |
| Dec 12 – 13 | 1.0 program `S01`–`S16` (`v1.0.0-rc.1`, `rc.2`) | ~30 | Contract freeze, split exit codes, fuzzing, multi-arch qualification, notarization, sealed holdout `15/15`. |

The repository holds 600 commits in total, 429 of them from the fork reset onward.

### A3. Hill 1 — Honest boundary (subtraction before addition)

The first climb removed capability. Upstream shipped CAPTCHA solving, 14 stealth patches, residential tunnelling, usage analytics, and a self-updating per-site rule feed. All of it was deleted in the first two days.

| Metric | Upstream (`bbdb91e`) | Now |
| :--- | :--- | :--- |
| Telemetry endpoints | Per-fetch events, error reporting, stats worker | 0 |
| CAPTCHA / challenge handling | Solver API integration and auto-clicker | Classified on first response, exit `2`, typed `block_reason`, zero retries |
| Bundled site rules | Remote-curated, weekly agent-invented rules | 2 structural entries (`x.com`, `twitter.com` → `render: cef`) |
| License | Mixed free/Pro | MIT |

This is a deliberate ceiling, not a gap to close: on sites with active bot challenges `pleb` reports the block and stops. Part B treats it accordingly.

### A4. Hill 2 — Extraction fidelity (the ratchet)

| Checkpoint | On-disk fixtures | Contracts | `ratchet` | Open `frontier` |
| :--- | ---: | ---: | :---: | ---: |
| Fork reset (`a4c1dc3`) | 0 | 0 | — | — |
| `v0.1.0` (Nov 26) | 45 | — | 1.000 | 0 |
| `v0.5.0` (Nov 29) | 70 | — | 1.000 | 0 |
| `v0.10.0` (Dec 8) | 86 | — | 1.000 | 0 |
| `main` (Dec 13) | 121 | 128 | 1.000 | 0 |

Re-run on 2026-12-13: `[SCORECARD] ratchet=128/128 (1.000) frontier=0/0 signal_density=0.497 baseline_signal_density=0.523`. The baseline cohort floor is `0.522`.

The fixtures name the hills. Grouped by pattern:

- **Chrome removal without content loss**: landmark-safe link-density pruning, `<header>` surgery that keeps the `<h1>`, ARIA menu/tooltip/banner popovers, cookie walls, copy-page buttons, skip links, breadcrumbs, MediaWiki, rustdoc, mdBook and docs.rs chrome, promoted ads and upsell sidebars.
- **Structure fidelity**: code-gutter tables unwrapped to fenced blocks with language hoisting, wrapped code lines, `rowspan`/`colspan` tables, headerless GFM tables, CSS-grid matrices, `srcset` with commas inside CDN URLs, KaTeX/MathJax annotations, labeled SVG diagrams, `<details>`, definition lists, permalink glyphs.
- **Hidden and hostile content**: inline `opacity:0` and `font-size:0` cloaks, invisible Unicode tag characters, `sr-only` overlays, closed dialogs, concealed prompt-injection spans, Cloudflare email obfuscation.
- **Classification before extraction**: HTTP-200 challenges, cookie walls, soft 404s, login redirects, JavaScript shells (including SvelteKit and React streaming SSR), gated by a `prose_bytes >= 600` rule so documentation that quotes challenge text is never misclassified.
- **Non-HTML sources**: native Markdown, RSS/Atom/JSON Feed digests, WebVTT/SRT, YouTube captions, PDF (XY-cut reading order, ligatures, dehyphenation, rotated pages, tables), CSV/JSON/NDJSON, OpenAPI 3.x and Swagger 2.0.
- **Complexity**: single-pass `O(N)` `NodeMetrics` with a test-time visit counter (`visits(N) <= 4N`), replacing repeated subtree walks.

Recorded benchmark over the first 49 contracts (`cargo run --release --example corpus_benchmark`): 43 extractable fixtures reduced `48,578 → 14,480` bytes (`70.2%`) at `53.6 µs` mean, and all 6 challenge/login/shell fixtures classified correctly. These fixtures are small by design (under 15 KB), so the figure measures boilerplate removal on adversarial snippets, not throughput on full pages.

### A5. Hill 3 — Transport and rendering

| Climb | Before | After | Where |
| :--- | :--- | :--- | :--- |
| Error ontology | String-prefix matching on error text across layers | `TransportErrorKind` end to end; `untyped_error_matches == 0` enforced by a scanner test | Wave 1, `7f11107` |
| CEF readiness | `setInterval(300)` poll, `len > 500` heuristic, 1,500 ms floor | In-flight subresource counter, `MutationObserver` quiet window, unhydrated-SPA-root guard (protocol `v5-meta`, later `v6-meta`) | `6b24eb3`, `664335c` |
| Warm rendering | One CEF process per call | Idle-timeout Unix-socket daemon, proxy-partitioned slots, 64-connection cap, mutual `peer_cred` checks | `d3aa218`, `58e18bb`, `S06`/`S12` |
| Challenge handling | Duplicate CEF retry on detected challenges | Immediate exit `2`; 0 wasted CEF spawns across 35 SREP07 tasks | `97f4661`, `docs/28` |
| Fingerprint coherence | Cronet, CEF and Client Hints on different Chromium versions | All aligned to Chromium 154, parity enforced by test | `48f30d6`, `74e7860` |
| Fallback | `reqwest` | Owned async HTTP/1.1 + `rustls` + RFC 6265bis cookie jar + streaming decoder, with a conformance suite | `1808856`, `S09` |
| Egress safety | Redirects unchecked | DNS-pinned public-IP egress on redirects, subresources, sitemaps, proxies and CEF; `--public-only` MCP mode | `d91e5a2`, `bb4e9c1`, `S05` |
| Renderer isolation | Unsandboxed subprocess | macOS Seatbelt and Linux namespaces + seccomp, verified from browser-side `/proc`, fail-closed handshake | `docs/19` |
| Batch | One URL per process | Multi-URL and stdin batch, per-host concurrency, 1-record-per-input JSONL | `1da51d9`, `S04` |

Stress evidence: a 10-minute soak ran 30,620 CLI fetches and 7,655 MCP sessions on one daemon PID with 0 errors and RSS `19,168 → 20,400 KiB` (`docs/33` §1).

### A6. Hill 4 — Capability breadth

Each row is one specification in `docs/` landed behind a wave header commit and closed by a subtraction pass.

| Spec | Capability | Released |
| :--- | :--- | :--- |
| `01` | Transport daemon, batch fetch | pre-`v0.1.0` |
| `03` | Structured source negotiation: `Accept: text/markdown`, RFC 8288 `Link` mirrors, forge raw-source rewrite, feeds | `v0.1.0` |
| `04` | Resource salience index and content-addressed staging | `v0.1.0` |
| `05`, `34` | Search: 1 provider → 7 (`brave`, `tavily`, `serper`, `exa`, `firecrawl`, `searxng`, `duckduckgo`) with intent routing, RRF federation, credit-aware budgets; 3-tier credential vault | `v0.1.0`, Dec 13 |
| `06` | RFC 9421 Web Bot Auth signing, declarative WebMCP extraction, CDP renderer, AXTree format | `v0.1.0` |
| `07`, `08` | UI-gated disclosure rescue, `--reveal`, `--scroll`, passive CDP attach, XHR dataset capture | `v0.3.0` |
| `09` | Domain-pinned `storageState.json` handoff in an isolated authenticated runtime | `v0.3.0` |
| `10` | Supervised PDF worker, structured data extractors, anonymous HTTP page cache, MCP batching, offline `pleb extract` | `v0.4.0` |
| `11` | Bounded crawl and map with budgets, alias dedup, stop reasons | `v0.5.0` |
| `12` | Prebuilt Cronet archives, Homebrew, glibc ceiling | `v0.5.1` |
| `13` | OpenAPI operation reader | `v0.6.0` |
| `14`, `16` | Draft 2020-12 `pleb schema`, multi-section projection, typed option contract shared by CLI, MCP and docs | `v0.7.0`, `v0.8.0` |
| `15`, `17` | Local evidence snapshots, `cite:` URIs, exact-passage citations, typed refusals, offline diff and verify | `v0.8.0`, `v0.9.0` |
| `18`–`20` | Security boundaries, citation integrity, CEF sandboxing, egress and parser hardening | `v0.9.0`–`v0.9.2` |

MCP surface: 7 tools in a `tools/list` of 8,130 bytes against a frozen 9,216-byte cap.

### A7. Hill 5 — Dependency ownership

| Checkpoint | `Cargo.lock` packages |
| :--- | ---: |
| Fork reset | 241 |
| `v0.5.0` | 370 |
| `v0.9.2` (peak) | 376 |
| `v0.10.0` | 222 |
| `main` (Dec 13) | 138 |

Between Dec 8 and Dec 12 the following were replaced with owned implementations: `reqwest`, `scraper`/`ego-tree`, `htmd`, `pdf_oxide`, `tokio-tungstenite`, `robotstxt`, `psl`, `csv`, `tracing`/`tracing-subscriber`, `brotli`, `serde_path_to_error`, `urlencoding`. That is a 63% reduction from the peak. Release archives are 7.6–9.0 MiB. Supply-chain gates: `cargo-deny` with 0 advisories, SPDX 2.3 SBOM, SHA-256-pinned native dependencies.

### A8. Hill 6 — Agent ergonomics (SEI)

Paired 16-task cohort, same tasks re-run after each wave:

| Run | After wave | SEI / 100 | Unseen holdout that round | Notable |
| :--- | :--- | ---: | ---: | :--- |
| `s1` | baseline | 42.27 | — | `D3` context economy 2.50/15, `D5` recovery 1.58/15 |
| `s2` | A–C | 66.24 | 55.93 | `> 40 KiB` blowups `4 → 0`, CEF renders −57% |
| `s3` | D | 65.07 | — | Former holdout `55.93 → 73.23` |
| `s4` | E | 73.59 | — | CLI calls −30.4% vs `s1` |
| `s5` | F | 80.69 | 76.36 | 0/252 syntax errors |
| `s6` | G | 92.62 | — | CLI calls −47.8% vs `s1`, CEF calls `8 → 1` |
| `s7` | H | 93.20 | 76.92 | CLI-vs-MCP gap 0.16 pts, 0 wasted CEF spawns |

Wave I (`5f11661`, `1663488`) landed after `s7`; no `s8` score is recorded in the repository. The paired cohort has been re-run seven times and is partly fitted; the unseen holdout scores (56 → 76 → 77) are the better estimate of general performance.

### A9. Hill 7 — 1.0 qualification

From `docs/33`:

- Standing gates: `ratchet == 1.000`, `untyped_error_matches == 0`, `tools/list` 8,130 B.
- Fuzzing: 334,187 executions across 6 parser boundaries, 0 crashes.
- Real-kernel Linux qualification on `x86_64` and `aarch64` (AlmaLinux 9): 104/104 each, including seccomp-BPF PDF isolation.
- Sealed 15-task live holdout with no `src/` tuning: 15/15.
- macOS binary signed and notarized; three Tier-1 archives pass release smoke.
- Still open for GA: the passive 3-day dogfooding soak (ends 2026-12-15).

### A10. Measured on 2026-12-13

`bench/task_eval` had not run since Milestone 16 moved `--no-daemon` to the subcommand and renamed `--extract` to `--scope`; every `pleb` row scored 0 on an argument error. The four invocations were updated on 2026-12-13 (the edit landed inside `d72ad44`) and the offline suite re-run (`uv run bench/task_eval/evaluate.py --pleb-bin ./target/release/pleb --budgets 1200,2000,4000`, tokenizer `o200k_base`).

13 tasks: 9 answerable (3 are frozen 42–502 KB production pages) and 4 where the honest answer is "unavailable" (JS shell, login redirect, Turnstile challenge, soft 404). `S(B)` counts tasks completed with supporting evidence inside the token budget.

| Budget | Strategy | `S(B)` | Unavailable honest | False-usable | Injection leaks | Tokens / supported |
| ---: | :--- | ---: | ---: | ---: | ---: | ---: |
| 1,200 | `pleb fetch --focus` | 11/13 | 4/4 | 0 | 0 | 638 |
| 1,200 | BM25 chunk filter (Crawl4AI pattern) | 5/13 | 1/4 | 3 | 1 | 1,119 |
| 1,200 | Trafilatura | 2/13 | 0/4 | 4 | 0 | 44,908 |
| 1,200 | html2text | 0/13 | 0/4 | 4 | 6 | — |
| 4,000 | `pleb fetch --focus` | 13/13 | 4/4 | 0 | 0 | 1,229 |
| 4,000 | `pleb fetch` (clean, no focus) | 9/13 | 4/4 | 0 | 0 | 11,118 |
| 4,000 | BM25 chunk filter (Crawl4AI pattern) | 6/13 | 1/4 | 3 | 1 | 2,381 |
| 4,000 | Trafilatura | 4/13 | 0/4 | 4 | 0 | 22,454 |
| 4,000 | html2text | 0/13 | 0/4 | 4 | 6 | — |

Limits of this result:

- The task set was written in this repository and `--focus` was developed against it. It shows the size of the effect, not an independent ranking.
- The external rows are static extractors given frozen HTML. They have no way to signal a challenge or shell, so their false-usable counts reflect a missing feature rather than a bug. The BM25 row re-implements Crawl4AI's filter pattern; it is not Crawl4AI itself.
- `pleb_mcp_focus` scored 9/9 answerable at 4,000 tokens with 0 false-usable, but only 1/4 on the unavailable cases: three returned short error payloads that the harness did not recognise as honest. Whether that is harness drift or an MCP error-shape gap was not investigated here. **Resolved 2026-12-14: harness drift.** MCP errors carry no exit code by design and are typed by `kind` in `structuredContent`; the harness parsed only the prose and expected exit codes. With the harness reading `kind` on both surfaces, `pleb_mcp_focus` scores 4/4 unavailable and 13/13 at 4,000 tokens (11/13 at 1,200), identical to `pleb_focus_cli`, with the binary installed before the fix as well as after. The same check found one product defect: an MCP 404 told the agent to check its tool arguments and permissions; it now gives the CLI's hint to check the URL or map the site.
- Multi-URL batch track: focused batch completed 1 of 2 workflows inside the 4,000-token budget; unfocused batch completed 0 of 2.
- The live track against Jina Reader and Firecrawl was not run.

### A11. Scrapinghub article-extraction benchmark (2026-12-13)

First score on a benchmark not authored in this repository: 181 news and blog pages, body-text F1 over 4-token shingles, scored with the benchmark's own `evaluate.py` (repo at `4a3bc97`). Each page was piped to `pleb extract --url <page url>` with a release binary reporting `1.0.0-rc.3`; no flags or code were tuned, and all 181 extractions exited 0.

| Extractor | F1 | Precision | Recall |
| :--- | ---: | ---: | ---: |
| rs_trafilatura | 0.970 ± 0.004 | 0.951 | 0.990 |
| go_trafilatura | 0.960 ± 0.007 | 0.940 | 0.980 |
| trafilatura 2.0.0 | 0.958 ± 0.005 | 0.938 | 0.978 |
| Readability.js 0.6.0 | 0.947 ± 0.005 | 0.914 | 0.982 |
| goose3 | 0.896 ± 0.015 | 0.940 | 0.856 |
| dom_smoothie | 0.865 ± 0.008 | 0.785 | 0.963 |
| **`pleb --scope article --format text`** | **0.862 ± 0.012** | **0.771** | **0.977** |
| `pleb --scope clean --format text` | 0.818 ± 0.010 | 0.699 | 0.987 |
| `pleb --scope article --format markdown` | 0.699 ± 0.014 | 0.552 | 0.952 |
| html2text | 0.662 ± 0.015 | 0.499 | 0.983 |

Reading the result:

- Recall is competitive (0.977; only 3 pages below 0.8). `pleb` rarely drops article text.
- Precision is the gap. Median per-page precision is 0.835; 72 of 181 pages fall below 0.8 and 20 below 0.5. Against 136,505 ground-truth tokens, `pleb` emitted roughly 8,500 extra tokens before the article, 16,500 after it and 7,900 inside it. The trailing share is the largest: related-article lists, footers and copyright lines on news sites survive `--scope article`.
- Three pages scored zero on both measures because the output was a different article or footer text than the labelled body.
- The Markdown row is not a fair extraction score: link targets and image syntax count as false positives under this tokenizer. It is listed to show that the default output format cannot be scored on this benchmark as-is.
- The benchmark grades news article bodies only. It says nothing about documentation, code, tables or challenge classification, which is where the ratchet corpus concentrates.

### A12. First climb on the article-precision gap (2026-12-13)

Cause: `--scope article` chose a root (`<article>`, `<main>`, or the highest-scoring `div`) and emitted all of it. With no landmark, the highest-scoring `div` is always the outermost wrapper, so the result was close to `--scope clean`.

Fix (`narrow_article_root` in `src/extract/dom.rs`): from the chosen root, descend while a single container child holds at least 80% of its parent's non-link prose and at least 600 bytes. Minor siblings (byline, share bar, sign-up line, teasers, reply form) fall away; where prose is split across siblings the descent stops, so nothing is dropped. Fixture `frontier_article_body_container.html` failed before and passes after; `frontier_article_split_sections_kept.html` is the inverse guard. Corpus: `ratchet=130/130 (1.000)`.

| | F1 | Precision | Recall | Exact-match accuracy |
| :--- | ---: | ---: | ---: | ---: |
| Before | 0.862 ± 0.012 | 0.771 | 0.977 | 0.011 |
| After | 0.911 ± 0.011 | 0.853 | 0.976 | 0.238 |

The share threshold was tried at 60, 70, 75 and 80. F1 ranged 0.907–0.916, inside the benchmark's own error bars; 80 was kept because it was the only setting that left recall unchanged. The benchmark pages informed the diagnosis, so this score is no longer a blind measurement. The fixtures are synthetic and contain no benchmark text.

What remains, from the 23 pages where precision still trails Readability.js by more than 0.15:

- Three pages score zero because the wrong `<article>` or a footer block is selected.
- Pages with no landmark where the body shares a parent with long teaser or comment text, so no child reaches 80%.
- Image captions and inline "related" lines inside the body. Captions are useful to an agent and are not a defect; the benchmark counts them as errors.

### A13. WebMainBench (2026-12-13)

Second external benchmark, and the first that grades mixed pages: 7,809 human-annotated pages across 5,434 domains (ROUGE-5 F1 over jieba tokens against the annotated main content), plus a 545-page subset with calibrated Markdown ground truth scored separately for text, code, formulas and tables. Dataset revision `5da0972e`; scorers from `MinerU-HTML` at `4bdce7c` and `WebMainBench` at `996a4fe`; harness in `bench/webmainbench/`. The binary was built from a clean worktree at `a0a1672` (`1.0.0-rc.3`, no `cronet` feature, which offline `pleb extract` does not use), which is before the A12 article-root change. No flags or code were tuned.

**Harness calibration.** The three published heuristic baselines were re-run through the same harness and reproduced the leaderboard: Trafilatura 0.6403 (published 0.6402), Readability 0.6543 (0.6543), magic-html 0.7138 (0.7138).

**Mode.** The leaderboard's heuristic rows are `Html+MD`: the extractor returns a pruned HTML subtree and the benchmark converts it with `html2text`. `pleb extract --format html` returns the input document unchanged, so `pleb` has no such mode and is scored on its direct output with `--no-links --no-images`, the same way the benchmark scores `trafilatura-md`.

#### Full set, ROUGE-5 F1

| Extractor | All | Simple | Mid | Hard | Precision | Recall | Source |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| DeepSeek-V3.2 in the Dripper pipeline | 0.9098 | 0.9415 | 0.9104 | 0.8771 | — | — | published |
| Dripper (0.6B model) | 0.8779 | 0.9205 | 0.8804 | 0.8313 | — | — | published |
| htmlsift mini | 0.8463 | 0.8904 | 0.8467 | 0.8010 | — | — | published |
| magic-html | 0.7138 | 0.7857 | 0.7121 | 0.6435 | 0.794 | 0.719 | re-run |
| Readability | 0.6543 | 0.7415 | 0.6550 | 0.5652 | 0.762 | 0.645 | re-run |
| **`pleb --scope article`, Markdown** | **0.6530** | **0.7504** | **0.6549** | **0.5519** | **0.611** | **0.780** | measured |
| `pleb --scope article`, text | 0.6439 | 0.7385 | 0.6478 | 0.5433 | 0.636 | 0.715 | measured |
| Trafilatura (`Html+MD`) | 0.6403 | 0.7310 | 0.6417 | 0.5467 | 0.733 | 0.622 | re-run |
| `pleb --scope clean`, Markdown | 0.6381 | 0.7454 | 0.6359 | 0.5326 | 0.570 | 0.810 | measured |
| Resiliparse 2.1.0 | 0.6300 | 0.6998 | 0.6437 | 0.5412 | 0.629 | 0.687 | re-run |
| Trafilatura (direct Markdown) | 0.6280 | 0.7148 | 0.6306 | 0.5368 | 0.705 | 0.616 | re-run |

`pleb` lands level with Readability, 0.013 above Trafilatura and 0.061 below magic-html. Every model-based row is at least 0.19 ahead.

Diagnostic row, not comparable to the table above: re-rendering `pleb`'s Markdown to HTML and passing it through the benchmark's `html2text` gives **0.7038** (`--scope article`) and 0.6896 (`--scope clean`). The 0.051 difference is Markdown dialect (fenced versus indented code, table and list syntax breaking 5-grams), not content. The remaining 0.010 to magic-html and 0.17+ to the model rows is content selection.

By page type (`--scope article`, Markdown; pages can carry more than one tag):

| Slice | Pages | `pleb` | `pleb` renormalised | Trafilatura | Readability | magic-html |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| No code, table or formula | 3,691 | 0.724 | 0.751 | 0.722 | 0.698 | 0.737 |
| Has table (data or layout) | 3,686 | 0.571 | 0.641 | 0.554 | 0.595 | 0.672 |
| Has code | 528 | 0.671 | 0.793 | 0.605 | 0.780 | 0.856 |
| Has formula | 253 | 0.750 | 0.820 | 0.736 | 0.783 | 0.850 |
| Conversational (forums, comment threads) | 712 | 0.597 | 0.625 | 0.577 | 0.465 | 0.469 |

Where the points go, by page (`--scope article`, Markdown):

| Class | Pages | Share |
| :--- | ---: | ---: |
| F1 ≥ 0.8 | 2,954 | 37.8% |
| Over-inclusion (recall ≥ 0.8, precision < 0.8) | 1,979 | 25.3% |
| Mixed (neither ≥ 0.8; dialect breakage plus partial selection) | 2,423 | 31.0% |
| Miss (both < 0.2) | 252 | 3.2% |
| Under-inclusion (precision ≥ 0.8, recall < 0.8) | 201 | 2.6% |

Reading the result:

- The shape matches A11. Recall is the best of any heuristic row (0.780 against 0.62–0.72); precision is the worst (0.611 against 0.73–0.79). Median output is 1.16× the annotated length and the 90th percentile is 2.65×; Trafilatura's median is 0.92×.
- Tables are the largest weak slice: 47% of pages, 0.571 against 0.726 on pages without one.
- Forum and comment pages are a strength. `pleb` leads every heuristic extractor there, and magic-html and Readability collapse to 0.47.
- Under renormalisation the "mixed" class shrinks from 2,423 to 1,513 pages, so about 900 pages lose points only to Markdown dialect.
- magic-html is bimodal (median page 0.899, mean 0.714); `pleb` is evenly mediocre (median 0.719, mean 0.653). Most `pleb` pages have something to trim rather than something broken.
- 2 pages exited 6 because their recorded URL carries userinfo (`http://user@host/…`), which `--url` rejects. 7 pages produced empty output. Both are counted as zero.

#### 545-page subset, fine-grained metrics

Scored without the optional LLM formula splitter. On that setting `text_edit`, `code_edit`, `table_edit` and `table_TEDS` reproduce the published magic-html row exactly; `formula_edit` does not (0.29 here, 0.64 published), so `formula_edit` and `overall` are comparable only within the "this run" rows.

| Extractor | overall | text\_edit | code\_edit | formula\_edit | table\_edit | table\_TEDS | Source |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| mineru-html 4.1.1 | 0.8256 | 0.8621 | 0.9093 | 0.9399 | 0.6780 | 0.7388 | published, LLM-split |
| htmlsift mini | 0.6322 | 0.7666 | 0.8168 | 0.6861 | 0.3293 | 0.5619 | published, LLM-split |
| **`pleb --scope article`, Markdown** | **0.5227** | **0.7518** | **0.8199** | **0.1860** | **0.3380** | **0.5180** | this run |
| `pleb --scope clean`, Markdown | 0.5188 | 0.7295 | 0.8113 | 0.1785 | 0.3361 | 0.5387 | this run |
| magic-html 0.1.5 | 0.4305 | 0.7800 | 0.4150 | 0.2930 | 0.2638 | 0.4006 | this run |
| Trafilatura 2.0.0 (Markdown) | 0.3481 | 0.7868 | 0.1801 | 0.2910 | 0.1694 | 0.3129 | this run |
| Resiliparse 2.1.0 | 0.2234 | 0.7682 | 0.0427 | 0.3058 | 0.0000 | 0.0000 | this run |
| `pleb --scope article`, text | 0.2146 | 0.7612 | 0.0000 | 0.3118 | 0.0000 | 0.0000 | this run |

- **Code**: 0.820, twice magic-html and 4.5× Trafilatura, level with htmlsift mini (0.817) and 0.09 below the model leader. This is the prediction from B4 item 2 confirmed.
- **Tables**: content 0.338 and structure 0.518, ahead of every heuristic extractor and level with htmlsift mini on content; the model leader is at 0.678 / 0.739.
- **Text**: 0.752, the lowest heuristic row (0.77–0.79). Same cause as the full set: extra material around the body.
- **Formulas**: 0.186, below every heuristic row in the same run. `pleb` Markdown-escapes TeX inside `$…$` and `$$…$$` (`\approx` is emitted as `\\approx`, `_` as `\_`), so formula bodies no longer match. Of the 98 subset pages whose ground truth contains TeX commands, 66 (14 of 31 domains) come out with doubled backslashes inside math delimiters. Plain-text output, which does not escape, scores 0.312. For a math-aware reader this is a fidelity defect, not a scoring artifact.

Limits of this result:

- One run, one binary. The extractor is deterministic, so there is no run-to-run variance, but nothing here has been repeated on another machine.
- The comparison to model-based rows uses their published numbers; none was re-run.
- Dialect renormalisation uses Python-Markdown and can introduce its own losses; treat 0.704 as an estimate of the content-selection score, not a leaderboard entry.
- The dataset is 85% English and skews to `.com`. It contains no JavaScript shells, challenges or logins, so it says nothing about classification.

#### Wave record

`docs/36` fixes a split of this dataset (20/80 dev/holdout when these rows were recorded; see the re-split note below) and the rules for climbing it. One row is appended per wave barrier. "Climb" is the dialect-neutral row (`pleb-article-md-renorm`), "published" is the direct row (`pleb-article-md`).

| Barrier | Commit | Climb dev / holdout / all | Published dev / holdout / all | code\_edit | table\_edit | table\_TEDS | text\_edit | formula\_edit | Scrapinghub F1 |
| :--- | :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Baseline, 2026-12-13 | `a0a1672` | 0.7010 / 0.7045 / 0.7038 | 0.6512 / 0.6534 / 0.6530 | 0.8199 | 0.3380 | 0.5180 | 0.7518 | 0.1860 | 0.862 |
| After the A12 article-root change, 2026-12-13 | `1a3d497` | 0.7192 / 0.7240 / 0.7231 | 0.6688 / 0.6722 / 0.6715 | 0.8126 | 0.3676 | 0.5508 | 0.7749 | 0.1927 | 0.911 (A12) |

**Re-split, 2026-12-13.** Before any wave ran, `docs/36` §3 took one fifth of the dataset out of the holdout as a sealed vault, scored only for milestone claims. In the two rows above "holdout" is the original 6,312 pages and "all" is the full set, so both include the vault pages. From here on the columns are dev / holdout / open, where holdout is 4,723 pages and open is dev plus holdout (6,220). The same two runs re-aggregated on the new splits are the reference for the first barrier:

| Commit | Climb dev / holdout / open | Published dev / holdout / open | Recall (climb) dev / holdout / open | Tail guard dev / holdout / open |
| :--- | :--- | :--- | :--- | :--- |
| `a0a1672` | 0.7010 / 0.7043 / 0.7035 | 0.6512 / 0.6532 / 0.6527 | 0.8405 / 0.8377 / 0.8384 | 134 / 431 / 565 |
| `1a3d497` | 0.7192 / 0.7231 / 0.7222 | 0.6688 / 0.6714 / 0.6708 | 0.8235 / 0.8221 / 0.8224 | 152 / 483 / 635 |

The tail guard is the count of pages with recall below 0.50 on the climb row (`docs/36` §2).

Calibration baselines on the new splits, identical in both runs (`docs/36` §3 rule 4 compares against these):

| Baseline | Dev | Holdout | Open |
| :--- | ---: | ---: | ---: |
| `trafilatura-html-md` | 0.6571 | 0.6354 | 0.6406 |
| `readability-html-md` | 0.6489 | 0.6568 | 0.6549 |
| `magichtml-html-md` | 0.7047 | 0.7208 | 0.7169 |

Structure metrics on the open part of the 545 subset (434 pages), from a fine-track run of the `1a3d497` binary with `--split open`. These replace the full-subset values as the reference for the `docs/36` §6 guard test:

| Commit | code\_edit | table\_edit | table\_TEDS | text\_edit | formula\_edit | overall |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `1a3d497`, open subset | 0.8014 | 0.3821 | 0.5669 | 0.7753 | 0.1749 | 0.5401 |

`a0a1672` was not re-run on the open subset; its full-subset values are in the first table.

Look counts: holdout 2 (both rows above, on the original holdout), vault 0. The two full-set scorings included the vault pages inside "holdout" and "all"; no vault-only number has been computed. Subtracting the re-split holdout from the original would give the vault's mean at these two commits. Both predate any climb under `docs/36`, so that is a baseline, not an adaptive look.

#### Barrier 1 (2026-12-14)

Wave: A14 link-led blocks (`eb96eee`), A15 raw TeX (`fe19543`), A16 article-root repair (`4b624a7`, landed under the waiver in `docs/36` §5). Verifier: a session that authored no `src/` change in the wave. Binary built from a clean worktree of `4b624a7`; `rouge` and `fine` run on `--split open`; reference is the `1a3d497` row above. The three calibration baselines reproduce their recorded values on dev, holdout and open to four decimals.

| Commit | Climb dev / holdout / open | Published dev / holdout / open | Recall (climb) dev / holdout / open | Tail guard dev / holdout / open | Default scope dev / holdout / open |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `4b624a7` | 0.7242 / 0.7283 / 0.7273 | 0.6752 / 0.6770 / 0.6766 | 0.8300 / 0.8287 / 0.8290 | 137 / 442 / 579 | 0.6364 / 0.6391 / 0.6385 |

| Commit | code\_edit | table\_edit | table\_TEDS | text\_edit | formula\_edit | overall | Scrapinghub F1 | Discounts used / overturned | Holdout looks | Vault looks |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- | ---: | ---: |
| `4b624a7`, open subset | 0.7918 | 0.3853 | 0.5725 | 0.7870 | 0.2277 | 0.5529 | 0.912 | 1 / 0 | 3 | 0 |

Wave gain on the climb metric against `1a3d497`:

| Split | Pages | ΔF1 | 95% interval | ΔPrecision | ΔRecall | Pages gaining > 0.10 | Pages losing > 0.10 | Pages losing > 0.30 recall |
| :--- | ---: | ---: | :--- | ---: | ---: | ---: | ---: | ---: |
| Dev | 1,497 | +0.0050 | [+0.0018, +0.0087] | +0.0013 | +0.0065 | 30 | 13 | 0 |
| Holdout | 4,723 | +0.0052 | [+0.0032, +0.0073] | +0.0017 | +0.0066 | 98 | 54 | 4 |
| Open | 6,220 | +0.0051 | [+0.0034, +0.0069] | +0.0016 | +0.0066 | 128 | 67 | 4 |

- **Overfit test: passes.** The holdout gain (+0.0052) is as large as the dev gain (+0.0050) and its interval is above zero. The A16 thresholds were chosen over three looks at dev; they hold on pages nobody opened, and the holdout tail falls by 41 pages.
- **Guard test: passes.** Scrapinghub 0.911 → 0.912 (the `1a3d497` binary re-scored in the same run gives 0.911). Holdout tail guard 483 → 442. No structure guard falls by more than 0.01, but `code_edit` falls 0.0096 (0.8014 → 0.7918), which is at the limit.
- **`code_edit` is unattributed.** On the 103-page dev subset `code_edit` is 0.6324 at `1a3d497`, `e572b1c` and `4b624a7`, and no dev page's value moved, so the whole fall is on holdout subset pages that may not be opened. Attributing it by commit would cost holdout looks and was not done. If it falls again at barrier 2 the guard fails. The dev subset cannot see this metric move, which is `docs/36` §10 item 1 in practice.
- **`code_edit`, follow-up.** The A15 author traced the TeX path: text inside `pre` and inline `code` is written before the TeX-aware escaping runs, and the scorer reads only fenced and indented blocks, which A15 neither creates nor removes. That leaves content selection (`eb96eee` or `4b624a7`) dropping or keeping a code block on a holdout subset page.
- **Discount test: passes.** `b52c6b4c` was re-opened: what `eb96eee` removes is a video player's control strip. The discount stands.
- **A14 losers recorded as not opened**, re-opened against the landed rule. `8fb9c17a` loses one heading that is not annotated. `3670b9fd` loses its "Author(s)" line, `75e98f94` a masked contact block and `99e43e2c` one line naming the linked items; each is a few annotated lines, not body prose. **`9f41cc03` loses 159 lines of match results, 152 of them annotated**: each result row is a `div` with two links and more than half its text in links, so the link-led rule removes the panels. Its F1 loss is 0.07, below the 0.10 that forces a page open, so no condition fired. Captured as `frontier_article_linked_result_rows_kept.html`, which passes at `1a3d497` and fails from `eb96eee` on. Corpus: `ratchet=140/140`, `frontier=0/2`.
- **Gate amendments re-read.** A14's condition 5 discount is kept, now provisional and verifier-checked (`docs/36` §5.1 rule 3). A15's rule that structure commits count condition 6 on the published row is kept: both climb-row losers (`d8bfa68a`, `f92851ce`) were re-opened and differ only in backslash escaping inside math, with no text removed.
- **Line ceiling.** Non-blank, non-comment `src/` lines added minus removed: A14 60, A15 59, A16 8. Each is within its ceiling.
- **Collateral on holdout.** 54 holdout pages lose more than 0.10 F1 against 98 gaining, and 4 lose more than 0.30 recall. That ratio is the one waived for A16 on dev; it is not a barrier condition, and the pages cannot be opened.
- **Subtraction pass:** `e91df64`, authored by the `src/extract/dom.rs` owner and audited by the verifier, as `docs/02` has it. `src/extract/dom.rs` only, 6 lines added and 20 removed. Two items are equivalences (a `text_len < 150` check implied by `score >= 150`, and a root-selection call written twice). The third removes the 65% cumulative floor from `narrow_article_root`, a constant no fixture and no dev page depended on; that is a behaviour change by deletion. The verifier rebuilt the commit from a clean worktree: dev climb metric 0.7242 → 0.7243 [−0.0001, +0.0002], published +0.0001, default scope unchanged, tail guard 137 → 137, no page moving 0.10, calibration baselines exact, Scrapinghub 0.912, `ratchet=140/140`, `frontier=0/2`. Holdout was not scored for it; barrier 2 covers it. The dev reference for the next wave is this commit's dev run (climb 0.7243, published 0.6753, tail 137).

#### Barrier 2 (2026-12-15)

Wave: A17/A18 formula-escaping & image-alt TeX (`8de243a` `v1.0.0-rc.4` baseline), A20 landmark-free root guard (`8acf997`), A21 1-active-column / 1-row-`<pre>` layout table unwrap (`8d70e68`), A22 link-dominated sidebar/aside cap lift (`9f1476c`), A23 non-ASCII link-char length gate (`764845f`), plus BM25 stopword/inflection ranking (`54cf1f1`) and extract subtraction pass (`36bfb5d`, −55 prod LOC, ΔF1 +0.0000 on dev). Binary built from a clean detached worktree of `36bfb5d`; `rouge` and `fine` run on `--split open`; reference is Barrier 1 (`4b624a7`). All three calibration baselines reproduce their recorded values on dev, holdout and open to four decimals (`trafilatura 0.6571/0.6354/0.6406`, `readability 0.6489/0.6568/0.6549`, `magichtml 0.7047/0.7208/0.7169`). Zero holdout or vault pages were opened.

| Commit | Climb dev / holdout / open | Published dev / holdout / open | Recall (climb) dev / holdout / open | Tail guard dev / holdout / open | Default scope dev / holdout / open |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `36bfb5d` | 0.7315 / 0.7326 / 0.7323 | 0.6848 / 0.6840 / 0.6842 | 0.8372 / 0.8368 / 0.8369 | 120 / 383 / 503 | 0.6431 / 0.6458 / 0.6451 |

| Commit | code\_edit | table\_edit | table\_TEDS | text\_edit | formula\_edit | overall | Scrapinghub F1 | Discounts used / overturned | Holdout looks | Vault looks |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- | ---: | ---: |
| `36bfb5d`, open subset | 0.7978 | 0.4005 | 0.6000 | 0.7963 | 0.2701 | 0.5729 | 0.912 | 0 / 0 | 4 | 0 |

Wave gain on the climb metric against Barrier 1 (`4b624a7`):

| Split | Pages | ΔF1 | 95% interval | ΔPrecision | ΔRecall | Pages gaining > 0.10 | Pages losing > 0.10 | Pages losing > 0.10 recall |
| :--- | ---: | ---: | :--- | ---: | ---: | ---: | ---: | ---: |
| Dev | 1,497 | +0.0073 | [+0.0036, +0.0111] | +0.0046 | +0.0072 | 24 | 8 | 8 |
| Holdout | 4,723 | +0.0043 | [+0.0023, +0.0064] | −0.0001 | +0.0082 | 90 | 39 | 24 |
| Open | 6,220 | +0.0050 | [+0.0032, +0.0068] | +0.0010 | +0.0079 | 114 | 47 | 32 |

Published (`pleb-article-md`) and default (`pleb-clean-md`) holdout gains against `4b624a7`: published **+0.0070** `[+0.0050, +0.0090]` (`0.6770 → 0.6840`, 102 gainers / 32 losers, tail 626 → 563); default **+0.0067** `[+0.0058, +0.0076]` (`0.6391 → 0.6458`, 82 gainers / 6 losers, tail 432 → 425).

- **Overfit test: passes.** Holdout climb gain (+0.0043) exceeds 50% of dev gain (`0.5 × 0.0073 = +0.00365`, 58.9% transfer) and the 95% holdout CI lower bound is strictly positive (`+0.0023 > 0`). Zero waivers and zero discounts across A20–A23.
- **Guard test: passes.** Holdout tail guard drops sharply **442 → 383** (−59 pages; open tail **579 → 503**, −76 pages). Every one of the six open-subset structure metrics rises over Barrier 1 (`code_edit` 0.7918 → 0.7978, `table_edit` 0.3853 → 0.4005, `table_TEDS` 0.5725 → 0.6000, `text_edit` 0.7870 → 0.7963, `formula_edit` 0.2277 → 0.2701, `overall` 0.5529 → 0.5729). Scrapinghub F1 holds at **0.912** (`0.9115`, `P=0.8514, R=0.9807`, unchanged vs `rc.4` and Barrier 1).
- **Subtraction pass:** `36bfb5d` (−55 prod LOC across `src/extract/{data,dom,feed,focus,html_markdown,resources,ui_gates,url}.rs`), gated on dev at ΔF1 `+0.0000` `[+0.0000, +0.0000]` across all 1,497 pages and all 3 rows, with `ratchet=163/163` and SREP `question` mode lifted `7/9 → 8/9` (`original` 9/9, `outline_then_sections` 9/9, `absent`/`present` 24/24).

#### Re-score after the A12 change

The A12 article-root change landed while this section was being written, tuned on Scrapinghub and before `docs/36` existed. It was re-scored here from a clean build of `1a3d497` as the first use of the `compare` gate. The holdout pages had not been seen by anyone, so this is a blind test of that change.

| Split | Pages | ΔF1 (climb) | 95% interval | ΔPrecision | ΔRecall | Pages gaining > 0.10 | Pages losing > 0.10 |
| :--- | ---: | ---: | :--- | ---: | ---: | ---: | ---: |
| Dev | 1,497 | +0.0182 | [+0.0147, +0.0216] | +0.0403 | −0.0170 | 111 | 18 |
| Holdout | 6,312 | +0.0195 | [+0.0178, +0.0211] | +0.0401 | −0.0150 | 470 | 46 |
| Holdout after the re-split | 4,723 | +0.0188 | [+0.0169, +0.0207] | +0.0394 | −0.0156 | 343 | 39 |
| Open after the re-split | 6,220 | +0.0187 | [+0.0170, +0.0204] | +0.0396 | −0.0159 | 454 | 57 |
| All | 7,809 | +0.0192 | [+0.0178, +0.0207] | +0.0401 | −0.0154 | 581 | 64 |

- **It generalises.** The holdout gain is as large as the dev gain, the published score rises 0.653 → 0.672 (now above Readability, 0.042 below magic-html), and `--scope clean` and the three calibration baselines are unchanged to four decimals.
- **It costs recall, which Scrapinghub did not show.** Scrapinghub recall moved 0.977 → 0.976; here recall falls 0.015. On dev, 60 of 1,497 pages lose more than 0.10 recall and 14 lose more than 0.50, and those 60 pages account for 0.012 of the 0.017 drop. The worst case went from a perfect score to recall 0.28 (output 45,879 → 13,325 characters against 45,815 annotated): the descent chose one container of a body that is split across several.
- **Gate verdict.** Under `docs/36` §5 this change passes the gain, ratio and other-row conditions and fails two: the recall floor (−0.017 against −0.005) and the rule that no dev loser may show main content removed. It stays on `main` because it predates the protocol and is net positive; recovering those pages is the first item under hill H2.
- Structure metrics on the 545 subset: `text_edit` +0.023, `table_edit` +0.030, `table_TEDS` +0.033, `code_edit` −0.007. Empty outputs in text mode rose from 22 to 37 pages.

### A14. Second climb: link-led blocks beside the body (2026-12-14)

Pattern: a `div` or `section` of linked headlines inside the article root, usually with its own heading and short deks ("Also in …", "4 min read"). The heading defeats the generic link-density prune and the block matches no recirculation name, so `--scope article` kept it.

Source of the idea: Readability's conditional cleaning (read in `dom_smoothie`), magic-html's repeated-sibling deletion and rs-trafilatura's per-container link-density test all remove this shape. None of their code or keyword lists was copied; the rule below uses only `pleb`'s existing per-node metrics.

Fix (`collect_article_link_led_prune_ids` in `src/extract/dom.rs`, article scope only): a `div` or `section` with at least 2 links and at least half its text in links is removed when its parent's running prose is at least 300 bytes and at least twice the text of all such blocks under that parent. A block is kept if it holds 10 or more commas, is at least half list items, or contains a landmark, an `h1`, a table header or code. Fixture `frontier_article_trailing_teaser_block.html` failed before and passes after. Inverse guards: `frontier_article_linked_sources_kept.html`, `frontier_article_link_directory_kept.html` (link sections outweigh the prose) and `frontier_article_link_led_content_kept.html` (reading list and comma-rich credits). Corpus: `ratchet=134/134 (1.000)`.

Dev gate (`docs/36` §5), 1,497 dev pages, against the `1a3d497` extractor; calibration baselines identical to the base run (0.6571 / 0.6489 / 0.7047):

| | Climb metric | Precision | Recall | Published metric | Tail guard | Pages +0.10 / −0.10 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Base | 0.7192 | 0.6937 | 0.8235 | 0.6688 | 152 | |
| After | 0.7209 | 0.6970 | 0.8224 | 0.6705 | 153 | 6 / 0 |

ΔF1 +0.0018, paired bootstrap 95% interval [+0.0012, +0.0024]. Of 218 pages whose score moved, 184 rose and 34 fell; none lost 0.30 recall. `--scope clean` is unchanged.

- **Tail guard.** One page entered the tail: `b52c6b4c-bcad-4dd0-844f-f370b02a7523` (recall 0.564 → 0.458). What was removed is a video player's control strip (loading notice, play, pause, mute, time, speed, subtitles), which the annotation marks as content. No body text was lost, so the page is discounted under condition 5 as amended in the same commit. Under the earlier wording (a bare count) this change failed that condition.
- **First attempt, rejected.** With the prose only required to outweigh the link-led blocks and a 75% list share, the gain was larger (+0.0024) but two pages lost content: an image gallery with linked captions (`807c73d7`, recall −0.43) and a heading, sentence and list of linked file types (`bcd6d780`, recall −0.33). The 2× prose multiple and the 50% list share restore both pages to their base output.
- **Known losses that remain.** `9f41cc03` (F1 −0.070): rows of linked match results beside a short summary are removed. `75e98f94`, `8fb9c17a`, `3670b9fd` and `99e43e2c` lose 0.03–0.05 and were not opened.
- Not measured for this commit: holdout, the 545 subset and Scrapinghub. They are scored at the wave barrier.

### A15. H1: raw TeX on pages that ship a typesetter (2026-12-14)

First commit taken through the `docs/36` loop. Pattern: a static fetch of a page that loads MathJax or KaTeX carries TeX source in text nodes between `$…$`, `$$…$$`, `\(…\)` and `\[…\]`, and the Markdown writer escaped it as prose (`\frac` → `\\frac`, `x_i` → `x\_i`). It appears on 19 dev-subset pages across 8 domains. Fix: when a `<script>` names MathJax or KaTeX, copy those spans verbatim and escape only the prose around them; a single `$` needs non-space on both inner sides and no digit after the closer, so prices stay prose. Fixtures `frontier_tex_typesetter_raw_math.html` and the inverse guard `frontier_tex_no_typesetter_literal_dollars.html`, both now `ratchet`. Net 59 logical lines.

Dev split only, against the `1a3d497` extractor, the same base A14 used. The two changes were measured separately and touch different stages (A14 selects blocks, this one escapes text), so neither table includes the other:

| Metric | Before | After |
| :--- | ---: | ---: |
| `formula_edit` (103-page dev subset, `--scope article`) | 0.1742 | 0.2640 |
| `text_edit` / `code_edit` / `table_edit` / `table_TEDS` | 0.7401 / 0.6324 / 0.2592 / 0.4937 | 0.7443 / 0.6324 / 0.2592 / 0.4937 |
| Published row F1 (1,497 dev pages) | 0.6688 | 0.6702, Δ +0.0014 [+0.0005, +0.0026]; 9 pages gain > 0.10, 0 lose |
| Default-scope row F1 | 0.6349 | 0.6364 |
| Climb row F1 | 0.7192 | 0.7187, Δ −0.0004 [−0.0009, −0.0001]; 0 pages gain > 0.10, 2 lose |
| Climb row recall / tail guard | 0.8235 / 152 | 0.8229 / 152 |

The climb-row dip is the harness, not the extractor. Both losing pages were opened: nothing was removed, and the only difference is `\\(\\PageIndex{1}\\)` becoming `\(\PageIndex{1}\)`, which Python-Markdown then strips to `(\PageIndex{1})`. As first written, `docs/36` §5 condition 6 would have rejected the commit on that row; the owner approved counting condition 6 on the published row for structure commits, and `docs/36` §5 and §10 now say so. Holdout was not scored; the full 545-subset `formula_edit` and the holdout rows are due at the first wave barrier.

---

### A16. Repair of the A12 descent: narrow after pruning, stop at direct body text (2026-12-14)

Commit repaired: `1a3d497` (A12). Class: repair commit (`docs/36` §5). Landed under a one-time owner waiver of condition 6 (`docs/36` §5 "Waivers", `c283fc3`); the reasons it needed one are below.

What A12 got wrong, found by tracing dev pages that lost recall:

- **Phantom text.** The descent ran on metrics collected before pruning, so it followed text that is detached later (`select` options, tooltip text) and left the real body behind. Fixture `frontier_article_select_options_not_prose.html`.
- **Nested containers.** Where each container holds its own paragraphs beside the next container, every level shed a little and the losses compounded. Fixture `frontier_article_nested_sheets_kept.html`.
- **Teaser `<article>`.** A single small `<article>` card was taken as the root when the body sat in a plain `div`. Fixture `frontier_article_teaser_card_not_root.html`, inverse guard `frontier_article_minority_article_kept.html`.

Fix (`src/extract/dom.rs`): `narrow_article_root` now runs after `prune_dom` on post-prune metrics; it stops when the parent's direct block content exceeds 5% of its non-link prose, and when the kept container would hold less than 65% of the starting root. In `select_article_landmark_id` a lone `<article>` must hold at least a quarter of the body text. `prune_dom` loses an unused parameter. 43 lines added, 26 removed.

Dev gate against `main` at `e572b1c`, 1,497 pages, both binaries built from clean worktrees:

| | Climb metric | Precision | Recall | Published metric | Tail guard | Pages +0.10 / −0.10 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Base | 0.7205 | 0.6966 | 0.8219 | 0.6719 | 153 | |
| After | 0.7242 | 0.6950 | 0.8300 | 0.6752 | 137 | 24 / 11 |

ΔF1 +0.0037, paired bootstrap 95% interval [+0.0006, +0.0072]; Δrecall +0.0081; published ΔF1 +0.0033 [+0.0004, +0.0065]; `--scope clean` unchanged; no page loses 0.30 recall. Scrapinghub F1 0.912 → 0.912 (precision 0.856 → 0.851, recall 0.975 → 0.981). Against the pre-A12 baseline `a0a1672` the climb metric is +0.0232 with recall −0.0105 and tail 134 → 137, so A12's recall loss is reduced, not removed, and the H2 target of dev recall ≥ 0.835 is not met.

**Why a waiver.** Condition 6 fails on both prongs: 11 losers against 24 gainers is above one fifth, and one loser lost annotated text. All 11 were opened and the base and candidate outputs diffed line by line against the annotation:

| Page | ΔF1 | ΔRecall | Verdict |
| :--- | ---: | ---: | :--- |
| `7c990955` | −0.13 | −0.13 | **Body text lost**: a group page's member list (248 bytes) beside its description. Names are links, so the list is small in non-link prose and the description clears 80% |
| `97e27532` | −0.10 | 0.00 | No text lost; +934 bytes of a customer-service block |
| `6061db9b` | −0.15 | 0.00 | No text lost; +385 bytes of related news headings |
| `9c55ed1d` | −0.18 | +0.01 | No text lost; +731 bytes of image captions |
| `9b76483b` | −0.14 | 0.00 | No text lost; +612 bytes of sidebar notices |
| `0467c429` | −0.34 | 0.00 | No text lost; +2,368 bytes of a listing |
| `6e74a22b` | −0.54 | 0.00 | No text lost; +3,755 bytes of print and contents chrome |
| `9587ad0f` | −0.44 | +0.01 | No text lost; +1,274 bytes of a social block |
| `26a109c5` | −0.31 | +0.28 | No text lost; +1,608 bytes of a sign-up block |
| `4d927bc7` | −0.26 | +0.05 | No text lost; +1,324 bytes of post meta |
| `ba8cd43c` | −0.30 | 0.00 | No text lost; +72 bytes of a list heading |

The ten precision losers are the cost of stopping earlier. `7c990955` was not fixed, since a rule added for it would be fitted to one dev page; its shape is captured as `frontier_article_member_list_beside_description.html` (tier `frontier`, which in its synthetic form also fails on `e572b1c`) for the rest of H2.

**Looks at dev, and what was tried.** This change was shaped over three scored looks at dev, which is more than a climb should take; the barrier's holdout comparison is the check on it.

1. Variants scored against `1a3d497` before the rebase (climb metric on dev / tail guard / Scrapinghub F1; `1a3d497` itself is 0.7192 / 152 / 0.911):

| Variant | Dev climb | Tail | Scrapinghub | Outcome |
| :--- | ---: | ---: | ---: | :--- |
| Direct-content stop and 80% root floor, pre-prune metrics | 0.7196 | n/a | 0.901 | Superseded |
| Same, share measured on link-inclusive text | 0.7070 | n/a | 0.879 | Rejected |
| Post-prune metrics, root floor 80% | 0.7219 | 135 | 0.904 | Rejected: breaks the A12 ratchet fixture |
| Post-prune metrics, root floor 65% | 0.7227 | 138 | 0.906 | Kept |
| Post-prune metrics, no root floor | 0.7228 | 138 | 0.906 | Rejected: no bound on cumulative loss |
| Root floor 80% plus "kept text ≥ 50% of all text, links included" | 0.7214 | 134 | 0.901 | Rejected: no gain |
| Same at 65% | 0.7196 | 134 | 0.901 | Rejected |

The 5% direct-content threshold and the quarter-of-body share were each tried at one value only.

2. First score against `e572b1c`: +0.0035 [+0.0000, +0.0074], tail 138, 15 losers. Five had lost body text; four were multi-post pages (`ac30a9fe`, `a3802fb3`, `4219e443`, `69d57baf`) where the quarter-of-body filter discarded small `<article>` elements before counting them, leaving one "lone" article.
3. The filter was restricted to pages with exactly one `<article>` and the result re-scored; that is the table above. Those four pages are byte-identical to `main`.

Not measured for this commit: holdout and the 545 subset, which are scored at the wave barrier. One earlier comparison in this work scored the base binary against itself after a build was skipped; it was caught by checksum and re-run, and no number above comes from it.

### A17. H1 remainder, step 1: literal bracket pairs stay unescaped (2026-12-14)

Before any code, the dev `formula_edit` residue was classified page by page with the benchmark's own formula splitter (`docs/36` §2, "Formula fidelity diagnostic"). Of the 66 dev-subset pages the metric averages over, 40 have no formula in the reference: about half pair two bare prices into a formula, and about half are `pleb`'s own escaping, where a literal `[text]` was written `\[text\]` and read as display math. Real formula loss is confined to about 7 pages (MathML with no TeX annotation, TeX held in image `alt` text, a few typesetter pages).

This commit takes the escaping half. Pattern: prose containing a bracketed word that is not a link (`[1]`, `[sic]`, `[Editor: …]`, a log line's `[warn]`). CommonMark reads such a pair as literal text, so the backslashes were noise for every reader. Fix (`literal_bracket_pairs` in `src/extract/html_markdown.rs`): an innermost `[`…`]` pair inside one text node is left unescaped unless it is followed by `(` or `:` (inline link, reference definition) or its content is a footnote, alert or task-box marker; a `(` or `:` arriving from the next text node after a bare `]` is escaped instead. Unpaired brackets stay escaped. Fixtures `frontier_literal_bracket_pairs.html` and the inverse guard `frontier_literal_bracket_link_lookalikes.html`, both `ratchet`. Three older expectations that pinned the escaped form were updated (`\[draft\]` and `\[backup\]` in the two A15 fixtures, `\[reply\]` in `tests/extract_tests.rs`). Net 26 logical lines. Escaping every literal `$` was considered and not done: it is a dialect change whose gain is almost all denominator.

Dev gate against `main` at the barrier (`b1-sub-dev-3889ea5`, 1,497 pages; calibration baselines identical):

| Metric | Before | After |
| :--- | ---: | ---: |
| Published row F1 | 0.6753 | 0.6770, Δ +0.0017 [+0.0013, +0.0021]; 3 pages gain > 0.10, 0 lose |
| Climb row F1 | 0.7243 | 0.7244, Δ +0.0001 [+0.0000, +0.0002] |
| Default-scope row F1 | 0.6364 | 0.6380 |
| Climb row Δrecall / tail guard | | +0.0000 / 137 → 137 |
| `formula_edit`, benchmark (103-page dev subset) | 0.2602 | 0.3159 |
| `formula_edit`, 26 pages whose reference has a formula | 0.6605 | 0.6682 |
| `text_edit` / `code_edit` / `table_edit` / `table_TEDS` | 0.7588 / 0.6324 / 0.2568 / 0.4936 | 0.7591 / 0.6324 / 0.2569 / 0.4937 |

As the diagnostic predicted, the benchmark number moves by 0.056 and the fidelity number by 0.008: most of the gain is pages leaving the average. Two near-zero pages fell on `formula_edit` (`dd4bd97e` 0.059 → 0.023, `c2348f33` 0.081 → 0.000); both are in the real-loss class and were not opened further. Holdout and the open 545 subset were not scored.

### A18. H1 remainder, step 2: TeX from formula-renderer image alt text (2026-12-14)

Pattern: a page that shows formulas as server-rendered images keeps the TeX source in the image's `alt` (WordPress `<img class="latex" src="…/latex.php?latex=…">`, CodeCogs `latex.codecogs.com`). With `--no-images` the formula was dropped; with images kept it was written as escaped image alt text, never as math. Fix (`tex_image_alt` in `src/extract/html_markdown.rs`): an `<img>` whose class list has the token `latex`, or whose `src` is one of those renderer endpoints, has its non-empty `alt` emitted as `$…$` in both image modes. An `alt` that already holds a `$` stays an image (an edge the verifier found before landing). Fixtures `frontier_tex_renderer_image_alt.html` (images on and off) and the inverse guard `frontier_tex_named_images_stay_images.html` (a `latex-logo` class, a figure whose alt mentions `x^2`, a dollar-bearing alt on a CodeCogs `src`), both `ratchet`. No existing ratchet expectation changed. Net 13 logical lines.

Dev gate against `9e83577` (A17), 1,497 pages, scored on the binary that landed (`pleb-h1c2`); calibration baselines unchanged:

| Metric | Before | After |
| :--- | ---: | ---: |
| Published row F1 | 0.6770 | 0.6769, Δ −0.0001 [−0.0002, +0.0000]; 0 pages gain > 0.10, 1 loses |
| Climb row F1 | 0.7244 | 0.7243, Δ −0.0001 [−0.0002, +0.0000]; 0 / 1 |
| Default-scope row F1 | 0.6380 | 0.6380 |
| Climb row Δrecall / tail guard | | −0.0000 / 137 → 137 |
| `formula_edit`, benchmark (103-page dev subset) | 0.3159 | 0.3245 |
| `formula_edit`, 26 pages whose reference has a formula | 0.6682 | 0.6865 |
| `text_edit` / `code_edit` / `table_edit` / `table_TEDS` | 0.7591 / 0.6324 / 0.2569 / 0.4937 | 0.7601 / 0.6324 / 0.2569 / 0.4937 |

Exactly one dev page moved on any `pleb` row: `96601067` (blogphysica.wordpress.com), the page the fix targets. Published F1 0.8532 → 0.7528 (precision 0.846 → 0.673, recall 0.861 → 0.854); on the dev subset its `formula_edit` rose 0.054 → 0.530 and its `text_edit` 0.801 → 0.903. Opened by the author and diffed independently by the verifier: nothing was removed, and every changed line is the same sentence with its formulas restored (output 8,990 → 10,195 characters). The full-set ROUGE reference was built by `html2text`, which drops formula images, so restored math scores as lost precision there; the 545-subset reference has the formulas. Condition 6 therefore failed on its ratio alone (1 loser, 0 gainers), and the owner granted a one-time waiver for this commit, recorded in `docs/36` §5 "Waivers" (`e0fb8b0`). Holdout and the open 545 subset were not scored.

### A19. H6 table fidelity: classified and shelved (2026-12-14)

No code landed. Before writing any, the dev-subset table residue was classified page by page at `5c34446` with the benchmark's own table splitter (scratch scripts and per-page results in `/Volumes/rabbitx10/build/wmb/h6`, outside the repo). `table_edit` and `table_TEDS` average only over pages where the reference or the output yields a table: 22 of the 103 dev-subset pages, at 0.2569 and 0.4937.

| Cause | Pages | Area |
| :--- | ---: | :--- |
| `pleb` writes a layout table as a Markdown table (empty header row, one cell holding headings, lists or a code fence) where the reference has no table; each scores 0 | 8 | H3, layout versus data tables |
| A reference table is missing from the output: an article-dates block and a reference list fall outside the selected root, and one whole-page layout table is flattened, correctly, where the reference keeps it | 3 | root selection in `src/extract/dom.rs`; reference convention |
| Partial matches. The reference writes simple tables as Markdown and tables with merged cells, nesting or block content as raw HTML, and `table_edit` compares that HTML character by character with `pleb`'s pipe tables | 11 | metric convention |

If the 8 layout tables stopped being emitted as tables, dev `table_edit` would be about 0.40 by arithmetic alone (5.65 / 14), nearly all of it pages leaving the average. That belongs to H3.

The one writer defect found: a cell that spans several rows is carried into the covered rows as an empty cell, so a row label such as "GAS" over an `R²` row and a `p`-value row is lost from the second row. No fixture covers row spans; the empty carry dates from the renderer rewrite (`9f57371`). Filling the label down, as `pandas.read_html` does, is a one-line change. A scratch build scored dev `table_edit` 0.2569 → 0.2545 (`0f5d90f8` 0.695 → 0.648, `70dc9279` 0.780 → 0.773), because the reference keeps the merged cell and the scorer drops empty cells. A structure commit must raise its target metric, so it cannot land as a climb. Writing HTML for merged-cell tables would match the reference's convention but is a dialect change, which `docs/36` §2 rules out without agent-task evidence.

Owner decision, 2026-12-14: H6 is shelved. The row-span fill-down stays undone; it is a readability fix that would need its own justification outside this benchmark.

### A20. H2 remainder: landmark-free `div`/`section` root guard for bare-`<body>` and `<table>`-layout pages (2026-12-15)

Pattern (observed on 29 dev tail pages across 29 distinct domains): on landmark-free pages (no `<article>` or `<main>`) whose main content lives directly under `<body>` (`<p>`/`<h1>` siblings) or inside layout `<table>` cells, `select_article_landmark_id` (`src/extract/dom.rs`) unconditionally picked the largest `<div>` or `<section>` (`>= 150 B` non-link prose) even when it was a 200–1,800 B copyright footer, legal notice, or citation box holding a tiny fraction of `body`. Fix (`select_article_landmark_id`): require either the chosen `div`/`section` OR the sum of `body`'s direct `div`/`section` children to hold at least half of `body`'s non-link prose (`score * 2 >= body_score || body_div_section_score * 2 >= body_score`); otherwise return `body_id`. Multi-`<div>` pages remain byte-identical, and root selection is strictly non-shrinking. Fixtures `frontier_article_table_layout_not_hijacked_by_footer_div.html`, `frontier_article_bare_body_not_hijacked_by_box_div.html`, and inverse guard `frontier_article_dominant_div_still_narrows_chrome.html` (all `ratchet`). Net +15 lines.

Dev gate against `v1.0.0-rc.4` (`d703163`, `rc4-dev`), 1,497 dev pages (attempt 1 tried re-selecting root post-prune in `prune_with_gates`, which caused 6 recall losses; attempt 2 kept `baseline_root_id` unchanged and passed all 8 `docs/36` §5 conditions with zero waivers and zero discounts):

| Metric | `rc4-dev` | After A20 | Delta |
| :--- | ---: | ---: | :--- |
| Climb row F1 (`pleb-article-md-renorm`) | 0.7244 | 0.7304 | +0.0060 `[+0.0028, +0.0095]`; 15 gainers, 2 losers |
| Climb row Precision / Recall / Tail (`Rec<0.50`) | 0.6956 / 0.8297 / 137 | 0.6983 / 0.8386 / 120 | +0.0027 / +0.0089 / −17 (0 new tail pages) |
| Published row F1 (`pleb-article-md`) | 0.6771 | 0.6822 | +0.0051 `[+0.0023, +0.0083]` |
| Default-scope row F1 (`pleb-clean-md`) | 0.6382 | 0.6382 | +0.0000 |

Condition 6 verdicts (0 pages lost >0.10 recall; both >0.10 F1 losers opened and diffed against annotation):
- `1d65ddd4`: ΔF1 −0.129, ΔRec +0.023 — **Addition** (0 annotated lines removed; widened from partial div to full table-layout page).
- `1d928b60`: ΔF1 −0.274, ΔRec +0.082 — **Addition** (0 annotated lines removed; widened from partial div to full body).
Ratio: 2 addition losers vs 15 gainers (≤ 3 limit). Holdout and open 545 subset deferred to Barrier 2.

### A21. H3: unwrap 1-active-column and 1-row `<pre>` headerless layout tables (2026-12-15)

Pattern (classified in §A19 across 6 of 8 dev-subset zero-scoring table pages and dozens of full-dev pages): HTML4/classic sites wrap headings, forum threads, spacer-column bios, or `<pre>` code/diff panes in headerless `<table>` elements (no `<thead>`, `<caption>`, `<tfoot>`, or `<th>`) where either all non-empty cells lie in at most one column (1-column stacks and spacer-column wrappers) or a single headerless row wraps `<pre>` blocks. `is_nested_layout_table` (`src/extract/dom.rs`) previously unwrapped only `cell_count == 1` or nested tables, emitting the rest as malformed pipe tables (`||` / `| --- |`). Fix: track `nonempty_rows` and whether more than one column index ever holds content (`multiple_active_cols`, subsuming `cell_count == 1`), unwrapping headerless tables when `!multiple_active_cols || (nonempty_rows == 1 && has_pre)`. Headered tables, 2D headerless key-value data tables, and multi-row `<pre>` tables (`git blame`) stay GFM tables. Fixtures `frontier_layout_table_one_dim_unwrapped.html` and inverse guard `frontier_data_table_headerless_2d_preserved.html` (both `ratchet`). Net +28 lines.

Structure-commit dev gate against A20 (`8acf997`, `rc5-hilla2-dev` and `fine-dev-hilla2`; attempt 1 unwrapped any headerless table containing block tags, which broke 2 multi-row data tables `54aa3595` and `cb45f64a`; attempt 2 restricted to `!multiple_active_cols || (nonempty_rows == 1 && has_pre)` and passed all `docs/36` §5 conditions with zero waivers and zero discounts):

| Metric | After A20 | After A21 | Delta |
| :--- | ---: | ---: | :--- |
| `overall` (103-page dev subset) | 0.4937 | 0.5429 | **+0.0492** |
| `table_edit` / `table_TEDS` (dev subset) | 0.2589 / 0.5375 | 0.3149 / 0.6561 | **+0.0560 / +0.1186** |
| `code_edit` / `text_edit` / `formula_edit` (dev subset) | 0.5797 / 0.7734 / 0.3187 | 0.6507 / 0.7739 / 0.3187 | **+0.0710 / +0.0005 / +0.0000** |
| Published row F1 (`pleb-article-md`, 1,497 dev) | 0.6822 | 0.6834 | **+0.0012** `[+0.0005, +0.0021]`; 2 gainers, 1 loser; tail 174 → 173 |
| Default-scope row F1 (`pleb-clean-md`) | 0.6382 | 0.6395 | **+0.0013** `[+0.0005, +0.0022]` |
| Climb row F1 / Recall / Tail (`pleb-article-md-renorm`) | 0.7304 / 0.8386 / 120 | 0.7301 / 0.8373 / 120 | −0.0003 / −0.0013 / 120 → 120 |

Condition 6 verdicts (every page losing >0.10 F1 or >0.10 recall on either row opened, plus `21646b42` which shifted 0.558 → 0.488 on climb while `3c1ec233` left the tail): all 7 opened pages (`ba9db3d3`, `86879f6e`, `fd837d1b`, `313d5a67`, `cb6ed664`, `97cf07fd`, `21646b42`) had **0 annotated words removed** (`gt_words_lost == 0`; ROUGE-5 formatting shift only from unwrapping single-column pipe cells into separate paragraphs). Published-row ratio: 1 loser (`ba9db3d3`) vs 2 gainers (≤ ceil(2/2) = 1). Holdout and open 545 subset deferred to Barrier 2.

### A22. Link-dominated `sidebar`/`widget`/`related`/`aside` chrome above flat non-link caps (2026-12-15)

Pattern (observed on 16 dev pages across 16 domains, led by `4bd8dbb1` +0.881, `7947b15e` +0.294, `2614f814` +0.213, `5eef63a8` +0.188, `341d3794` +0.161): long archive sidebars, widget lists, and `<aside>` link panels with dozens of dated entries accumulate >180–240 B of dates/counts/separators despite being ≥ 65% link text, bypassing the flat `non_link < 180` (`removable_aside`) and `non_link < 240` (`is_link_chrome`) caps in `collect_link_density_prune_ids` (`src/extract/dom.rs`). Fix: allow `removable_aside` and `is_link_chrome` to prune containers with `link_count >= 5 && link_text_bytes * 100 >= prose_bytes * 65` (preserving all landmark/H1/table-header/code guards and explanatory prose sidebars). Fixtures `frontier_link_chrome_sidebar_archive_pruned.html` and inverse guard `frontier_explanatory_sidebar_prose_preserved.html` (both `ratchet`). Net +2 lines.

Dev gate against A21 (`8d70e68`, `rc5-hillb2-dev`), 1,497 dev pages (all 16 moving pages strictly positive; **0 negative pages across all 3 rows**):

| Metric | After A21 | After A22 | Delta |
| :--- | ---: | ---: | :--- |
| Climb row F1 (`pleb-article-md-renorm`) | 0.7301 | 0.7309 | **+0.0008** `[+0.000001, +0.002165]`; 2 gainers, 0 losers |
| Climb row Precision / Recall / Tail | 0.6981 / 0.8373 / 120 | 0.6989 / 0.8373 / 120 | +0.0008 / +0.0000 / 120 → 120 |
| Published row F1 (`pleb-article-md`) | 0.6834 | 0.6842 | **+0.0008** `[+0.000001, +0.002147]`; 2 gainers, 0 losers |
| Default-scope row F1 (`pleb-clean-md`) | 0.6395 | 0.6408 | **+0.0013** `[+0.000440, +0.002631]`; 7 gainers, 0 losers |

Condition 6 verdicts: 0 losers, 0 recall regressions, 0 new tail pages. Holdout and open 545 subset deferred to Barrier 2.

### A23. Non-ASCII multi-byte link-length measurement in link-density pruning (2026-12-15)

Pattern (observed on 10 dev article pages and 47 dev clean pages across >10 domains, led in article mode by `46af99ed` `caijing.com.cn` +0.464, `c2e8e4c0` `weather.com.cn` +0.121, `50c37653` `xpgod.com` +0.105, `b5cb3752` `yc.cn` +0.103, `a1b62197` `xbshare.com` +0.099): `collect_link_density_prune_ids` in `src/extract/dom.rs` gated average link length using raw UTF-8 `link_text_bytes` (`<= 20 * link_count` and `/ link_count <= 32`), penalizing 3-byte CJK and 2-byte Arabic/Cyrillic characters by 2–3× so short non-ASCII nav and recirculation link lists escaped pruning. Fix: track `NodeMetrics::link_text_chars` alongside `link_text_bytes` in `src/extract/dom.rs` and `src/extract/ui_gates.rs`, and gate with exact multiplication `link_text_chars <= 20 * link_count` and `link_text_chars <= 32 * link_count` (Attempt 1 used truncating integer division `(link_text_chars / link_count) <= 32`, which pruned `93a8876e`'s 4 `<button>` MCQ options at 32.75 chars/link and failed Condition 5/6; Attempt 2 replaced truncating division with exact `<= 32 * link_count`, matching the `<= 20 * link_count` check directly above it). Fixtures `frontier_non_ascii_link_nav_pruned.html` and inverse guard `frontier_non_ascii_headed_link_list_preserved.html` (both `ratchet`). Net +14 lines.

Dev gate against A22 (`9f1476c`, `rc5-hillc-dev`), 1,497 dev pages:

| Metric | After A22 | After A23 | Delta |
| :--- | ---: | ---: | :--- |
| Climb row F1 (`pleb-article-md-renorm`) | 0.7309 | 0.7315 | **+0.0006** `[+0.0001, +0.0015]`; 4 gainers, 0 losers |
| Climb row Precision / Recall / Tail | 0.6989 / 0.8373 / 120 | 0.6995 / 0.8372 / 120 | +0.0006 / −0.0001 / 120 → 120 |
| Published row F1 (`pleb-article-md`) | 0.6842 | 0.6848 | **+0.0006** `[+0.0001, +0.0014]`; 2 gainers, 0 losers |
| Default-scope row F1 (`pleb-clean-md`) | 0.6408 | 0.6431 | **+0.0024** `[+0.0016, +0.0033]`; 17 gainers, 0 losers |

Condition 6 verdicts: 0 pages lost >0.10 F1 or >0.10 recall across all 3 rows, 0 new tail pages (`93a8876e` preserved all 4 MCQ options at 0.964 recall; `f8d16975` moved −0.039 F1 / −0.096 recall while remaining at 0.737 recall). Holdout and open 545 subset deferred to Barrier 2.



## Part B — The Field on 2026-12-13

Everything in this part comes from public pages, registries and the GitHub API read on 2026-12-13 by a research pass; it was not re-verified a second time. Prices, versions and star counts are as seen that day. "Not found" means the vendor's public pages did not state it.

### B1. Who does what

| Player | Model | Block handling | Rendering | Extraction | Telemetry / data custody |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`pleb`** | Local binary, MIT | Chrome network stack (Cronet), then CEF; signs with Web Bot Auth; stops at challenges | CEF or attached CDP | Deterministic | None; bytes stay local |
| Wick 0.13.x ([repo](https://github.com/wickproject/wick)) | Local binary, MIT | Cronet, then CEF with "20+ stealth patches"; CAPTCHA user-in-the-loop or CapSolver key; residential tunnel; replays AWS WAF tokens | CEF | Markdown, method undocumented | On by default (hostname, strategy, outcome, country); opt-out |
| Scrapling 0.5.4 ([repo](https://github.com/D4Vinci/Scrapling)) | Local Python, BSD-3, ~109k stars | TLS impersonation; stealth Chromium; ships `--solve-cloudflare` | Chromium | Deterministic | Not stated |
| Crawl4AI 0.9.6 ([changelog](https://raw.githubusercontent.com/unclecode/crawl4ai/main/CHANGELOG.md)) | Local Python + hosted cloud, Apache-2.0, ~89k stars | playwright-stealth, "Undetected Browser" | Playwright Chromium | html2text + optional BM25/LLM filters | Not stated |
| Firecrawl ([pricing](https://www.firecrawl.dev/pricing.md)) | Hosted + AGPL core, ~220k stars | Managed "enhanced proxies" (cloud only) | Hosted browsers | Heuristic + LLM JSON | Hosted; zero retention on Enterprise |
| Jina Reader ([site](https://jina.ai/reader/)) | Hosted (Elastic) + Apache-2.0 branch | Not found | Hosted browsers | Heuristic; ReaderLM-v2 is non-commercial | Hosted |
| Tavily ([credits](https://docs.tavily.com/documentation/api-credits)) / Exa ([pricing](https://exa.ai/pricing)) | Hosted search + contents | Not found | Not found | Query-focused chunks | Hosted |
| Cloudflare Browser Run ([FAQ](https://developers.cloudflare.com/browser-run/faq/index.md)) | Hosted | None by design: always identified as a bot, signs with Web Bot Auth | Chromium; Kitesurf beta | Markdown, AX tree, LLM JSON | Hosted |
| Browserbase, Steel, Hyperbrowser, Browser Use cloud | Hosted browsers | CAPTCHA solving, stealth, residential proxies | Chromium | Agent-driven | Hosted |
| Bright Data, Zyte, Spider, ScrapingBee | Hosted unblockers | CAPTCHA solving, fingerprinting, IP rotation | Hosted | Varies | Hosted |
| Playwright MCP / Chrome DevTools MCP | Local | None | Chromium | AX-tree snapshots | DevTools MCP: usage statistics on by default |
| Anthropic `web_fetch` ([doc](https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-fetch-tool)), OpenAI `web_search`, Gemini URL context | Model-side | None; datacenter egress | Anthropic: no JavaScript | Model-side | Vendor cache |

### B2. Where `pleb` stands

**Ahead of every tool surveyed** (no surveyed tool documents an equivalent):

- Local evidence snapshots with `cite:` handles, exact-passage citations, offline verify and two-layer diff.
- Honest unavailability as a typed contract: exit codes, `block_reason`, `content_outcome`. A vendor-run benchmark found 20.4% of failed scrapes across 17 hosted APIs returned HTTP 2xx with a block page or empty shell ([String](https://usestring.ai/benchmark), run by a competing vendor). A10 above shows 0 false-usable results for `pleb` on its own tasks.
- Concealed-content suppression (CSS cloaks, invisible Unicode) as a tested extraction property.
- Zero telemetry combined with a Chrome-grade network stack. Wick, the only other Cronet + CEF local tool, reports per-fetch telemetry by default.
- Multi-provider search with rank fusion and credit budgets inside the fetcher. Others resell or expose one index.

**At parity with the best local tools**: Cronet-then-browser escalation (Wick), `Accept: text/markdown` negotiation and Web Bot Auth signing (Cloudflare), bounded crawl/map, MCP server, PDF and structured-data reading, release engineering.

**Behind, by choice**: success on actively protected sites. That benchmark puts hosted unblockers at 66–99.8% on 100 protected sites, and Wick reports 24/25 with its renderer and 17/25 with Cronet alone (self-test, 2026-11-29). Those figures rely on stealth patches, CAPTCHA solving or residential IPs, all of which `pleb` excludes. `pleb` should be compared with Wick's Cronet-only figure, not the headline ones.

**Behind, not by choice**:

- No interactive actions (click, type, multi-step flows) beyond `--reveal` and `--scroll`. Browser stacks and Firecrawl Interact cover this.
- No LLM or schema-driven extraction. On mixed and hard pages, LLM pipelines score 0.88–0.91 ROUGE-N F1 on WebMainBench against 0.64–0.65 for Trafilatura and Readability ([WebMainBench](https://github.com/opendatalab/WebMainBench), run by the authors of one tested system).
- No OCR, Office-document conversion or image captioning (Jina, MarkItDown, Docling).
- No Windows build.

**Unmeasured** — the claim "near SOTA" cannot be supported or refuted yet on these:

| Question | Public reference point | `pleb` number |
| :--- | :--- | :--- |
| Article body extraction | Scrapinghub benchmark: rs_trafilatura 0.970, Trafilatura 0.958, Readability.js 0.947 F1 | **Measured: 0.862 → 0.911** (A11, A12); 0.059 behind the leader, all of it precision |
| Mixed-page extraction incl. code and tables | WebMainBench: magic-html 0.714, Readability 0.654, Trafilatura 0.640 ROUGE-5 F1; model-based 0.85–0.91 | **Measured: 0.653 → 0.672** (A13) — above Readability, 0.042 below magic-html; code 0.820 and tables 0.338 lead the heuristic rows; precision and formula escaping trail |
| Unblock rate without evasion | Wick Cronet-only 17/25 | None recorded (`tests/unblock_canary_tests.rs` exists; no published rate) |
| Live head-to-head vs Jina Reader and Firecrawl | — | Harness track exists, not run |
| Search answer quality | AIMultiple: Parallel 87.0%, Exa 82.6%, Brave 77.9%, Tavily 70.6% ([page](https://aimultiple.com/agentic-search)) | None; `pleb` federates these providers, so its ceiling is theirs |

### B3. Assessment

`pleb` is at or beyond the state of the art on the properties it chose to compete on: custody, honest failure, context economy for agents, citation integrity, and engineering rigor. The evidence for that is internal (ratchet corpus, SEI, sealed holdout) plus the one external observation that its distinguishing features have no documented equivalent elsewhere.

On article-body extraction it is measurably behind: F1 0.911 (0.862 before the A12 climb) against 0.970 for the best deterministic extractor on the Scrapinghub benchmark, above goose3 and `dom_smoothie` and below Readability.js at 0.947. The deficit is boilerplate retained after and before the article on news pages, not lost content.

On mixed pages it is mid-field among heuristic extractors and far from the model-based leaders: ROUGE-5 F1 0.672 on WebMainBench after the A12 change (0.653 before; A13), above Readability and Trafilatura, 0.042 below magic-html and 0.17–0.24 below the model rows. The predicted structural advantage is real but narrow: code fidelity (0.820) and table fidelity (0.338 / 0.518) beat every heuristic extractor and match a small model, while precision is again the weakest of the field and formulas are damaged by TeX escaping. Unblock rate remains unscored on any external benchmark.

### B4. Next hills, in order of evidential value

1. Close the article-precision gap found in A11. Capture the worst news pages (trailing related-article blocks, footers, wrong-article selection) as `frontier` fixtures and climb them structurally; re-score after each wave. Done: first score (0.862) and first climb (0.911, A12). Next: wrong-root selection on multi-`<article>` pages, then sibling teaser and comment blocks on landmark-free pages. Target: Readability.js parity (0.947) first, then 0.96.
2. Climb WebMainBench under `docs/36`. Done: first score (0.653 direct, 0.704 dialect-neutral) and re-score after the A12 change (0.672 / 0.723; A13). Next: recover the pages where A12 dropped body content (recall −0.015). Targets in order: pass magic-html (0.714) on the direct score, then 0.75; lift `formula_edit` above the heuristic rows by ending TeX escaping; lift `table_edit` past 0.40.
3. Run the live track of `bench/task_eval` against Jina Reader and Firecrawl and record the result.
4. Publish a no-evasion unblock rate from the canary set, stated beside Wick's Cronet-only figure.
5. ~~Resolve the `pleb_mcp_focus` 1/4 honest-unavailable result from A10.~~ Done 2026-12-14: harness drift (A10).
6. Record an `s8` SEI run so Wave I has a measured outcome.
