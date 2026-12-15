# Milestone 41: Pre-GA Tradeoff Tightening (`1.0.0-rc.4`) & `1.1.0` Follow-Ups

**Date:** 2026-12-14  
**Source Analysis:** Web-tools benchmark tradeoff audit (`comparison.html`) + `/grill-me` alignment.  
**Coordinates With:** [docs/40-oc-lessons-swarm-plan.md](40-oc-lessons-swarm-plan.md) (Wave 1 / Wave 2) and [STABILITY.md](../STABILITY.md).

---

## 1. Release Posture

Take advantage of pre-GA `1.0.0-rc.*` status to land high-leverage default and wire-cap adjustments in **`1.0.0-rc.4`** before freezing **`1.0.0` GA** (since changing defaults or raising the MCP catalog ceiling post-GA would violate `STABILITY.md` compatibility guarantees). Additive ergonomics and optional profiles sequence into **`1.1.0`** alongside Wave 2 of `docs/40-oc-lessons-swarm-plan.md`.

---

## 2. Already Landed on `main`

1. **`581234c` — Compact CLI `-h` short help (`src/cli.rs`, `skills/pleb/SKILL.md`, `tests/golden/cli_help.txt`)**
   - `pleb fetch -h`: `4,855` → `3,120` chars (-35.7%, ~780 tok; -55% vs `--help`).
   - `pleb search -h`: `2,414` → `1,272` chars (-47.3%, ~318 tok; -63% vs `--help`).
   - Preserves `--help` content, `tests/golden/schema_all.json`, and `tests/golden/mcp_tools_list.json` byte-identically.
2. **`c8e5b68` — Focus anchor/tail pruning & unmatched H1 restraint (`src/extract/focus.rs`)**
   - Uses double-quoted phrases and short-query (`<= 6` terms) atomic literals for ranking and section pruning while preserving matching heading descendants.
   - Adds coverage-aware BM25 tail stop-early (`weak_partial < 0.30 * top`, `weak_tail` after 4 hits `< 0.25 * top` only when no new query terms are added).
   - Emits title-only for unmatched long (`> 300 B`) H1 introductions (neutralizing redirect-to-parent lead/infobox traps).
   - Verified on `bench/task_eval/retrieval.py`: `original` 9/9 (`16,106` → `9,365` tok, -41.9%), `question` 7/9 (`23,028` → `13,721` tok, -40.4%), `present_cli` 6/6 (`11,504` → `2,403` tok, -79.1%), `present_mcp` 6/6 (`11,596` → `2,645` tok, -77.2%).

---

## 3. Agreed Decisions for `1.0.0-rc.4` (Pre-GA Contract Adjustments)

### 3.1 Tighter Default Budgets
- **`DEFAULT_FOCUS_MAX_BYTES`: `16_000` → `8_000` bytes (~2,000 tok)** (`src/extract/focus.rs`, `src/arguments/document.rs`, `README-FULL.md`, `llms-full.txt`, `tests/golden/{schema_all.json,cli_help.txt}`, `tests/mcp_and_cef_tests.rs`).
  - Halves worst-case unanchored/absent `--focus` fallback output while keeping multi-paragraph docs and API methods intact; callers reading full RFC sections pass explicit `--max-bytes` or `--section`.
- **`SearchLimit` default: `8` → `5`** (`src/arguments/mod.rs`: `Bounded<1, 20, 5>`, updating generated docs and golden snapshots).
  - Cuts default discovery volume ~38% without sacrificing recall on typical top-5 queries.

### 3.2 MCP Full-Catalog Wire Cap Raised to `12,288 B` (12 KiB, ~3,000 tok)
- Raise the frozen max-ID `tools/list` cap in `STABILITY.md`, `README.md`, `README-FULL.md`, and `tests/cli_tests/{schema,mcp_and_setup}.rs` from **`9,216 B`** to **`12,288 B`**.
- **Unlocks immediately (without stripping parameter guidance):**
  - Readable property descriptions on `pleb_extract` (currently `0 B` on 10+ fields).
  - Exposing `find` (Wave 2 whole-document literal search + `certified_absent`) on MCP `pleb_fetch` / `pleb_extract` if desired in Wave 2, and `budget` on `pleb_search`.
  - Still ~2.5× leaner than Firecrawl hosted MCP (~7,500 tok) and ~14× leaner than Context.dev MCP (~42,789 tok), with zero body duplication (`structuredContent` holds metadata only).

### 3.3 `SKILL.md` Operational Refinements (4 Targeted Lines)
Keep `SKILL.md` compact (~5 KB) and add four high-ROI behavioral nudges:
1. **Plain `pleb status` for renderer checks:** Change `pleb status --json` → plain `pleb status` (514 chars ≈ 128 tok vs. ~610–1,000 tok JSON; reserve `pleb status --json` for machine callers / `search_onboarding`).
2. **Nuanced search snippet-stop rule:** Stop at `pleb search` snippets when an authoritative result directly answers a simple factual lookup (version, date, release); fetch the primary page with `--focus`/`--find` whenever exact code, flags, caveats, or citations matter.
3. **Opt-in `--no-links` for fact-only lookups:** Keep inline Markdown links enabled by default, and add a 1-line note to pass `--no-links` (`no_links=true`) for pure fact lookups on link-dense docs (Wikipedia, MDN, Rustdoc) to cut 25–45% token overhead.
4. **Official public JSON API fallback on Exit 2:** Stay strictly URL- and standard-driven (no hardcoded site subcommands or per-site error-hint tables); add a 1-line note that after an exit `2` challenge on walled sites, agents should prefer official public JSON APIs (e.g., `registry.npmjs.org`, `api.stackexchange.com`) paired with `--focus`.

---

## 4. Agreed Decisions for `1.1.0` (Additive Capabilities)

### 4.1 Bounded In-Memory Daemon Digest Buffer (`(url, acquired_sha256)`)
**Implementation clarification after rc.5.** A pinned `--section --expect-sha256 DIGEST` read can reuse eligible HTTP responses after `--outline` or `--find`, even when `page_cache` declined them. [The buffer excludes CEF and CDP](../src/fetch/acquire/cache.rs) on both admission and replay. A browser read may reacquire the page.

- **Storage:** Bounded LRU **in-memory only** inside `daemon.sock` (zero disk writes under `<state_dir>`; TTL capped to daemon idle lifetime, e.g., `<= 300s`, bounded entry/total bytes).
- **Addressing:** Keyed by `(canonical_url, acquired_sha256, accept_class/render_class)`. **Never** returned on bare URL lookups — hit **only** when the caller explicitly passes `--expect-sha256` / `expected_sha256` matching the exact 256-bit digest they previously received.
- **Hard exclusions (fail-closed):** Never admits authenticated requests (`--storage-state`, `--cookie-header`, `Authorization`, signed requests), `Cache-Control: no-store`, `--no-cache`, or `evidence capture`.

### 4.2 Opt-In Slim MCP Profile (`pleb mcp --profile core`)
For weaker/smaller-context LLMs (which suffer tool/parameter choice confusion across 7 tools / 25+ flags) and token-hawk MCP setups:
- **`--profile full` (default):** All 7 tools under the `12,288 B` cap with clear descriptions.
- **`--profile core` (~3.5–4 KB ≈ 900 tok):** 3 tools (`pleb_fetch` with core reading args only: `url`, `focus`, `find`, `outline`, `sections`, `max_bytes`, `offset`, `expected_sha256`, `no_links`; `pleb_search`; `pleb_status`) with **clear, readable descriptions** (never `0 B` stubs).

---

## 5. Explicit Non-Goals (Reaffirmed)

- No hardcoded site-prose CLI adapters (`oc npm` / `oc so` style) or domain-specific Exit 2 hint tables.
- No automatic unwrapping of inline links in default extraction (preserves navigation and corpus link expectations).
- No generic `--fields` JSON selector for now (rely on Wave 2's additive JSON distillation + `--focus`).
- No `pleb status --brief` flag (plain `pleb status` already delivers 128-tok diagnostics).
- No anti-bot evasion, CAPTCHA solving, or weakening of RFC 9111 `page_cache` / `SECURITY.md` custody boundaries.
