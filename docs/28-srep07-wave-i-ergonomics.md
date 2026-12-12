# Milestone 28: SREP07 Wave I Ergonomics & Frontier Improvements

## 1. Baseline and Goals

SREP07 (`b6b5f1b`, `/tmp/pe-srep07/comparison-report.md`) delivered a new all-time high on Paired-16 (**`93.20 / 100`**, `+50.93` vs. `srep01`), a **`+28.40 pt`** surge on Old SREP06 Holdout-3 (`51.94 → 80.34`), the highest unseen holdout score in SREP history (**`76.92`** on `C5, E5, F5`), **`0` wasted CEF spawns across all 35 tasks**, and the tightest CLI-vs-MCP parity across all 7 runs (`+0.16 pts`), while **Non-D3 (`/85`) rose on all 8/8 paired cohorts**.

At the same time, SREP07's strict audit surfaced the single biggest remaining structural gap — unbounded default single-URL plain `pleb fetch` stdout (`4/4` audited blowups costing `−5.0` to `−8.8 pts` on `D3`) — alongside 12 crisp captures under `/tmp/pe-srep07/captures/`.

Wave I targets all 5 remaining clusters to push **Paired-16 past `95+`**, **All-35 past `92+`**, and **zero default uncontrolled blowups** while strictly preserving every standing invariant (`ratchet == 1.000`, `untyped_error_matches == 0`, MCP `tools/list < 9,216 B` with 1,024-byte ID and zero `outputSchema`, fail-closed `Set-Cookie` and DNS-pinned `verified_public_egress` custody, zero SVG `<path d="...">` hashes, zero CAPTCHA/PO-token evasion, and zero `data/site-rules.json` hacks).

---

## 2. Wave I1 — Single-URL Fetch Cap, Focus Definition/Identifier Precision, Dual-H1 `#sec:0` Alignment & Redirect/Cue Polish

### `I1-1`: Default Single-URL Plain `pleb fetch` Stdout Cap (`<= 32 KiB`) (`src/main.rs`, `src/arguments/document.rs`, `README.md`, `README-FULL.md`, `llms-full.txt`, `skills/pleb/SKILL.md`)
- Apply a default `32 KiB` (`32_768 B`, matching multi-URL batch fetch) stdout cap on plain single-URL `pleb fetch` when `--max-bytes` is omitted, `!raw`, `!json`, `!jsonl`, `-o` is omitted, `--scope != full`, and no `--focus`/`--section`/`--outline`/`--metadata-only` projection is active.
- When capped, emit clean truncation framing (`Next-Offset: <N>`, `Sections (...)`, and concise recovery guidance: `pass --offset <N>, --section "...", --focus "...", --max-bytes <N>, or --scope full`) so bare fetches on long transcripts or 14–18 page PDFs never cause accidental `> 40 KiB` context blowups.
- Keep `--json`, `--jsonl`, `--raw`, `-o <file>`, `--scope full`, explicit `--max-bytes <N>`, `--focus`, `--section`, `--outline`, and MCP contracts unchanged. Update CLI help, `README.md`, `README-FULL.md`, `llms-full.txt`, `skills/pleb/SKILL.md`, and parity tests cleanly.

### `I1-2`: `--focus` Sphinx `<dt>` Definition-Body Floor, Trailing `[...]` & `CamelCase`/`snake_case` Identifier Protection (`src/extract/focus.rs`, `src/extract/mod.rs`)
- **Sphinx `<dt>` definition-body floor & trailing `[...]`**: From `/tmp/pe-srep07/captures/r7-docs-a3-taskgroup-focus-elision.raw`, retain the opening definition paragraph(s) immediately following bold/Sphinx `<dt>` class or function signatures (`**class asyncio.TaskGroup**`) within budget, and always emit a trailing `[...]` marker whenever trailing paragraphs inside a matched section are omitted.
- **Atomic `snake_case` & `CamelCase` identifier protection**: From `/tmp/pe-srep07/captures/r7-explore-focus-snake-case-fallback.raw` and `/tmp/pe-srep07/captures/r7-docs-a5-pkg-go-dev-focus-chrome.raw`, treat single-token `snake_case` (`union_by_name`, `model_validate_json`) and multi-hump `CamelCase` (`WithCancelCause`, `TaskGroup`) focus queries as exact/escaped atomic identifiers first — emitting an explicit zero-match warning when a single identifier query has zero literal occurrences instead of splitting into generic subtokens (`name`, `With`) and returning unrelated sections!

### `I1-3`: Dual-H1 Heading-Only `#sec:0` Alignment (`pathlib` & `dataclasses`) & Minor Evidence Polish (`src/evidence/diff.rs`, `src/evidence_command.rs`)
- **Dual-H1 heading-only `#sec:0` alignment**: Fix the root cause verified in `/tmp/pe-srep07/captures/r7-evidence-f4-pathlib-diff.json` and `r7-evidence-f5-dataclasses-diff.json`: Sphinx/Python docs emit two `heading_path.len() == 1` units (`#sec:0` synthesized from `<title>` with version `3.12.16` vs `3.13.18` and empty body, plus `#sec:1` from the document `<h1>`), which previously caused `unique_match` (`single_root`) to return `false` and skip `roots_with_context()`. Allow a heading-only `#sec:0` (`byte_start == 0`, `heading_path.len() == 1`, empty body) to align as `Changed #sec:0` when normalized versioned title matches AND `#sec:1..N` corroborate the same page — strictly preserving ALL numbered-record inverse guards (`# ACME-123` vs `# ACME-456`, `# ACME-1.2.3` vs `# ACME-1.2.4`).
- **Minor evidence formatting & plain hint polish**: Eliminate empty `()` / trailing spaces on genuinely untitled bare-`<pre>` `#doc` imports (`rfc5988`/`rfc8288`) and include `; hint:` in plain-mode `invalid_citation` stderr (preserving zero raw-input echoing).

### `I1-4`: Version-Alias Redirect `--path-filter` Substitution Hint, Cue Arithmetic, Search `/index.md` Dedup & `pleb_status` Daemon Text (`src/crawl.rs`, `src/extract/focus.rs`, `src/search/`, `src/mcp.rs`)
- **Version-alias redirect `--path-filter` hint**: From `/tmp/pe-srep07/captures/r7-explore-duckdb-redirect-filter-hint.raw`, when a seed redirects across a version-alias prefix (`/docs/stable/` → `/docs/2.0/`) and `--path-filter` starts with the pre-redirect seed prefix (`/docs/stable/data/`), suggest the substituted post-redirect filter (`try "/docs/2.0/data/"`).
- **Cue arithmetic & collapsed-sections breadcrumbs**: Align `Sections (N headings)` total vs. `shown + (+M more)` counts cleanly, and include repeated-heading breadcrumbs inside `<!-- Collapsed sections: ... -->`.
- **Search `/index.md` dedup & `pleb_status` text daemon summary**: Collapse duplicate `/foo/` vs `/foo/index.md` URL pairs in `pleb search` results, and append compact `| Daemon: running (pid ...)` (or `stopped`) to `pleb_status`'s text summary while keeping MCP `tools/list` strictly `< 9,216 B` (zero `outputSchema`).

---

## 3. Wave I2 — Tier 2 Frontier Extraction (Render Next.js SSR, Docs Chrome & MediaWiki `.noprint`) & Whole-Document PDF Dehyphenation

All new corpus fixtures in `tests/corpus/` must be `< 15 KB`, sanitized, promoted to `"tier":"ratchet"`, and paired with strict inverse false-positive guards (zero `data/site-rules.json` hacks, zero SVG `<path d="...">` hashes, zero committed PDFs).

### `I2-1`: `frontier_render_nextjs_stream_and_icons.html` (Next.js `<div hidden id="S:1">` Preservation Under `--reveal`, Residual Mobile Tail & CSS-Grid `[icon]`) (`src/extract/dom.rs`, `src/extract/ui_gates.rs`, `src/extract/html_markdown.rs`)
- From `/tmp/pe-srep07/captures/r7-spa-render-pricing.raw`:
  - Preserve Next.js Streaming SSR content (`<div hidden id="S:...">` templates/stream chunks or already-visible sections) when `--reveal disclosures`/`--reveal all` runs (`## Start for free` must NOT disappear under `--reveal`!).
  - Strip residual mobile-only plan-selector tails (`Select Plan` `<div class="lg:hidden">` chrome) once their paired comparison matrix has been deduplicated against the desktop grid; suppress redundant `UI-Gated` cues when `height:0px` tables already render completely in initial non-reveal Markdown; and emit honest neutral `[icon]` placeholders for unlabeled checkmark `<svg>` cells inside CSS-grid pricing comparison matrices (zero hardcoded SVG `<path d="...">` hashes!).

### `I2-2`: `frontier_docs_chrome_and_noprint.html` (CSS-Hidden Stale-Version Banners, Docs Utility Chrome & MediaWiki `.noprint`) (`src/extract/dom.rs`, `src/extract/html_markdown.rs`)
- From `/tmp/pe-srep07/captures/r7-docs-a5-pkg-go-dev-focus-chrome.raw`, `/tmp/pe-srep07/captures/r7-explore-duckdb-chrome-leak.raw`, and `/tmp/pe-srep07/captures/r7-hostile-ja-wiki-sqlite.raw`:
  - Prune CSS-hidden stale-version warning banners (e.g., `pkg.go.dev` hidden banner with `display:none`/inactive class on current package versions), docs search-shortcut / GitHub-issue action bars (`duckdb.org`, plus preventing false `Author: GitHub User` attribution from nav/repo links), and MediaWiki `.noprint` template/help chrome (`ja.wikipedia`) in `--scope clean`/`article`.
  - Add strict inverse false-positive guards preserving visible deprecation/version banners, genuine `<meta name="author">` / article bylines, and real article content.

### `I2-3`: Whole-Document Case-Insensitive PDF Dehyphenation Attestation, Morphological Recovery & Cross-Page Wrap Stitching (`src/extract/pdf_engine.rs`)
- Diagnose offline read-only against `/tmp/pe-srep07/captures/r7-papers-pdf-midline-hyphens.raw`, `/tmp/pe-srep07/captures/r7-hostile-spanner-pdf-dehyphen.raw`, `/tmp/pe-srep07/captures/r7-hostile-bigtable-pdf-dehyphen.raw`, `/tmp/pe-srep04/captures/r4-papers-mapreduce-osdi04-pdf.raw`, and `/tmp/pe-srep02/captures/r2-papers-raft-twocol-pdf.raw` (zero PDFs committed!):
  - **Whole-document case-insensitive attestation**: Build the unhyphenated word attestation set across the **entire PDF document** case-insensitively BEFORE formatting pages, so `Iterator` on Page 2 attests `iter-ator` on Page 1 (restoring `--focus "iterator"` on MapReduce!), `Cluster` attests `clus-ter`, `However` attests `How-ever`, `Workloads` attests `work-loads`, etc.
  - **Principled morphological wrap recovery**: When a line-wrapped ASCII hyphen splits at a valid English `hypher` syllable boundary and the right half is a non-standalone morphological suffix or bound fragment (e.g. `-tion`, `-ment`, `-ity`, `-ically`, `-ator`, `-cating`, `-cies`, `-nificantly`, `-rization`, `-tifies`, `-ery` — where neither half forms a standalone compound!), conservatively rejoin even without whole-doc attestation — **strictly preserving ALL real compounds** (`read-only`, `two-phase`, `lock-free`, `in-memory`, `web-based`, `on-demand`, `per-request`, `re-executed`, `user-defined`, `UTF-8`, `x86-64`, `re-sign`, `re-creation`), subtraction operators, and fenced code blocks!
  - **Conservative cross-page wrap stitching**: Rejoin unambiguous mid-word prose wraps split directly across a page boundary (`in-` at bottom of page `N` + `vestigate` at top of page `N+1`) without corrupting `## Page N+1` headings or independent column/paragraph breaks!
  - Cover with synthetic `assemble_pdf` tests + inverse guards (zero PDFs committed) AND verify offline against all 5 real PDF captures!

---

## 4. Explicitly Rejected (Standing Invariants)
- **Rejected**: Replaying unverified CLI `page-cache` entries (`verified_public_egress: false`) into `public_only` MCP `requests[]` batches.
- **Rejected**: Weakening fail-closed `Set-Cookie` refusal on `evidence capture` or `page-cache`.
- **Rejected**: Hardcoding SVG `<path d="...">` hashes, domain-specific `data/site-rules.json` hacks, or YouTube PO-token/CAPTCHA evasion.
- **Rejected**: Adding `outputSchema` or exceeding `9,216 B` on MCP `tools/list` (with 1,024-byte JSON-RPC ID).
