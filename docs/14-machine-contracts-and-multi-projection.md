# Milestone 14: Machine Contracts, Multi-Projection, and Structured MCP

## 1. Purpose, Scope, and Architectural Boundary

`pleb` provides a typed, bounded local acquisition and extraction interface while general-purpose code execution stays in the caller's sandbox. Shell-capable agents already compose `pleb` via `argv` and `--json`/`--jsonl`, whereas programmatic and MCP-only callers currently pay three structural costs measured at `v0.6.0`:

1. **No offline machine-readable contract:** Python, TypeScript, and external sandbox bindings have no standalone Draft 2020-12 JSON Schemas for `pleb` inputs, CLI JSON/JSONL records, MCP structured outputs, or typed error envelopes.
2. **Lossy MCP batch serialization and catalog prose overhead:** `BatchItemSuccess` captures `resources`, `tools`, `ui_gates`, and `acquired_sha256`, but `format_mcp_batch_output` drops those discovery arrays when rendering prose headers. Meanwhile, the 6-tool `tools/list` array weighs `11,544` bytes (`2,600` `o200k_base` tokens), with `7,029` bytes spent on property description members.
3. **Repeated acquisition and unbounded batch retention:** Reading several independently selected sections from one page, applying distinct per-URL projections in a batch, filtering resources by kind, or asserting that a follow-up fetch matches an earlier discovery digest requires repeated calls. On anonymous CLI `--jsonl`, `fetch_batch` reads all stdin URLs up front, spawns one task per URL immediately, and retains every completed body and host semaphore entry in memory.

Milestone 14 resolves these gaps in three dependency-ordered, wave-honest slices — each commit publishes only behavior implemented at that commit:

- **Wave 1 — Public Machine Contract Catalog (`src/schema.rs`, `pleb schema [operation]`):** Standalone Draft 2020-12 JSON Schema validation entries for all implemented operations, dispatched immediately after CLI argument parsing with zero `RuntimeContext`, `PLEB_HOME`, Tokio, daemon, Keychain, or network side effects.
- **Wave 2 — Multi-Projection, Digest Preconditions, Resource Filtering, Per-URL Batch, and Bounded JSONL Streaming:** Repeatable `--section` / MCP `sections`, `--resource-kind` / `resource_kinds`, `--expect-sha256` / `expected_sha256`, closed heterogeneous MCP `requests`, bounded anonymous CLI `--jsonl` streaming with fallible output sink, and lockstep contract catalog updates.
- **Wave 3 — Negotiated Structured MCP Results & Compact 6-Tool Catalog:** Session-negotiated MCP `2025-06-18` `structuredContent` with single-copy wire budgeting across all 6 tools, unified final-cut offset/truncation accounting, `mcp_structured` contract schemas, and compressing the 6-tool `tools/list` array below `8,192` bytes.

### Authority Boundaries & Explicit Non-Goals

Milestone 14 preserves two distinct MCP authority levels and keeps privileged CLI workflows strictly outside guest/batch interfaces:

- **Single-tool `pleb_fetch` authority:** Retains local URL support (`public_only: false`), optional nonblank `url` origin assertion with `render: "cdp"` and `no_navigate: true` (passive loopback attach), and selective `stage_resources` / `resources`.
- **Public batch (`urls` and `requests`) authority:** Strictly network-only (`public_only: true`). Rejects forced browser modes (`render: "cef"` / `"cdp"`), `wait_for_selector`, `reveal`/`scroll`, explicit proxy, `format: "axtree"`, `stage_resources`, and network resource enrichment (`resources` other than `none` or `manifest`) at preflight before dispatching item `0`, and enforces `public_only` through rewrites, redirects, mirrors, robots checks, DNS pinning, and cache eligibility. Guest/MCP payloads are never deserialized directly into trusted `FetchOptions`.
- **Explicit non-goals:**
  - No embedded scripting engine or `eval`/`execute(source)` tool (`QuickJS`, `Boa`, `Rhai`, `Starlark`, `Wasmtime`, or arbitrary expression evaluation).
  - No declarative multi-step research planner (`pleb query` / `pleb_query` — deferred to Milestone 15).
  - No guest/MCP exposure of CLI-only privileged features (`--storage-state`, `--cookie-domain`, `--output-dir`, `--format raw`, `--stage`, credential vault, `daemon.sock`, or arbitrary filesystem paths).
  - No execution of discovered OpenAPI operations or WebMCP page tools, no CAPTCHA evasion, and no replacement of the 6 named MCP tools.

---

## 2. Wave 1 — Public Machine Contract Catalog (`src/schema.rs`, `pleb schema`)

### 2.1 Offline CLI Dispatch

```text
pleb schema [operation]
```

- Valid `operation` values: omitted / `all`, `fetch`, `extract`, `search`, `crawl`, `map`, `status` (typed Clap `ValueEnum` so invalid values use `Cli::try_parse`'s existing exit `1` + JSON stderr error envelope with empty `stdout`).
- **Pre-runtime dispatch:** Dispatched in `main()` immediately after successful `Cli::try_parse()`, before initializing tracing, Tokio, `PLEB_HOME`, `RuntimeContext`, `daemon.sock`, Keychain, or network state. Writes deterministic UTF-8 JSON through a fallible `stdout` writer (`io_error` / exit `1` on write failure) and emits byte-identical output with or without global `--json`. Must succeed when `PLEB_HOME` points to an unwritable path (for example `/dev/null/unwritable`).

### 2.2 Contract Catalog & Standalone Validation Entries

The outer document emitted by `pleb schema` is a **contract catalog** (not itself a single instance validator) that identifies both the contract format version and the binary version separately:

```json
{
  "contract_version": 1,
  "pleb_version": "<CARGO_PKG_VERSION>",
  "operations": {
    "fetch": {
      "tool": "pleb_fetch",
      "mcp_input": { "$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": { ... }, ... },
      "outputs": {
        "cli_json": { "$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": { ... }, ... },
        "cli_metadata_json": { "$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": { ... }, ... },
        "cli_batch_json": { "$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": { ... }, ... },
        "cli_jsonl_item": { "$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": { ... }, ... },
        "cli_stage_json": { "$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": { ... }, ... }
      }
    },
    "extract": { "tool": "pleb_extract", "mcp_input": { ... }, "outputs": { "cli_json": { ... } } },
    "search": { "tool": "pleb_search", "mcp_input": { ... }, "outputs": { "cli_json": { ... } } },
    "crawl": { "tool": "pleb_crawl", "mcp_input": { ... }, "outputs": { "cli_json": { ... } } },
    "map": { "tool": "pleb_map", "mcp_input": { ... }, "outputs": { "cli_json": { ... } } },
    "status": { "tool": "pleb_status", "mcp_input": { ... }, "outputs": { "cli_json": { ... }, "mcp_status_json": { ... } } }
  },
  "errors": {
    "cli_error_envelope": { "$schema": "https://json-schema.org/draft/2020-12/schema", ... },
    "mcp_tool_error": { "$schema": "https://json-schema.org/draft/2020-12/schema", ... },
    "batch_item_failure": { "$schema": "https://json-schema.org/draft/2020-12/schema", ... }
  }
}
```

- Requesting one operation (`pleb schema fetch`) emits `{ "contract_version": 1, "pleb_version", "operation", "tool", "mcp_input", "outputs", "errors" }`.
- **Self-contained validation invariant:** Every exported schema entry (`mcp_input`, each entry in `outputs`, and each entry in `errors`) is an independently valid Draft 2020-12 JSON Schema root carrying its own reachable `$defs` (zero dangling `#/$defs/...` references to an outer document). Every entry is tested offline against both valid and deliberately invalid instances.
- **Surface accuracy:** Distinct outputs are modeled accurately rather than collapsed:
  - CLI `fetch --json` (`content` string, nullable `content_type`, optional `representation_url`/`warning`/`next_offset`, omitted empty arrays / false `cached`) vs `fetch --metadata-only --json` (omits `content`) vs batch `--json` array / `--jsonl` `ok`-discriminated items vs `--stage --json` `StagedAssetOutput`.
  - CLI `extract --json` (optional `url`, required string `content_type`, nullable `title`, optional `content` under `--metadata-only`).
  - `crawl --json` (`CrawlPage.url` final URL, optional `requested_url`, `pages_attempted`, `seed_final_origin`, `document_leaves`, `failed_pages`, traversal omission counts) and `map --json` (`from_sitemap`, `sitemaps_fetched`, `urls`, `document_leaves`, `failed_pages`).
  - CLI `status --json` (includes `daemon`, `search_providers`, `agent_identity`, `skills`) vs MCP `pleb_status` (sanitized subset).
  - Negotiated `mcp_structured` output schemas are added in Wave 3 in the same commit that activates `structuredContent`.
- **Shared constructors & canonical vs. tolerated inputs:** `src/schema.rs` owns canonical property schemas, enum arrays, and numeric bounds shared with `src/mcp.rs` `tool_definitions()`. Canonical `mcp_input` schemas describe exact target modes (including single-URL, passive `render: "cdp"` + `no_navigate: true` with optional nonblank `url`, and public network-only batch branches) and canonical types (`stage_resources` as string array; runtime retains tolerated CSV string and null-as-absent compatibility where documented, and caps oversized single-document `max_bytes` at `262_144` UTF-8 bytes).
- **Wave honesty:** Wave 1 publishes schemas solely for features already implemented at Wave 1; Wave 2 adds `sections`, `resource_kinds`, `expected_sha256`, `requests`, and `SectionMatch` to `src/schema.rs` and `src/mcp.rs` in the same commit that implements them.

---

## 3. Wave 2 — Multi-Projection, Digest Preconditions, Resource Filtering, Per-URL Batch, and Bounded JSONL Streaming

### 3.1 Multi-Section Extraction Over One Acquisition (`MAX_SECTION_SELECTORS = 16`)

- **Internal representation (`src/extract/mod.rs`):** Replace `ExtractOptions::section: Option<String>` with `pub sections: Vec<String>`. Clear `sections` in `without_projection_or_slice()`, suppress `Sections:` cues whenever `!sections.is_empty()`, and carry a typed `AppliedSelection` (`None`, `Outline`, `SingleSection`, `MultiSection(Vec<SectionMatch>)`) through `ExtractedDocumentDraft` and PDF/raw-source finalization so projection never runs twice and never drops on PDFs.
- **Validation (`validate_projection_options`):**
  - Reject empty or whitespace-only selectors explicitly (`invalid_input` / `-32602`, an intentional tightening from `v0.6.0` where blank CLI `--section ""` silently returned the whole document).
  - Reject `sections.len() > 16`.
  - Any nonempty `sections` requires `format == OutputFormat::Markdown` and rejects `focus`, `outline`, and `stage`.
  - `sections.len() == 1` preserves single-section `offset > 0` fence-safe continuation; `sections.len() >= 2` rejects `offset > 0` and always emits `next_offset: None` with default `SliceOrigin`.
- **CLI & MCP surfaces:**
  - CLI `pleb fetch` and `pleb extract`: repeatable `--section <SELECTOR>` (`ArgAction::Append`).
  - MCP `pleb_fetch` and `pleb_extract`: accept either singular `section: string` or plural `sections: string[]` (`1..=16` non-empty strings, actual JSON array required); passing both fails with `-32602`.
- **Single-parse matching, union body, and byte accounting (`src/extract/focus.rs`):**
  - Parse the Markdown document once via `split_sections`. Resolve each selector independently in caller order using the existing normalized case-insensitive exact → prefix → substring precedence (keeping all roots at the winning precedence and their descendants).
  - Emit **one** `SectionMatch` record per selector in caller order (including repeated selectors and misses), carrying **status and byte accounting only** (no duplicated body text):
    ```rust
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct SectionMatch {
        pub selector: String,
        pub matched: bool,
        pub content_bytes: usize,
        pub truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub warning: Option<String>,
    }
    ```
  - Render the **deduplicated union of matched source section blocks once in document order** into `doc.content` (eliminating double-emission when selectors overlap, such as `["Auth", "Authentication"]` or parent + child). Apply one UTF-8 and fence-safe `max_bytes` cut to that unified body (charging separators, fence closure, and truncation suffix to the single budget).
  - Compute each matched selector's `content_bytes` and `truncated` flag against the final cut: a matched selector whose blocks fall entirely beyond the cut reports `matched: true, content_bytes: 0, truncated: true`; overlapping selectors count their own delivered source bytes independently; an unmatched selector reports `matched: false, content_bytes: 0, truncated: false` even when the byte budget is exhausted.
  - Serialize `sections: Vec<SectionMatch>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`) on `FetchOutput`, `MetadataOnlyFetchOutput`, `ExtractOutput`, and `BatchItemSuccess` when `options.sections.len() >= 2`.
- **OpenAPI multi-section (`src/extract/openapi.rs`):**
  - Index the API title, `Operations`, optional `Unresolved Paths`, optional `Schemas`, and every operation (`METHOD /path`) from the parsed JSON value before rendering.
  - Resolve **all** requested selectors against that complete parsed inventory (fixing `Schemas` discovery on specs past the `128 KiB` overview cap as well as late operations like `GET /p0899`).
  - Render the deduplicated union of selected units once in document order under a single `min(max_bytes, 128 KiB)` ceiling (`128 KiB` when `max_bytes` is unset). An earlier broad match exhausting the ceiling marks later matched selectors `matched: true, content_bytes: 0, truncated: true` rather than falsely claiming them missing.
- **Structural authenticated miss redaction (`src/fetch/mod.rs`, `src/fetch/acquire.rs`):**
  - Replace the brittle `content.starts_with("<!-- Section ")` check with structural redaction driven by `matched == false` **before** formatting or truncation across ordinary fetch, PDF, and raw-source returns.
  - When `ctx.is_authenticated()`, unmatched `SectionMatch.warning` and synthetic miss comments use a fixed advisory (`requested section was not found in authenticated document`) containing zero document headings or JSON keys, while preserving all matched sections and obeying `max_bytes` down to `1` byte.

### 3.2 Named-Field Resource Filtering (`--resource-kind` / `resource_kinds`)

- Store `pub resource_kinds: Vec<ResourceKind>` once on `ExtractOptions` (inherited by `FetchOptions`, zero duplicate field). Empty means unfiltered.
- CLI: repeatable `--resource-kind <diagram|image|transcript|document|dataset|schema>` on `pleb fetch` and `pleb extract`.
- MCP: `resource_kinds: string[]` (actual array of `1..=6` `ResourceKind` enum strings) on `pleb_fetch` and `pleb_extract`.
- **Ordering and stable IDs:** Filter `doc.resources` **after** DOM/YouTube indexing and permitted passive network-XHR merging, preserving original `r_<8hex>` URL-hash identifiers and descriptor order, and **before** cue formatting, manifest assembly, JSON serialization, and `--resources`/`--stage-resources` enrichment selection. Filtering does not alter inline Markdown images or rescued SVG text.
- **Selection and zero-request rules:** Filtering itself performs zero network requests; paired with `resources: none|manifest`, it issues zero asset fetches. If `--stage-resources` names an ID or URL excluded by `resource_kinds`, it takes the existing missing-resource warning path and makes zero fetches for that token. Paired with `--metadata-only`, zero body fields are emitted while preserving `content_bytes`.

Successful `--metadata-only` discovery arrays (`resources`, `tools`, and `ui_gates`) reflect the acquired document as a whole, independent of body projection. With `--storage-state`, diagnostics, stderr cues, and warnings remain redacted.

### 3.3 Representation Digest Precondition (`--expect-sha256` / `expected_sha256`)

- Add `pub expected_sha256: Option<String>` on `FetchOptions` (`--expect-sha256 <64-hex>` on CLI `pleb fetch`; `expected_sha256` on MCP `pleb_fetch` single-URL and `requests[i]`).
- **Preflight validation:** Must be exactly 64 ASCII hex digits (normalized lowercase); invalid syntax fails before any network I/O (`invalid_input` / `-32602`). Reject `--expect-sha256` at preflight when combined with `--stage`, `--format raw`, or homogeneous multi-URL batches (`urls` / `2+` CLI URLs / `-` stdin); use MCP `requests[i].expected_sha256` for per-URL batch digests.
- **Exact byte domain:** Compares against the exact `acquired_sha256` that this invocation would report for its selected representation (raw transport body for HTTP/negotiated Markdown/PDF; accepted mirror bytes for `markdown_mirror`; rewritten/cached/revalidated body across all three forge `raw_source` branches; UTF-8 bytes of captured HTML for CEF/CDP/passive attach; stored body for page-cache hits). Never retries another representation to hunt for a matching digest, and excludes `expected_sha256` from the page-cache key.
- **Side-effect boundary:** Check immediately after acquisition bytes are available — **before** PDF worker dispatch, resource enrichment (`--stage-resources`, `diagrams`/`transcripts`/`all`), artifact creation, or opening `-o <path>`. On mismatch:
  - Return `FetchError::DigestMismatch { expected, actual }` (`kind: "digest_mismatch"`, exit code `1`; in batch mode, a typed `BatchItemFailure` with `kind: "digest_mismatch"`).
  - Leave any existing `-o` file intact, create no output/artifact files, issue zero enrichment requests, and do not admit the mismatched representation into `page-cache` or extend its freshness (normal acquisition transport, cookie rotation, cache lookup accounting, and mandatory invalidations remain permitted).
  - In authenticated mode, omit any response-derived body content and redact diagnostic URLs per existing authenticated rules.

### 3.4 Closed Heterogeneous Per-URL Batch Requests (`requests`)

- Generalize `src/fetch/batch.rs` to execute `BatchRequest { url: String, fetch: FetchOptions, metadata_only: bool }`, preserving a thin helper for homogeneous URL lists.
- **MCP `pleb_fetch` `requests` parameter:** Accepts `1..=10` closed objects (`additionalProperties: false`; unknown nested keys fail with indexed `-32602`). Each item requires `url` and permits only:
  - `section`, `sections`, `outline`, `focus`, `max_bytes`, `metadata_only`, `expected_sha256`, `resource_kinds`.
- **Inheritance & exclusions:**
  - Mutually exclusive with top-level `url`, `urls`, `no_navigate`, `offset`, and all per-item override keys (`section`, `sections`, `outline`, `focus`, `max_bytes`, `metadata_only`, `expected_sha256`, `resource_kinds`).
  - Inherits shared acquisition/formatting options (`format`, `extract`, `expand`, `source`, `no_images`, `no_links`, `no_rewrite`, `no_cache`, `respect_robots`, `tools`, `resources: none|manifest`, `max_chars_per_url`).
  - Rejects forced browser rendering (`render: "cef"` / `"cdp"`), `wait_for_selector`, `reveal`/`scroll`, explicit proxy, `format: "axtree"`, `stage_resources`, and network `resources` (`diagrams`/`transcripts`/`all`) at preflight.
  - Validates **all** items, inherited format compatibility, digest syntax, and `validate_public_seed` before dispatching item `0` (malformed item `10` returns indexed `-32602` with zero network I/O).
  - Carries per-item `metadata_only` through `BatchItemResult` into the MCP batch formatter so mixed metadata-only and body-bearing items format accurately.

### 3.5 Bounded Producer/Consumer Streaming for CLI `--jsonl`

- Add `fetch_batch_stream` in `src/fetch/batch.rs` with a fallible completion sink `FnMut(usize, &BatchItemResult) -> std::io::Result<()>` and bounded `BatchSummary { total, succeeded, failure_codes }`:
  - **Anonymous CLI `pleb fetch - --jsonl`:** Read URL lines asynchronously (bounded max line length, preserving CRLF, blank/`#` comment skipping, final line without trailing newline, and empty-input exit `1` / `invalid_input`), polling stdin readiness and `JoinSet` completions independently via `tokio::select!` with at most `concurrency` (`1..=16`) tasks in flight. Emit and flush each JSONL line immediately as its task completes and drop the `BatchItemResult` without retaining completed bodies. Retire idle host semaphore entries from `host_sems` so distinct-host state stays bounded (maintaining the per-effective-host cap of `2`; bounded-window head-of-line blocking is accepted). Maintain a bounded task-to-input association so any panicked task still emits one failure record.
  - **Fallible sink behavior:** On `ErrorKind::BrokenPipe`, stop stdin intake, cancel remaining in-flight tasks, and exit cleanly; on other read/write errors, return `io_error` (exit `1`) while preserving already-flushed complete JSONL lines.
  - **Authenticated CLI `--storage-state ... --jsonl`:** Preserve the existing bounded whole-input preflight (`<= 1 MiB`, `<= 1,000` URLs, validating every target origin and CDP credential usability before loading the cookie jar, plus `--storage-state -` vs URL-stdin conflict), then execute serially and emit/drop each JSONL record without retaining bodies.
  - **Collecting modes (`--json`, plain Markdown):** Continue collecting results to preserve deterministic input order and existing exit codes (`0`, `4`, single uniform failure code, or `1`).

---

## 4. Wave 3 — Negotiated Structured MCP Results & Compact Catalog

### 4.1 Session-Scoped Protocol Negotiation (`src/mcp.rs`)

- Bump `DEFAULT_PROTOCOL` to `"2025-06-18"` (`SUPPORTED_PROTOCOLS = &["2025-06-18", "2025-03-26", "2024-11-05"]`).
- Track `negotiated_protocol: Option<&'static str>` per `serve_io` session:
  - `None` before `initialize` (preserving legacy text-only responses for uninitialized direct test/script callers).
  - A valid `initialize` updates the session to the requested version if supported and to `DEFAULT_PROTOCOL` otherwise. Invalid parameters leave the session unchanged.
- **Superseded in `1.0.0-rc.14`:** results that carry page text no longer emit `structuredContent`. Clients show the model only that field when it is present, so page text beside it was lost. See [Structured MCP replies](../README-FULL.md#structured-mcp-replies).
- Emit `"structuredContent"` **only** when `negotiated_protocol == Some("2025-06-18")` and `isError == false`. Legacy sessions (`2025-03-26`, `2024-11-05`, or uninitialized) and all `isError: true` responses keep the exact `v0.6.0` `{ content, isError }` shape.
- Omit `outputSchema` from `tools/list` (optional under MCP `2025-06-18`); full standalone input/output schemas live in `pleb schema [operation]`.

### 4.2 Single-Copy Wire Budgeting & Unified Final Cut

Wire budgeting counts the compact JSON-RPC line, including the request `id`, JSON escaping, `content`, `structuredContent`, and the trailing newline.

The MCP specification recommends repeating serialized structured JSON in a text block for older clients (SHOULD). pleb negotiates structured output and deliberately keeps large machine lists and document bodies in a single place on the wire. Older sessions still receive text responses. [MCP 2025-06-18 tool results](https://modelcontextprotocol.io/specification/2025-06-18/server/tools#structured-content)

- **Wire-budget rule:** Batch `pleb_fetch`, `pleb_crawl`, `pleb_map`, `pleb_search`, and `pleb_status` enforce `wire_line_bytes <= 256 KiB` (`MAX_MCP_BATCH_RESPONSE_BYTES`). Single-document `pleb_fetch` and `pleb_extract` enforce `max_bytes <= 262,144` on extracted content AND enforce a bounded `structuredContent` metadata/discovery envelope (`<= 64 KiB`, trimming optional `resources`/`tools`/`ui_gates` tails with explicit `omitted_resources`/`omitted_tools`/`omitted_ui_gates` counts if needed, so 32 × 16 KiB WebMCP schemas or huge DOM resource tables cannot blow up the response).
- **One final cut:** Text bodies, delivered `content_bytes`, `truncated`, `sections` byte counts, and `next_offset` are derived together from ONE final cut. Never emit `next_offset` unless the result is a linear resumable slice with positive source byte progress (`delivered_source_bytes > 0`). Never truncate an actionable URL string into a broken prefix; omit whole overlong optional records/URLs with explicit omission counts.

| Tool | `structuredContent` (`2025-06-18`, `isError: false`) | `content[0].text` (`2025-06-18`) |
|---|---|---|
| `pleb_fetch` (single) | `{ url, final_url, representation_url?, status_code, content_type, title, strategy, content_outcome, acquired_sha256, cached, escalated, truncated, next_offset?, timing_ms, content_bytes, warning?, sections?, resources, tools, ui_gates, omitted_*? }` (no body copy). | Existing header block + document body (`<= 262,144` content bytes). |
| `pleb_fetch` (batch `urls`/`requests`) | `{ mode: "batch", count, succeeded, failed, truncated, items: [...] }`. Success items preserve `index`, `url`, `ok: true`, `final_url`, `representation_url?`, `status_code`, `content_type`, `title`, `strategy`, `content_outcome`, `acquired_sha256`, `cached`, `escalated`, `truncated`, `next_offset?`, `timing_ms`, `content_bytes`, `warning?`, `sections?`, `resources`, `tools`, `ui_gates`, `omitted_*?` (no body copy). Failure items preserve `{ index, url, ok: false, error, kind, block_reason?, exit_code }`. | Formatted per-item headers + non-`metadata_only` bodies from the same final cut (plus compact discovery counts). Combined JSON-RPC line `<= 256 KiB`; degradation trims bodies first, then optional discovery arrays with explicit `omitted_*` counts, never dropping mandatory item identity/status/error records. |
| `pleb_extract` | `{ url?, content_type, title, content_outcome, acquired_sha256, truncated, next_offset?, timing_ms, content_bytes, warning?, sections?, resources, tools, ui_gates, omitted_*? }` (`timing_ms` measured in `handle_extract`; no body copy). | Existing header block + extracted content. |
| `pleb_search` | When `urls_only: true`: `{ provider, providers_used?, urls, timing_ms?, paced_ms?, collapsed_duplicates?, fallback_from?, omitted_urls? }` (zero snippets). Otherwise bounded `SearchResponse` with `omitted_results?` if trimmed to fit `256 KiB`. | Compact search summary header + text results (or newline URLs for `urls_only`), sized jointly with `structuredContent` `<= 256 KiB`. |
| `pleb_crawl` | `{ seed_url, seed_final_origin?, stop_reason, pages_fetched, pages_attempted, truncated, pages: [{ url, requested_url?, status_code, title?, depth, content_bytes, acquired_sha256, alias_urls? }], document_leaves, failed_pages, traversal_omitted_leaves?, wire_omitted_*? }` (no page body copy). | Formatted crawl report built from the exact same retained page set and final cut, combined line `<= 256 KiB`. |
| `pleb_map` | `{ seed_url, seed_final_origin?, stop_reason, total_urls, pages_attempted, sitemaps_fetched, from_sitemap, truncated, urls, document_leaves, failed_pages, traversal_omitted_leaves?, wire_omitted_*? }` (single copy of URLs/leaves/failures). | Concise modern summary line (seed, stop reason, counts, and any omissions) rather than duplicating up to 5,000 URLs; legacy sessions retain the full legacy text report. Combined line `<= 256 KiB`. |
| `pleb_status` | Exact sanitized MCP status object built once. | Pretty-printed JSON of the same status object (checked against the wire budget). |

### 4.3 Compact 6-Tool Catalog (`< 8,192` Bytes)

- Retain all 6 named tools (`pleb_fetch`, `pleb_search`, `pleb_crawl`, `pleb_map`, `pleb_extract`, `pleb_status`).
- Derive property types, enums, and numeric bounds from `src/schema.rs` while keeping `tools/list` descriptions concise and constraint-focused (full cross-field Draft 2020-12 conditionals live in `pleb schema` and are enforced in Rust).
- **Hard gate:** Compact serialized `tools` array from `tool_definitions()` must be strictly `< 8,192` bytes (down from `11,544` bytes at `v0.6.0`), enforced by a regression test in `tests/mcp_and_setup_tests.rs` alongside behavioral validation tests for bounds, defaults, and exclusions.

---

## 5. Verification Matrix & Standing Gates

Standing gates apply to every commit (`cargo fmt --check`, Cronet + default `clippy --all-targets -- -D warnings`, Cronet + default `cargo test`, `corpus_evaluation` `ratchet == 1.000` & original-cohort density `>= 0.522`, `untyped_error_matches == 0`, and synced `README.md`, `README-FULL.md`, `llms.txt`, `llms-full.txt`, `skills/pleb/SKILL.md` + `tests/cli_tests.rs` assertions). Feature-specific acceptance gates apply starting in the wave that introduces each feature:

1. **Wave 1 (`pleb schema`):**
   - Succeeds with `PLEB_HOME=/dev/null/unwritable`, `PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`; byte-identical with and without `--json`; unknown operation exits `1` with empty `stdout` and JSON stderr error envelope.
   - Every exported validation entry resolves all `$ref` offline as a standalone Draft 2020-12 schema and is verified against both a valid instance and a deliberately invalid instance.
   - `tools/list` property names, enums, and bounds match `src/schema.rs` definitions; CLI-only privileged flags stay absent from `mcp_input`.
2. **Wave 2 (Multi-projection, digest, filtering, `requests`, bounded JSONL):**
   - Multi-section (`--section A --section B` and MCP `sections`): 1 acquisition + 1 selection index per representation, deduplicated union body in document order, independent per-selector `SectionMatch` byte accounting without body duplication, `offset` rejected with `2+` selectors, blank selectors rejected, PDF multi-section works, OpenAPI mixed selector case (e.g. `["Schemas", "GET /p0899", "Missing"]` on a 900-op spec) finds both existing sections, authenticated hit-then-miss redacts miss diagnostics even under `max_bytes = 1` and `--metadata-only`.
   - `--resource-kind` / `resource_kinds`: preserves original `r_<8hex>` IDs, filters before manifest/cues/enrichment, zero asset fetches with `none`/`manifest`, filtered-out `--stage-resources` token warns and skips download, zero body fields under `--metadata-only`.
   - `--expect-sha256` / `expected_sha256`: invalid hex rejected preflight; rejects `--stage`, `--format raw`, and homogeneous multi-URL batches at preflight; matching digest succeeds and mismatched digest fails (`kind: "digest_mismatch"`, exit `1`) before enrichment, PDF worker dispatch, cache admission, or opening `-o`, verified across fresh HTTP, stale/`304`, forge `raw_source`, `markdown_mirror`, PDF, and renderer paths.
   - Closed MCP `requests`: rejects unknown item keys, top-level per-item conflicts, forced browser modes (`render: "cef"`/`"cdp"`), proxies, private seeds, and malformed trailing items before dispatching item `0`; executes mixed per-item `outline`/`sections`/`metadata_only`/`expected_sha256` in one batch call.
   - Bounded CLI `--jsonl`: anonymous pipe emits first completed line before stdin EOF with bounded in-flight tasks, retires idle host semaphores, stops cleanly on broken pipe, and preserves batch exit codes (`0`, `4`, uniform failure, `1`); authenticated `--storage-state` JSONL still runs whole-input preflight (`<= 1 MiB`, `<= 1,000` URLs, origin checks) before loading credentials and sending any request.
3. **Wave 3 (Negotiated structured MCP & `< 8 KiB` catalog):**
   - `2025-06-18` sessions emit `structuredContent` across all 6 tools (batch discovery arrays preserved when fitting, exact `omitted_*` counts otherwise; `pleb_map` single-copy URLs; `pleb_search` `urls_only` emits zero snippets; `next_offset` aligned with the final wire cut) with actual compact JSON-RPC wire line including `id`, escaping, and `\n` strictly `<= 256 KiB` for batch/crawl/map/search/status.
   - Uninitialized calls, `2024-11-05`, `2025-03-26`, and all `isError: true` responses omit `structuredContent`.
   - Compact `tools` array from `tool_definitions()` is strictly `< 8,192` bytes while keeping all 6 tools and validation parity.
