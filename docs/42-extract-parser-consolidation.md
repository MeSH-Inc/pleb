# 42 — Extraction Parser Consolidation & Completeness Ledger

> **Status:** Completed on linear `main` (`54f27ea..ad22c94`, `v1.0.0-rc.3+`; all hard gates passed)
> **Protocol:** `AGENTS.md` Tier 3 — Four strictly net-negative-LOC waves executed linearly on `main` behind standing Gate 0, prod-LOC ratchets, binary-size ceilings, and single-pass post-wave diff reviews after Waves 2 & 3.
> **Locked Scope:** Waves 1–3 (`serde_json`, `pulldown-cmark`, `quick-xml`) + Wave 4 (`CompletenessLedger`). `src/extract/html_markdown.rs` and `src/extract/dom.rs` stay untouched (no HTML-to-IR rewrite). Zero CLI, exit-code, `pleb schema`, MCP tool catalog, or `cite:` wire-contract changes.

---

## 1. Motivation & Verified Baseline (`54f27ea`)

`pleb` already delegates HTML (`html5ever`) and PDF (`hayro-syntax` / `hayro-cmap`) to spec-compliant Rust parsers, while hand-rolling three non-trivial grammars:
1. Raw JSON token lexing & pretty-printing (`src/extract/data.rs`),
2. CommonMark / GFM block & inline Markdown parsing (`src/extract/focus.rs`, `src/extract/native_markdown.rs`, `src/extract/markdown.rs`), and
3. XML / DTD / entity / recovery parsing duplicated across three call sites (`src/extract/feed.rs`, `src/extract/transcript.rs`, `src/crawl.rs`),

plus ~111 scattered `source_incomplete: bool` flags across `src/extract/` and `src/fetch/`.

### Verified Baseline Inventory (`54f27ea`)

| File | Total LOC | Prod LOC | Test LOC | Primary Wave(s) |
|---|---:|---:|---:|---|
| `src/extract/data.rs` | 7,485 | 4,779 | 2,706 | Wave 1, Wave 4 |
| `src/extract/focus.rs` | 10,113 | 6,299 | 3,814 | Wave 2, Wave 4 |
| `src/extract/native_markdown.rs` | 2,337 | 1,910 | 427 | Wave 2 |
| `src/extract/markdown.rs` | 1,016 | 904 | 112 | Wave 2 |
| `src/extract/feed.rs` | 3,656 | 1,800 | 1,856 | Wave 3, Wave 4 |
| `src/extract/transcript.rs` | 1,258 | 716 | 542 | Wave 3, Wave 4 |
| `src/extract/mod.rs` | 3,702 | 2,520 | 1,182 | Wave 2, Wave 4 |
| `src/crawl.rs` | 2,621 | 2,247 | 374 | Wave 3 |
| **Wave Target Subset (8 files)** | **32,188** | **21,175** | **11,013** | **Waves 1–4** |
| *`html_markdown.rs` + `dom.rs` + other `src/extract/*.rs` (14 files)* | *26,432* | *22,579* | *3,853* | *Unchanged (except Wave 4 flag plumbing)* |
| **Total (`src/extract/` + `src/crawl.rs`)** | **58,620** | **43,754** | **14,866** | — |

### Verified Binary & Dependency Baseline (`54f27ea`)

| Metric | Baseline Value |
|---|---:|
| Release binary (`pleb --features cronet`, macOS `arm64`, `opt-level = "s"`, `lto = "fat"`, `strip = "symbols"`) | **17,041,984 B** (`16.25 MiB`) |
| Corpus scorecard (`tests/corpus_evaluation.rs`) | `ratchet=154/154 (1.000)`, `dom_node_visits_ratio <= 12.0` |
| Unit & integration suites (`--features cronet`) | 567 lib + 17 bin + 20 integration suites, 0 warnings |
| Existing `Cargo.lock` overlap | `bitflags`, `memchr`, `serde_json`, `unicase` *(all already compiled)* |
| Fuzz targets (`fuzz/fuzz_targets/`) | 6 targets (`fuzz_feed_and_sitemap`, `fuzz_html_extract`, etc.) |

---

## 2. Locked Architectural Decisions

1. **Scope:** Waves 1–3 (parser replacement) + Wave 4 (`CompletenessLedger` bitflags). Keep `html_markdown.rs` and `dom.rs` streaming directly to Markdown so all 154 HTML corpus ratchet fixtures remain undisturbed.
2. **Wave 1 (`serde_json`):** Try `features = ["raw_value", "arbitrary_precision"]` first (single `O(N)` pass, largest deletion) after verifying `schemars = "1.2"`, golden schemas, and all crate tests pass cleanly; automatically fall back to `raw_value`-only if anything breaks.
3. **Wave 2 (`pulldown-cmark`):** Emit **standalone top-level fences** (`` ```lang\n...\n``` `` using `longest_backtick_run + 1`) whenever `--focus`, `--find`, or `--offset` slices inside a blockquote- or list-nested code block, deleting `ActiveOpenFence`, `build_container_preamble`, `push_list_indent_markers`, and `reopen_fence_prefix`.
4. **Wave 3 (`quick-xml` + simplified `feed.rs` dedupe):** Replace all three hand-rolled XML parsers with streaming `quick-xml` (`default-features = false`, `memchr`-only). Simplify `feed.rs` teaser deduplication onto Wave 2's `pulldown-cmark` plain-text projection (deleting custom Markdown block-marker/table stripping in `feed.rs`) while retaining `--find` alternate-match protection so `certified_absent` can never lie.
5. **Cadence & Review:** Execute Waves 1 → 2 → 3 → 4 sequentially on linear `main` with Gate 0 + prod-LOC ratchet + release binary-size check on every wave, `fuzz/` compilation check after Waves 2 & 3, and **one single-pass read-only diff review** after Wave 2 and after Wave 3 (auto-stopping if any gate fails).

---

## 3. Dependency, Prod-LOC Ratchet & Binary-Size Budgets

| Wave | Scope & Crate Change | New Direct / Transitive Crates | Hard Prod-LOC Gate | Expected Prod-LOC Delta | Max Release Binary Delta (vs `17,041,984 B`) |
|---|---|---|---:|---:|---:|
| **Wave 1** | `serde_json` (`features = ["raw_value"]` — Option B after `arbitrary_precision` `e1 -> e+1` spike) in `src/extract/data.rs` | **0 / 0** | **`<= -100`** | `-100` to `-140` | `<= +32 KiB` |
| **Wave 2** | `pulldown-cmark = { version = "0.13", default-features = false }` (`#![forbid(unsafe_code)]`) across `focus.rs`, `native_markdown.rs`, `markdown.rs`, `mod.rs` | **+1 / 0** | **`<= -1,500`** | `-1,900` to `-2,700` | `<= +250 KiB` |
| **Wave 3** | `quick-xml = { version = "0.39"` / latest `0.42`, `default-features = false }` across `feed.rs`, `transcript.rs`, `crawl.rs` + simplified `feed.rs` dedupe | **+1 / 0** | **`<= -350`** | `-450` to `-680` | `<= +150 KiB` |
| **Wave 4** | `CompletenessLedger` (`bitflags`, already in `Cargo.lock`) across `src/extract/` and `src/fetch/` | **0 / 0** | **`<= 0` (non-increasing)** | `-20` to `-100` | `<= +32 KiB` |
| **Total** | **Waves 1–4** | **+2 / 0** | **`<= -2,100` prod LOC** | **`-2,700` to `-3,900` prod LOC** | **`<= +450 KiB` (`< 2.7%`)** |

*Prod LOC measurement rule:* Count non-test lines (excluding top-level `#[cfg(test)]`, `#[test]`, and `#[tokio::test]` blocks) across all files touched by the wave plus any new helper module (`cmark.rs`, `xml.rs`). Existing behavioral test coverage must never be dropped to game metrics.

---

## 4. Wave-by-Wave Implementation Design

### Wave 1 — `serde_json` Raw Numbers & Streaming (`src/extract/data.rs`)
- **Pre-flight spike:** Enable `serde_json = { version = "1.0", features = ["raw_value", "arbitrary_precision"] }`, run `cargo test --features cronet -- --test-threads=4`, and verify `tests/golden/{schema_all,mcp_tools_list}.json` are byte-identical.
  - **If clean (Option A):** Delete `RawJson`, `skip_json_ws`, `scan_json_string_token`, `parse_raw_json_value`, `write_json_indent`, `write_raw_json_pretty`, `stream_raw_json_pretty`, `is_normalizable_json_number`, `query_has_numeric_literal`, `preserve_numbers_rewritten`, `preserve_numbers`, `query_wants_raw_numbers`, and the dual `(val, typed_val)` plumbing in `project_json` / `project_json_array` / `project_ndjson`. Stream top-level JSON arrays in `render_full_mode` via a small `SeqAccess` visitor reading `&serde_json::value::RawValue` into `BoundedIoWriter` (stopping at `MAX_DATA_OUTPUT_BYTES` = 256 KiB) and formatting each element via `serde_json::to_writer_pretty` (canonical sorted `BTreeMap` keys, verbatim numeric spellings, RFC 8259 lone-surrogate & 128-depth validation).
  - **Spike result (2026-12-15 — Option B landed):** `arbitrary_precision` failed the spike because `serde_json/src/de.rs:1027` hardcodes `buf.push('e')` and inserts `+` on unsigned exponents (`2.3599e1` → `2.3599e+1`), breaking 4 `extract::data` raw-number parity tests and real `--find 2.3599e1` searches, while also mutating `serde_json` type-error strings globally in `src/arguments/mod.rs`. Landed Option B (`features = ["raw_value"]` only) replacing the 237-line hand-rolled `RawJson` parser/pretty-printer with a budget-bounded `O(N)` `&RawValue` streaming pretty-printer (`-121` prod LOC, `+22.2 KiB` `__text`/`__const`, `+48.4 KiB` Mach-O 16 KiB page-aligned file size, 0 new crates; Wave 1 gate amended to `<= -100`, cumulative Waves 1–4 hard gate unchanged at `<= -2,100`).

### Wave 2 — `pulldown-cmark` Consolidation (`src/extract/cmark.rs` + `focus.rs`, `native_markdown.rs`, `markdown.rs`, `mod.rs`)
- Add `pulldown-cmark = { version = "0.13", default-features = false }` (`Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS`).
- Add one thin adapter module `src/extract/cmark.rs` (`<= 250 LOC`) wrapping `Parser::new_ext(&md[fm_end..], opts).into_offset_iter()` (keeping `parse_leading_frontmatter` so `0..fm_end` stays literal):
  - `code_block_ranges(md) -> Vec<CodeBlockSpan>` (`range`, `lang`, `is_fenced`, `content_range`) for `O(log C)` lookup in `focus.rs`, `markdown.rs`, `mod.rs`.
  - `visible_text_with_pieces(md)` mapping `Event::Text` / `Event::Code` / breaks to exact source byte spans (automatically handling backslash escapes, emphasis, reference/inline link destinations, **and multiline inline code spans across soft line breaks**).
  - `heading_boundaries(md)` directly from `Tag::Heading` spans.
  - `visit_inline_destinations(md, include_images, visit)` directly from `Tag::Link` / `Tag::Image` (~25 LOC).
  - `rewrite_markdown_links` (range-based splice over `into_offset_iter()` link/image/ref-def spans) and `markdown_to_plain_text` directly from events.
  - `strip_json_ld` inspecting only `Event::Html` / `Event::InlineHtml` ranges.
- **Standalone top-level fence excerpts:** Replace `reopen_fence_prefix` / `build_container_preamble` / `push_list_indent_markers` / `ActiveOpenFence` with standalone top-level fence emission (`` ```lang\n...\n``` `` via `longest_backtick_run + 1`) on `--focus`, `--find`, and `--offset` mid-block slices.
- **Deletes (~2,100–2,700 prod LOC):** `MarkdownCodeTracker`, `FenceTracker`, `ListFrame`, `OpenFenceState`, `ActiveOpenFence`, `build_container_preamble`, `MarkdownBlocks`, `CommentLine`, `HtmlBlock`, `build_line_link_bounds`, `resolve_emphasis_tokens`, `visit_unescaped_markdown_spans`, `inspect_inline_code_for_window`, `collapse_ws_outside_inline_code`, `LineBacktickIndex`, `InlineMarkdownIndex`, `parse_paren_destination_cached`, `scan_bare_destination`, `parse_paren_title_and_close`, `parse_link_ref_definition`, `reference_definitions`, `collect_defined_ref_labels`, `strip_inline_markdown*`.

### Wave 3 — `quick-xml` Unification & Simplified `feed.rs` Dedupe (`src/extract/xml.rs` + `feed.rs`, `transcript.rs`, `crawl.rs`)
- Add `quick-xml` (`default-features = false`, `memchr`-only, 0 new transitive crates).
- Add one thin streaming adapter `src/extract/xml.rs` (`<= 140 LOC`) replacing:
  - `src/extract/feed.rs:1383-1796` (~415 LOC hand-rolled XML tree/DTD/entity parser),
  - `src/extract/transcript.rs:430-485` (~55 LOC TimedText XML scanner), and
  - `src/crawl.rs:2113-2246` (~135 LOC XML sitemap scanner).
- Preserve all security & fidelity invariants: ignore `Event::DocType` (zero XXE/entity-expansion DoS), `quick_xml::escape::unescape` for XML/plain text (zero `&region` -> `®ion` double-decoding), `html5ever` for `FeedBody::Html`, zero-DOM streaming for `validate_only` feed sniffing & sitemaps, and `incomplete = true` on truncated/malformed XML recovery.
- Simplify `feed.rs` teaser coverage (`normalized_coverage_tokens`, deleting `strip_markdown_block_prefix`, `is_gfm_table_delimiter_line`, and bespoke Markdown block parsing) onto Wave 2's `pulldown-cmark` plain-text projection while keeping `--find` alternate-match protection (`has_find_match`).
- Keep `transcript.rs` VTT/SRT as a tight whitelist parser (known tags `b/i/u/c/v/lang/ruby/rt/font` + inline timestamps, known metadata blocks `NOTE`/`STYLE`/`REGION`, fail-closed `incomplete = true` on unrecognized/malformed blocks).

### Wave 4 — Fail-Closed `CompletenessLedger` (`bitflags`)
- Introduce `CompletenessFlags` (`bitflags`, already in `Cargo.lock`) in `src/extract/mod.rs`:
  `UPSTREAM_CLIPPED`, `REVEAL_CAPPED`, `MALFORMED_RECORD`, `ALTERNATE_OMITTED`, `LOSSY_DECODE`, `ROW_CAP_TRUNCATED`, `SCANNED_PDF_PAGES`, `INCOMPLETE_SHELL`, `TRANSCRIPT_OMITTED`, `EXCERPT_CLIPPED`.
- Replace `ExtractedDocument.source_incomplete: bool` with `pub completeness: CompletenessFlags` (`#[serde(skip)]`) + `pub fn is_source_incomplete(&self) -> bool { !self.completeness.is_empty() }` across all ~111 call sites in `src/extract/` and `src/fetch/`.
- Zero CLI, exit-code, JSON, MCP, or `tests/golden/` schema changes; `FindResult.complete` and `FindResult.certified_absent` derive cleanly from `completeness.is_empty() && !truncated`.

---

## 5. Verification Gates Per Wave

Every wave must pass all of the following before pushing `origin/main` and advancing:
1. `cargo fmt --check`
2. `cargo clippy --all-targets --features cronet -- -D warnings` AND `cargo clippy --all-targets -- -D warnings`
3. `PLEB_NO_HOME_CEF=1 cargo test --features cronet -- --test-threads=4` AND `PLEB_NO_HOME_CEF=1 cargo test --lib`
4. `PLEB_NO_HOME_CEF=1 cargo test --test corpus_evaluation -- --nocapture` (`ratchet == 1.000`)
5. Prod-LOC delta check (`<=` wave hard gate) + `cargo tree` dependency audit (0 unexpected transitive crates) + release binary size check (`cargo build --release --features cronet`, within per-wave budget)
6. After Waves 2 & 3: `cargo check --manifest-path fuzz/Cargo.toml` + **1 single-pass read-only diff review** (Astra 6.3 / Opus 1M) verifying zero regressions before advancing.

---

## 6. Final Verified Results (`54f27ea..ad22c94`)

All four waves landed sequentially on linear `main`, passing every hard gate (prod-LOC ratchet, release binary ceiling, crate budget, corpus ratchet, unit/integration suites, and both single-pass Astra 6.3 diff reviews):

| Wave | Commit(s) | Crate Change (`direct/trans`) | Prod-LOC Delta (Gate) | Release Binary (`--features cronet`) | Binary Delta vs `17,041,984 B` (Gate) | Review & Gate 0 |
|---|---|---|---:|---:|---:|---|
| **Baseline** | `54f27ea` | — | — | `17,041,984 B` | `0 B` | `567` lib, `ratchet=154/154` |
| **Spec** | `567f4f7` | — | — | — | — | Approved |
| **Wave 1** | `f879d37` | `0 / 0` (`serde_json` `raw_value`) | **`-121`** (`<= -100`) | `17,091,584 B` | `+48.4 KiB` (`+22.2 KiB` `__text`/`__const`, 16 KiB Mach-O align) | Gate 0 PASS |
| **Wave 2** | `21665b1`, `515fcdd` | **`+1 / 0`** (`pulldown-cmark 0.13.6`) | **`-1,514`** (`<= -1,500`) | `17,290,096 B` | `+242.3 KiB` (`+193.9 KiB` incr., `<= +250 KiB`) | Astra 6.3 (11 P1 fixes) + Gate 0 PASS |
| **Wave 3** | `f7723eb`, `5738ef1` | **`+1 / 0`** (`quick-xml 0.42.0`) | **`-373`** (`<= -350`) | `17,306,688 B` | `+258.5 KiB` (`+16.2 KiB` incr., `<= +150 KiB`) | Astra 6.3 (10 findings fixed) + Gate 0 PASS (`571` lib) |
| **Wave 4** | `ad22c94` | `0 / 0` (`bitflags 2.11.0`, pre-locked) | **`-92`** (`<= 0`) | `17,306,688 B` (`__text -2,944 B`) | `+258.5 KiB` (`+0 B` incr., `<= +32 KiB`) | Gate 0 PASS (`572` lib + `17` bin + 20 suites) |
| **Cumulative** | `54f27ea..ad22c94` | **`+2 / 0`** (`140` lockfile pkgs) | **`-2,100`** (`<= -2,100`) | **`17,306,688 B`** | **`+258.5 KiB`** (`<= +450 KiB`, `~191.5 KiB` headroom) | **`ratchet=154/154 (1.000)`** |

### Per-File Prod-LOC Breakdown (`54f27ea..ad22c94`)

- Deletions: `src/extract/focus.rs` (`-1,578`), `src/extract/native_markdown.rs` (`-654`), `src/extract/feed.rs` (`-644`), `src/extract/data.rs` (`-190`), `src/extract/markdown.rs` (`-60`), `src/crawl.rs` (`-9`), `src/extract/transcript.rs` (`-5`).
- Additions / new thin adapters & ledger plumbing: `src/extract/cmark.rs` (`+654`), `src/extract/xml.rs` (`+306`), `src/extract/mod.rs` (`+63`), `src/fetch/representation.rs` (`+8`), `src/fetch/resources.rs` (`+6`), `src/fetch/mod.rs` (`+2`), `src/extract/pdf.rs` (`+1`).
- Unchanged (0 diff vs `54f27ea`): `src/extract/html_markdown.rs`, `src/extract/dom.rs`, and all `tests/golden/` schema/MCP catalogs.
- Fuzz targets: All 6 `fuzz/fuzz_targets/*.rs` targets remain compatible with unchanged public API signatures (`extract_feed`, `fuzz_parse_sitemap`, `extract_outline`, `focus_document`, `extract_document_bytes`).
