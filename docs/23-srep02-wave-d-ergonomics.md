# Milestone 23: SREP02 Wave D Ergonomics & Frontier Improvements

## 1. Baseline and Goals

SREP02 paired re-scoring (`8110c91`) lifted composite 16-task `SEI` from **`42.27` → `66.24 / 100` (`+23.97`)**, eliminated all `> 40 KiB` paired context blowups (`4 → 0`), cut CLI calls by `20%` and CEF renders by `57%`, lifted `D4` extraction fidelity from `63.4% → 85.9%`, and verified generalization on 4 unseen holdouts (`55.93 / 100`).

Wave D targets the remaining highest-leverage structural clusters surfaced in `/tmp/pe-srep02/comparison-report.md` while strictly preserving every standing invariant (`ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B` with 1,024-byte ID, fail-closed `Set-Cookie` and DNS-pinned `public_only` privacy/SSRF custody, zero CAPTCHA/PO-token evasion, and zero `data/site-rules.json` hacks).

---

## 2. Wave D1 — `--focus`, `crawl`/`map`, Cache, Search/Evidence Polish & PTY Harness

### `D1-1`: `--focus` Overhaul (Tight Budgets, Zero-Match Warnings, Hyphen Flags, Code Doc-Comments, CSV Row Focus)
- **Tight-budget truncation (`src/extract/focus.rs`)**: Never discard all positive-scoring paragraphs/sections when the top match exceeds `--max-bytes` (e.g. CJK Wikipedia `--focus ... --max-bytes 800`); truncate the highest-scoring match cleanly at a UTF-8 char/sentence boundary (with balanced fence repair) instead of backfilling zero-relevance bullets/images.
- **Explicit zero-match warning (`src/extract/focus.rs`, `src/extract/mod.rs`)**: When `--focus` finds zero matches and falls back to prefix slicing, emit an explicit `doc.warning` (`focus query "..." matched no sections; showing document prefix — pass --outline to inspect headings`).
- **Hyphen-value CLI args (`src/arguments/document.rs`)**: Enable `allow_hyphen_values = true` on `--focus` and `--section` so `--focus -shm` and `--section -v` parse cleanly without `=`.
- **Compound hyphenated-token boosting (`src/extract/focus.rs`)**: Score hyphenated compounds (e.g. `x-markdown-tokens`, `idempotency-key`) as compound terms alongside split tokens so exact header/flag identifiers rank cleanly above generic mentions.
- **Code-window doc-comment expansion & fence safety (`src/extract/focus.rs`)**: When a code-window match lands on a declaration (`pub fn`, `fn`, `struct`, `enum`, `trait`, `def`, `class`, `function`, `const`, `type`), expand upward across contiguous preceding doc comments (`///`, `//!`, `/**`, `/*`, `#`) and attributes (`#[...]`, `@...`) up to 25 lines; ensure `--scope full --focus` on fenced JSON/code never leaves unclosed fences.
- **Row-level `--focus` for tabular data (`src/extract/data.rs`, `src/extract/mod.rs`)**: On CSV/TSV/NDJSON exceeding `MAX_DATA_TABLE_ROWS` (`200`), filter rows matching focus tokens (keeping header + `## Summary` + up to 200 matching rows + `Showing M matching rows of N total` note) so queries like `--focus Nvidia` on a 503-row CSV find rows past 200.

### `D1-2`: Landmark-First `crawl`, Zero-Hit Focus Condensation & Smart `map`
- **Landmark-first BFS (`src/crawl.rs`, `src/extract/dom.rs`)**: Tag discovered links inside `<main>`/`<article>`/`[role="main"]` ahead of `<header>`/`<nav>`/`<footer>` links so BFS at equal depth prioritizes substantive content pages over navbar chrome.
- **Zero-hit `--focus` condensation (`src/crawl.rs`)**: When `pleb crawl --focus` runs, condense zero-match crawled pages to a brief metadata stub (avoiding dumping full irrelevant pages into the output budget).
- **Smart `pleb map` (`src/crawl.rs`)**:
  - When `stop_reason == ResultLimitReached`, compute a top-prefix rollup (`prefix_counts`, up to 8 prefixes) from already-scanned sitemap entries and print it in the truncation cue.
  - On subpath seeds (e.g. `https://docs.astral.sh/uv/`), probe `<seed_dir>/sitemap.xml` when origin `/sitemap.xml` yields no matches (within existing sitemap limits).
  - When `--path-filter` yields `0` matches and the seed path has a non-root prefix not matched by `--path-filter`, emit a concise origin-root hint (`paths are matched from origin root; try "/uv/concepts/"`).

### `D1-3`: Search Snippets, Evidence UX, `Vary: Accept` Cache & Harness PTY Fix
- **Bounded search snippets (`src/search/`)**: Cap per-result default `snippet` length to `500` UTF-8 chars (whitespace-normalized, `…`-terminated) so providers like Exa never dump 9 KiB into a single result.
- **Evidence UX (`src/evidence_command.rs`, `src/evidence/diff.rs`, `src/mcp.rs`, `skills/pleb/SKILL.md`)**:
  - Replace bare `> Line diff truncated.` with exact byte totals and `--max-bytes` guidance.
  - Surface parent section citation (`#sec:N`) alongside sliced `snippet_citation` (`#sec:N@start..end`) in plain-text and MCP `evidence search` text.
  - Emit `Integrity: verified (...)` on `stderr` *before* printing `stdout` (or flush `stdout` cleanly) in `src/evidence_command.rs:65-79` so citation/body never splits around stderr.
  - Document `<collection>/<snapshot_id>` whole-snapshot alignment diff mode in `skills/pleb/SKILL.md`.
- **`Vary: Accept` cache check (`src/policy/page_cache.rs`, `src/fetch/acquire.rs`)**: Ensure anonymous public responses carrying `Vary: Accept` / `Vary: accept, accept-encoding` hit `page-cache` cleanly under `AcceptClass::MarkdownNegotiate` and `AcceptClass::Html` (preserving 100% fail-closed `Set-Cookie`, `Vary: Cookie`, `Vary: *`, `private`, `no-store`, and `verified_public_egress`).
- **Harness PTY fix (`bench/ergonomics/pleb_trace.py`)**: Defer merged stderr whenever `subcommand not in ("auth", "mcp") and os.path.sameopenfile(1, 2)` (removing the `not os.isatty` check that broke merged-PTY agent shells) and add a PTY regression test in `bench/ergonomics/test_harness.py`.

---

## 3. Wave D2 — Frontier Extraction, Classification & Smart Cronet-First Reveal

All new fixtures in `tests/corpus/` must be `< 15 KB`, sanitized from `/tmp/pe-srep02/captures/*.raw`, promoted to `"ratchet"`, and paired with inverse false-positive guards (zero `data/site-rules.json` hacks).

### `D2-1`: `frontier_cookie_wall_http200.html` (Atypon / Generic HTTP 200 Cookie Wall)
- Classify low-prose (`prose_bytes < 600`) HTTP 200 cookie-required walls (e.g., `/action/cookieAbsent`, `"Cookies Turned Off"`, `"browser needs to accept cookies"`, `"enable cookies to continue"`) as `ResponseClassification::Blocked { status: 200, reason: BlockReason::CookieWall }` (exit `2`, `block_reason: "cookie_wall"`).
- Inverse guard: substantive articles discussing cookies (`prose_bytes >= 600`) remain `Ok`.

### `D2-2`: `frontier_svg_foreign_object.html` (Draw.io / Mermaid `<foreignObject>` SVG Labels)
- Extend SVG diagram label extraction (`src/extract/dom.rs`) to harvest visible text inside `<foreignObject>` HTML subtrees (deduplicated alongside `<text>`/`<title>`/`<desc>`) for both inline and standalone SVGs.

### `D2-3`: Recursive XY-Cut Two-Column PDF Extraction (`src/extract/pdf_engine.rs`)
- Split horizontal bands around full-width titles, abstracts, figures, and footers BEFORE testing for vertical column gutters so two-column academic papers (`raft.pdf`, `arXiv:2602.13543`) read left-column-then-right-column cleanly without interleaving lines or inverting headings. Add synthetic multi-band two-column PDF unit tests via `assemble_pdf`.

### `D2-4`: Self-Referential Markdown Alternate & Mirror Metadata (`src/fetch/acquire.rs`, `src/extract/native_markdown.rs`)
- When `<link rel="alternate" type="text/markdown" href="...">` resolves to `final_url_parsed` (self-referential negotiation advertisement, e.g. Vercel), perform a bounded 1x `Accept: text/markdown` request under `--source auto` (`strategy: "markdown_negotiated"`).
- When following a Markdown mirror, carry forward HTML `<head>` `published_date`/`author` when the mirror lacks frontmatter metadata, and strip trailing `<script type="application/ld+json">...</script>` blocks embedded in Markdown mirrors.

### `D2-5`: Cronet-First `in_dom` `--reveal` & ARIA Table / Switch Extraction
- Under `RenderMode::Auto` + `--reveal <tabs|disclosures|all>` (without `--scroll` or `--wait-for-selector`), inspect static Cronet HTML first: if matching `in_dom` panels exist and `0` unmounted panels of the requested kind remain, rescue directly over Cronet (`~100ms`, zero CEF spawn); escalate to CEF only when unmounted panels of the requested kind exist (or explicit `--render cef`).
- Generalize WAI-ARIA `role="table"`/`role="grid"` handling (`src/extract/html_markdown.rs`, `src/extract/dom.rs`) to handle `role="rowgroup"` / intermediate wrapper `<div>`s cleanly, and index non-form content-landmark `role="switch"` / billing toggle controls in `ui_gates.rs` without leaking form inputs.

### `D2-6`: HN Residual Chrome & Editorial Sidebar Pruning
- Clean residual `&#124;` / `[reply]` chrome in legacy layout tables and editorial sidebar/newsletter containers via general HTML5/link-density rules with strict inverse guards (zero single-site rules).

---

## 4. Explicitly Rejected (Standing Invariants)
- **Rejected**: Caching `Set-Cookie`-emitting responses in `page-cache` or `evidence capture` (preserves fail-closed privacy).
- **Rejected**: Bypassing DNS-pinned `verified_public_egress` for MCP `public_only` batches (preserves SSRF isolation).
- **Rejected**: Hardcoding SVG `<path d="...">` hashes or YouTube PO-token/botguard evasion.
- **Rejected**: Adding `outputSchema` to MCP `tools/list` (preserves `< 9,216 B` ceiling with 1,024-byte ID).
