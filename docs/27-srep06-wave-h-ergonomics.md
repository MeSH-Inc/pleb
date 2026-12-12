# Milestone 27: SREP06 Wave H Ergonomics & Frontier Improvements

## 1. Baseline and Goals

SREP06 (`a99fd15`, `/tmp/pe-srep06/comparison-report.md`) broke **`90+`** across every paired cohort (`32` grounded tasks, `242` non-help calls; Gates A & B PASS, `0/235` syntax errors, `0/8` PTY interleaving, `0` bot-challenge retries, `9/9` workers improved on Paired-16):

- **Paired 16-Task SEI**: `42.27 (s1) → 66.24 (s2) → 65.07 (s3) → 73.59 (s4) → 80.69 (s5) → 92.62 / 100 (s6)` (**`+11.93`** vs `s5`, **`+50.35`** vs `s1`; Mechanical-D2 **`89.09`**, 9-worker mean **`91.76`**, CLI calls `−47.8%` vs `s1`, CEF calls `8 -> 1`).
- **Paired 20 / 23 / 26 / 29-Task SEIs**: **`92.02`** (`+11.75`) · **`93.03`** (`+12.15`) · **`91.09`** (`+11.45`) · **`91.32`** (`+11.81`; Old SREP05 Holdout-3 `C4,F4,G4` vaulted `76.36 → 94.19`, **`+17.83`**).
- **Discoverability & Surface Parity**: Zero-Skill H1 (`93.58`) vs. Skill-Guided (`91.94`, gap `−1.64`) and MCP (`93.09`, gap `+0.49`) — tightest parity in SREP history.
- **Anti-Goodhart Catch — Brand-New Unseen SREP06 Holdout-3 (`A5, B5, D4`)**: **`51.94 / 100`** (`A5` `pkg.go.dev/context` flawless in 2 calls / 7.7 KiB; `B5` 2003 `dvips` GFS PDF & `D4` `render.com/pricing` surfaced 6 high-leverage generalization defects across `7` saved captures in `/tmp/pe-srep06/captures/`).

Wave H targets those exact captured root causes to push **All-32 SEI past `92+`** and **Unseen Holdout generalization cleanly above `80+`**, while strictly preserving all standing invariants (`ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B` with 1,024-byte ID and zero `outputSchema`, fail-closed `Set-Cookie` and DNS-pinned `verified_public_egress` privacy/SSRF custody, zero SVG `<path d="...">` hashes, zero CAPTCHA/PO-token evasion, and zero `data/site-rules.json` hacks).

---

## 2. Wave H1 — Focus/CSV Precision, Trailing-Slash `map`, Heading-Only `#sec:0` Alignment & Manifest Hygiene

### `H1-1`: Structured CSV/TSV/NDJSON Atomic Decimals, Zero-Match Atomic Dotfile Warning & Focus Polish (`src/extract/focus.rs`, `src/extract/data.rs`, `src/extract/mod.rs`)
- **Atomic dotted/decimal matching in structured CSV/TSV/NDJSON `--focus`**: Port Wave `G1-1`'s bounded atomic decimal/dotted token matcher into the structured row filter (repro: `/tmp/pe-srep06/captures/r6-papers-gapminder-decimal-focus.raw`) so `--focus "23.599"` and `--focus "82.603"` match only rows containing the bounded literal value rather than splitting into `.23`/`599.`/`82` false positives, while keeping normal text/key matching intact.
- **Explicit zero-match warning for single atomic dotfile/dotted queries**: When the entire `--focus` query is a single atomic dotfile or dotted identifier (e.g., `.python-version`, `TT.now`, `23.599`) and the document contains zero literal occurrences (repro: `/tmp/pe-srep06/captures/r6-explore-uv-layout-dotfile-focus.raw`), emit the explicit zero-match warning (preserving authenticated focus-miss redaction!) instead of silently splitting into subtokens (`python`, `version`) and returning unrelated sections.
- **Definition-section opening prose floor & single-ATX breadcrumbs**:
  - When a matched section defines a focused symbol or matches by heading (e.g., `## Task groups` for `--focus "asyncio.TaskGroup"`, or `crawl --focus` matching `## 2.1. Checkpointing`), retain its opening definition paragraph(s) within budget instead of aggressively eliding core opening prose or trimming the section to a tiny stub.
  - Strip nested `#` prefixes in repeated generic heading breadcrumbs so `#### model\_copy > ##### Parameters` emits cleanly as `##### model\_copy > Parameters` (single ATX prefix).

### `H1-2`: Trailing-Slash Flat `pleb map` `prefix_counts` Suppression & Plain Manifest Stderr Hygiene (`src/crawl.rs`, `src/main.rs`)
- **Trailing-slash flat-slice `prefix_counts`**: Extend Wave `G2-4`'s flat `--path-filter` leaf suppression to trailing-slash single-URL leaf buckets one segment beneath `--path-filter` (e.g., `pydantic.dev/docs/validation/latest/concepts/<slug>/` when every bucket has `count: 1` and represents direct leaf siblings with no multi-URL aggregation), while strictly preserving any slice with `count >= 2` or genuine multi-level directory aggregation.
- **Plain `--resources manifest --metadata-only` stderr hygiene**: Suppress duplicate `Title:` lines and irrelevant full-document `Sections (...)` stderr cues when emitting a plain `--resources manifest --metadata-only` listing.

### `H1-3`: Heading-Only `#sec:0` Semver/Em-Dash Alignment & Evidence Polish (`src/evidence/diff.rs`, `src/evidence/ops.rs`, `src/evidence_command.rs`)
- **3-part semver & em-dash heading-only `#sec:0` alignment**: Align heading-only `#sec:0` roots whose normalized titles differ only by 2- or 3-part version numbers across em-dashes/separators (repro: `/tmp/pe-srep06/captures/r6-evidence-f4-pathlib-sec0-alignment-miss.json`, `# pathlib — Object-oriented filesystem paths — Python 3.12.16 documentation` vs. `3.13.18`, 81 B each) when `#sec:1..N` corroborate the same page — strictly preserving all Wave G numbered-record inverse guards (`# ACME-123` vs `# ACME-456` with generic `## Status / Open` must stay unaligned!).
- **`local_import` HTML `<title>` fallback & error hint polish**:
  - Fall back to sanitized HTML `<title>` when `evidence import` ingests HTML lacking an `<h1>` (e.g., RFC 8288 showing `(untitled)` in `evidence list`).
  - Standardize `; hint:` framing on `robots.txt` refusals and sharpen `invalid_citation` JSON `"hint"` with concrete citation grammar guidance (preserving full credential/URL sanitization).

---

## 3. Wave H2 — Tier 2 Frontier Extraction (`render.com/pricing`, Headerless GFM Tables) & PDF Hard-Hyphen / Ligature / Title Overhaul

All new corpus fixtures in `tests/corpus/` must be `< 15 KB`, sanitized, promoted to `"tier":"ratchet"`, and paired with strict inverse false-positive guards (zero `data/site-rules.json` hacks, zero SVG `<path d="...">` hashes, zero committed PDFs).

### `H2-1`: `frontier_render_css_grid_and_height0.html` (CSS `height:0px` In-DOM Disclosures, Non-`<table>` Tailwind Responsive Grid Dedup & Sticky `markdown_mirror` Fix) (`src/extract/ui_gates.rs`, `src/extract/dom.rs`, `src/extract/html_markdown.rs`, `src/fetch/`)
- From `/tmp/pe-srep06/captures/r6-spa-render-pricing.raw`:
  - **CSS `height:0px` / `overflow:hidden` in-DOM disclosure detection**: When `<button aria-expanded="false">` omits `aria-controls` but an adjacent/sibling container already holds the collapsed content in the DOM via `height: 0px` / `max-height: 0` / `overflow: hidden` / `grid-rows-[0fr]`, classify it as in-DOM (rescuable statically via Cronet `--reveal disclosures` / `--reveal all`) rather than `unmounted` — eliminating the wasted `19.97s` CEF escalation on `render.com/pricing`. Add inverse guard so genuinely empty/unmounted disclosures still classify as `unmounted` and escalate!
  - **Non-`<table>` Tailwind responsive container deduplication**: Extend Wave `G2-1`'s semantic responsive deduplication from `<table>` pairs to paired Tailwind responsive CSS-Grid / `<div>` comparison containers (`lg:hidden` / `md:hidden` / `sm:hidden` paired with a viable `hidden lg:block` / `hidden lg:grid` desktop counterpart covering the same sections/items), strictly preserving Wave G's semantic correspondence guard so distinct mobile-only content, unique links, and controls are never deleted!
  - **Fix sticky `markdown_mirror` drop after `--source literal` / CEF**: Ensure prior `--source literal` or CEF fetches on a URL do not poison subsequent default `--source auto` requests (including `--offset` and `--no-cache`) from resolving `<link rel="alternate" type="text/markdown">`, strictly preserving fail-closed `Set-Cookie`, digest, and `site_cache` invariants, with a loopback integration test.

### `H2-2`: `frontier_headerless_gfm_table.html` (Valid GFM `| --- |` Delimiters on Headerless `<table><tbody>` Tables) (`src/extract/html_markdown.rs`)
- From `/tmp/pe-srep06/captures/r6-spa-render-pricing.raw` and `/tmp/pe-srep06/captures/r6-hostile-ja-wikipedia-sqlite.raw`:
  - When a `<table>` has no column header row (or after empty-header stripping in `--scope clean`/`article`), emit a valid GFM table structure with a `| --- |` separator row (without promoting a data record into a fake column header or dropping rows!) rather than bare pipe-delimited lines lacking `| --- |`. Preserve `--scope full` and standard headered tables untouched, with inverse guards.

### `H2-3`: PDF Hard ASCII `U+002D` Line-Wrap Dehyphenation, Unicode Ligature NFKC (`U+FB00..U+FB06`) & Filename `/Title` Rejection (`src/extract/pdf_engine.rs`, `src/extract/pdf.rs`)
- Diagnose offline read-only against `/tmp/pe-srep06/captures/r6-hostile-spanner-osdi2012.raw`, `r6-hostile-bigtable-osdi06.raw`, `/tmp/pe-srep04/captures/r4-papers-mapreduce-osdi04-pdf.raw`, `/tmp/pe-srep02/captures/r2-papers-raft-twocol-pdf.raw` (zero PDFs committed!):
  - **Principled hard ASCII `U+002D` line-wrap dehyphenation**: Conservatively rejoin mid-word hard ASCII hyphens across wrapped PDF prose lines (e.g., `work-loads`, `an-other`, `un-like`, `Person-alized`, `al-lows`, `pa-rameters`, `infrastruc-ture`, `communi-cation`, `uncommit-ted`, `con-figurations`, and column-wrap splits like `la-\n\ntency` / `con-\ntains` when layout confirms wrap) using principled lexical/morphological/layout evidence rather than expanding hardcoded word lists — strictly preserving real compounds (`read-only`, `two-phase`, `lock-free`, `client-server`, `key-value`, `UTF-8`, `x86-64`, `re-sign`, `re-creation`), subtraction operators (`123 -\n4`), and fenced code blocks!
  - **Unicode presentation-form ligature NFKC (`U+FB00..U+FB06` → ASCII)**: Normalize `ﬀ`/`ﬁ`/`ﬂ`/`ﬃ`/`ﬄ`/`ﬅ`/`ﬆ` during PDF extraction before heading/focus/evidence indexing so `dvips` PDFs (GFS SOSP 2003) extract ASCII `offers`/`different`/`efficient`/`file` and `--focus "offers"` hits cleanly.
  - **Filename `/Title` rejection**: Reject filename-like PDF `/Title` metadata (`.dvi`, `.tex`, `.ps`, `.eps`, `.pdf`, `.doc`, `.docx`, `Microsoft Word - ...`) in favor of the Page 1 heading (`The Google File System` instead of `Title: paper.dvi`), with inverse guards preserving legitimate dotted titles (`SQLite 3.22.0 Release Notes`, `Node.js Guide`).
  - **Negative numeric math exponents**: Conservatively reconstruct clear negative numeric powers (`10^-9`, `10^-6`) while strictly preserving all Wave G footnote/version/date/table/identifier inverse guards and line-level fence protection!
  - Cover all four with synthetic `assemble_pdf` tests + inverse guards (zero PDFs committed).

---

## 4. Explicitly Rejected (Standing Invariants)
- **Rejected**: Replaying unverified CLI `page-cache` entries (`verified_public_egress: false`) into `public_only` MCP `requests[]` batches (preserving `unverified_cli_entry_replays_only_in_ordinary_mcp_single`).
- **Rejected**: Weakening fail-closed `Set-Cookie` refusal on `evidence capture` or `page-cache`.
- **Rejected**: Hardcoding SVG `<path d="...">` hashes, domain-specific `data/site-rules.json` hacks, or YouTube PO-token/CAPTCHA evasion.
- **Rejected**: Adding `outputSchema` or exceeding `9,216 B` on MCP `tools/list` (with 1,024-byte JSON-RPC ID).
