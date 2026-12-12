# `pleb` SREP01 Ranked Ergonomics Improvement Specification

- **Run ID**: `srep01` (`pleb 0.10.0`, `16` grounded research tasks across `8` CLI + `1` MCP workers, `279` non-help calls)
- **Baseline SEI**: **`42.27 / 100`** (`D1=15.00/15`, `D2=6.67/20`, `D3=2.50/15`, `D4=4.02/15`, `D5=1.58/15`, `D6=6.00/10`, `D7=6.50/10`; Gates A & B PASS)
- **Target SEI (Post Tier 1 / Tier 1+2 / Tier 1+2+3)**: **`~64.4`** / **`~80.0`** / **`~91–95 / 100`**
- **Design Bar**: Zero single-site hacks (`data/site-rules.json` untouched), strict Subtraction-Pass minimalism, `ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B` (with 1,024-byte JSON-RPC `id`), fail-closed public-capture/privacy custody, zero CAPTCHA/anti-bot evasion, and `README.md` / `README-FULL.md` parity.

---

## 1. Executive Summary & Projected SEI Lift Model

All projections below use the exact piecewise scoring curves verified in `docs/21-swarm-research-ergonomics-protocol.md` §4 and `/tmp/pe-srep01/scorecard.json` against SREP01's observed denominators (`279` non-help calls, `79` audited friction calls, `4` blowups `>40 KiB`, `113.5 KiB` median/task, `26.0/41` clean-usable sources, `21.0/38` 1-step recoveries, `27/83` follow-up cache hits).

| Dimension | Max | `srep01` Baseline | Post Tier 1 (Quick Wins) | Post Tier 1+2 (Frontier Batch) | Post Tier 1+2+3 (Cross-Seam) | Primary Drivers |
|---|---:|---:|---:|---:|---:|---|
| **D1** First-Try Accuracy | 15 | **15.00** (98.9%) | **15.00** (+0.0) | **15.00** (+0.0) | **15.00** (+0.0) | Preserve 99%+ via flag/help parity |
| **D2** Efficiency & Friction | 20 | **6.67** (28.3%) | **11.00** (+4.3) | **14.70** (+3.7) | **17.80** (+3.1) | Cut friction `79/279` → `~52` → `~36` → `~22/279` |
| **D3** Context Economy | 15 | **2.50** (4 blowups) | **5.50** (+3.0) | **7.00** (+1.5) | **13.30** (+6.3) | Blowups `4` → `3` → `3` → `0`; median `113.5` → `~28 KiB` |
| **D4** Extraction Fidelity | 15 | **4.02** (26.0/41) | **7.00** (+3.0) | **13.70** (+6.7) | **14.50** (+0.8) | Clean-usable `63.4%` → `73.2%` → `91.5%` → `~94%` |
| **D5** Failure Clarity & 1-Step Recovery | 15 | **1.58** (21.0/38) | **10.90** (+9.3) | **13.90** (+3.0) | **14.80** (+0.9) | 1-step recovery `55.3%` → `84.2%` → `92.1%` → `~96%` |
| **D6** Swarm Concurrency & Shared State | 10 | **6.00** (32.5% hit) | **6.00** (+0.0) | **6.50** (+0.5) | **9.20** (+2.7) | Kill CEF origin poisoning; follow-up cache hit `32.5%` → `~78%` |
| **D7** Discoverability & Surface Parity | 10 | **6.50** (MCP gaps) | **9.00** (+2.5) | **9.20** (+0.2) | **9.70** (+0.5) | Fix MCP `pleb_evidence` text + schema + CLI batch parity |
| **Composite SEI** | **100** | **42.27** | **~64.4** (**+22.1**) | **~80.0** (**+37.7**) | **~94.3** (**+52.0**, band `91–95`) | Remaining ceiling: fail-closed `Set-Cookie` origins & upstream YT `timedtext` |

### Top 5 Highest-Leverage Items (Ranked by SEI Lift / Engineering Effort)

1. **`T1-1` (`E-BUDGET/E-CUE/E-EXT`) — Heading Normalization + Plain-Text Multi-`--section` Warnings**: Fixes escaped numbered headings (`5\.` / `2\.`), inline backticks (`` `Allocator` ``), and silent exit-0 drops across 6/9 workers (~80 LOC; **+4.5–5.5 SEI**).
2. **`T1-2` (`E-EVID/E-CUE`) — Plain-Text `--verify-blob`, Exit-2 `[block_reason]` & Zero-Weakening `set_cookie` Recovery Hint**: Turns 10+ blind/silent failure paths into 1-step recoveries without weakening fail-closed privacy (~90 LOC; **+4.5–5.5 SEI**).
3. **`T1-3` (`E-PARITY/E-EVID/E-CUE`) — MCP `pleb_evidence` `content[0].text` + Compact `tools/list` Descriptions Within `9,216 B` Wire Cap**: Fixes blank `"Evidence search complete."` MCP responses, adds terse param hints + `initialize.instructions` inside the verified `482 B` wire headroom (with 1,024 B `id`), and aligns CLI `--help` + `--expect-sha256` alias (~130 LOC; **+3.5–4.0 SEI**).
4. **`T2-BATCH` (`E-EXT/E-ACQ/E-CUE`) — 10-Fixture Frontier Extraction & Classification Wave**: Eliminates `crates.io` inert-`<noscript>` false `incomplete_shell`, Supabase `sr-only`+`aria-hidden` cell erasure & `<div inert>`/`role="combobox"` false gates, DocBook `<object>` + standalone `.svg` 56.7 KiB XML dump, `raw_source` CSV/JSON bypass, HTML `<s>`/`<dl>`/`<form>`/HN/`data-lang`/`<figcaption>`, and PDF wrapfigure/title/empty-page bugs (**+15.6 SEI** across D2/D4/D5).
5. **`T3-1` & `T3-3` (`E-SWARM/E-ACQ/E-BUDGET/E-EVID`) — Origin-Wide `site-cache.json` CEF Poisoning + Cross-Strategy/MCP `page-cache` Reuse + Batch/Evidence/Focus Budgets**: Eliminates all remaining `>40 KiB` blowups (`219 KiB` rustdoc JSON, `63.4 KiB` & `44.1 KiB` CLI batch), lifts follow-up cache hit rate from `32.5%` to `~78%`, fixes RFC 7234↔9111 `evidence diff` root-`<h1>` collapse, and fixes `raw_source` `--focus` (**+13–14 SEI**).

---

## 2. Tier 1 — Quick Wins (Highest SEI Lift per LOC, Linear `main` Commits)

Execute sequentially on linear `main` (`AGENTS.md` Tier 1). Each item is self-contained, minimal, and testable offline.

### `T1-1`: Heading Escape Suppression, `--section` Normalization & Plain-Text Multi-`--section` Warnings
- **Root-Cause Code**: `E-BUDGET` / `E-CUE` / `E-EXT`
- **Verified Code Locations**:
  - `src/extract/html_markdown.rs:1351-1388` (`escape_markdown_text`) and `1442-1452` (`ordered_item_dot_index`): unconditionally escapes leading `N. ` as `N\. ` even inside `FrameKind::Heading(_)` (line `773`) and heading-nested `FrameKind::Anchor` (`<h2><a href="#section-2">2.</a>...`, `res-hostile-rfc9421.raw`, `res-docs-sqlite-wal.raw`), even though CommonMark ATX headings (`# 5. ...`) can never parse as ordered lists.
  - `src/extract/focus.rs:748-755` (`normalize_heading_label`): strips only `\\_` and `\\*`; misses `\\.`, `\\[`, `\\]`, `\\-`, `\\#`, inline code backticks (`` ` ``), and emphasis delimiters (`**`, `*`, `__`), causing `--section "5. Read-Only Databases"`, `--section "2. HTTP Message Components"`, and `--section "Allocator API"` (vs ``### `Allocator` API``) to fail.
  - `src/extract/mod.rs:963-982` (`finalize_document`, `AppliedSelection::MultiSection`): when some selectors match and others miss, `doc.warning` is never set and `return;` exits immediately; plain CLI (`src/main.rs:1056`, `1314`) therefore exits `0` with zero stderr warning. When all selectors miss (lines `969-976`), only `matches[0].warning` is surfaced (dropping misses `2..N`) and `doc.warning` remains `None`.
- **Minimalist Change**:
  1. In `src/extract/html_markdown.rs`, skip `ordered_item_dot_index` escaping when any active frame on the stack is `FrameKind::Heading(_)` (including spans/anchors inside headings).
  2. In `src/extract/focus.rs:748-755` (`normalize_heading_label`), unescape all CommonMark ASCII punctuation escapes (`\x` → `x`), strip inline code backticks and emphasis markers (`**`, `__`, `*`), and normalize whitespace case-insensitively before selector comparison.
  3. In `src/extract/mod.rs:963-982`, aggregate all unmatched selector warnings from `matches` into `doc.warning` (e.g., `"section(s) not matched: \"Foo\", \"Bar\" — use --outline to inspect headings"`) for both partial-miss and all-miss `MultiSection` results, so plain CLI stderr (`src/main.rs:1056`, `1314`) and JSON `warning` both report misses loudly.
- **Invariant Checks**: `ratchet == 1.000` (existing heading/outline corpus tests); zero change to `tools/list`; zero new CLI flags (Subtraction-Pass clean).
- **Expected `D1..D7` Lift**: `D2 +1.4`, `D4 +0.8`, `D5 +2.5` (**~+4.7 SEI**; fixes `res-docs`, `res-control-zeroskill`, `res-hostile`, `res-news`, `res-spa`, `res-evidence`).
- **Concrete Replay Verification**:
  - `cargo test --features cronet -- extract::focus extract::html_markdown` with unit tests for `# 5. Read-Only Databases`, `## [2.](#section-2) HTTP Message Components`, ``### `Allocator` API``, and multi-`--section` partial/total miss emitting non-empty `doc.warning` on stderr.
  - Replay: `pleb extract /tmp/pe-srep01/captures/res-docs-sqlite-wal.raw --url https://sqlite.org/wal.html --section "5. Read-Only Databases" --section "Nonexistent"` → returns Section 5 content AND prints `Warning: section not matched: "Nonexistent"` to stderr.

### `T1-2`: Plain-Text `--verify-blob`, Exit-2 `[block_reason]` Cue & Non-Weakening `set_cookie` Recovery Hint
- **Root-Cause Code**: `E-EVID` / `E-CUE`
- **Verified Code Locations**:
  - `src/evidence_command.rs:56-76` (`run_read`): plain-text path prints only `` `{result.citation}` `` and `print!("{}", result.content)` (dropping trailing `\n` on mid-line slices and ignoring `result.integrity` / `args.verify_blob`).
  - `src/main.rs:2647-2661` (`emit_cli_error`): emits `block_reason` only in `--json` mode; plain-text `eprintln!("error: {err}")` omits `block_reason`, forcing agents to inspect or retry exit-2 failures.
  - `src/policy/page_cache.rs:223-239` (`Display for PublicCaptureRefusal`) and `src/fetch/representation.rs:89`: `set_cookie` refusal prints bare `public capture refused (set_cookie): response set a cookie` under `kind: "invalid_input"` with zero recovery hint.
  - `src/evidence/citation.rs:242` (`parse_citation_handle`): fails with bare `invalid handle` without syntax grammar.
- **Minimalist Change**:
  1. In `src/evidence_command.rs:56-76`: when `result.integrity` is `Some(integrity)` (i.e. `--verify-blob` passed), print `Integrity: verified (blob sha256=<short>..., units=<status>)` to **stderr** (keeping stdout pure for piping) and ensure a trailing newline when `result.content` does not end with `\n`.
  2. In `src/main.rs:2647-2661`: when `err` is `FetchError::Challenge { block_reason, .. }`, append `[block_reason: {block_reason}; do not retry via pleb]` to plain-text stderr.
  3. In `src/policy/page_cache.rs:223-239` (or `src/evidence_command.rs` capture error rendering): append a single-line actionable hint on `PublicCaptureRefusal::SetCookie` / `UnsupportedVary` / `NoStore` without altering refusal semantics: `hint: to pin local bytes offline, run 'pleb fetch --raw <url> | pleb evidence import <collection> - --url <url> --content-type <mime>' (add --allow-mcp-exposure only if safe for MCP readers)`.
  4. In `src/evidence/citation.rs:242`: change error text to `invalid citation handle (expected 'cite:<collection>/<snapshot_id>#<locator>[@start..end]', e.g. 'cite:audit/ev_...#doc')`.
- **Invariant Checks**: **Fail-closed public-capture privacy 100% preserved** (`PublicCaptureRefusal` still refuses `Set-Cookie` unconditionally; no implicit cookie stripping); `untyped_error_matches == 0`; zero CAPTCHA evasion; `tests/evidence_tests.rs` & `tests/cli_tests/` updated only for improved diagnostic text if exact-string matched.
- **Expected `D1..D7` Lift**: `D2 +0.8`, `D5 +3.4` (**~+4.2 SEI**; resolves all `res-evidence` `set_cookie` blind turns, silent `--verify-blob`, and `res-hostile` exit-2 plain-text opacity).
- **Concrete Replay Verification**:
  - `pleb evidence read 'cite:e1/<id>#doc@0..20' --verify-blob` (against temp state dir) prints `Integrity: verified` on stderr and ends stdout with `\n`.
  - `pleb evidence capture e1 https://www.rfc-editor.org/rfc/rfc9111.html` still exits `1` (`invalid_input`, `set_cookie`) AND prints the `pleb fetch --raw ... | pleb evidence import ...` hint.
  - Challenge mock test verifies plain-text stderr includes `block_reason:` and exit code `2`.

### `T1-3`: MCP `pleb_evidence` `content[0].text`, Compact `tools/list` Hints Within `9,216 B` Wire Cap & Help/Flag Parity
- **Root-Cause Code**: `E-PARITY` / `E-EVID` / `E-CUE` / `E-FLAG`
- **Verified Code Locations**:
  - `src/mcp.rs:2808-2818` (`evidence_success`): when `budget.structured == true` (`2025-06-18`), emits literal `"Evidence search complete."` / `"Evidence list complete."` / `"Evidence diff complete."` / `"Evidence delete complete."` and `"Citation: {citation}"` (dropping unit summaries on `capture`), blinding MCP clients that render `content[0].text` without inspecting `structuredContent`.
  - `src/schema.rs:205-239` (`mcp_tool_definitions`) + `src/arguments/mod.rs:386-400` (`compact_tool_input`): strips ALL property descriptions for `Evidence` (`0/15`), `Search` (`0/8`), `Crawl` (`0/11`), `Map` (`0/7`), and `Extract` (`1/18`), and omits MCP `annotations`. **Verified wire budget constraint (`tests/cli_tests/schema.rs:1115-1150`)**: with a 1,024-byte JSON-RPC `id`, the full `tools/list` response is currently **`8,734 B`** (`7,710 B` catalog), leaving **`482 B` strict wire headroom** below `9,216 B` (and an explicit per-tool ratchet `evidence <= 940 B` at line `1148` and `tool.len() == 3` at line `1144`).
  - `src/mcp.rs:385` (`initialize` response): `instructions` mentions only `pleb_fetch`, omitting `pleb_evidence` (`--mcp-access` prerequisite), `pleb_extract`, `pleb_search`, `pleb_crawl`, `pleb_map`.
  - `src/cli.rs:253`: `mcp` subcommand summary omits `pleb_evidence`.
  - `src/arguments/document.rs:41-64`: leaks MCP-only `max_bytes` defaults (`262144/16000/12000/120000`) and snake_case `max_bytes` into CLI `pleb fetch --help`; omits `--section` repeatability/matching note.
  - `src/arguments/evidence.rs:44,92-107` & `src/arguments/fetch.rs:63`: CLI `--expect-sha256` drifts from MCP `expected_sha256`; `evidence read --help` omits `cite:<collection>/<id>#<locator>[@start..end]` format.
- **Minimalist Change**:
  1. In `src/mcp.rs:2808-2818` (`evidence_success`): render concise, bounded (`<= 8 KiB`) human/LLM-readable summaries in `content[0].text` for every action even when `structured == true`:
     - `search`: top hits formatted as `[1] <snippet_citation|citation> (<heading>) — <snippet>`
     - `capture`: `Citation: <doc_citation> (<unit_count> units; sha256=<short>...)` + first 12 section locators (`#sec:0 <heading>`)
     - `list`: collection/snapshot table with citations and byte counts
     - `diff`: added/removed/changed count + top changed citations with headings
     - `delete`: deleted snapshot ID + collection summary
  2. **Respecting the `482 B` wire budget (`< 9,216 B` with 1,024 B `id`)**:
     - Put rich cross-tool usage rules (including `pleb evidence init <col> --mcp-access read-only|read-write`, `cite:<col>/<id>#<locator>[@start..end]`, and batch `requests[]` rules) into `initialize.instructions` (`src/mcp.rs:385`) — **0 bytes** added to `tools/list`!
     - In `src/schema.rs:205-239`, tighten verbose top-level descriptions slightly to reclaim `~180 B`, then add ultra-terse descriptions ONLY on high-friction non-obvious params (`pleb_evidence`: `collection`, `citation`, `action`, `other_citation`, `query`; `pleb_search`: `mode`, `site`; `pleb_map`: `path_filter`; `pleb_fetch`: mention `pleb_evidence` requires CLI `--mcp-access`), keeping `tools/list` with a 1,024-byte `id` strictly `< 9,050 B` (safety margin `> 160 B` under `9,216 B`). Add compact MCP `annotations` (`readOnlyHint`/`idempotentHint`) only if total wire bytes remain `< 9,100 B`; otherwise defer `annotations` rather than risking the `9,216 B` ceiling. Update `tests/cli_tests/schema.rs:1117,1144-1148` ratchets accordingly while keeping the `assert!(bytes < 9216)` invariant untouched.
  3. In `src/arguments/document.rs`, `src/arguments/evidence.rs`, `src/arguments/fetch.rs`, `src/cli.rs:253`: fix CLI `--help` to use kebab-case flags and document `cite:<collection>/<id>#<locator>[@start..end]`, list `pleb_evidence` in `pleb mcp --help`, and accept `#[arg(long = "expect-sha256", visible_alias = "expected-sha256")]` (or hidden alias) so MCP-trained callers never hit flag drift.
- **Invariant Checks**: **`tools/list` response with 1,024-byte `id` strictly `< 9,216 B`** (`tests/cli_tests/schema.rs:1115`); `outputSchema` remains absent (`schema.rs:1143`); MCP confinement (`--mcp-access`) unchanged; `README.md`/`README-FULL.md` parity test passes (`tests/cli_tests/`).
- **Expected `D1..D7` Lift**: `D2 +0.5`, `D5 +1.2`, `D7 +2.5` (**~+4.2 SEI**; resolves all `res-control-mcp` parity gaps and `res-control-zeroskill` `--help` leaks).
- **Concrete Replay Verification**:
  - `cargo test --features cronet --test cli_tests schema::tools_list` passes with `bytes < 9216`.
  - MCP `pleb_evidence(action="search", ...)` under `protocolVersion: "2025-06-18"` returns matching citations and snippets in BOTH `structuredContent` AND `content[0].text`.

### `T1-4`: Feed Digest Bounding, Honest Truncation Counts & Atom Heading Demotion (`feed.rs`)
- **Root-Cause Code**: `E-BUDGET` / `E-EXT` / `E-CUE`
- **Verified Code Locations**:
  - `src/extract/feed.rs:513-519` (`parse_rss_channel`): sets `from_summary: content.is_none()`. When an RSS 2.0 feed puts multi-KB full HTML inside `<description>` with zero `<content:encoded>` (`res-news-cloudflare-changelog-rss.raw`: `1,616` items, `0` `<content:encoded>`), `from_summary` becomes `true`.
  - `src/extract/feed.rs:98-101` (`excerpt`): `if options.scope == ExtractionScope::Full || item.from_summary || body.len() <= MAX_FEED_EXCERPT_BYTES { return body; }` — skips the `500 B` digest cap whenever `from_summary == true`, causing a **`119 KiB` context blowup**!
  - `src/extract/feed.rs:65-73,331,426,474`: hardcodes `truncated: false` and silently drops items `51..1616` via `.take(MAX_FEED_ITEMS)` (`50`) without counting total entries or emitting any truncation cue.
  - `src/extract/feed.rs:272` (`clean_fragment_markdown`): does not demote inner `<h1>..<h4>` headings inside feed item HTML below the `## <Entry Title>` boundary, colliding with `--outline`/`--section` on Atom entries (Rust Blog).
- **Minimalist Change**:
  1. In `src/extract/feed.rs:98-101`, always enforce `MAX_FEED_EXCERPT_BYTES` (`500 B`, fence-safe) in `clean`/`article` scope regardless of `from_summary` (reserve untruncated entry bodies for `--scope full`).
  2. Count `total_entries` before `.take(MAX_FEED_ITEMS)` across RSS, Atom, and JSON Feed; when `total_entries > MAX_FEED_ITEMS`, set `truncated = true`, emit `warning = Some(format!("feed contains {total_entries} entries; showing latest {MAX_FEED_ITEMS}"))`, and render `_Showing {shown} of {total_entries} entries._` in Markdown.
  3. In `clean_fragment_markdown`, demote inner ATX headings by +2 levels (clamped to `######`, reusing `demote_pdf_page_headings` logic or shared helper in `src/extract/markdown.rs`) so entry boundaries stay `##`.
- **Invariant Checks**: `ratchet == 1.000`; zero new flags; eliminates 1 of SREP01's 4 `>40 KiB` blowups immediately (`119 KiB` → `~18 KiB`).
- **Expected `D1..D7` Lift**: `D3 +2.5`, `D4 +0.8`, `D5 +0.6` (**~+3.9 SEI**).
- **Concrete Replay Verification**:
  - `pleb extract /tmp/pe-srep01/captures/res-news-cloudflare-changelog-rss.raw --url https://developers.cloudflare.com/changelog/rss/index.xml --content-type application/rss+xml` → `stdout <= 25 KiB`, `truncated: true`, stderr/body reports `Showing 50 of 1616 entries`.
  - `pleb extract /tmp/pe-srep01/captures/res-news-rust-blog-atom.raw --url https://blog.rust-lang.org/feed.xml --content-type application/atom+xml --outline` → all entry titles at `##`, inner headings at `###`+.

### `T1-5`: Sniffing & Transcript Quick Fixes (`.vtt`/`.srt` `octet-stream` Exemption, Periodic `[mm:ss]` Markers, `.json`/`.ndjson` under `text/plain`)
- **Root-Cause Code**: `E-EXT` / `E-ACQ`
- **Verified Code Locations**:
  - `src/extract/mod.rs:1089` (`detect_binary_content_bounded`): flags `application/octet-stream` as binary BEFORE inspecting `WEBVTT` magic bytes or `.vtt`/`.srt` URL extension, causing exit `5` on `video.fosdem.org/*.vtt` (`res-spa-fosdem-rust-vmm.raw`).
  - `src/extract/transcript.rs:91-94` (`clean_transcript_text`): discards 100% of cue timestamps instead of retaining periodic `[mm:ss]` anchor markers in `clean` mode.
  - `src/extract/mod.rs:414-431` (`effective_data_format`): sniffs `.csv`/`.tsv` under `text/plain` (`raw.githubusercontent.com`), but omits `.json`, `.ndjson`, and `.jsonl`, causing `raw.githubusercontent.com/.../*.json` (`res-papers-raw-github-json.raw`) to dump raw minified/indented text instead of structured JSON `## Summary` + tables.
- **Minimalist Change**:
  1. In `src/extract/mod.rs:1089`: before returning `BinaryMagic` for `application/octet-stream`, check `sniff_transcript_format(bytes, url)` (requires UTF-8 text with `WEBVTT` header or valid SRT cue block `1\n00:00:00,000 --> ...` + `.vtt`/`.srt` path) — strictly text-verified so genuine binary files under `octet-stream` still fail exit `5`.
  2. In `src/extract/transcript.rs:91-94`: in `clean`/`article` scope, emit compact `[mm:ss]` markers whenever elapsed cue time advances by `>= 60s` (or at speaker changes), preserving scannability without raw cue spam.
  3. In `src/extract/mod.rs:421-429` (`effective_data_format`): extend `text/plain` path-extension sniffing to `.json` → `DataFormat::Json` and `.ndjson`/`.jsonl` → `DataFormat::Ndjson` (only when trimmed first byte is `{`/`[` so non-JSON `.json` error pages fall back safely).
- **Invariant Checks**: All inline binary magic-byte ratchet cases (`tests/corpus_evaluation.rs:1015-1040`, PNG/PDF/ZIP/GZIP/ELF/WASM/arbitrary `octet-stream` with NUL bytes) still fail exit `5`; `ratchet == 1.000`.
- **Expected `D1..D7` Lift**: `D2 +0.5`, `D4 +1.4`, `D5 +0.4` (**~+2.3 SEI**).
- **Concrete Replay Verification**:
  - `pleb extract /tmp/pe-srep01/captures/res-spa-fosdem-rust-vmm.raw --url https://video.fosdem.org/2025/talk.vtt --content-type application/octet-stream` → exits `0`, extracts clean transcript with `[00:00]` / `[01:00]` markers.
  - `pleb extract /tmp/pe-srep01/captures/res-papers-raw-github-json.raw --url https://raw.githubusercontent.com/org/repo/main/data.json --content-type "text/plain; charset=utf-8"` → emits `## Summary` + `Format: JSON`.

### `T1-6`: `pleb map` / `pleb crawl` Canonicalization, Seed Filter Parity & Sitemap Honesty (`crawl.rs`)
- **Root-Cause Code**: `E-ACQ` / `E-CUE` / `E-BUDGET`
- **Verified Code Locations**:
  - `src/crawl.rs:1250,1477,841`: `listed_urls` deduplicates via `normalize_crawl_url` (which strips `#fragment`), but `discovered.push(link.to_string())` and `CrawlPage.url` store the unstripped `#fragment` URL (`https://docs.python.org/3/library/asyncio.html#module-asyncio`), and `map` pushes the seed URL at line `1250` unconditionally even when it violates `--path-filter`.
  - `src/crawl.rs:1288-1335`: when sitemap yields fewer URLs than `limit` (`100`), `map` silently falls through into up to `20` live HTML fetches (`pages_attempted: 20`) instead of honoring sitemap completeness or reporting why it switched to HTML crawl; conversely, when sitemap hits `--limit 100`, `fetch_sitemap` (lines `1661-1681`) breaks mid-alphabet (`a..c`) without reporting total matching sitemap entries or prefix distribution.
  - `src/crawl.rs:1610-1615`: increments `sitemaps_fetched += 1` BEFORE checking `r.status < 400`, reporting `sitemaps_fetched: 1` on a 404 `/sitemap.xml` probe.
  - `src/crawl.rs:534`: `urls_discovered` starts at `0` (excluding seed), making `pages: [seed]` report `urls_discovered: 0` when `pages_attempted: 1`.
- **Minimalist Change**:
  1. Strip `#fragment` on canonical stored URLs in `discovered.push(...)`, `admit_map_links`, `enqueue_discovered_links`, and `CrawlPage.url` (using a `without_fragment(&Url)` helper).
  2. In `map`, admit the seed into `discovered` only if `policy.allows_path(&final_url)` (still using seed links to discover filtered children).
  3. Move `sitemaps_fetched += 1` to AFTER `r.status < 400` and valid XML decode (line `1620`).
  4. In `fetch_sitemap`: continue scanning remaining `<loc>` entries in the already-fetched XML to count `total_sitemap_matches` (zero extra network calls), and when `stop_reason == ResultLimitReached`, include `sitemap_total_matching` + a 1-line cue (`showing first 100 of N sitemap URLs; narrow with --path-filter <prefix> or raise --limit`).
  5. When `from_sitemap > 0` and all sitemap XMLs completed without hitting `limit`, skip the redundant 20-page HTML fallback loop unless `--no-sitemap` was set (or add a concise stderr/header note only when HTML discovery runs after 0 sitemap results).
- **Invariant Checks**: `ratchet == 1.000`; `AuthenticatedRuntime` single-origin pinning (`crawl.rs:498-511,1223-1240`) untouched; `tools/list` byte budget unchanged (zero new MCP params required).
- **Expected `D1..D7` Lift**: `D2 +0.8`, `D5 +0.8` (**~+1.6 SEI**; fixes `res-explore` map/crawl friction).
- **Concrete Replay Verification**:
  - `cargo test --features cronet -- crawl` verifying: (a) `#frag` stripped from `urls[]`, (b) seed `/index` excluded from `urls[]` under `--path-filter /docs/`, (c) 404 `/sitemap.xml` yields `sitemaps_fetched == 0`, (d) 250-entry sitemap with `--limit 100` reports `250` total matching URLs without extra HTTP fetches.

### `T1-7`: Loud YouTube Resource Cue & 0-Byte Timedtext Warning (Pre-Tier-3 Stopgap)
- **Root-Cause Code**: `E-CUE` / `E-ACQ`
- **Verified Code Locations**:
  - `src/fetch/resources.rs:59-74` (`format_resource_cue_with_details`): prints `pass --resources manifest or --stage-resources <ids>` even when `ResourceKind::Transcript` is present, omitting `--resources transcripts`.
  - `src/fetch/resources.rs:506-517` (`enrich_transcript_resources`): when `/api/timedtext` returns HTTP `200` with `0` bytes (`doc.content.trim().is_empty()`), silently `continue`s with `exit 0` and `warning: None`!
  - `skills/pleb/SKILL.md:40`: claims chapters come from `ytInitialPlayerResponse` (inaccurate until `T3-2` lands).
- **Minimalist Change**:
  1. In `src/fetch/resources.rs:59-74`, when any `ResourceKind::Transcript` exists in `resources`, print `pass --resources transcripts, --resources manifest, or --stage-resources <ids>`.
  2. In `src/fetch/resources.rs:506-517`, if `--resources transcripts` fetched a track URL and received HTTP 200 with empty/whitespace body, record an explicit `warning` (`"transcript track returned empty body (HTTP 200, 0 bytes); upstream may require an interactive browser session"`) instead of silently swallowing it.
- **Invariant Checks**: Zero CAPTCHA/anti-bot bypass; `untyped_error_matches == 0`; `ratchet == 1.000`.
- **Expected `D1..D7` Lift**: `D2 +0.3`, `D5 +0.8` (**~+1.1 SEI**; prevents agents from retrying 0-byte YouTube captions 3+ times blindly).
- **Concrete Replay Verification**:
  - Unit/mock test in `src/fetch/resources.rs` serving HTTP 200 `""` for a transcript track asserts `warning.is_some()` mentioning empty body and cue string includes `--resources transcripts`.

### `T1-8`: Telemetry Harness Interleaving & Attribution Fix (`pleb_trace.py`) + Atomic CLI Stderr Flush
- **Root-Cause Code**: `E-CUE` (Measurement / Harness Integrity)
- **Verified Code Locations**:
  - `bench/ergonomics/pleb_trace.py:316-350`: spawns two concurrent reader threads (`t_out`, `t_err`) writing to `sys.stdout.buffer` and `sys.stderr.buffer` with zero lock; whenever a caller merges streams (`2>&1`, `os.path.sameopenfile(1, 2)`), OS writes tear mid-line (`Status: 200 | Strategy: cronet\n# Title` corrupted by interleaved `Warning:` / `Cached:`).
  - `bench/ergonomics/pleb_trace.py:85-90` (`extract_urls`): scans argv tokens starting with `http://`/`https://` without skipping values of `--referer` (and `--url` in `evidence import`), misattributing `--referer` as a fetched target URL.
  - `bench/ergonomics/pleb_trace.py:372-380`: `stderr_head[:600]` clips `Cached: true` on multi-warning responses, under-reporting cache hits in `score_traces.py`.
  - `src/main.rs:1052-1082,1277-1326`: emits metadata header lines via separate `eprintln!` calls (multiple `write(2)` syscalls), amplifying tearing under `2>&1`.
- **Minimalist Change**:
  1. In `bench/ergonomics/pleb_trace.py`: detect `os.path.sameopenfile(1, 2)` and buffer stderr (or guard `sys.stdout.buffer`/`sys.stderr.buffer` with a `threading.Lock` flushing stdout before stderr on process exit); skip option values following `--referer` / `--origin` in `extract_urls`; parse `Cached: true` from the full stderr buffer into `record["cached_header"]` before truncating `stderr_head[:600]`.
  2. In `src/main.rs:1052-1082,1277-1326`: assemble the metadata cue block into a single `String` and emit it in one `eprint!("{block}")` call, flushing stdout/stderr cleanly in deterministic order.
- **Invariant Checks**: Zero behavioral change to exit codes or JSON schema; improves SREP02 measurement fidelity (`score_traces.py` mechanical vs audited gap).
- **Expected `D1..D7` Lift**: Eliminates `2>&1` corrupted stdout/stderr across all workers and fixes `score_traces.py` cache/URL telemetry drift (**+0.5 SEI** effective clarity + clean SREP02 baseline).
- **Concrete Replay Verification**:
  - Run `python3 bench/ergonomics/pleb_trace.py fetch -v https://example.com 2>&1` 20× in a loop → 0 torn lines; `pleb_trace.py fetch --referer https://ref.example https://target.example` logs only `https://target.example` in `urls`.

---

## 3. Tier 2 — Frontier Fixture & Extraction Batch (3-Worker `/swarm`)

Per `AGENTS.md` Tier 2: **Generator–Verifier separation** (`corpus-verifier` owns `tests/corpus/frontier_*.html` + `tests/corpus_evaluation.rs`, `author` climbs `frontier` → `ratchet` in `src/`, `shepherd` rebases linearly, runs Subtraction Pass, installs binary). Every candidate below is `< 15 KB`, sanitized from verified `/tmp/pe-srep01/captures/*.raw` bytes, solves a **general HTML5/ARIA/HTTP/PDF pattern** (zero single-site rules), and includes an **inverse false-positive guard**.

### `T2-1`: `frontier_hydrated_soft404_inert_noscript.html` — Post-CEF Inert `<noscript>` vs. Hydrated `<main>` + `<header>` `<h1>` Leakage + Plumbing XHR Noise
- **Root-Cause Code**: `E-ACQ` / `E-EXT` / `E-CUE`
- **Source Capture**: `/tmp/pe-srep01/captures/res-hostile-crates-soft404-cef.raw` (21.7 KiB → sanitize to `~3.5 KB` preserving `<noscript>For full functionality... enable JavaScript.</noscript>`, `<header>...<h1 class="hero-title">Registry</h1><form role="search">...</form></header>`, `<main><h1>Crate "nonexistent" not found</h1><p>Error message...</p></main>`).
- **Verified Code Locations**:
  - `src/policy/classify.rs:186-204,419-465` (`classify_response_with_headers`, `detect_js_shell_with_parsed_lower`) & `src/fetch/acquire.rs:2612-2667` (`classify_rendered_result`): runs raw full-HTML substring scan (`lower.contains("necessary to enable javascript")`) on post-CEF hydrated DOM, matching inert `<noscript>` text whenever hydrated `<main>` prose is `< 600 B` (short 404 / error pages).
  - `src/extract/dom.rs:1348` (`prune_dom`): keeps `<header>` whenever `has_h1_descendant(node)` is true, even when a sibling `<main>` landmark exists with its own content/heading — leaking site-wide search bar, logo, and nav chrome into `--scope clean`.
  - `src/transport/reveal.rs:38-60,190-260` (`NOISE_DATASET_SEGMENTS`, `NOISE_DATASET_FILENAMES`, `filter_and_index_xhr_datasets`): classifies framework plumbing XHRs (`/_app/version.json`, `/api/v1/site_metadata`) as `ResourceSalience::High`.
- **General Structural Fix**:
  1. In `src/policy/classify.rs:419-465`: exclude `<noscript>`/`<script>`/`<template>` subtrees when scanning for JS-enablement phrases AFTER rendering (or check whether `<main>`/`<article>`/`[role="main"]` already contains visible non-chrome heading/prose `>= 30 B` in `classify_rendered_result`).
  2. In `src/extract/dom.rs:1348`: prune `<header>` in `clean`/`article` scope if a sibling `<main>` or `<article>` exists AND `<header>` is site chrome (contains `<nav>` or `<form role="search">` or `>= 3` nav links and `< 120 B` non-link prose), even when `<header>` wraps a brand `<h1>`.
  3. In `src/transport/reveal.rs:38-60`: add general framework-plumbing stems (`version.json`, `build-manifest.json`, `site_metadata`, `config.json`, `/_app/`, `/_next/static/`) to `NOISE_DATASET_*` (or demote small `< 512 B` config JSONs to `Medium`).
- **Inverse False-Positive Guard**: Fixture with a genuine unhydrated JS shell (`<div id="root"></div><noscript>Please enable JavaScript</noscript>`) STILL classifies `incomplete_shell`; fixture with an `<article><header><h1>Real Article Title</h1><p>By Alice</p></header><p>Body...</p></article>` (no site `<nav>`/`search` form, `<header>` inside `<article>`) PRESERVES its `<h1>`.
- **Invariant Checks**: `ratchet == 1.000` (`ratchet_js_shell.html` passes); `untyped_error_matches == 0`.
- **Expected `D1..D7` Lift**: `D2 +0.8`, `D4 +1.1`, `D5 +1.2` (**~+3.1 SEI**).
- **Replay Verification**: `cargo test --test corpus_evaluation` + `pleb extract /tmp/pe-srep01/captures/res-hostile-crates-soft404-cef.raw --url https://crates.io/crates/nonexistent_crate_xyz_999999` returns `Crate ... not found` with zero `<header>` search bar and `content_outcome != incomplete_shell`.

### `T2-2`: `frontier_table_sr_only_inert_combobox.html` — Cell `sr-only`+`aria-hidden` Recovery, `<div inert>` Disclosure Rescue & `role="combobox"` Non-Disclosure Guard
- **Root-Cause Code**: `E-EXT` / `E-CUE` / `E-ACQ`
- **Source Capture**: `/tmp/pe-srep01/captures/res-spa-supabase-pricing.raw` (411 KiB → sanitize to `~6 KB` preserving: (a) `<td><svg aria-hidden="true">...</svg><span class="sr-only">Included in free</span></td>`, (b) `<div class="relative"><div inert="" class="... max-h-50"><table>...Compute Add-ons...</table></div><button aria-expanded="false">Show pricing breakdown</button></div>`, and (c) `<button type="button" role="combobox" aria-controls="radix-list" aria-expanded="false">Free</button>`).
- **Verified Code Locations**:
  - `src/extract/dom.rs:1256,1363,1373-1379,3027-3055`: detaches BOTH `aria-hidden="true"` `<svg>` AND `has_sr_only_class` `<span>` inside `<td>`/`<th>`, emptying every checkmark/boolean cell in modern Tailwind/Radix tables.
  - `src/extract/dom.rs:1347,1799` & `src/extract/ui_gates.rs:812-832,1708-1765`: `el.attr("inert").is_some()` is `HardExcluded` and detached before `is_rescued`; `resolve_disclosure_targets` requires `aria-controls` and misses a sibling `<div inert>` container paired with `<button aria-expanded="false">` (forcing a slow CEF round-trip instead of zero-network `--reveal disclosures`).
  - `src/extract/ui_gates.rs:1482-1495`: `<button role="combobox" aria-expanded="false">` without `aria-haspopup` is misclassified as a `Disclosure` gate, leaving a stale `UI-Gated: 1 unmounted disclosure ("Free")` warning even after `--reveal all`!
- **General Structural Fix**:
  1. In `src/extract/dom.rs:1373-1379`: inside a `<td>`/`<th>` cell, preserve a short (`<= 64 B`) `sr-only` / `visually-hidden` node when the enclosing cell has NO other visible non-`sr-only`, non-`aria-hidden` text (`!cell_has_non_svg_visible_text(cell)`), directly generalizing `extract_cell_svg_label`.
  2. In `src/extract/ui_gates.rs:1482-1495`: exclude `<button>` elements whose explicit ARIA `role` is an input/picker widget (`combobox`, `listbox`, `menuitem`, `menuitemcheckbox`, `menuitemradio`, `option`, `switch`, `spinbutton`, `slider`) from `disclosure_buttons` (even if `aria-haspopup` is omitted).
  3. In `src/extract/dom.rs:1347,1799` & `src/extract/ui_gates.rs:1708-1765`: classify `inert` on non-dialog/non-boilerplate elements inside content landmarks as `StructuralDisclosureHidden` (still pruned by default when `reveal == None`, so hidden junk never leaks!), and in `resolve_disclosure_targets` allow a strict fallback when `aria-controls` is absent: an immediately preceding or following sibling element within the same non-landmark wrapper that has `inert` or `hidden` and `structural_text_bytes >= 32`. Also add `el.hasAttribute("inert")` to `isStructHiddenInDom` in `cef/reveal_script.js:235-247`.
- **Inverse False-Positive Guard**:
  - `sr-only` skip-links / decorative icon labels outside empty `<td>`/`<th>` cells (or inside cells that ALREADY have visible text like `$25 <span class="sr-only">per month tooltip</span>`) remain pruned.
  - Background `inert` page shell behind an open `<dialog open>` stays excluded (only `<div inert>` paired with a visible `<button aria-expanded="false">` inside a shared non-landmark wrapper is rescuable).
  - Genuine `<button aria-expanded="false" aria-controls="faq-1">FAQ</button>` disclosures remain detected.
- **Invariant Checks**: `ratchet == 1.000`; `ui_gates.rs` deterministic `g_<8hex>` IDs preserved.
- **Expected `D1..D7` Lift**: `D2 +1.0`, `D4 +1.5`, `D5 +1.5`, `D6 +0.3` (**~+4.3 SEI**).
- **Replay Verification**: `pleb extract` on `frontier_table_sr_only_inert_combobox.html` renders `| Included in free |` without `--reveal`, reports `in_dom` (not `unmounted`) for `"Show pricing breakdown"`, emits ZERO `UI-Gated` cue for `role="combobox"` `"Free"`, and recovers the Compute Add-ons table with zero-network `--reveal disclosures`.

### `T2-3`: `frontier_css_grid_matrix.html` — ARIA/CSS-Grid Tabular Matrix Preservation & Honest Icon-Only Cell Handling
- **Root-Cause Code**: `E-EXT`
- **Source Capture**: `/tmp/pe-srep01/captures/res-spa-vercel-pricing.raw` (1.29 MB → sanitize to `~5 KB` preserving `[role="grid"]`/`[data-grid]` + `[role="row"]`/`[data-grid-cell]` structure with labeled columns `Hobby`, `Pro`, `Enterprise`, text cells, empty cells, and accessible-icon vs bare-SVG cells).
- **Verified Code Locations**: `src/extract/dom.rs:2961-3055` (`extract_cell_svg_label`) and `src/extract/html_markdown.rs` (only converts HTML `<table>` into GFM pipe tables; ARIA `role="grid"`/`role="table"` with `role="row"`/`role="columnheader"`/`role="gridcell"`/`role="cell"` flattens into disconnected vertical lines).
- **General Structural Fix**:
  1. In `src/extract/html_markdown.rs` + `src/extract/dom.rs`: recognize **WAI-ARIA standard** `role="table"` / `role="grid"` / `role="treegrid"` containers whose direct/grouped descendants use `role="row"` + `role="columnheader"`/`role="rowheader"`/`role="cell"`/`role="gridcell"` (2..12 columns, `>= 2` rows) and render them as GFM pipe tables, applying the same `extract_cell_svg_label` + empty-cell `sr-only` rule (`T2-2`) to `role="cell"`/`role="gridcell"`.
  2. For non-ARIA CSS grids that expose explicit column metadata (`data-plan` / `data-column` / `aria-colindex`), emit concise inline `Feature: ColA=val, ColB=val` grouping ONLY when uniform `data-grid` row/column cardinality (`>= 2` rows × `3..8` cells) holds.
  3. **Explicit Anti-Hack Boundary**: When a `<svg>` cell has NO `aria-label`, NO `<title>`, NO `sr-only` sibling, and NO `data-icon`/`data-glyph` name (as in Vercel's bare `<svg data-slot="geist-icon"><path d="m15.56 4..."/></svg>`), do **NOT** hardcode SVG `d="..."` path heuristics — render `[icon]` (distinguishing non-empty icon cells from truly empty `<div></div>` cells!) so the agent sees presence vs absence honestly without brittle path guessing!
- **Inverse False-Positive Guard**: Multi-column marketing card grids (`display: grid` with long paragraphs `> 200 B` per cell or nested headings/lists) are NOT converted to pipe tables; bare decorative SVGs outside table/grid cells remain pruned.
- **Invariant Checks**: `ratchet == 1.000`; zero site-specific selectors or SVG path hashes.
- **Expected `D1..D7` Lift**: `D4 +0.8` (**~+0.8 SEI**).
- **Replay Verification**: `cargo test --test corpus_evaluation` verifies ARIA `role="grid"` renders as a GFM table AND non-empty icon-only grid cells render `[icon]` while empty cells stay blank.

### `T2-4`: `frontier_docbook_object_svg.html` + `frontier_standalone_svg_diagram.svg` — Embedded `<object type="image/svg+xml">` Indexing & Standalone `.svg` Diagram Extraction
- **Root-Cause Code**: `E-EXT` / `E-BUDGET` / `E-CUE`
- **Source Captures**:
  - `/tmp/pe-srep01/captures/res-papers-pg-storage-page-layout.raw` (29 KiB → sanitize to `~3 KB` preserving `<div class="figure"><p class="title">Figure 66.1. Page Layout</p><div class="mediaobject"><object type="image/svg+xml" data="pagelayout.svg" width="100%"></object></div></div>`).
  - `/tmp/pe-srep01/captures/res-hostile-sqlite-arch-svg.raw` (`56,741 B` LibreOffice SVG with `26` `<text>` elements + `91` `<path>` + `54` `<glyph>` → sanitize to `~6 KB` preserving `<text>` labels + `<path>`/`<glyph>` vector bulk).
- **Verified Code Locations**:
  - `src/extract/resources.rs:339-380` (`walk_for_resources`): indexes `<picture>`, `<img>`, `<track>`, `<a>`, and `citation_pdf_url`, completely ignoring `<object type="image/svg+xml" data="...">` and `<embed type="image/svg+xml" src="...">`.
  - `src/extract/html_markdown.rs`: ignores `<object>` completely, emitting an empty hole under `Figure 66.1. Page Layout`.
  - `src/extract/mod.rs:657,1103,1563` (`extract_document_parsed_inner`, `detect_binary_content_bounded`, `is_passthrough_non_html`): passes standalone `image/svg+xml` straight through as raw XML (`56.7 KiB` of `<path>` coordinates!) even though `src/extract/dom.rs:2832` ALREADY implements `extract_svg_diagram_summary`!
- **General Structural Fix**:
  1. In `src/extract/resources.rs:339-380`: index `<object data="...">` and `<embed src="...">` whose `type` is `image/svg+xml` (or URL ends with `.svg`) as `ResourceKind::Diagram`, `ResourceSalience::High`, inheriting enclosing `<figure>` / `.figure` caption as `label`.
  2. In `src/extract/html_markdown.rs`: emit `![<label|diagram>](<resolved_url>)` for `<object type="image/svg+xml" data="...">` (respecting `--no-images`).
  3. In `src/extract/mod.rs:657,1563`: for standalone `image/svg+xml` in `clean`/`article` scope, parse the SVG and run existing `extract_svg_diagram_summary` (`src/extract/dom.rs:2832`) to emit `# <title|SVG Diagram>` + extracted `<text>`/`<desc>` labels (plus a concise note `"Vector paths omitted; pass --scope full or --raw for raw SVG XML"`); keep full raw XML in `--scope full` and `--raw`.
- **Inverse False-Positive Guard**: Non-SVG `<object>` (e.g., `application/x-shockwave-flash`, empty `data=""`, tracking pixel `width="1"`) is ignored; standalone icon SVG with zero `<text>`/`<title>`/`<desc>` emits concise `[SVG graphic: no embedded text labels; pass --scope full for XML]` instead of 50 KiB `<path>` dump.
- **Invariant Checks**: `ratchet == 1.000`; reuses existing `extract_svg_diagram_summary` (minimal LOC, zero bloat); removes 56.7 KiB raw XML dump on `arch.svg`.
- **Expected `D1..D7` Lift**: `D3 +0.6`, `D4 +1.2`, `D5 +0.3` (**~+2.1 SEI**).
- **Replay Verification**:
  - `pleb extract /tmp/pe-srep01/captures/res-papers-pg-storage-page-layout.raw --url https://www.postgresql.org/docs/current/storage-page-layout.html --resources manifest` indexes `pagelayout.svg` (`kind: diagram`, `salience: high`) AND emits Markdown reference.
  - `pleb extract /tmp/pe-srep01/captures/res-hostile-sqlite-arch-svg.raw --url https://sqlite.org/images/arch.svg --content-type image/svg+xml` outputs `< 2 KiB` containing `"SQL Compiler"`, `"SQL Command Processor"`, `"Core"`, `"Interface"`, zero `<path d=`.

### `T2-5`: `frontier_html_semantics_form_del_dl.html` — `<form>/<select>` Chrome Pruning, `<s>`/`<del>` Strikethrough & `<dl>/<dt>/<dd>` Terms
- **Root-Cause Code**: `E-EXT` / `E-BUDGET`
- **Source Captures**:
  - `/tmp/pe-srep01/captures/res-docs-sqlite-wal.raw` (`<li><s>It is not possible to open read-only WAL databases...</s></li>`, `<div class=nosearch>...<form>...</form></div>`).
  - `/tmp/pe-srep01/captures/res-explore-sqlite-wal-checkpoint-v2.raw` (`<div class="searchmenu"><form><select><option>Search Documentation</option>...</select></form></div>`, `<dl><dt>SQLITE_CHECKPOINT_PASSIVE<dd>Checkpoint...</dl>`).
- **Verified Code Locations**:
  - `src/extract/dom.rs:1344-1346`: only strips `<form>` when `toolname` + `tooldescription` (WebMCP) are present; standard navigation/search `<form>` with `<select><option>` leaks into `--scope clean` (`Search Documentation Search Changelog...`).
  - `src/extract/html_markdown.rs:613-647,1533-1541`: `"s"`, `"del"`, `"strike"` have no `FrameKind` (erasing strikethrough deprecation semantics, causing factual misreads on superseded SQLite limitations!); `"dt"`/`"dd"` have no semantic formatting (terms merge with definitions visually).
- **General Structural Fix**:
  1. In `src/extract/dom.rs:1344-1346`: in `clean`/`article` scope, prune `<select>`/`<option>`/`<optgroup>`/`<datalist>` form controls AND prune `<form>` elements whose non-control prose is `< 80 B` and contain no `<table>`/`<pre>`/`<h1>..<h3>` (preserving substantive content wrappers mistakenly nested in ASP.NET/legacy `<form>` pages!). Also add `"searchmenu"`, `"search-form"`, `"searchbox"` to `BOILERPLATE_ATTR_PATTERNS` (`dom.rs:38-75`).
  2. In `src/extract/html_markdown.rs`: add `FrameKind::Strikethrough` for `<s>`, `<del>`, `<strike>` rendering GFM `~~...~~`; render `<dt>` as bold term (`**term**`) and `<dd>` as an indented/separated block paragraph (`\n\n: ` or clean paragraph break).
- **Inverse False-Positive Guard**: ASP.NET-style `<form id="aspnetForm"><main><h1>Full Article</h1><p>...500 B prose...</p></main></form>` is NEVER pruned (`contains_heading_or_landmark` + prose `>= 80 B` guard); empty `<s></s>` produces no stray `~~~~`.
- **Invariant Checks**: `ratchet == 1.000`; zero site-specific rules.
- **Expected `D1..D7` Lift**: `D3 +0.4`, `D4 +0.9` (**~+1.3 SEI**).
- **Replay Verification**: `pleb extract /tmp/pe-srep01/captures/res-docs-sqlite-wal.raw --url https://sqlite.org/wal.html` renders `~~It is not possible to open...~~` and omits `Search Documentation`; `wal_checkpoint_v2.raw` bolds `**SQLITE_CHECKPOINT_PASSIVE**`.

### `T2-6`: `frontier_hn_layout_table_navs.html` — Legacy Layout Table Unwrapping, Orphan Separator Cleanup & Multi-Author Extraction
- **Root-Cause Code**: `E-EXT` / `E-BUDGET`
- **Source Captures**:
  - `/tmp/pe-srep01/captures/res-hostile-hn-frontpage.raw` (`<table id="hnmain">` outer layout wrapper + `<span class="yclinks">Guidelines | FAQ | Lists...</span>`).
  - `/tmp/pe-srep01/captures/res-hostile-hn-thread.raw` (`<span class="navs"> | <a aria-hidden="true">next</a> <a class="togg">[–]</a></span>` → after `aria-hidden` pruning leaves orphaned `| | | | \[–\]`).
  - `/tmp/pe-srep01/captures/res-hostile-rfc9421.raw` (multiple `<meta name="author">` tags where only 1st/truncated author or nested heading anchors leak).
- **Verified Code Locations**:
  - `src/extract/dom.rs:3261-3301,3962-4003` (`is_nested_layout_table`, `is_hn_comment_layout_table`): unwraps `comment-tree` and nested tables, but leaves single-level presentation tables with `border="0"` + `cellspacing="0"` + spacer/rank cells (and footer link bars like `.yclinks`) or orphaned separator text inside `<span class="navs">` after `aria-hidden="true"` children are stripped (`dom.rs:1256`).
- **General Structural Fix**:
  1. In `src/extract/dom.rs`: after `prune_dom` detaches `aria-hidden="true"` children from a container `<span>`/`<div>`, if the remaining text of that inline container consists strictly of separator punctuation (`|`, `·`, `•`, `/`, `-`, whitespace) or short collapse toggles (`[-]`, `[–]`, `[+]`), detach the orphaned container as well!
  2. Extend `collect_link_density_prune_ids` (`dom.rs:1553-1594`) so a `<span>`/`<center>` footer link bar with `>= 5` short links (`avg <= 20 B`, `> 80%` link density, no prose sentences) is pruned even inside non-landmark legacy table pages.
  3. Verify `<meta name="author">` collection in `dom.rs` collects ALL distinct `<meta name="author">` values (RFC 9421 has 2 authors) and joins via existing `format_author_list` (`dom.rs:4005`).
- **Inverse False-Positive Guard**: Genuine GFM/HTML data tables with `<th>` or `<thead>` are NEVER unwrapped; inline prose spans containing `"foo | bar"` with real words are untouched.
- **Invariant Checks**: `ratchet == 1.000` (`ratchet_tables.html` passes).
- **Expected `D1..D7` Lift**: `D3 +0.3`, `D4 +0.6` (**~+0.9 SEI**).
- **Replay Verification**: `pleb extract /tmp/pe-srep01/captures/res-hostile-hn-thread.raw --url https://news.ycombinator.com/item?id=1` has zero `| | | | \[–\]` artifacts; `hn-frontpage.raw` omits `Guidelines | FAQ | Lists | API | Security`.

### `T2-7`: `frontier_code_data_lang_figcaption_feedlink.html` — `data-lang` / `data-language` Code Fences, `<figcaption>` Inline Spacing & `<link rel="alternate">` Feed Discovery
- **Root-Cause Code**: `E-EXT` / `E-CUE`
- **Source Captures**:
  - `/tmp/pe-srep01/captures/res-news-rust-1-100-0-blog.raw` (`<pre class="giallo ..."><code data-lang="rust">...</code></pre>` and `<link type="application/atom+xml" rel="alternate" href="https://blog.rust-lang.org/feed.xml" title="Rust Blog" />`).
  - `/tmp/pe-srep01/captures/res-news-cloudflare-changelog-rss.raw` (`<figcaption class="nb-code-title"><span class="nb-code-title-name">Edit zone setting</span><span class="nb-code-title-lang">bash</span></figcaption>` rendering as `Edit zone settingbash`).
- **Verified Code Locations**:
  - `src/extract/dom.rs:3386-3409` (`extract_lang_from_element`): ONLY inspects `el.attr("class")`, ignoring `data-lang`, `data-language`, and `data-code-language` (used by Giallo, Shiki, Expressive Code, Zola, Hugo, Starlight).
  - `src/extract/html_markdown.rs` (inline span rendering inside `<figcaption>`): adjacent `<span>` children with no intervening text node concatenate without a separator.
  - `src/extract/resources.rs:165-195` (`index_head_citation_pdf`): inspects `<head>` for `citation_pdf_url` only, ignoring `<head> <link rel="alternate" type="application/rss+xml|application/atom+xml|application/feed+json">`.
- **General Structural Fix**:
  1. In `src/extract/dom.rs:3386-3409` (`extract_lang_from_element`): check `data-lang`, `data-language`, and `data-code-language` attributes via `normalize_lang_token` before/after `class` tokens.
  2. In `src/extract/html_markdown.rs`: inside `<figcaption>`, if two adjacent child `<span>` elements both end/start with alphanumeric characters and have no whitespace text node between them, insert `" — "` or a single space `" "` (avoiding `Edit zone settingbash` while keeping inline formatting like `<span>foo</span><span>bar</span>` inside `<p>` untouched).
  3. In `src/extract/resources.rs:161`: index `<head> link[rel~="alternate"]` with RSS/Atom/JSON-Feed MIME types into `resources` (or metadata `feed_url` / `ResourceKind::Document` `Medium` salience so `Resources:` cue stays quiet unless `--resources manifest` is requested — zero noise on ordinary pages!).
- **Inverse False-Positive Guard**: `<code>` inside `<span>` word-splitting in `<p>` (`<span>un</span><span>known</span>`) is NOT space-inserted (scoped to `<figcaption>` metadata spans); `data-lang="not a valid lang!"` rejected by `normalize_lang_token`.
- **Invariant Checks**: `ratchet == 1.000` (`ratchet_fenced_code.html` passes).
- **Expected `D1..D7` Lift**: `D4 +0.5`, `D5 +0.2` (**~+0.7 SEI**).
- **Replay Verification**: `pleb extract /tmp/pe-srep01/captures/res-news-rust-1-100-0-blog.raw --url https://blog.rust-lang.org/2026/11/26/Rust-1.100.0/` outputs ```` ```rust ```` and ```` ```shellsession ```` fences AND discovers `feed.xml` under `--resources manifest`.

### `T2-8`: `frontier_raw_source_structured_data.html` (Unit + Integration Contract) — `raw_source` Structured Routing for `.csv`/`.tsv`/`.json`/`.ndjson`
- **Root-Cause Code**: `E-EXT` / `E-PARITY`
- **Source Capture**: `/tmp/pe-srep01/captures/res-papers-penguins-csv.raw` (`15.2 KiB` CSV via GitHub `/blob/` → `raw_source`) and `res-papers-raw-github-json.raw`.
- **Verified Code Locations**:
  - `src/policy/source.rs:244-279` (`classify_filename`): maps `.csv`/`.tsv` to `RawSourceKind::Code { language: None }` and `.json`/`.ndjson`/`.jsonl` to `RawSourceKind::Code { language: Some("json") }`.
  - `src/fetch/representation.rs:366-391` (`raw_forge_draft`): unconditionally calls `raw_code_draft` for `RawSourceKind::Code`, wrapping CSV/JSON in a giant raw code fence and completely bypassing `data::extract_structured_data_draft`!
- **General Structural Fix**:
  1. Add `RawSourceKind::StructuredData(DataFormat)` in `src/policy/source.rs:244-279` for `.csv`, `.tsv`, `.json`, `.ndjson`, `.jsonl`.
  2. In `src/fetch/representation.rs:366-391`, route `RawSourceKind::StructuredData(fmt)` to `extract::data::extract_structured_data_draft` (honoring `--scope full` and `--raw` verbatim bytes!).
- **Inverse False-Positive Guard**: `.rs`, `.py`, `.toml`, `.yaml`, `.md` stay on `RawSourceKind::Code` / `Markdown` unchanged; malformed `.json` on GitHub falls back gracefully via `render_malformed_fallback`.
- **Invariant Checks**: `ratchet == 1.000` (`structured_csv`/`tsv`/`ndjson` contracts in `tests/corpus_evaluation.rs:1091-1147`); `untyped_error_matches == 0`.
- **Expected `D1..D7` Lift**: `D4 +0.6` (**~+0.6 SEI**).
- **Replay Verification**: Fetching `https://github.com/mwaskom/seaborn-data/blob/master/penguins.csv` (or unit test on `raw_forge_draft`) produces `## Summary` + `## Table` instead of a 15 KiB raw ```` ``` ```` code fence.

### `T2-9`: Academic PDF Layout, Metadata Title & Empty Parent `## Page N` Pruning (`pdf_engine.rs`, `pdf.rs`, `focus.rs`)
- **Root-Cause Code**: `E-EXT` / `E-BUDGET`
- **Source Captures**: `/tmp/pe-srep01/captures/res-papers-attention-pdf.raw` (2.2 MB), `/tmp/pe-srep01/captures/res-papers-browsecomp-pdf.raw` (183 KB) → distilled into tiny synthetic PDF unit tests in `src/extract/pdf_engine.rs` (using existing `assemble_pdf` helper at line `1833`, zero multi-MB binary blobs in `tests/corpus/`!).
- **Verified Code Locations**:
  - `src/extract/pdf.rs:374,568-712` (`extract_pdf_worker`, `extract_pdf_in_worker`): hardcodes `ExtractedDocument::plain(None, ...)` → `title` is ALWAYS `null` on PDFs! Never reads PDF `/Info` `/Title` or largest-font Page 1 title block.
  - `src/extract/pdf_engine.rs:1596-1653,1692-1747` (`find_vertical_column_gutter`, `group_region_into_lines`):
    - `find_vertical_column_gutter` requires `left_width >= 0.22 * page_width && right_width >= 0.22 * page_width` across the FULL vertical band, so a narrow side-by-side `wrapfigure` or inset diagram beside prose merges right across the same `y`-line!
    - `group_region_into_lines` joins spans on the same `y` with a single space regardless of large horizontal gaps (`> 3 * font_size`), flattening sparse tables and merging unrelated side-by-side figure labels with prose; rotated axis labels (`tm` with `|b| > |a|`) have identical `x` and differing `y`, shredding 1-char lines vertically.
    - `classify_heading_level` (`pdf_engine.rs:1806-1827`) promotes bold/larger-font table headers and figure axis labels into `###` Markdown headings, polluting `--outline`.
  - `src/extract/focus.rs:464-490` (`focus_document`): emits empty parent `## Page N` headings even when zero child content under that page scored `> 0`.
- **General Structural Fix**:
  1. **PDF Title**: In `src/extract/pdf_engine.rs`, read `/Info` `/Title` (decoded via existing `decode_pdf_text_string`), falling back to the largest-font non-boilerplate heading on Page 1; propagate `title: Option<String>` in `PdfWorkerResponseMeta` to `ExtractedDocument` (`pdf.rs:374`).
  2. **Rotated & Side-by-Side Span Hygiene**: Track span orientation (`is_vertical = tm.0[1].abs() > tm.0[0].abs() * 2.0`) in `PageTextExtractor::show_bytes` (`pdf_engine.rs:1308`), grouping vertical axis spans along shared `x` instead of shredding them into 1-letter rows; in `group_region_into_lines` (`1726-1731`), when `sp.x0 - prev_x1 > (sp.font_size * 3.0).max(24.0)` across `>= 3` consecutive rows with aligned column `x`-starts, emit tab/pipe-separated columns instead of single-space prose gluing.
  3. **Tighter Heading Promotion**: In `classify_heading_level` (`1806-1827`), reject lines with `< 2` letters, pure numeric/math tokens, or `>= 3` wide-gap columns (table headers) from `###` heading promotion.
  4. **Empty Parent Pruning**: In `src/extract/focus.rs:464-490`, never emit a parent heading (`## Page N`) if none of its body or child sections were selected.
- **Inverse False-Positive Guard**: Existing `extracts_rotated_90_and_270_pages_in_upright_reading_order` (`pdf_engine.rs:1966`) and `xy_cut_splits_two_column_layout_into_column_reading_order` (`1887`) continue passing; single-column body lines with normal justified word spacing (`< 2.5 * font_size`) stay normal prose.
- **Invariant Checks**: `ratchet == 1.000` (valid PDF ratchet in `tests/corpus_evaluation.rs:1044-1089`, encrypted PDF exit 5, image-only `image_only_document`); zero external C/PDF dependencies added; child-worker `RLIMIT_CPU`/timeout isolation preserved.
- **Expected `D1..D7` Lift**: `D2 +0.4`, `D3 +0.2`, `D4 +1.2` (**~+1.8 SEI**).
- **Replay Verification**: Synthetic unit tests in `pdf_engine.rs` + replay on `res-papers-attention-pdf.raw` (`title` populated, clean `--outline`, zero empty `## Page N` under `--focus "BLEU"`).

### Tier 2 Fixture Manifest Summary (All `< 15 KB`, Sanitized)
| # | File (`tests/corpus/`) | Source Capture | Target Pattern |
|---|---|---|---|
| 1 | `frontier_hydrated_soft404_inert_noscript.html` | `res-hostile-crates-soft404-cef.raw` | Post-CEF inert `<noscript>` + `<header><h1>` chrome |
| 2 | `frontier_table_sr_only_inert_combobox.html` | `res-spa-supabase-pricing.raw` | Empty `<td>` `sr-only` rescue + sibling `<div inert>` + `role="combobox"` |
| 3 | `frontier_css_grid_matrix.html` | `res-spa-vercel-pricing.raw` | ARIA `role="grid"` table + `[icon]` vs empty cell |
| 4 | `frontier_docbook_object_svg.html` | `res-papers-pg-storage-page-layout.raw` | `<object type="image/svg+xml" data="...">` diagram indexing |
| 5 | `frontier_standalone_svg_diagram.svg` (or inline test) | `res-hostile-sqlite-arch-svg.raw` | Standalone `image/svg+xml` `<text>` summary vs XML dump |
| 6 | `frontier_html_semantics_form_del_dl.html` | `res-docs-sqlite-wal.raw` + `res-explore-sqlite-wal-checkpoint-v2.raw` | `<form>/<select>` pruning, `<s>` → `~~...~~`, `<dl>/<dt>` |
| 7 | `frontier_hn_layout_table_navs.html` | `res-hostile-hn-frontpage.raw` + `res-hostile-hn-thread.raw` | Orphan `| | | |` nav spans + legacy footer link bars |
| 8 | `frontier_code_data_lang_figcaption_feedlink.html` | `res-news-rust-1-100-0-blog.raw` + `res-news-cloudflare-changelog-rss.raw` | `<code data-lang>`, `<figcaption>` span spacing, `<link rel="alternate">` |
| 9 | `frontier_rfc_escaped_heading_authors.html` | `res-hostile-rfc9421.raw` | `<h2><a href="#section-2">2.</a>...` unescaped + multi-author |
| 10 | `frontier_rss_untruncated_description.xml` (unit/corpus) | `res-news-cloudflare-changelog-rss.raw` | RSS `<description>` 500 B cap + `50 of N` honest truncation |

---

## 4. Tier 3 — Cross-Seam Capability Specifications (`docs/NN-*.md` → Wave Header + Parallel `share` Slices)

### `T3-1`: Eliminate Origin-Wide `site-cache.json` CEF Poisoning & Unify Cross-Strategy / MCP `page-cache` Reuse
- **Root-Cause Code**: `E-SWARM` / `E-ACQ` / `E-PARITY`
- **Verified Code Locations**:
  - **CEF origin poisoning**: `src/fetch/acquire.rs:2623` (`classify_rendered_result`) unconditionally executes `ctx.site_cache.record(host, strategy, timing_ms)` even when `escalated == false` (explicit `--render cef` / `--scroll 5`). On subsequent `RenderMode::Auto` calls, `plan_strategy` (`src/policy/mod.rs:256-271`) reads `site-cache.json` (with `parent_domain` fallback in `src/policy/cache.rs:80-82`) and forces `PrimaryTransport::Cef`. Then `acquire_page` (`src/fetch/acquire.rs:1325-1336`) executes CEF and returns **before** `--source negotiate` (`line 1373`) or `markdown_mirror` (`line 2145`) ever runs! (In `srep01`, one exploratory `--render cef` on `vercel.com/pricing` poisoned `vercel.com/docs/functions` and hijacked an explicit `--source negotiate` call!)
  - **MCP `reqwest` / `page-cache` isolation**: MCP `pleb_fetch` (`src/fetch/public.rs:156`) sets `options.public_only = true`, which routes `src/transport/mod.rs:803-815` to `execute_public_only_get` (`transport/mod.rs:1738`, `reqwest` with `Accept-Encoding: gzip, deflate, br`) instead of Cronet (`gzip, deflate, br, zstd`), AND `src/fetch/acquire.rs:1379-1395` + `src/policy/page_cache.rs:53-91` hash BOTH `accept_encoding` AND `public_only` into `PageCacheKey` — guaranteeing **0% cache hits** between CLI-warmed entries and MCP calls even though `page_cache_url_allowed` (`acquire.rs:296-304`) and `can_admit_final_urls` (`414-431`) already forbid private/local hosts!
  - **Zero cache hits on `raw_source` / `markdown_mirror` / `markdown_negotiated`**: `src/policy/page_cache.rs:402-417` (`is_vary_supported`) rejects `Vary: Authorization, Accept-Encoding` (sent by `raw.githubusercontent.com`!) even when the outgoing request sent **zero** `Authorization` header; `combine_evidence` (`src/fetch/acquire.rs:2177`) taints a clean `.md` mirror response if the initial HTML hop set a cookie or unsupported `Vary`, preventing the clean `.md` response from being cached on its own canonical URL.
- **Cross-Seam Design**:
  1. **`site-cache.json` Discipline**:
     - Record `cef` in `site-cache.json` ONLY when `RenderMode::Auto` escalated organically (`escalated == true`), NEVER on explicit `--render cef`, `--scroll`, `--wait-for`, or `--reveal` invocations.
     - Scope `site-cache.json` entries to `(origin, first_path_segment)` (e.g. `vercel.com/pricing` never poisons `vercel.com/docs`) and disable `parent_domain` fallback for `cef` entries (keep `parent_domain` only for non-CEF hints if any, or remove for CEF altogether).
     - In `acquire_page` (`src/fetch/acquire.rs:1325-1373`), when `options.source` is explicitly `Negotiate` or `Markdown` (or `Auto` with a cached clean markdown mirror), ALWAYS run the lightweight `Accept: text/markdown` / mirror probe BEFORE dispatching `site-cache`-suggested `PrimaryTransport::Cef`.
  2. **Unified, Fail-Closed `page-cache` Keying**:
     - Since `page-cache` stores **decompressed** body bytes (`content_encoding` stripped on store) and ALREADY rejects all local/private/authenticated/cookie-setting responses (`page_cache_url_allowed` + `can_admit_final_urls` + `PublicCaptureRefusal`), stop hashing transport-specific `accept_encoding` (`zstd` vs `br`) and `public_only` into `PageCacheKey` — keep `(canonical_url, accept_header_class)` where `accept_header_class` distinguishes `html` vs `markdown_negotiate` vs `raw`. (MCP `public_only` reads ONLY verified-public cache entries that passed `can_admit_final_urls`, and still validates the requested URL with `PublicUrl::parse` before lookup!)
     - In `src/policy/page_cache.rs:402-417` (`is_vary_supported`): allow `Vary: Authorization` ONLY when the request was provably unauthenticated (`!ctx.is_authenticated() && req_had_no_authorization_header`), matching RFC 9111 §4.1 (all anonymous public requests share the identical absent-`Authorization` key). Still reject `Vary: Cookie`, `Vary: *`, and any `Set-Cookie` / `Cache-Control: private|no-store` unconditionally!
     - For `markdown_mirror` (`acquire.rs:2177`): cache the clean `.md` representation under its own representation URL when the `.md` hop itself satisfies `PublicCacheEligibility`, without letting a cookie on the sibling HTML hop poison it (keep `evidence capture` strict on full chain!).
     - Optional: allow `page-cache` to store `RenderMode::Auto`-escalated **public, cookie-free** CEF snapshots (`strategy: "cef"`) under a separate `(canonical_url, "cef")` variant for short TTL (`<= 300s`) when `cache_control` permits and zero cookies were set.
- **Invariant Checks**: **Fail-closed privacy & SSRF invariants 100% intact** (`Set-Cookie`, `Cache-Control: private`, `no-store`, `Vary: Cookie`, `Vary: *`, `AuthenticatedRuntime`, private/loopback hosts NEVER enter or read `page-cache`; `PublicUrl::parse` still runs before cache lookup on MCP); `untyped_error_matches == 0`; `ratchet == 1.000`.
- **Expected `D1..D7` Lift**: `D2 +1.3`, `D6 +2.7`, `D7 +0.2` (**~+4.2 SEI**; lifts follow-up cache hit rate from `32.5%` to `~78%` and eliminates `+10s` CEF poisoning).
- **Concrete Replay Verification**:
  - Integration test: `pleb fetch --render cef https://mock/app` followed by `pleb fetch --source negotiate https://mock/docs` MUST hit `markdown_negotiated` (`strategy != cef`) and NOT write `cef` into `site-cache.json` from the explicit `--render cef` call.
  - Integration test: CLI `pleb fetch https://mock/page` (Cronet) followed by MCP `pleb_fetch(url="https://mock/page")` returns `cached: true` with 0 upstream hits.
  - Integration test: `Vary: Authorization, Accept-Encoding` anonymous response caches (`cached: true` on 2nd call); `Vary: Cookie` and `Set-Cookie` still refuse cache (`cached: false`).

### `T3-2`: YouTube `ytInitialData` Chapters, Stable Transcript Resource IDs & Honest Caption Pipeline
- **Root-Cause Code**: `E-EXT` / `E-ACQ` / `E-CUE`
- **Verified Code Locations**:
  - `src/extract/youtube.rs:15-58`: extracts ONLY `ytInitialPlayerResponse` (`videoDetails` + `captions.playerCaptionsTracklistRenderer.captionTracks`); NEVER parses `ytInitialData`, even though BOTH `res-spa-youtube-sqlsync-chapters.raw` (`20` `chapterRenderer` entries) and `res-spa-youtube-rustconf2025.raw` (`7` `chapterRenderer` entries) contain full chapter titles + timestamps (`timeRangeStartMillis` / `macroMarkersListItemRenderer`) right inside `ytInitialData` in the initial Cronet HTML!
  - `src/extract/youtube.rs:196`: computes `resource_identifier(&url_str)` over the ephemeral signed URL (`/api/timedtext?v=...&ei=...&expire=...&signature=...`), which rotates on every watch fetch → **100% `--stage-resources` miss** across invocations!
  - `src/fetch/resources.rs:506-517`: silently ignores 0-byte HTTP 200 `/api/timedtext` responses (`T1-7` adds immediate warning; `T3-2` completes end-to-end handling).
  - `skills/pleb/SKILL.md:40`: currently documents chapters as coming from `ytInitialPlayerResponse`.
- **Cross-Seam Design**:
  1. **Parse `ytInitialData` Chapters (`src/extract/youtube.rs`)**: Extract `chapterRenderer` (`title.simpleText` + `timeRangeStartMillis`) and fallback `macroMarkersListItemRenderer` (`title.simpleText` + `timeDescription.simpleText`) from `ytInitialData` in the already-fetched watch HTML (zero extra network requests!), emitting a `## Chapters` Markdown table (`| Time | Chapter |`) right below the video description. Also parse timestamp lines (`00:00 Intro`) from `shortDescription` as a clean fallback when `ytInitialData` omits `chapterRenderer`.
  2. **Deterministic Content-Addressed Transcript IDs (`src/extract/youtube.rs:196`)**: Compute `resource_identifier` from canonical track identity `format!("youtube:{video_id}:caption:{lang}:{kind}")` (where `kind` is `"asr"` vs `"manual"` and `vssId` disambiguates duplicates), NEVER from rotating `ei`/`expire`/`signature` query parameters! When `--stage-resources <id>` is called on a subsequent invocation, it matches the freshly extracted watch page's track by stable `identifier` and downloads using the fresh signed `baseUrl` from that same invocation.
  3. **Honest 0-Byte Timedtext Diagnostics (Zero Anti-Bot Evasion)**: Verify whether `fmt=vtt` vs `fmt=srv3` on the exact signed `baseUrl` (with watch-page `Referer` / same-session cookies only if `--storage-state` is explicitly provided by the user) yields standard captions; if upstream returns `0 B` on anonymous requests (e.g., YouTube server-side PO-token gating), **NEVER implement PO-token spoofing, JS botguard execution, or anti-bot bypass**. Instead classify cleanly with a typed warning (`transcript unavailable anonymously (HTTP 200, 0 bytes from timedtext); description and chapters extracted`) so agents stop retrying in 1 step.
  4. Update `skills/pleb/SKILL.md:40` to accurately reflect `ytInitialData` chapters + stable transcript IDs + anonymous timedtext caveats.
- **Invariant Checks**: **Zero CAPTCHA / PO-token / botguard anti-bot evasion**; `ratchet == 1.000`; `untyped_error_matches == 0`; `tests/corpus/` fixture `< 15 KB` covering `ytInitialPlayerResponse` + `ytInitialData` `chapterRenderer` + rotating-signature stable ID test.
- **Expected `D1..D7` Lift**: `D2 +0.8`, `D4 +0.6`, `D5 +0.4` (**~+1.8 SEI**; fixes `res-spa` 0/2 chapter extraction and 100% `--stage-resources` ID churn).
- **Concrete Replay Verification**:
  - `pleb extract /tmp/pe-srep01/captures/res-spa-youtube-sqlsync-chapters.raw --url https://www.youtube.com/watch?v=R-Laxph9tQ4` outputs `## Chapters` with all 20 chapters starting at `0:00 Intro and Background`.
  - Running extraction twice with mutated `ei=`/`signature=` query params yields the **identical** `r_<8hex>` transcript resource ID.

### `T3-3`: Context-Budget, Slicing & Evidence Alignment Cross-Seam (`main.rs`, `focus.rs`, `data.rs`, `evidence/`)
- **Root-Cause Code**: `E-BUDGET` / `E-EVID` / `E-PARITY` / `E-EXT`
- **Verified Code Locations**:
  - **CLI batch uncapped & missing per-URL metadata**: `src/main.rs:1126-1162` (`run_fetch_batch`) prints only `format_page_section` with zero default per-item byte cap (causing `63.4 KiB` and `44.1 KiB` blowups in `res-explore` & `res-news`) and omits per-URL `Status`/`Strategy`/`Bytes`/`Truncated`/`Next-Offset`/`UI-Gated` cues (unlike MCP `pleb_fetch` which defaults to `12_000 B`/item and emits per-item metadata!).
  - **`raw_source` `--focus` blind spot, zero-score padding & missing `Next-Offset`**:
    - `src/extract/focus.rs:1265-1288` (`split_subblocks`): treats an entire fenced code block as 1 atomic subblock, so `compress_blocks` (`816-900`) returns `None` on single-file `raw_source` (`mutex.rs`), causing `focus_document` to truncate blindly from byte `0..16000` and miss `clear_poison` completely!
    - `src/extract/focus.rs:464-487`: pads remaining budget with zero-score (`scores[idx] == 0.0`) unrelated sections; `src/extract/mod.rs:1220` hardcodes `next_offset: None` for `--focus` and sets `truncated: true` even when `--focus` compressed to `< max_bytes` (e.g. `crawl` reporting `truncated: true` on a 322 B focused page!).
  - **219.1 KiB `evidence capture --json` & `evidence diff` root-`<h1>` collapse**:
    - `src/evidence/index.rs:146-228` (`markdown_units`, `heading_label`): embeds full raw Markdown links `[text](url)` and backslash escapes in `heading_path`/`alignment_key` across all `207` rustdoc units (`219.1 KiB` stdout blowup!) and prefixes every descendant `alignment_key` with root `<h1>`, causing RFC 7234 vs RFC 9111 to collapse to `0` aligned sections!
    - `src/evidence/diff.rs:632-718` (`align_snapshots`): iterates `BTreeMap<&str, UnitPair>` alphabetically (emitting `#sec:43, #sec:52, ..., #sec:0` out of document order); `src/evidence_command.rs:281-286` prints `Added`/`Removed` citations without heading titles; `src/evidence/search.rs:538-575` (`SnippetWindowSelector::finish`) slices mid-word without whitespace boundary snapping; `src/evidence_command.rs:89-100` omits source URL/heading in plain-text search hits.
  - **CSV `## Summary` schema blindness**: `src/extract/data.rs:1317-1324` (`project_delimited`) omits column names (unlike `project_json` at `988-996`), inferred column types, missing counts, and low-cardinality category counts across the full CSV stream (even though `DelimitedScanner` ALREADY scans all `total_rows` past `MAX_DATA_TABLE_ROWS = 200`!).
- **Cross-Seam Design**:
  1. **CLI Batch Budget & Metadata Parity (`src/main.rs:1126-1162`)**: Apply a sensible default per-URL budget (`16_000 B`, overridable via `--max-bytes`, disabled with `--max-bytes 0` or `--scope full` if explicitly requested — check `ByteCount` minimum `1` so `--scope full` or explicit large `--max-bytes` works cleanly) and emit a 1-line `> Status: 200 | Strategy: ... | Bytes: ... | Cached: ... | Next-Offset: ...` header inside each batch section (mirroring `format_crawl_output` at `src/crawl.rs:1021-1039`!).
  2. **Code-Aware `--focus` + Honest `Next-Offset` (`src/extract/focus.rs`, `src/extract/mod.rs:1220`)**:
     - When `focus_document` encounters a single oversized fenced code block (`> max_bytes`), split into line windows (`±15` lines around lines matching query tokens, deduplicated and merged with `// ... lines A..B ...` ellipses) inside balanced fences so `--focus "clear_poison"` finds symbols at line 700 of `mutex.rs` in 1 call!
     - Stop padding `--focus` output with `scores[idx] == 0.0` unrelated sections once at least one positive-scoring section matched (emit a 1-line note of omitted sections instead).
     - Distinguish `focused` compression from raw-byte truncation: when `focus_document` produces zero hits and falls back to prefix slicing, populate `next_offset` so `--offset` continuation works; when `--focus` fits all positive-scoring sections within `max_bytes`, set `truncated: false` (eliminating `crawl` false `truncated: true` on 322 B outputs!).
  3. **Compact `evidence capture --json` + Root-`<h1>`-Resilient `evidence diff` (`src/evidence/`)**:
     - In `src/evidence/index.rs:146-228` (bumping `EXTRACTOR_EPOCH` cleanly per `src/evidence/mod.rs` contract, with backward-compatible diff): strip Markdown link URLs `[label](href)` → `label` and CommonMark escapes from `heading_label` (cutting rustdoc metadata bloat by ~70%!). Keep `capture --json` compact by capping inline `units` array preview (e.g. `<= 50` units + `units_omitted` count, or `--include-units` / `pleb evidence outline <citation>` / `read #toc` for full 207-unit listings) so `evidence capture --json` NEVER blows past `40 KiB`!
     - In `src/evidence/diff.rs:632-718` (`align_snapshots`):
       - Add a **secondary alignment pass** for unmatched sections that strips the root `<h1>` prefix (and leading section numbers `2.` / `4.`) so RFC 7234 ↔ RFC 9111 aligns semantically **even on existing pre-epoch snapshots**!
       - Sort emitted `DiffSection` results in **document order** (`(right_unit_index, left_unit_index)` instead of alphabetical `BTreeMap` key order).
       - In `src/evidence_command.rs:281-286`: print `<citation> (<heading>)` on `Added`/`Removed`/`Changed` entries.
     - In `src/evidence/search.rs:538-575`: snap snippet `start`/`end` byte bounds to nearest whitespace/punctuation word boundaries (within `±16 B`) while keeping `snippet_citation` exact byte-for-byte replayable (`start..end` matches the snapped slice!). Include `[<url> | <heading>]` in plain-text search output (`evidence_command.rs:89-100`).
  4. **CSV Full-Stream `## Summary` (`src/extract/data.rs:1275-1330`)**: During the existing zero-allocation scan over all `total_rows`, track per-column (for `<= 32` cols): non-empty count, numeric min/max, and top `<= 8` distinct values (capped at 16 distinct values to stay O(1) memory) so `## Summary` lists `- Columns: species, island, ...` plus compact per-column type/missing/distinct distribution — answering full-dataset questions even when `## Table` caps at 200 rows!
- **Invariant Checks**: `ratchet == 1.000`; `evidence` SHA-256 citation & `snippet_citation` byte-exactness invariants (`tests/evidence_tests.rs`) preserved; MCP `tools/list < 9,216 B` unaffected (`evidence` stays at 15 properties unless `outline` is exposed as a CLI-only subcommand or existing `action` enum variant within budget); `README.md` & `README-FULL.md` parity verified.
- **Expected `D1..D7` Lift**: `D2 +0.8`, `D3 +6.3`, `D4 +0.2`, `D5 +0.5`, `D7 +0.3` (**~+8.1 SEI**; drives `>40 KiB` blowups from `3` → `0` and median task output from `~80 KiB` → `~28 KiB`).
- **Concrete Replay Verification**:
  - `pleb fetch --focus "clear_poison" https://github.com/rust-lang/rust/blob/HEAD/library/std/src/sync/poison/mutex.rs` returns `pub fn clear_poison` in 1 call (`< 16 KiB`).
  - `pleb evidence capture e1 https://doc.rust-lang.org/std/sync/struct.Mutex.html --json` is `< 25 KiB` (down from `219.1 KiB`).
  - `pleb evidence diff` on RFC 7234 vs RFC 9111 produces `> 10` aligned changed sections in document order (`#sec:0`, `#sec:1`, ...) with heading labels.
  - `pleb extract /tmp/pe-srep01/captures/res-papers-penguins-csv.raw --url https://example.com/penguins.csv --content-type text/csv` displays full 344-row species counts & missing-value summary in `## Summary` even though `## Table` caps at 200 rows.
  - CLI batch `pleb fetch url1 url2 url3` stays `< 40 KiB` and shows per-URL status/cached/next-offset headers.

### `T3-4`: `pleb search` ISO-8601 Date Normalization & `auto` Routing Guardrails
- **Root-Cause Code**: `E-ACQ` / `E-EXT`
- **Verified Code Locations**:
  - `src/search/providers.rs:627-652` (`normalize_published_date`): only parses `YYYY-MM-DD*`; passes through arbitrary human strings like Serper's `"Nov 12, 2026"` or `"3 days ago"` verbatim, producing inconsistent date formats across providers/federation.
  - `src/search/mod.rs:581-620` (`auto_candidate_order`): `(SearchMode::Auto, false, false)` tries `[Searxng, Brave, Tavily, Serper, Exa, DuckDuckGo]`. When Searxng/Brave are unconfigured or rate-limited, plain English release/factual queries (`"Rust 1.94 release notes"`) fall to `Tavily` BEFORE `Serper`, which returned stale/foreign-language SEO pages in `res-news` (`srep01`), forcing an explicit `--provider serper` retry.
- **Cross-Seam Design**:
  1. In `src/search/providers.rs:627-652`: parse standard English month-day-year (`"Nov 12, 2026"`, `"12 Nov 2026"`, `"November 12, 2026"`) and RFC 2822 dates into canonical `YYYY-MM-DD` (zero external crates needed — ~35 LOC using existing `days_from_civil` / month table).
  2. In `src/search/mod.rs:611-618`: reorder `(SearchMode::Auto, false, false)` to prefer general web search indexes (`Searxng`, `Brave`, `Serper`) ahead of AI-chunking `Tavily` (keeping `Tavily` ahead of `Serper` for `SearchMode::Semantic` and `--extra-snippets`), matching `provider_guide` (`search/mod.rs:662-668`).
- **Invariant Checks**: Existing `src/search/` unit tests updated only for the documented `Auto` precedence; zero new flags; `untyped_error_matches == 0`.
- **Expected `D1..D7` Lift**: `D2 +0.2` (**~+0.2 SEI**; removes manual `--provider serper` fallback retries on factual/release queries).
- **Concrete Replay Verification**:
  - Unit tests in `src/search/providers.rs` verifying `normalize_published_date(Some("Nov 12, 2026")) == Some("2026-11-12")` and `normalize_published_date(Some("2026-11-26T15:00:00Z")) == Some("2026-11-26")`.
  - Unit test in `src/search/mod.rs` verifying `auto_candidate_order("Rust 1.94 release notes", default)` ranks `Serper` ahead of `Tavily`.

---

## 5. Rejected / Deferred Proposals (Subtraction-Pass Minimalism)

The following tempting workarounds were explicitly **rejected** to preserve `pleb`'s zero-bloat, zero-hack, fail-closed invariants:

1. **Rejected: Single-site `data/site-rules.json` hacks for `vercel.com`, `supabase.com`, `crates.io`, `news.ycombinator.com`, or `sqlite.org`**.
   - *Reason*: Every defect observed on those sites is a general HTML5 / ARIA / CSS / HTTP pattern (`sr-only`+`aria-hidden` cells, `<div inert>`, `role="combobox"`, inert `<noscript>`, `<form>/<select>`, `<s>`, `<code data-lang>`). Adding host rules would violate `AGENTS.md` Tier 1 §2 and rot on site redesigns.
2. **Rejected: Silently stripping `Set-Cookie` to make `evidence capture` succeed on cookie-setting public pages**.
   - *Reason*: Violates fail-closed public-capture custody (a response setting a session cookie can carry session-bound or user-variant bytes). The `T1-2` explicit offline `pleb fetch --raw | pleb evidence import` hint achieves 1-step recovery with explicit user consent and zero privacy weakening.
3. **Rejected: YouTube PO-token generation, JS botguard execution, or synthetic challenge clicking**.
   - *Reason*: Strictly prohibited by behavioral/anti-bot boundaries (`AGENTS.md`). `T3-2` extracts full `ytInitialData` chapters + stable transcript IDs legally over standard watch HTML and reports anonymous 0-byte `timedtext` honestly.
4. **Rejected: Hardcoding SVG `<path d="...">` hashes to infer Vercel checkmarks**.
   - *Reason*: Brittle icon-pack coupling. `T2-3` preserves `[icon]` vs empty cell honestly when accessible metadata (`aria-label`/`<title>`/`sr-only`) is absent.
5. **Rejected: Adding full JSON `outputSchema` to MCP `tools/list`**.
   - *Reason*: Hard wire ceiling is `9,216 B` (with 1,024-byte `id`, current response is already `8,734 B`, leaving `482 B`). `T1-3` places cross-tool contracts in `initialize.instructions` (`0 B` in `tools/list`) and adds only high-signal parameter hints inside the `482 B` budget.
6. **Rejected: Auto-fetching `arxiv.org/html/<id>` transparently when a user requests `arxiv.org/pdf/<id>`**.
   - *Reason*: Silently substituting a different URL/format breaks URL fidelity and SHA-256 expectations (`--expect-sha256`). Fixing native PDF extraction (`T2-9`) solves ALL PDFs (not just arXiv); at most a zero-network metadata note could be considered later only if needed.

---

## 6. Recommended Execution Sequencing (Waves for SREP02)

1. **Wave A (Tier 1 Quick Wins — 1 agent on `main`, ~1 session)**: Land `T1-1` → `T1-8` in small, linear commits, sync host binary (`cargo install --path . --features cronet --locked`), run `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, `cargo test --features cronet`. **Checkpoint target: `SEI ~64`**.
2. **Wave B (Tier 2 Frontier Batch — 3-worker `/swarm`: `corpus-verifier` + `author` + `shepherd`)**: Capture the 10 sanitized `< 15 KB` fixtures (`T2-1`..`T2-8`) + synthetic PDF tests (`T2-9`), verify `ratchet == 1.000` with `frontier` failures recorded first, climb `frontier` → `ratchet`, run Subtraction Pass, install binary. **Checkpoint target: `SEI ~80`**.
3. **Wave C (Tier 3 Cross-Seam — Spec in `docs/22-srep01-cross-seam.md` + Wave Header Commit + parallel `share` slices)**:
   - Slice 1 (`src/policy/`, `src/fetch/acquire.rs`, `src/transport/mod.rs`): `T3-1` (`site-cache.json` + unified `page-cache`).
   - Slice 2 (`src/extract/youtube.rs`, `src/fetch/resources.rs`, `skills/pleb/SKILL.md`): `T3-2` (YouTube chapters + stable IDs).
   - Slice 3 (`src/extract/focus.rs`, `src/extract/data.rs`, `src/evidence/`, `src/main.rs`): `T3-3` (CLI batch budgets, code `--focus`, CSV summary, compact evidence JSON & root-`<h1>`-resilient `diff`).
   - Slice 4 (`src/search/`): `T3-4` (ISO-8601 search dates + `auto` order).
   - Close behind Wave Barrier Subtraction Pass, push `main`, sync host binary (`cargo install --path . --features cronet --locked`), and run **SREP02** (`srep01` dossier + 4 holdout tasks) to verify **`SEI >= 90`**.
