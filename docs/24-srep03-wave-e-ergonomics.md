# Milestone 24: SREP03 Wave E Ergonomics & Frontier Improvements

## 1. Baseline and Goals

SREP03 (`f720b9a`, `/tmp/pe-srep03/comparison-report.md`) verified Wave D across 23 grounded tasks (`16` paired `A1..H2` + `4` `srep02`-paired `A3,B3,D3,E3` + `3` brand-new unseen holdouts `C3,F3,G3`; Gates A & B PASS, `0/8` PTY interleaving, `0/293` syntax errors):

- **Paired 16-Task non-D3 subtotal (`/85`)**: `55.19 → 58.94` (**`+3.75`** across all 6 non-D3 dims; `D4` `85.9% → 89.7%`, follow-up cache hit rate `39.1% → 49.2%`, 9-worker mean `70.47 → 73.06`, `r3-hostile` `68.51 → 91.46`), while 2 uncapped multi-URL batch `--jsonl` calls (`49.2 KiB`, `52.0 KiB`) cost `-5.00 pts` on `D3` (`65.07` composite; `70.07` without the 2 batch blowups).
- **Paired 20-Task SEI**: `62.89 → 65.06` (**`+2.17`**); **Former Holdout-4 (`A3,B3,D3,E3`)**: `55.93 → 73.23` (**`+17.30`**; `D3` Linear dropped `1.75 MB → 32.8 KB`).
- **Brand-New Unseen Holdout-3 (`C3,F3,G3`)**: **`62.50 / 100`** (`0` blowups, `0` syntax errors, `0` CEF spawns, clean two-column reading on unseen Spanner PDF).

Wave E targets the Top 5 remaining structural clusters surfaced in `/tmp/pe-srep03/comparison-report.md` while strictly preserving every standing invariant (`ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B` with 1,024-byte ID, fail-closed `Set-Cookie` and DNS-pinned `public_only` privacy/SSRF custody, zero CAPTCHA/PO-token evasion, and zero `data/site-rules.json` hacks).

---

## 2. Wave E1 — Batch Cap, `--focus`, Unified `evidence diff`/Outline, Feeds/Crawl & MCP/CLI Polish

### `E1-1`: Default Aggregate CLI Batch Stdout Cap (`src/fetch/mod.rs`, `src/main.rs`)
- **Aggregate batch budget**: When `pleb fetch` runs in multi-URL batch mode (stdin or multiple URLs, plain or `--jsonl`) and the user did not specify an unbounded per-URL budget (or when `--max-bytes` is omitted or defaults to per-URL), enforce a default aggregate stdout ceiling (`<= 32 KiB` default total across the batch, auto-dividing per-URL content budget fairly across `N` URLs with a sane minimum floor and JSON-safe truncation metadata) so 3–5 URL batches stay safely below the `40 KiB` context blowup threshold while honoring explicit user `--max-bytes` overrides cleanly.
- Emit a clear truncation indicator on shortened batch items so callers know they can drill into any specific URL via cached single-URL fetch.

### `E1-2`: `--focus` & Search Snippet Polish (`src/extract/focus.rs`, `src/extract/data.rs`, `src/extract/mod.rs`, `src/evidence/store.rs`)
- **Word / Markdown-link boundary snapping**: Snap `--focus` excerpts and `evidence search` snippet windows to clean word/sentence/Markdown-link boundaries (never slicing mid-word like `cannot run to com` or mid-Markdown-link `[text](https://...)` when a nearby boundary fits within budget).
- **Compound identifier & phrase priority**: Keep underscore/hyphenated identifiers (`UV_PYTHON`, `requires-python`, `read-only`) and contiguous multi-word phrases (`"Figure 2"`, `"Table 2"`) weighted strongly above scattered single-token OR floods (`python`, `2`).
- **Source-code doc-comment walk & trailing omission cue**: In fenced-code `--focus`, walk up across the full contiguous doc-comment block above a matched declaration (bounded safely, e.g., up to 48 lines or budget share) and emit an explicit trailing omission cue (`[... truncated; pass --offset / higher --max-bytes]`) whenever trailing lines of a matched code block are cut.
- **Pre-cap JSON-array `--focus`**: Run row-level `--focus` *before* applying `MAX_DATA_TABLE_ROWS` (`200`) on uniform JSON arrays (matching CSV/TSV/NDJSON) and include `## Summary` column stats when tabular JSON arrays are rendered.
- **Headingless `.vtt` & PDF `## Page N` breadcrumbs**: Support timestamp-block chunking (`[MM:SS]`) for `--focus` on headingless WebVTT transcripts, and preserve ancestor `## Page N` headings when `--focus` selects passages inside PDFs.

### `E1-3`: Unified `evidence diff` Hunks, Phantom-Deletion Fix, `evidence outline` & Refusal Hints (`src/evidence/diff.rs`, `src/evidence_command.rs`, `src/evidence/store.rs`, `src/arguments/evidence.rs`, `src/main.rs`, `skills/pleb/SKILL.md`)
- **Unified `@@` hunks & phantom-deletion elimination**: Replace uncollapsed interior/trailing diff emission with standard unified-diff hunks (`@@ -a,b +c,d @@`, default 3 context lines) and eliminate the pre-diff 256-line slice window that fabricated false `-` deletions on shifted large sections (run linear-space / bounded Myers or Patience diff over the full section up to a generous safety ceiling before collapsing unchanged lines and applying `--max-bytes` output budgeting).
- **Versioned `#sec:0` root-H1 alignment & clear mode header**: Allow whole-snapshot alignment diff to align root `#sec:0` when normalized title/body similarity is high despite embedded version/chapter numbers (e.g. Python 3.12→3.13, PostgreSQL 15→17), and distinguish alignment-diff headers from single-passage `#doc` diff headers clearly.
- **`pleb evidence outline <collection>/<snapshot_id>` & plain preview cap**: Add offline `pleb evidence outline <collection>/<snapshot_id>` (with optional `--offset`/`--limit`) to inspect stored `#sec:*` unit handles without re-capturing, and cap plain-text `evidence capture`/`import` unit listings at `50` units with an explicit `... N more units (run pleb evidence outline ...)` footer (matching JSON's 50-unit preview cap).
- **Concrete `set_cookie` refusal hint (zero privacy weakening)**: Preserve 100% fail-closed `Set-Cookie` refusal on `evidence capture`, while interpolating the actual `<collection>`, `<url>`, and already-observed response `Content-Type` into the one-line `pleb fetch --raw ... | pleb evidence import ...` recovery hint.

### `E1-4`: Feed `--max-entries`, `crawl`/`map` Hints, YouTube Warning Dedup & MCP/CLI Parity (`src/extract/feeds.rs`, `src/crawl.rs`, `src/extract/youtube.rs`, `src/mcp.rs`, `src/cli.rs`, `src/schema.rs`, `skills/pleb/SKILL.md`, `README*.md`)
- **Feed `--max-entries` & entry-boundary truncation**: Add optional `--max-entries <N>` (or clean entry-boundary truncation when feeds exceed `--max-bytes`) for RSS/Atom/JSON feeds (`1,616`-entry feeds never slice mid-entry).
- **`crawl`/`map` parity**: Extend `map`'s origin-root `path_filter_hint` to `pleb crawl --path-filter`, populate `prefix_counts` on truncated non-sitemap `pleb map` runs, and stop marking `[No focus matches]` condensed crawl stubs as `truncated: true`.
- **YouTube warning dedup**: Deduplicate repeated identical empty-`timedtext` warnings (4× → 1×).
- **MCP `2025-06-18` & CLI parity (strictly preserving `< 9,216 B` `tools/list` with 1,024-byte ID!)**:
  - Return `structuredContent` + concise recovery hints on MCP `isError: true` responses (without leaking CLI `"exit_code"`).
  - Avoid duplicating pretty-JSON inside `pleb_status` `content[0].text` when `structuredContent` carries the object (return a concise 1-line summary in `content[0].text`).
  - Only add compact MCP `annotations` if `tools/list` with a 1,024-byte ID stays strictly `< 9,216 B` (NEVER add `outputSchema`).
  - Fix single-`--section` JSON `sections[]` parity, deduplicate repeated identical `UI-Gated` labels (`"Assets 2" (×6)`), shell-quote exit-5 `--stage '<url>'` hints, and document `"switch"` in `skills/pleb/SKILL.md`.

---

## 3. Wave E2 — Tier 2 Frontier Corpus Batch & PDF/HTML Extraction Fixes

All new corpus fixtures in `tests/corpus/` must be `< 15 KB`, sanitized from `/tmp/pe-srep03/captures/*.raw`, promoted to `"tier":"ratchet"`, and paired with inverse false-positive guards (zero `data/site-rules.json` hacks, zero large binary PDFs committed).

### `E2-1`: Academic PDF Type1/CMMI Math Glyphs, Running Footers, Spurious Headings & Multi-Column XY-Cut (`src/extract/pdf_engine.rs`)
- Diagnose directly against `/tmp/pe-srep03/captures/r3-hostile-spanner-osdi2012-pdf.raw` and `/tmp/pe-srep03/captures/r3-papers-arxiv-2602-13543-twocol.raw`:
  - Map Type1 / Computer Modern (`CMMI` / `CMSY`) glyph encodings (`ε`, `≤`, `,`/`.` vs `;`/`:`, math operators) cleanly without dropping symbols or corrupting `[earliest, latest]`.
  - Detect and strip repeating page running headers/footers across pages so footers never inject mid-sentence between column 1 and column 2.
  - Escape literal leading `#` in body text so lines like `# fragments # directories` aren't promoted into Markdown headings, and suppress footer/math-line false headings.
  - Tighten XY-cut column-gutter detection so `arXiv:2602.13543` Pages 3 & 6 read left-column-then-right-column cleanly while keeping `raft.pdf`, `spanner-osdi2012.pdf`, and single-column spec tables regression-free.
  - Cover all 4 behaviors with deterministic synthetic `assemble_pdf` unit tests (zero large PDFs committed).

### `E2-2`: `frontier_docsrs_line_gutter.html` (`docs.rs` / Generic Source-Viewer Line-Number Gutters)
- Strip numeric line-number gutter columns (`1\n2\n...\nN` inside `<div data-nosnippet>` / `<pre class="line-numbers">` / `<td class="line-numbers">` / source-viewer gutter wrappers) ahead of code blocks so `--max-bytes` captures actual source code instead of `1..729`. Add inverse guard so real numbered lists and numeric tables stay intact.

### `E2-3`: `frontier_mkdocs_tabbed_labels.html` (MkDocs Material `.tabbed-set` / Tabbed Label Pairing)
- From `r3-explore-uv-settings-tabbed-labels.raw`: prevent `<input type="radio"><label>pyproject.toml</label><label>uv.toml</label>` sibling tab headers from smashing into `pyproject.tomluv.toml` with unlabeled code blocks; pair tab labels cleanly with their corresponding `.tabbed-block` / tabbed panels.

### `E2-4`: `frontier_goblog_triple_h1_img.html` (Site-Suffixed `<title>` Triple-H1 Dedup & Full-Width Diagram Indexing)
- From `r3-news-go-blog-jsonv2.raw`: deduplicate site-suffixed `<title>` headings when an identical/prefix-matching `<h1>` already opens the article (preventing triple-H1 bloat in `--outline`), and ensure substantive article diagrams with percentage dimensions (`width="100%"` / no pixel `width` attribute) are indexed in `--resources` rather than silently skipped.

### `E2-5`: `frontier_infoq_article_widgets.html` (In-`<article>` Editorial Widgets & HN Top-Bar Micro-Chrome)
- From `r3-news-infoq-article-boilerplate.raw` and `r3-hostile-hn-{frontpage,thread}-chrome.raw`: prune in-`<article>` social-share / rating / newsletter / sponsor-promo widgets via general structural/ARIA/link-density rules with strict inverse guards; clean HN's 1-row top navbar pipe clutter and `[past][23 comments]` link spacing cleanly without domain rules.

### `E2-6`: `frontier_pricing_sr_only_counters.html` & `frontier_pricing_svg_checkmarks.html` (Accessible Counters, CSS-Grid Checkmarks & Negotiated JSON-LD)
- From `r3-spa-supabase-pricing.raw` and `r3-spa-vercel-pricing.raw`:
  - When a container pairs an `.sr-only` text node with a sibling `aria-hidden="true"` visual clone (animated counters like `$10`), emit the `.sr-only` value once in both `--scope clean` and `--scope full` (never blank `$` in `clean` and never doubled `$1010` in `full`)!
  - Recognize semantic checkmark/cross `<svg>` icons inside pricing comparison grid cells (preserving boolean ✓ / — indicators instead of blank `hobby=, pro=, enterprise=`, via general semantic attributes/table-cell structure without hardcoding SVG `<path d="...">` hashes!) and keep grid columns aligned.
  - Ensure negotiated Cloudflare Markdown (`strategy: "markdown_negotiated"`) runs the same JSON-LD block cleanup as `markdown_mirror` (without breaking inline/fenced examples).

---

## 4. Explicitly Rejected (Standing Invariants)
- **Rejected**: `--ignore-response-cookies` or any weakening of fail-closed `Set-Cookie` refusal on `evidence capture` or `page-cache`.
- **Rejected**: Bypassing DNS-pinned `verified_public_egress` for MCP `public_only` batches or weakening SSRF/auth boundaries.
- **Rejected**: Hardcoding SVG `<path d="...">` hashes, domain-specific `data/site-rules.json` hacks, or YouTube PO-token/CAPTCHA evasion.
- **Rejected**: Adding `outputSchema` or exceeding `9,216 B` on MCP `tools/list` (with 1,024-byte JSON-RPC ID).
