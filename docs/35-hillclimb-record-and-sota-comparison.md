# 35 — Hill-Climb Record and SOTA Comparison

Status: record as of 2026-12-13 (`main` at `d72ad44`, `pleb 1.0.0-rc.3`; measurements in A10 used a release binary built at `dedcac7`, `1.0.0-rc.2`).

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
- `pleb_mcp_focus` scored 9/9 answerable at 4,000 tokens with 0 false-usable, but only 1/4 on the unavailable cases: three returned short error payloads that the harness did not recognise as honest. Whether that is harness drift or an MCP error-shape gap was not investigated here.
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

---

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
| Article body extraction | Scrapinghub benchmark: rs_trafilatura 0.970, Trafilatura 0.958, Readability.js 0.947 F1 | **Measured: 0.862** (A11) — moved out of "unmeasured"; 0.108 behind the leader, all of it precision |
| Mixed-page extraction incl. code and tables | WebMainBench: Trafilatura code-block score 0.18, table score 0.12 on the fine-grained subset | None |
| Unblock rate without evasion | Wick Cronet-only 17/25 | None recorded (`tests/unblock_canary_tests.rs` exists; no published rate) |
| Live head-to-head vs Jina Reader and Firecrawl | — | Harness track exists, not run |
| Search answer quality | AIMultiple: Parallel 87.0%, Exa 82.6%, Brave 77.9%, Tavily 70.6% ([page](https://aimultiple.com/agentic-search)) | None; `pleb` federates these providers, so its ceiling is theirs |

### B3. Assessment

`pleb` is at or beyond the state of the art on the properties it chose to compete on: custody, honest failure, context economy for agents, citation integrity, and engineering rigor. The evidence for that is internal (ratchet corpus, SEI, sealed holdout) plus the one external observation that its distinguishing features have no documented equivalent elsewhere.

On article-body extraction it is measurably behind: F1 0.862 against 0.970 for the best deterministic extractor on the Scrapinghub benchmark (A11), level with `dom_smoothie` and below Readability.js. The deficit is boilerplate retained after and before the article on news pages, not lost content. Mixed-page extraction and unblock rate remain unscored on any external benchmark.

### B4. Next hills, in order of evidential value

1. Close the article-precision gap found in A11. Capture the worst news pages (trailing related-article blocks, footers, wrong-article selection) as `frontier` fixtures and climb them structurally; re-score after each wave. Done: first score recorded (0.862). Target: Readability.js parity (0.947) first, then 0.96.
2. Score it on WebMainBench's fine-grained subset, where code and table fidelity are graded and heuristic extractors are weakest. This is where the ratchet corpus predicts an advantage.
3. Run the live track of `bench/task_eval` against Jina Reader and Firecrawl and record the result.
4. Publish a no-evasion unblock rate from the canary set, stated beside Wick's Cronet-only figure.
5. Resolve the `pleb_mcp_focus` 1/4 honest-unavailable result from A10.
6. Record an `s8` SEI run so Wave I has a measured outcome.
