# Milestone 25: SREP04 Wave F Ergonomics & Frontier Improvements

## 1. Baseline and Goals

SREP04 (`1808856`, `/tmp/pe-srep04/comparison-report.md`) verified Wave E and the full 4-phase dependency reroll across 26 grounded tasks (`16` paired `A1..H2` + `4` `srep02`-paired `A3,B3,D3,E3` + `3` `srep03`-paired `C3,F3,G3` + `3` brand-new unseen holdouts `A4,B4,E4`; Gates A & B PASS, `0` blowups across `272` calls, `0/8` PTY interleaving, **zero dependency-reroll regressions**):

- **Paired 16-Task SEI**: `42.27 (s1) → 66.24 (s2) → 65.07 (s3) → 73.59 / 100 (s4)` (**`+8.52`** vs `s3`, **`+31.32`** vs `s1`; 9-worker mean **`77.02`**, CLI calls **`-30.4%`** vs `s1`, follow-up cache hit rate **`52.6%`**).
- **Paired 20-Task SEI**: `62.89 (s2) → 65.06 (s3) → 72.90 / 100 (s4)` (**`+7.84`**).
- **Paired 23-Task SEI**: `64.65 (s3) → 74.69 / 100 (s4)` (**`+10.04`**; former SREP03 Holdout-3 `C3,F3,G3` surged `62.50 → 87.05`, **`+24.55`**).
- **Brand-New Unseen Holdout-3 (`A4,B4,E4`)**: `57.88 / 100` (`0` syntax errors, `0` blowups, `0` CEF spawns), exposing 4 concrete unseen defects.

Wave F targets the Top 5 remaining highest-leverage clusters surfaced in `/tmp/pe-srep04/comparison-report.md` to push Paired-16 SEI past `80+` while strictly preserving every standing invariant (`ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B` with 1,024-byte ID, fail-closed `Set-Cookie` and DNS-pinned `public_only` privacy/SSRF custody, zero SVG `<path d="...">` hashes, zero CAPTCHA/PO-token evasion, and zero `data/site-rules.json` hacks).

---

## 2. Wave F1 — `--focus`/Batch, Water-Filling `evidence diff`, Hints/Classifications & MCP/SKILL Polish

### `F1-1`: `--focus` Tail-Scrap Elimination, CJK Phrase/Compound Priority, HTML Code Windowing & Batch `next_offset` (`src/extract/focus.rs`, `src/fetch/batch.rs`, `src/main.rs`)
- **Tail-scrap elimination**: When adding another trailing section/excerpt in `--focus` would leave too little remaining budget to fit a meaningful complete sentence or clause (avoiding 1-char/1-word scraps like `"V"`, `"r"`, `"data"`, or bare trailing `"-"`), omit that trailing partial section cleanly instead of appending garbage, and emit clear ellipsis/truncation indicators when mid-section excerpts are cut.
- **Exact CJK phrase & compound `_`/`-` priority**: On CJK queries (e.g., `ブランチテストカバレッジ`), weight exact multi-char substring/phrase matches strongly above stray 2-char overlapping bigrams (`スト`, `ラン`) so unrelated sections do not flood or displace the exact matching section (`r4-hostile-ja-wikipedia-sqlite.raw`). Preserve strong compound `_`/`-` identifier priority (`UV_PYTHON`, `requires-python`, `read-only`) over single-token splits (`r4-explore-sqlite-wal.raw`).
- **HTML `<pre><code>` windowing & earlier-match notices**: Extend code-windowing (`+/-15` lines with doc-comment context) to oversized fenced code blocks extracted from HTML `<pre><code>` pages (not only `raw_source`), and when earlier high-scoring sections/matches in source files (`mutex.rs`) are skipped before a matched window, note omitted earlier lines cleanly.
- **Batch `next_offset` parity**: Whenever default `<= 32 KiB` aggregate CLI batch clamping shortens an item (plain `Next-Offset:` or `--jsonl` `next_offset`), always recompute and emit accurate `next_offset` / `truncated: true` metadata on the clamped record so callers can immediately resume from the exact cutoff byte.

### `F1-2`: Whole-Snapshot `evidence diff` Water-Filling Allocator, `#sec:0` Alignment, Primary Parent Citations & Plain `outline` Breadcrumbs (`src/evidence/diff.rs`, `src/evidence/search.rs`, `src/evidence_command.rs`, `src/mcp.rs`, `src/fetch/acquire.rs`)
- **Max-min water-filling diff budget allocator**: Replace sequential `remaining / remaining_units` budgeting in `src/evidence/diff.rs` (which stranded `20.4 KiB` of unused budget under `--max-bytes 40976` and emitted a circular `pass --max-bytes 40976` hint!) with up-front max-min water-filling across changed units plus newline-safe truncation. Passing the exact recommended `--max-bytes` value must guarantee zero truncation across all computed changed units!
- **Corroborated versioned `#sec:0` alignment**: Ensure versioned/renumbered `#sec:0` root headings (e.g., Python 3.12→3.13 `json.html`, PostgreSQL 15→17 `wal-intro.html`) align cleanly when normalized title + body similarity corroborate the same document, while keeping unrelated `# Issue 123` vs `# Issue 987` unaligned.
- **Primary parent `#sec:N` citations in `evidence search`**: Surface the full parent section citation (`#sec:N`) ahead of the byte-sliced `snippet_citation` (`#sec:N@start..end`) in both CLI plain text and MCP `pleb_evidence(search)` `content[0].text` so agents read the whole clean passage first while retaining exact snippet replay handles.
- **Plain `evidence outline` breadcrumbs & `robots.txt` full URL**: Include parent `heading_path` breadcrumbs in plain `pleb evidence outline` output (matching `--json`), emit actionable guidance on `edit_work` skips, and report the full disallowed URL path (not origin-only) in `robots.txt` refusal errors.

### `F1-3`: Fix 4 Misleading Hints & Classifications (`src/extract/mod.rs`, `src/crawl.rs`, `src/policy/classify.rs`, `src/main.rs`, `src/fetch/mod.rs`, `skills/pleb/SKILL.md`)
- **`pleb extract` SVG hint**: Remove the nonexistent `--raw` flag suggestion from `pleb extract`'s standalone SVG footer hint (eliminating the sole syntax error across all 272 SREP04 calls!), keeping `--raw` only on `pleb fetch` where `--raw` exists. Document standalone `.svg` extraction in `skills/pleb/SKILL.md`.
- **Redirect-aware & depth-aware `pleb map` hints**: When a seed URL redirects (including cross-subdomain redirects like `docs.pydantic.dev/latest/` → `pydantic.dev/docs/validation/latest/`), print the redirected origin/path clearly and compute `path_filter_hint` cleanly without duplicating overlapping path segments (never suggesting `/docs/validation/latest/get-started/latest/concepts/`!). Bucket `Top prefixes:` one path segment deeper than the active `--path-filter` prefix when `--path-filter` is set.
- **`google.com/sorry/index` challenge classification**: Classify HTTP 429 / 200 `/sorry/index` interstitials carrying active anti-bot/unusual-traffic challenge markers as `FetchError::Challenge` (`block_reason: "bot_challenge"`, exit `2`, zero retries) rather than generic `rate_limited`, and document `rate_limited` cleanly in `skills/pleb/SKILL.md`.
- **`markdown_mirror` / `markdown_negotiated` stderr cue & CLI JSON `"hint"` parity**: When `--source auto` serves a `markdown_mirror` or `markdown_negotiated` representation, include a concise cue indicating `--source literal` is available for live HTML/UI gates; include `"hint"` in CLI `--json` error envelopes when a recovery hint exists (matching MCP `structuredContent.hint`).

### `F1-4`: MCP `2025-06-18` Compact `annotations` Inside `9,216 B` (`src/mcp.rs`, `tests/cli_tests/schema.rs`)
- Add compact MCP `2025-06-18` tool `annotations` (e.g. `readOnlyHint`, `idempotentHint`, `destructiveHint`, `openWorldHint`) across remaining `pleb_*` tools **strictly within the `< 9,216 B` `tools/list` ceiling (with 1,024-byte JSON-RPC ID)** — never add `outputSchema` and verify exact wire bytes via `tests/cli_tests/schema.rs`!

---

## 3. Wave F2 — Tier 2 Frontier Corpus Batch & PDF/HTML Extraction Fixes

All new corpus fixtures in `tests/corpus/` must be `< 15 KB`, sanitized from `/tmp/pe-srep04/captures/*.raw`, promoted to `"tier":"ratchet"`, and paired with inverse false-positive guards (zero `data/site-rules.json` hacks, zero SVG `<path d="...">` hashes, zero large binary PDFs committed).

### `F2-1`: Live `docs.rs` `<code>` Line-Number Gutter & Sole `#side-menu` Preservation (`src/extract/dom.rs`)
- From `r4-docs-docsrs-clap-cargo-toml.raw` and `r4-docs-docsrs-clap-changelog.raw`:
  - Allow `source_gutter()` to match live `docs.rs` `<div data-nosnippet><pre id="line-numbers"><code><a href="#1">1</a>...` line-number gutters (where every child inside `<code>` is an anchor/span line-number element, distinguishing it cleanly from actual `<pre class="line-numbers"><code>1\n2\n3</code></pre>` raw code examples and headered `<th>` data tables!).
  - Preserve `#side-menu` / directory-index containers when stripping them leaves the document effectively empty (`< 256` bytes of remaining body prose) so `docs.rs` source directory pages remain navigable in `--scope clean`!
  - Update `tests/corpus/frontier_docsrs_line_gutter.html` / add `tests/corpus/frontier_docsrs_dir_listing.html` + strict inverse guards.

### `F2-2`: Primary In-`<main>` Link-List Preservation (`src/extract/dom.rs`)
- From `r4-explore-sqlite-funclist.raw` and `r4-spa-fosdem-event-links-stripped.raw`:
  - Exempt primary content link lists inside `<main>` / `<article>` / primary content wrappers following a content heading (`<h2>`/`<h3>` like `<h3>Links</h3><ul>` or multi-column API index `<div class="columns"><ul>` representing the core page body) from `collect_link_density_prune_ids()`, while keeping navbars, footers, sidebars, and unrelated link-farm chrome pruned.
  - Add sanitized `< 15 KB` fixtures `tests/corpus/frontier_main_api_linklist.html` and `tests/corpus/frontier_event_links_section.html` + inverse guards.

### `F2-3`: PDF Type 1 `fi`/`fl` Ligatures, Full-Width Tables, Soft Hyphens & Combining Overbars (`src/extract/pdf_engine.rs`)
- Diagnose directly against `/tmp/pe-srep04/captures/r4-papers-mapreduce-osdi04-pdf.raw` and `/tmp/pe-srep04/captures/r4-hostile-spanner-osdi2012.raw` (and regression-check `r2-papers-raft-twocol-pdf.raw` and `r3-papers-arxiv-2602-13543-twocol.raw`):
  - Map Type 1 / TeX OT1 single-byte ligature encodings (`0x02` `fi`, `0x03` `fl`, `0x00`/`0x01` `ff`/`ffi`/`ffl` when `/ToUnicode` is absent and no explicit conflicting `/BaseEncoding` is declared) so MapReduce extracts `Simplified`, `Refinements`, and `Configuration` cleanly!
  - Detect full-width multi-column PDF tables (e.g., 3–5 aligned tabular columns spanning the full page width at consistent row baselines) BEFORE testing for a 2-column prose gutter so Spanner Page 6 Table 2 stays row-ordered instead of vertically bisected!
  - Rejoin obvious mid-word soft line-break hyphens across wrapped prose lines (preserving real compound hyphenated words!) and preserve combining math accents/overbars (`ε̄`) when positioned directly above a base glyph.
  - Add synthetic `assemble_pdf` unit tests + inverse guards (zero large PDFs committed).

### `F2-4`: SaaS Responsive Table Dedup, Inline-Flex Spacing, `role="radio"` Toggles & Pricing Grid Polish (`src/extract/dom.rs`, `src/extract/html_markdown.rs`, `src/extract/ui_gates.rs`)
- From `r4-spa-supabase-pricing-literal.raw` and `r4-spa-vercel-pricing-grid.raw`:
  - Suppress duplicate responsive viewport-only table clones (e.g. Tailwind `hidden lg:table` paired with `lg:hidden` sibling carrying identical pricing rows) and ensure clean inline spacing between adjacent inline-flex elements.
  - Index non-form content-landmark `role="radio"` / `role="radiogroup"` plan/billing toggle controls in `ui_gates.rs` (with strict inverse guard against ordinary `<form>` radio buttons!).
  - Render explicitly empty comparison grid cells cleanly without emitting noisy `[unknown]` labels where the cell is structurally empty, while preserving zero SVG `<path d="...">` hashes and strict inverse guards against misclassifying unlabeled warning/x icons.
  - Add sanitized `< 15 KB` fixture `tests/corpus/frontier_responsive_table_radio.html` + inverse guards.

### `F2-5`: Trailing Fenced Schema.org JSON-LD Cleanup on Markdown Mirrors & Contextual Diagram Indexing (`src/extract/native_markdown.rs`, `src/extract/resources.rs`)
- Strip trailing standalone fenced `` ```json `` blocks containing pure Schema.org JSON-LD (`"@context"` + `"schema.org"` + `"@type"`) at the end of `markdown_mirror` / `markdown_negotiated` documents (with strict inverse guard preserving mid-document tutorial/prose JSON-LD examples!).
- Allow empty-`alt=""` non-tiny substantive content diagrams inside `<main>`/`<article>` when explicitly wrapped in `<figure>` or accompanied by substantive figure/diagram cues (while strictly blocking `dot.gif`, 1px trackers, `style="width:100%;width:12px"`, and decorative UI icons!).

---

## 4. Explicitly Rejected (Standing Invariants)
- **Rejected**: Weakening fail-closed `Set-Cookie` refusal on `evidence capture` or `page-cache`.
- **Rejected**: Bypassing DNS-pinned `verified_public_egress` for MCP `public_only` batches or weakening SSRF/auth boundaries.
- **Rejected**: Hardcoding SVG `<path d="...">` hashes, domain-specific `data/site-rules.json` hacks, or YouTube PO-token/CAPTCHA evasion.
- **Rejected**: Adding `outputSchema` or exceeding `9,216 B` on MCP `tools/list` (with 1,024-byte JSON-RPC ID).
