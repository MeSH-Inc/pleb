# Milestone 11: Bounded, Evidence-Preserving Multi-Page Exploration

## 1. Purpose and Scope

Milestones 1 through 10 (`v0.4.1`, `73/73` corpus ratchet at `1.000`, `261` tests across 21 binaries) established high-precision single-document acquisition and extraction: Cronet/CEF/CDP rendering, native PDF and structured-data projection, RFC 9111 anonymous HTTP caching, focused extraction (`--focus`, `--section`, `--offset`), and bounded MCP batching (`pleb_fetch(urls)`).

Multi-page exploration (`pleb crawl`, `pleb map`, and their MCP counterparts) has not kept pace with single-document `fetch`:

- **Divergent acquisition**: `src/crawl.rs` calls `fetch::fetch_html`, which forces `SourceMode::None`, disables the anonymous page cache (`no_cache = true`), rejects verified PDFs, and hard-caps every page at `10,000` bytes.
- **Unbounded attempt budgets**: `CrawlOptions::max_pages` bounds collected successes (failed/skipped attempts release their reservation), and `map` increments its nominal 20-page HTML fetch cap only after a non-empty success. A failure-heavy site can consume unbounded network attempts.
- **Origin and alias divergence**: Anonymous `crawl` adopts the seed's final origin while `map` retains the input origin; child redirect aliases are not deduplicated by final URL; link admission filters `.pdf`/`.json`/`.rss`/`.atom` differently from sitemap admission.
- **Opaque partial results and MCP parity gaps**: `pleb_crawl` collapses child failures to a count and drops trailing pages without continuation guidance; `pleb_map` returns up to 5,000 URLs without a serialized 256 KiB wire cap or failure diagnostics; `pleb_search` hard-codes `extra_snippets: false` and lacks compact URL-list projection.
- **Corpus coverage blind spot**: Valid PDF, CSV, TSV, and NDJSON extraction contracts are tested in integration suites but not yet scored in `tests/corpus_evaluation.rs`.

**Milestone 11 unifies multi-page exploration with single-document acquisition and evidence preservation**: an agent starting at a documentation index can discover relevant pages, PDFs, and datasets under explicit attempt/queue/output budgets, reuse eligible cached representations across `map` -> `crawl` -> `fetch`, project per-page focused evidence within a context budget, and inspect exact stop reasons, typed failures, and follow-up reads across CLI and MCP.

### Explicit Non-Goals (Deferred to Milestone 12+)

- Distributed crawling, adaptive concurrency, cross-origin exploration, and persistent resume tokens.
- OCR, Office parsers (DOCX/XLSX), OpenAPI semantic operation readers, and PDF layout-engine changes.
- Shadow-root and iframe composed Markdown reading order.
- Search-result caching, new search providers, and HTTP/3 QUIC connection telemetry.
- Daemon protocol version bumps (`PROTOCOL_VERSION` stays `6`) and CEF `v6-meta` renderer protocol changes.
- New standalone agent-orchestration tools or MCP authentication handoff.

---

## 2. Shared Data Model and Contracts (Wave Header)

All four waves build against shared, additive types defined in `src/crawl.rs` and `src/fetch/mod.rs`. Existing JSON fields and CLI human-readable defaults remain intact; new fields use `#[serde(default, skip_serializing_if = "...")]` so existing consumers deserialize cleanly.

### 2.1 Exploration Budgets and Stop Reasons (`src/crawl.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraversalStopReason {
    /// Discovery frontier emptied naturally within all configured limits.
    FrontierExhausted,
    /// Returned page or URL count reached the configured result limit (`max_pages` / `limit`).
    ResultLimitReached,
    /// Attempted page acquisitions (including seed, failures, skips, and cache hits) reached `max_attempts`.
    AttemptLimitReached,
    /// Queued frontier discoveries reached `max_discovered_urls`.
    DiscoveryLimitReached,
    /// Aggregate output byte budget (`max_output_bytes`) was reached.
    OutputBudgetReached,
}
```

Budget accounting invariants:

1. **Seed counts**: The initial seed acquisition consumes `1` attempt slot (`attempts_used >= 1` whenever `max_pages > 0` and `max_attempts > 0`).
2. **Charge before dispatch**: Every page acquisition attempt increments `attempts_used` before transport dispatch, regardless of whether it succeeds, fails (`4xx`/`5xx`/timeout/robots/challenge), is skipped (non-HTML or off-origin redirect), or hits the anonymous page cache.
3. **Separate sitemap accounting**: Sitemap fetches (`robots.txt` + XML sitemap chains) are counted separately in `sitemaps_fetched` (bounded by `MAX_SITEMAPS = 64`, `MAX_SITEMAP_DEPTH = 3`, `MAX_SITEMAP_DECOMPRESSED_BYTES = 32 MiB`) and do not consume page-attempt slots.
4. **Independent limits**:
   - `CrawlOptions::max_pages` — maximum returned `CrawlPage` documents.
   - `CrawlOptions::max_attempts: Option<u32>` — explicit cap on attempted page acquisitions (default: `(max_pages.saturating_mul(2)).max(max_pages + 4)` when `None`, guaranteeing bounded work on failure-heavy sites).
   - `CrawlOptions::max_discovered_urls: Option<usize>` — explicit cap on queued discovery entries (default: `1_000`).
   - `CrawlOptions::max_output_bytes: Option<usize>` — optional aggregate extracted content budget across returned pages.
   - `CrawlOptions::per_page_max_bytes: Option<usize>` — per-page extraction ceiling (defaults to `10_000` when `None` for backwards compatibility).
   - `CrawlOptions::focus: Option<String>` — optional per-page focus query applied through the shared `extract::focus` projector.
   - `CrawlOptions::source: SourceMode` — representation mode (default `SourceMode::Auto` for anonymous crawl, preserving navigational HTML link discovery alongside negotiated Markdown reading).
   - `CrawlOptions::no_cache: bool` — explicit anonymous page-cache bypass (default `false`).
   - `CrawlOptions::include_document_leaves: bool` — whether to fetch discovered PDF/CSV/TSV/JSON/NDJSON leaves during crawl (default `false`: record them as `DiscoveredDocumentLeaf` inventory entries without downloading their bytes unless explicitly opted in).
   - `MapOptions::max_attempts: Option<u32>` — explicit cap on HTML page attempts during map traversal (default: `20`, charged before dispatch including failures).

### 2.2 Representation Identity, Aliases, and Document Leaves (`src/crawl.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentLeafKind {
    Pdf,
    Json,
    Ndjson,
    Csv,
    Tsv,
    Feed,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredDocumentLeaf {
    pub url: String,
    pub parent_url: String,
    pub kind: DocumentLeafKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub depth: u32,
}
```

Additive provenance fields on `CrawlPage`:
- `requested_url: Option<String>` (when distinct from final `url`)
- `representation_url: Option<String>` (when a Markdown mirror or raw source was read)
- `alias_urls: Vec<String>` (additional normalized requested URLs that redirected to the same final URL)
- `content_type: Option<String>`
- `cached: bool`
- `next_offset: Option<usize>` (emitted only when it addresses the exact returned representation and projection)
- `content_bytes: usize`

Additive summary fields on `CrawlResult` and `MapResult`:
- `CrawlResult`: `stop_reason: TraversalStopReason`, `pages_attempted: usize`, `sitemaps_fetched: usize`, `document_leaves: Vec<DiscoveredDocumentLeaf>`, `output_bytes: usize`, `remaining_frontier: usize`.
- `MapResult`: `stop_reason: TraversalStopReason`, `pages_attempted: usize`, `sitemaps_fetched: usize`, `failed_pages: Vec<CrawlFailure>`, `document_leaves: Vec<DiscoveredDocumentLeaf>`, `seed_final_origin: Option<String>`.

### 2.3 Shared Acquisition with Navigational Links (`src/fetch/mod.rs`)

```rust
pub struct FetchedNavigationDocument {
    pub output: FetchOutput,
    /// Outgoing links extracted from navigational HTML when available
    /// (retained even when a Markdown mirror or negotiated Markdown served `output.content`).
    pub discovered_links: Vec<url::Url>,
}
```

`fetch::fetch_document_with_links(ctx, url, options, collect_links)` shares the canonical acquisition, page-cache (Phase A/B + robots recheck + authenticated zero-touch bypass), PDF worker supervision, and structured-data projection pipeline with `fetch_document`. When `collect_links` is true and an HTML page advertises a Markdown mirror (`Link: rel="alternate"` or `<link rel="alternate">`), outgoing links are extracted from the navigational HTML before switching reading content to the Markdown mirror.

---

## 3. Four Dependency-Ordered Waves

### Wave 1 — Specification, Measurement Baseline, and Deterministic Search Tests

- **Objective**: Commit `docs/11-bounded-multipage-exploration.md`, land the compiling Wave Header Commit defining `TraversalStopReason`, `DocumentLeafKind`, `DiscoveredDocumentLeaf`, `FetchedNavigationDocument`, and additive `CrawlOptions` / `MapOptions` / `CrawlPage` / `CrawlResult` / `MapResult` fields; add a hermetic multi-page documentation fixture covering canonical-host seed redirects, duplicate child aliases, broken children, a late evidence section, a PDF leaf, and a CSV leaf; record baseline recall/attempt/token metrics.
- **Note**: The deterministic `1,099 ms` / `1,100 ms` Brave burst spillover fix via `reserve_dispatch_sync` already landed in `v0.4.1` (`ddb7235`) and remains an active invariant.
- **Touched Modules**: `docs/11-bounded-multipage-exploration.md`, `src/crawl.rs`, `src/fetch/mod.rs`, `src/main.rs`, `src/mcp.rs`, `tests/fetch_tests.rs`, `bench/task_eval/`.
- **Acceptance**:
  - Wave Header Commit compiles with zero warnings under `--features cronet` and default features; existing `261` tests and `73/73` corpus ratchet (`1.000`) pass unchanged.
  - Hermetic multi-page documentation fixture exists and records baseline attempts, origin reads, evidence recall, and output tokens.

### Wave 2 — Unified Discovery, Origin Policy, Alias Deduplication, and Attempt Budgets

- **Objective**: Unify `crawl` and `map` on one discovery admission engine (`src/crawl.rs`) enforcing identical URL normalization, origin policy, robots spacing, pre-dispatch attempt charging, deterministic discovery ordering (independent of child completion order), final-URL alias deduplication, and explicit `TraversalStopReason`.
- **Touched Modules**: `src/crawl.rs`, `src/extract/url.rs`, `src/extract/dom.rs`, `tests/fetch_tests.rs`.
- **Invariants**:
  - Anonymous `map` and `crawl` both adopt the seed's final origin; authenticated sessions stay strictly pinned to the validated initial `CanonicalOrigin` and run serially (`concurrency = 1`).
  - Distinct query-bearing dataset URLs survive normalization/deduplication (preserving `normalize_crawl_url` tracking-param stripping without collapsing semantic query params).
  - Out-of-order concurrent child completions produce identical ordered pages/URLs, failure ordering, counters, and `stop_reason`.
- **Acceptance**:
  - Seed linking to 20 failing children under `max_attempts = 4` dispatches at most 4 acquisitions (including seed) and reports `TraversalStopReason::AttemptLimitReached`.
  - Two distinct child aliases redirecting to one final URL emit one `CrawlPage` with both requested URLs preserved in `alias_urls`.
  - Inverting child response delays yields byte-identical `CrawlResult` and `MapResult` ordering and counters.
  - Frontier exhaustion (`FrontierExhausted`) and result limit (`ResultLimitReached`) are exercised independently.

### Wave 3 — Shared Acquisition, Page-Cache Reuse, Document Leaves, and Expanded Corpus Contracts

- **Objective**: Route `crawl` and `map` page reads through `fetch::fetch_document_with_links` so eligible anonymous exploration reuses `<state_dir>/page-cache/`, extracts outgoing links from navigational HTML even under Markdown mirror negotiation, records PDF/JSON/NDJSON/CSV/TSV/feed links as `DiscoveredDocumentLeaf` entries without downloading them during inventory (and reads them when `include_document_leaves` is enabled or via follow-up `pleb fetch`), and adds scored valid-PDF, CSV, TSV, and NDJSON contracts to `tests/corpus_evaluation.rs`.
- **Touched Modules**: `src/fetch/mod.rs`, `src/fetch/acquire.rs`, `src/crawl.rs`, `src/policy/page_cache.rs`, `tests/corpus_evaluation.rs`, `tests/wave2_pdf_data_tests.rs`, `tests/wave3_page_cache_tests.rs`.
- **Invariants**:
  - Full `PageCacheKey` identity (`request_url`, `source_mode`, `apply_rewrites`, `accept_header`, `accept_encoding`, `user_agent`, `public_only`) is preserved; `no-store`, redirect `Set-Cookie`, authenticated sessions, and changed `robots.txt` rules never leak cached bytes.
  - `tests/corpus_evaluation.rs` prints both original-cohort `signal_density` (asserting `>= 0.522` on the original 72-case baseline cohort) and expanded-corpus `ratchet == 1.000` so fixture mix changes cannot conceal regressions.
- **Acceptance**:
  - Eligible anonymous `crawl` followed by `pleb fetch` with the same representation key performs `1` origin body read (`cached: true` on the follow-up fetch).
  - Inverse tests verify `no-store`, redirect `Set-Cookie`, authenticated crawl, and post-crawl `robots.txt` disallow never serve stale or unauthorized cached bytes.
  - From one index, `map`/`crawl` discovers a PDF and a CSV leaf without downloading their bodies during inventory; follow-up `fetch` reads a named PDF page and known CSV cell.
  - Scored valid PDF, CSV, TSV, and NDJSON ratchet contracts pass at `1.000` alongside existing binary magic-byte checks.

### Wave 4 — Focused, Bounded CLI & MCP Delivery and Search MCP Parity

- **Objective**: Deliver URL inventory through `pleb map` with `--limit`, `--path-filter`, `--max-attempts`, `--no-cache`, `--no-sitemap`, and `--no-robots`. Deliver body projection through `pleb crawl` with `--focus`, `--max-output-bytes`, and `--include-leaves`, alongside attempt and cache controls. Expose the corresponding parameters in MCP. Enforce the exact `256 KiB` serialized JSON-RPC envelope budget (including caller `id`, metadata, escaping, and newline) on `pleb_crawl` and `pleb_map` with mandatory item headers prioritized over optional metadata. Surface typed child failures, `stop_reason`, and actionable follow-up URLs/projections. Add compact URL-list (`urls_only`) and `extra_snippets` parity on MCP `pleb_search`. Deduplicate CLI/MCP projection parameter validation into one shared helper.
- **Touched Modules**: `src/main.rs`, `src/mcp.rs`, `src/crawl.rs`, `src/search/mod.rs`, `README.md`, `README-FULL.md`, `llms.txt`, `llms-full.txt`, `skills/pleb/SKILL.md`, `tests/cli_tests.rs`, `tests/mcp_and_setup_tests.rs`, `tests/wave4_mcp_cef_tests.rs`, `bench/task_eval/`.
- **Acceptance**:
  - CLI `--json` and MCP `pleb_crawl` / `pleb_map` return matching ordered identities, outcomes, typed failures, document leaves, and `stop_reason` on the Wave 1 multi-page site.
  - Under a 4,000-token evaluation budget, focused exploration recovers the late documentation passage, PDF page evidence, and CSV dataset cell with source URLs while honestly reporting an unavailable-evidence query.
  - `pleb_crawl` and `pleb_map` with long URLs, Unicode, JSON escaping, and partial failures stay strictly `<= 256 KiB` serialized on the wire.
  - Full `cargo fmt --check`, `cargo clippy --all-targets` (with and without `cronet`), full `cargo test --features cronet`, README/CLI parity tests, `ratchet == 1.000`, `untyped_error_matches == 0`, and original-cohort `signal_density >= 0.522` all pass.

---

## 4. Standing Gates and Verification Checklist

- `ratchet == 1.000` across all `tests/corpus/` HTML, binary magic-byte, and new valid PDF/CSV/TSV/NDJSON contracts.
- Original-cohort `signal_density >= 0.522`.
- `untyped_error_matches == 0` across `src/transport/` and `src/daemon/` (recursively).
- Hermetic tests only (`/tmp/pleb-t-<pid>-<seq>` `0o700`, `PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`, `env!("CARGO_BIN_EXE_pleb")`).
- Subtraction Pass at wave closeout before cutting `v0.5.0`.
