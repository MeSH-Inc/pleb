# Milestone 26: SREP05 Wave G Ergonomics & Frontier Improvements

## 1. Baseline and Goals

SREP05 (`56bd503`, `/tmp/pe-srep05/comparison-report.md`) cleared **`80+`** across all three core paired cohorts (`29` grounded tasks, `261` non-help calls; Gates A & B PASS, `0/252` clap syntax errors, `0/8` PTY interleaving, only `3` raw bug captures needed across all 29 tasks):

- **Paired 16-Task SEI**: `42.27 (s1) → 66.24 (s2) → 65.07 (s3) → 73.59 (s4) → 80.69 / 100 (s5)` (**`+7.10`** vs `s4`, **`+38.42`** vs `s1`; **`83.33`** ex-YouTube, 9-worker mean **`82.93`**, `r5-news 92.64`, `r5-docs 91.49`, `MCP H2 90.63`).
- **Paired 20-Task SEI**: `80.27` (`+7.37`); **Paired 23-Task SEI**: `80.88` (`+6.19`); **Paired 26-Task SEI**: `79.64` (`+6.94`; former SREP04 Holdout-3 `A4,B4,E4` jumped `57.88 → 72.51`, **`+14.63`**).
- **Brand-New Unseen SREP05 Holdout-3 (`C4,F4,G4`)**: **`76.36 / 100`** — highest unseen holdout score ever (`0` syntax errors, `0` uncontrolled blowups, `0` CEF spawns, `93.75%` D4 fidelity).

Wave G targets the Top 5 remaining clusters surfaced in `/tmp/pe-srep05/comparison-report.md` to push Paired-16 SEI toward **`88+`** while strictly preserving every standing invariant (`ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B` with 1,024-byte ID, fail-closed `Set-Cookie` and DNS-pinned `public_only` privacy/SSRF custody, zero SVG `<path d="...">` hashes, zero CAPTCHA/PO-token evasion, and zero `data/site-rules.json` hacks).

---

## 2. Wave G1 — `--focus`/CLI Precision, Actionable Cues, `evidence diff` Summary & MCP/YouTube Polish

### `G1-1`: `--focus` Precision & `--raw --max-bytes` Contract (`src/extract/focus.rs`, `src/arguments/`, `src/cli.rs`, `README*.md`, `skills/pleb/SKILL.md`)
- **Atomic dotted/decimal/path tokens & phrase priority**: Keep dotted/decimal/leading-dot identifiers (`23.599`, `TT.now`, `.python-version`, `1.100.1`) atomic during exact-match and compound prioritization before falling back to split subtokens, and weight contiguous multi-word phrases (`"Table 2"`, `"Election Safety"`) strongly above scattered single-token OR hits while preserving sparse BM25 bounds.
- **Stop silently bypassing `--focus` on `< 12 KiB` documents**: Apply focus section selection and explicit zero-match warnings even when total document bytes are below `--max-bytes` (preserving authenticated focus-miss redaction and tight-budget tests!).
- **Ancestor context on repeated generic headings**: When `--focus` selects repeated generic child headings (`### Options`, `### Parameters`, `### Examples`, `### Usage`), prepend parent heading context (`## uv run > ### Options`) so callers know which parent section the block belongs to.
- **Reject `--raw --max-bytes` honestly**: Enforce conflict validation when `--raw` is combined with `--max-bytes` (consistent with `--raw` rejecting extraction/projection flags) instead of silently ignoring `--max-bytes`.

### `G1-2`: `--reveal` CEF Guard, Compound `UI-Gated:` Cues, Status/Command-Aware Hints & Feed/Sections Cues (`src/fetch/mod.rs`, `src/extract/ui_gates.rs`, `src/main.rs`, `src/extract/feed.rs`, `src/extract/mod.rs`)
- **Skip unnecessary CEF escalation on `--reveal`**: Under `--render auto --reveal <tabs|disclosures|all>` (including `--source literal --reveal all`), skip CEF escalation when static Cronet HTML has zero unmounted tabs/disclosures of the requested kind and is not an empty JS shell / blocked / explicit `--render cef` (even if read-only `switch` controls exist).
- **Compound `UI-Gated:` cues**: Preserve actionable `--reveal disclosures` / `--reveal tabs` guidance inside `UI-Gated:` cues even when read-only `switch` controls coexist on the same page.
- **Status- and command-aware CLI JSON `"hint"`**: Fix misleading `"Check the tool arguments and access permissions."` on HTTP 404 (emit URL/map guidance) and fix contradictory `"Check the input MIME type and supply supported text."` on remote binary `pleb fetch` exit 5 (emit `--stage` / `--raw -o` guidance, keeping `"supply supported text"` only for offline `pleb extract`!).
- **Feed, umbrella `Sections:`, plain `--resources manifest --metadata-only`, and batch mirror cues**:
  - Mention `--max-entries <N>` in cues for large/truncated feeds (`> 12 KiB`) and downgrade explicit user `--max-entries` from `Warning:` to a neutral note.
  - Expand `###` child headings in `Sections (...)` stderr cues when one umbrella `##` or `<h1>` owns `>= 75%` of document bytes.
  - Allow plain-text `--resources manifest --metadata-only` without requiring `--json`/`--jsonl`.
  - Include target URL attribution on multi-URL batch mirror cues.

### `G1-3`: Consolidated `evidence diff` Header, Top-Level JSON Truncation Fields, Heading-Only `#sec:0` Alignment & Error Hints (`src/evidence/diff.rs`, `src/evidence_command.rs`, `src/schema.rs`, `skills/pleb/SKILL.md`)
- **Consolidated truncation header & top-level JSON fields**: Replace repeated per-section truncation banners in whole-snapshot alignment diff plain text with one consolidated top-level summary (`Changed / Added / Removed / Unchanged / Truncated — pass --max-bytes N`), and expose top-level `truncated` and `recommended_max_bytes` in `evidence diff --json` (validating against `src/schema.rs`).
- **Heading-only `#sec:0` alignment**: Align heading-only `#sec:0` roots (e.g., 81 B Python 3.12→3.13 `pathlib` with zero body prose) when normalized versioned title matches AND subsequent `#sec:1` / document body corroborates the same page (keeping unrelated numbered tickets/records strictly unaligned!).
- **Actionable evidence error hints & enriched `evidence list`**: Add recovery hints to `robots_disallowed` (noting strict `robots.txt` enforcement on `evidence capture`), mixed-operand diff errors, and out-of-range `#sec:99` errors; include title, unit count, and origin in plain `evidence list`; document `evidence capture` `robots.txt` and `import -` stdin usage in `skills/pleb/SKILL.md`.

### `G1-4`: MCP Polish, Search `--help` Freshness Docs & Honest YouTube `timedtext` Guidance (`src/mcp.rs`, `src/schema.rs`, `src/arguments/search.rs`, `src/extract/youtube.rs`, `src/fetch/resources.rs`)
- **MCP parity inside `9,216 B`**: Set `pleb_fetch` MCP annotations to `readOnlyHint: false, destructiveHint: false, openWorldHint: true` (staging writes LRU-evicted cache artifacts rather than destroying user data; `pleb_evidence` retains `destructiveHint: true`), and expose the `daemon` status block in `pleb_status` `structuredContent` matching CLI `pleb status --json`. Strictly preserve `tools/list < 9,216 B` with a 1,024-byte JSON-RPC ID and zero `outputSchema`!
- **Search `--help` freshness routing**: Document `--provider auto` freshness routing concisely in `pleb search --help` and `README-FULL.md`.
- **Honest YouTube 0-byte `timedtext` guidance**: When anonymous YouTube `api/timedtext` returns HTTP 200 / 0 bytes, emit one clear diagnostic stating that anonymous `timedtext` returned 0 bytes and `--render cef` cannot bypass YouTube's session gate (suggesting linked transcripts or companion docs instead of wasted CEF retries — strictly honoring the anti-bot boundary).

---

## 3. Wave G2 — Frontier Extraction, PDF Hyphens/Superscripts & Content-First `crawl`

All new corpus fixtures in `tests/corpus/` must be `< 15 KB`, sanitized from `/tmp/pe-srep05/captures/*.raw` or prior captures, promoted to `"tier":"ratchet"`, and paired with inverse false-positive guards (zero `data/site-rules.json` hacks, zero SVG `<path d="...">` hashes, zero large binary PDFs committed).

### `G2-1`: `frontier_reveal_responsive_hidden.html` (`--reveal` Responsive Breakpoint Guard)
- From `/tmp/pe-srep05/captures/r5-spa-supabase-pricing.raw`: preserve Tailwind/CSS responsive viewport-hiding (`sm:hidden`, `md:hidden`, `lg:hidden`, `xl:hidden` alongside paired desktop containers) during `--reveal` disclosure/tab expansion so `--reveal all` does not resurrect duplicate mobile tables beside desktop tables. Add inverse guard so genuine hidden disclosures/tabs (`hidden`, `display:none` without responsive breakpoint mirror) still reveal cleanly!

### `G2-2`: `frontier_mediawiki_chrome.html` & `frontier_dt_bold_toc_anchor.html` (MediaWiki Chrome, Heading Self-Anchors & `<dt><b>` Double-Bolding)
- From `/tmp/pe-srep05/captures/r5-hostile-ja-wikipedia-sqlite.raw`:
  - Prune MediaWiki/wiki edit-pencil icon links (`OOjs_UI_icon_edit*`, `.mw-editsection`), bottom `.catlinks` category blocks, and template `[±]` edit bars cleanly in `--scope clean`/`article`, and suppress empty table header rows (`|  |  |`).
  - Unwrap Sphinx/MkDocs heading self-anchors (`<a class="headerlink">`, `<a class="toc-backref">`) and prevent `<dt><b>...</b></dt>` from emitting quadruple-asterisk `****bold****`.
  - Add strict inverse guards preserving substantive content tables, real bold definitions, and real article links.

### `G2-3`: PDF Soft-Hyphen Recovery, Numeric Superscripts & Nested `--section` Page Breadcrumbs (`src/extract/pdf_engine.rs`, `src/extract/focus.rs`)
- Improve conservative mid-word soft line-break hyphen rejoining across wrapped PDF prose lines (recovering `ter-abytes`, `exter-nal`, `Paral-lel`, `fail-ures` across Spanner, MapReduce, Bigtable, and Raft while strictly preserving real compounds like `read-only`, `two-phase`, `client-server`, `UTF-8`, `x86-64`, and fenced code blocks!).
- Reconstruct clear numeric superscripts (`10^10`) when a smaller raised numeric span sits immediately after a numeric base, without corrupting footnote numbers or normal inline text.
- Preserve ancestor `## Page N` heading context when `--section` matches a nested PDF subheading (`## Page 2` preserved on `--section "2.2 Types"`).
- Cover with synthetic `assemble_pdf` & `--section` unit tests + inverse guards (zero large PDFs committed).

### `G2-4`: Content-First `pleb crawl` Frontier & `pleb map` Flat-Slice Prefix Noise (`src/crawl.rs`)
- Ensure `pleb crawl` prioritizes `<main>` / `<article>` / primary content links strictly ahead of `<header>` / `<nav>` / `<footer>` / top navigation-bar links (including legacy top-bar tables like `sqlite.org`!) so bounded `--max-pages` crawls spend their budget on substantive pages rather than navbar links.
- Suppress all-`count: 1` filename leaf noise in `pleb map` `prefix_counts` when every bucket under a flat `--path-filter` slice has count 1. Add unit tests for both!

---

## 4. Explicitly Rejected (Standing Invariants)
- **Rejected**: Weakening fail-closed `Set-Cookie` refusal on `evidence capture` or `page-cache`.
- **Rejected**: Bypassing DNS-pinned `verified_public_egress` for MCP `public_only` batches or weakening SSRF/auth boundaries.
- **Rejected**: Hardcoding SVG `<path d="...">` hashes, domain-specific `data/site-rules.json` hacks, or YouTube PO-token/CAPTCHA evasion.
- **Rejected**: Adding `outputSchema` or exceeding `9,216 B` on MCP `tools/list` (with 1,024-byte JSON-RPC ID).
