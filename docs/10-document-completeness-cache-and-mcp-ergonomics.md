# Milestone 10 Specification: Document Completeness, Unauthenticated Pagination Cache, and MCP Research Ergonomics

## 1. Context and Scope

Milestones 1 through 9 established `pleb`'s HTML acquisition, escalation, disclosure rescue, declarative reveal/scroll, and domain-pinned authenticated handoff stack (`v0.3.1`, `72/72` corpus ratchet at `signal_density = 0.522`). Four cross-seam gaps now govern day-to-day agent research quality and codebase maintainability:

1. **Monolith decomposition**: `src/transport/cdp.rs` (`~3,915` lines) and `src/fetch.rs` (`~3,826` lines) combine independent concerns in single files. Splitting them into focused submodules before adding new document pipelines and cache plumbing keeps module ownership explicit.
2. **Non-HTML document extraction**: `application/pdf` responses currently fail with `FetchError::UnsupportedContentType` (exit `5`) on `pleb fetch`, `pleb extract`, and `pleb_fetch` MCP; `application/json`, `application/x-ndjson`, and `text/csv` endpoints (including M8 passive XHR datasets) lack compact structured Markdown projection for `--focus` and `--section`.
3. **Unauthenticated HTTP pagination cache**: `site-cache.json` caches transport strategy (`http` vs `cef`), not acquired document bytes. Follow-up `--section`, `--offset` / `--max-bytes`, `--focus`, and `--resources manifest` reads on the same public URL currently re-fetch the origin on every invocation.
4. **MCP research-loop ergonomics and Linux CEF parity**: `pleb_fetch` MCP is single-URL only, offline `pleb extract` has no MCP tool (`pleb_extract`), and `cef/renderer_linux.c` / `scripts/install-cef-linux.sh` have concrete Linux-only drift (`use-fake-ui-for-media-stream`, silent helper fallback, and incomplete installer readiness check).

### Strict Security and Scope Boundaries

- **Supervised child-process isolation for PDF parsing**: Untrusted PDF bytes are never parsed directly inside the CLI/MCP server process on a Tokio `spawn_blocking` thread (where `tokio::time::timeout` cannot stop runaway CPU/RAM and `catch_unwind` cannot survive abort/OOM). PDF extraction runs inside a supervised short-lived child of the `pleb` executable (`pleb --internal-pdf-extract`) with scrubbed environment, bounded stdin/stdout framing, bounded concurrency slots, OS memory/CPU limits where supported, and hard kill + reap on timeout, cancellation, or parent shutdown.
- **Strictly anonymous HTTP-only pagination cache**: `<state_dir>/page-cache/` caches **only** verified credential-free HTTP `200` acquisitions with complete per-hop cache-policy evidence. It is strictly bypassed (zero reads, zero writes) whenever `--storage-state` is active, whenever `--no-cache` is passed, whenever `--no-navigate` is active, whenever Web Bot Auth signing applies, whenever a URL has userinfo, whenever any request header carries `Cookie` / `Authorization` / `Proxy-Authorization`, whenever a proxy is configured, whenever CEF/CDP rendered the response, or whenever **any hop** (including intermediate redirects) emits `Set-Cookie`, `Cache-Control: no-store`, `Cache-Control: private`, `Vary: *`, or an unsupported `Vary` field.
- **No cloud OCR or external binaries**: PDF extraction uses pure-Rust `pdf_oxide` (`default-features = false`, MIT OR Apache-2.0, MSRV `1.88`) with zero external OCR calls. Scanned/image-only PDFs with zero extractable text across complete page inspection classify honestly as `ContentOutcome::ImageOnlyDocument` with a typed advisory warning.
- **Single-FD confined artifact reads in `pleb_extract` MCP**: Offline MCP extraction accepts bounded textual `content` OR a staged artifact reference (`artifact_id` / basename inside `<state_dir>/artifacts/`) opened via a single pinned directory-relative descriptor (`O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`) with `fstat` verification (`S_ISREG`, owner UID match, `st_nlink == 1`, private `0o600` mode, `limit + 1` bounded read on the same descriptor).
- **Allowlisted authenticated diagnostics**: All PDF and structured-data warnings/errors use typed enums (`PdfWarningKind`, `DataWarningKind`, `UnsupportedContentReason`) sanitized in authenticated mode so document metadata, malformed excerpts, URL stems, and worker stderr never escape under `--storage-state`.

---

## 2. Shared Bounds and Constants

| Constant | Value | Location | Purpose |
| :--- | :--- | :--- | :--- |
| `DEFAULT_PDF_MAX_RESPONSE_BYTES` | `20_971_520` (`20 MiB`) | `src/transport/mod.rs` | Default raw PDF ceiling when no smaller `--max-response-bytes` is specified |
| `MAX_PDF_PAGES` | `3_000` | `src/extract/pdf.rs` | Hard cap on extracted PDF pages per invocation (`truncated = true` when exceeded). Past page 200, reading also stops at 256 MiB of decoded page content |
| `MAX_PDF_TEXT_BYTES` | `4_194_304` (`4 MiB`) | `src/extract/pdf.rs` | Hard cap on UTF-8 extracted PDF text/Markdown |
| `PDF_EXTRACT_TIMEOUT` | `15s` | `src/extract/pdf.rs` | Hard wall-clock deadline before supervised worker SIGKILL + reap |
| `MAX_CONCURRENT_PDF_WORKERS` | `2` | `src/extract/pdf.rs` | Process-wide semaphore bounding simultaneous PDF worker children |
| `MAX_DATA_EXTRACT_BYTES` | `4_194_304` (`4 MiB`) | `src/extract/data.rs` | Maximum raw JSON/NDJSON/CSV input accepted for structured projection |
| `MAX_DATA_OUTPUT_BYTES` | `2_097_152` (`2 MiB`) | `src/extract/data.rs` | Aggregate generated Markdown/text output cap across all tables/records/keys |
| `MAX_DATA_TABLE_ROWS` | `200` | `src/extract/data.rs` | Maximum rows rendered in a Markdown table |
| `MAX_DATA_TABLE_COLS` | `32` | `src/extract/data.rs` | Maximum columns in a horizontal Markdown table (wider schemas project vertically) |
| `MAX_DATA_TOP_KEYS` | `128` | `src/extract/data.rs` | Maximum top-level JSON object keys projected before summary truncation |
| `MAX_DATA_CELL_CHARS` | `512` | `src/extract/data.rs` | Maximum characters rendered per table cell / scalar value |
| `MAX_DATA_NESTING_DEPTH` | `16` | `src/extract/data.rs` | Maximum JSON nesting depth traversed during summary/projection |
| `PAGE_CACHE_DEFAULT_TTL_SECS` | `300` (`5 min`) | `src/policy/page_cache.rs` | Default freshness TTL when origin supplies no explicit freshness lifetime |
| `PAGE_CACHE_MAX_TTL_SECS` | `3600` (`1 hour`) | `src/policy/page_cache.rs` | Upper clamp on origin freshness lifetime (`max-age` / `Expires`) |
| `PAGE_CACHE_MAX_ENTRY_BYTES` | `16_777_216` (`16 MiB`) | `src/policy/page_cache.rs` | Maximum single cached record payload (covers standard HTML and PDFs up to 16 MiB; 16–20 MiB PDFs remain extractable uncached) |
| `PAGE_CACHE_MAX_TOTAL_BYTES` | `67_108_864` (`64 MiB`) | `src/policy/page_cache.rs` | Total disk budget for `<state_dir>/page-cache/` (charging headers, bodies, and temp files) |
| `PAGE_CACHE_MAX_ENTRIES` | `256` | `src/policy/page_cache.rs` | Maximum entry count in `<state_dir>/page-cache/` |
| `MAX_MCP_BATCH_URLS` | `10` | `src/mcp.rs` | Maximum URLs in one `pleb_fetch` MCP batch call |
| `MAX_MCP_BATCH_TOTAL_CHARS` | `120_000` | `src/mcp.rs` | Combined Unicode scalar char ceiling across extracted item bodies in a batch |
| `MAX_MCP_BATCH_RESPONSE_BYTES` | `262_144` (`256 KiB`) | `src/mcp.rs` | Hard cap on entire serialized JSON-RPC batch response including metadata |
| `MAX_MCP_INLINE_EXTRACT_BYTES` | `1_572_864` (`1.5 MiB`) | `src/mcp.rs` | Decoded inline UTF-8 limit for `pleb_extract` MCP (safe beneath the `4 MiB` JSON-RPC line cap after JSON escaping) |
| `MAX_MCP_EXTRACT_OUTPUT_BYTES` | `262_144` (`256 KiB`) | `src/mcp.rs` | Default output cap for `pleb_extract` MCP when `max_bytes` is omitted |

---

## 3. Compiling Wave Header Contract

Before Waves 2–4 begin, land one compiling **Wave Header Commit** (immediately following Wave 1's pure split) defining the shared cross-seam types and daemon wire version:

1. **Byte-preserving `AcquiredPage` (`src/fetch/mod.rs`)**:
   - Change `AcquiredPage.body` from `String` to `Vec<u8>` (preserving exact acquired entity bytes across raw-source rewrites, Markdown mirrors, HTML, PDFs, JSON/CSV, and offline `pleb extract`).
   - Compute `acquired_sha256` strictly over the acquired entity bytes **before** charset decoding so online and offline digests match identically for both UTF-8 and non-UTF-8/binary documents.
   - Add `ContentOutcome::ImageOnlyDocument` (`"image_only_document"`), `FetchOptions.no_cache: bool`, `FetchOutput.cached: bool`, and typed `UnsupportedContentReason` (`BinaryPayload`, `EncryptedPdf`, `PdfWorkerTimeout`, `PdfParseError`) on `FetchError::UnsupportedContentType` (preserving exit code `5` and sanitized authenticated formatting).
2. **Per-hop HTTP cache-policy evidence (`src/transport/mod.rs`)**:
   - Add `HttpCacheEvidence`:
     - `etag: Option<String>` (bounded `<= 256` bytes)
     - `last_modified: Option<String>` (bounded `<= 128` bytes)
     - `cache_control: Vec<String>` (preserving repeated `Cache-Control` headers across the final response; bounded)
     - `vary: Vec<String>` (preserving repeated `Vary` headers; bounded)
     - `expires: Option<String>`
     - `date: Option<String>`
     - `age_secs: Option<u64>`
     - `had_set_cookie_any_hop: bool` (set `true` if **any** hop in the request/redirect chain carried `Set-Cookie`, without persisting cookie values)
     - `transport_used_cookies: bool` (set `true` whenever a cookie-jar-enabled transport sent cookies or could not prove zero ambient cookies)
     - `cache_evidence_complete: bool` (must be `true` for page-cache admission; distinguishes observed absence from unavailable evidence)
   - Add optional conditional request validators (`if_none_match: Option<String>`, `if_modified_since: Option<String>`) to `RequestHeaderOptions`.
3. **Daemon Protocol `v6` (`src/daemon/protocol.rs`, `src/daemon/client.rs`, `src/daemon/server.rs`)**:
   - Bump `PROTOCOL_VERSION` from `5` to `6`.
   - Extend `DaemonRequest::HttpGet` with `if_none_match: Option<String>`, `if_modified_since: Option<String>`, and `stateless_anonymous: bool` (instructing the daemon to execute on a zero-cookie-jar anonymous transport path when eligible for page-cache admission).
   - Extend `DaemonResponseHeader` with `cache_evidence: Option<HttpCacheEvidence>`.
   - Enforce per-request `max_body_bytes` **before** allocating the response body buffer in `read_frame` (preventing a peer from forcing a `256 MiB` allocation for a `16 MiB` or `20 MiB` request).
4. **Shared `RuntimeContext` in MCP (`src/mcp.rs`)**:
   - Pass `Arc<RuntimeContext>` through `serve_io` / `call_tool` / `call_fetch` so MCP batch execution shares the existing context directly without cloning or rebuilding runtimes.
   - Add `RuntimeConfig::pdf_worker_executable: Option<PathBuf>` (defaulting to `std::env::current_exe()` and populated from `env!("CARGO_BIN_EXE_pleb")` in hermetic tests, matching `daemon_executable`).

---

## 4. Wave 1 — Monolith Decomposition (Zero Behavior Change)

Split the two monoliths while preserving every existing public export, signature, constant, and test contract verbatim:

### 4.1 `src/transport/cdp.rs` -> `src/transport/cdp/`
- Preserve exact public surface (`CdpRenderer`, `CdpRenderOptions`, `CdpRenderResult`, `CdpAuthSeed`, `CdpAttachResult`, `render`, `render_attached`, `sanitize_cdp_url_for_display`, `CdpRenderer::with_env_only_access_creds`, and existing constants). Note: CDP intentionally rejects configured proxies before connecting (verified by `tests/cdp_tests.rs`); proxy CONNECT is explicitly out of scope.
- Submodules:
  - `src/transport/cdp/mod.rs`: Public structs, URL/SSRF validation, Access header helpers, `CdpRenderer` methods (`render`, `render_attached`), and re-exports.
  - `src/transport/cdp/connect.rs`: WebSocket dialer, HTTP 101 upgrade/redaction, TLS native roots, and peer IP resolution.
  - `src/transport/cdp/session.rs`: `CdpSession` RPC framing, `PendingReply` dispatch, `Fetch.requestPaused` interception, Document CSP fulfillment (`Fetch.getResponseBody` + `Fetch.fulfillRequest`), child-target containment, DOM/AXTree/WebMCP/reveal capture.
  - `src/transport/cdp/attach.rs`: Read-only passive attach (`render_attached`), separate passive RPC allowlist, and TOCTOU document-swap guards.
- Keep private unit tests colocated with their owning submodule (using `pub(super)` only where sibling modules genuinely share a helper).

### 4.2 `src/fetch.rs` -> `src/fetch/`
- Preserve exact public surface (`FetchOptions`, `FetchOutput`, `FetchError`, `ContentOutcome`, `FetchTarget`, `HtmlFetchResult`, `BatchFetchOptions`, `BatchItemResult`, `fetch_document`, `fetch_target`, `fetch_html`, `fetch_raw`, `fetch_staged_asset`, `fetch_batch`, `sha256_hex`, `sanitize_diagnostic_origin`, `DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES`, `DEFAULT_RAW_MAX_RESPONSE_BYTES`, etc.).
- Submodules:
  - `src/fetch/mod.rs`: Public API, types, error mapping, diagnostic redaction, and `pub(super)` shared `host_semaphore`.
  - `src/fetch/acquire.rs`: Strategy routing, raw-source & Markdown mirror negotiation, HTTP/CEF/CDP acquisition, `fetch_html` (used by `src/crawl.rs`), and post-render classification.
  - `src/fetch/resources.rs`: `enrich_document_resources`, subresource staging, transcript inlining, and cue formatting.
  - `src/fetch/batch.rs`: `BatchFetchOptions`, `BatchItemResult`, ordered `fetch_batch`, and unit tests.

---

## 5. Wave 2 — Native PDF and Structured Data Extraction

### 5.1 Content Detection and Routing Precedence

Apply one explicit, ordered decision table to every acquired HTTP response (and identically for offline `pleb extract` starting at step 2):

1. **HTTP status & active challenge classification**: Status `>= 400`, `304 Not Modified` (handled in Wave 3), WAF blocks, and active challenge signals execute first (`src/policy/classify.rs`).
2. **Positive HTML detection**: If `Content-Type` is `text/html` / `application/xhtml+xml` OR the leading 1,024 bytes (after UTF-8 BOM / ASCII whitespace) start with a positive HTML tag (`<!doctype html`, `<html`, `<head`, `<body`, `<script`, `<meta`), route to HTML classification (`is_html = true`, even if an origin mislabeled an HTML interstitial as `application/pdf`).
3. **Verified PDF detection**: If `Content-Type` is `application/pdf` / `application/x-pdf`, OR (`Content-Type` is `application/octet-stream`/absent AND URL path ends with `.pdf`), verify `b"%PDF-"` within the first 1,024 bytes (`src/artifacts.rs` and `src/extract/pdf.rs` share one `has_pdf_magic(bytes)` helper). Valid PDF magic routes to `src/extract/pdf.rs`; non-HTML non-PDF garbage fails with `UnsupportedContentType`.
4. **Syndication feed detection (before generic JSON/XML)**: Existing `src/extract/feed.rs` matches RSS, Atom, and JSON Feed (`application/feed+json` or `application/json` whose top-level JSON contains `"version": "https://jsonfeed.org/..."` and `"items"` array) before generic data projection.
5. **Structured data projection**: `application/json`, `text/json`, `application/*+json` (not matched as JSON Feed), `application/x-ndjson`, `application/ndjson`, `application/jsonl`, `text/csv`, and `text/tab-separated-values` route to `src/extract/data.rs`.
6. **Plain text / Markdown / XML**: Handled by existing text/native-markdown extractors.
7. **Other binary payloads**: Reject with `FetchError::UnsupportedContentType` (exit `5`).

**Response byte limit selection**:
- For requests whose URL path ends in `.pdf` or after receiving response headers with `Content-Type: application/pdf`, allow up to `min(explicit_user_limit, DEFAULT_PDF_MAX_RESPONSE_BYTES)` (`20 MiB` when `--max-response-bytes` is omitted); for non-PDF documents retain `DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES` (`16 MiB`).
- Keep `fetch_raw` (`--format raw`) strictly on its unmodified raw-byte path. Note: ordinary unauthenticated `-o` writes use standard file writes while authenticated `-o` writes use `0o600` atomic temp-rename writes.

### 5.2 Supervised Pure-Rust PDF Extractor (`src/extract/pdf.rs`)

**Crate verification gate**: Pin `pdf_oxide = { version = "0.3", default-features = false }` in `Cargo.toml`, inspect the resolved `Cargo.lock` dependency graph (verifying zero C/C++ `links` crates or native toolchains beyond existing workspace deps), and verify compilation on `pleb`'s `rust-version = "1.89"` MSRV.

**Supervised worker architecture (`pleb --internal-pdf-extract`)**:
- Acquire a permit from the process-wide `Semaphore` (`MAX_CONCURRENT_PDF_WORKERS = 2`).
- Spawn `RuntimeConfig::pdf_worker_executable` (defaulting to `std::env::current_exe()`) with hidden CLI flag `--internal-pdf-extract` (`#[arg(hide = true)]`), calling `crate::auth::scrub_sensitive_env(&mut cmd)`, `stdin(Stdio::piped())`, `stdout(Stdio::piped())`, `stderr(Stdio::null())`, and `kill_on_drop(true)`.
- Write a length-prefixed request frame (`format`, `max_pages`, `max_text_bytes`, raw PDF bytes) to worker `stdin` and close `stdin`.
- Inside the worker process:
  - Enforce Unix `RLIMIT_AS` / `RLIMIT_CPU` soft bounds where supported (gracefully skipping if restricted by host sandbox).
  - Parse via `PdfDocument::from_bytes(bytes)` inside `std::panic::catch_unwind`.
  - Check `doc.is_encrypted()` **before** page counting or conversion; reject PDFs that need a password with typed `PdfWorkerError::Encrypted`. (Until 1.2.0, PDFs that open with the empty user password were rejected too.)
  - Convert pages `0..page_count.min(MAX_PDF_PAGES)` using `ConversionOptions` with `reading_order_mode` column-aware layout (`to_markdown` for Markdown, `extract_text` for Text).
  - **Heading nesting under pages**: Demote any heading emitted inside a page by 1 level (`#` -> `###`, `##` -> `####`, clamped to `######`) so `## Page <n>` remains an unambiguous top-level section boundary under `src/extract/focus.rs` (`--section "Page 3"` returns all of Page 3 including internal headings!).
  - Emit optional concise `## Contents` outline summary when PDF bookmarks exist (linking bookmark titles to `(Page N)`).
  - Count extracted non-whitespace characters **before** adding `## Page <n>` scaffolding.
  - Stop once cumulative UTF-8 output exceeds `MAX_PDF_TEXT_BYTES`, setting `truncated = true` and `warning_kind = Some(PdfWarningKind::OutputTruncated)`.
- On parent timeout (`PDF_EXTRACT_TIMEOUT = 15s`), future cancellation, or parent drop: terminate (`SIGKILL`) and reap the worker child **before** releasing the semaphore slot.
- **Outcome classification**:
  - `extracted_text_chars > 0` (even short receipts like `"Paid"`): `ContentOutcome::Complete`.
  - `extracted_text_chars == 0` AND all pages were inspected (`page_count <= MAX_PDF_PAGES` and `!truncated`) AND document contains image/non-text XObjects: `ContentOutcome::ImageOnlyDocument` with typed warning `PdfWarningKind::ImageOnly`.
  - `extracted_text_chars == 0` on a partially inspected or blank PDF: `ContentOutcome::IncompleteShell` (or `ImageOnlyDocument` only when complete inspection confirms image-only) with typed warning `PdfWarningKind::NoExtractableText`.
- Carry `content_outcome: ContentOutcome` into offline `ExtractOutput` (`src/main.rs`) as well so offline `pleb extract --json` and `pleb_extract` MCP report `image_only_document` identically to online fetch.

### 5.3 Structured Data Extractor (`src/extract/data.rs`)

- Add `csv = "1"` (Unlicense/MIT, MSRV `1.73`, pure Rust).
- **Superseded ratchet update**: Existing `tests/corpus/ratchet_json_passthrough.html` currently asserts exact raw passthrough for `application/json` in `clean_md`. Update that fixture cleanly to verify both `--format raw` (exact unmodified bytes) and `clean_md` (structured `## Summary` + bounded Markdown projection), while leaving `frontier_canary_json_feed_application_json.html` untouched as JSON Feed.
- **Mode behavior**:
  - `ExtractMode::Clean` / `ExtractMode::Article`: Structured Markdown (`## Summary` / `## Schema` + bounded Markdown tables or per-key sections) or concise plain text (`OutputFormat::Text`).
  - `ExtractMode::Full`: Pretty-printed bounded JSON/CSV inside a dynamically-sized backtick fence (`compute_fence_delimiter` from `src/extract/mod.rs` so embedded triple backticks can never break out of fences) capped at `MAX_DATA_OUTPUT_BYTES`.
  - `OutputFormat::Html`: Escaped `<pre><code>` representation capped at `MAX_DATA_OUTPUT_BYTES`.
  - Top-level JSON scalars (`"hello"`, `42`, `true`, `null`): Render cleanly under `## Value`.
- **Hard escaping and bounds**:
  - Enforce `MAX_DATA_EXTRACT_BYTES`, `MAX_DATA_OUTPUT_BYTES`, `MAX_DATA_TABLE_ROWS`, `MAX_DATA_TABLE_COLS`, `MAX_DATA_TOP_KEYS`, `MAX_DATA_CELL_CHARS`, and `MAX_DATA_NESTING_DEPTH` *during* construction (never build unbounded strings before truncating).
  - Escape pipe `|`, newlines, heading prefixes, and backtick runs in every table cell, key name, and malformed-data fallback snippet.
  - Malformed JSON / NDJSON / CSV falls back to a bounded, fence-escaped excerpt with typed warning `DataWarningKind::MalformedFallback` (no raw parser error echo under `--storage-state`).

---

## 6. Wave 3 — Strictly Anonymous HTTP Pagination Cache (`src/policy/page_cache.rs`)

### 6.1 Scope: HTTP-Only, Credential-Free Acquisitions

Wave 3 caches **only** direct/daemon HTTP acquisitions (`strategy` in `cronet`, `reqwest`, `http1_fallback`, `raw_source`, `markdown_mirror`) that pass both pre-lookup and post-acquisition eligibility gates. Browser-rendered captures (`cef`, `cdp`, `--no-navigate`) are explicitly excluded from `<state_dir>/page-cache/` so neither persistent CEF cookies, unfiltered `capture_meta` XHR URLs, fragment-route states, nor missing `axtree_text`/`imperative_tools` can ever contaminate cached reads.

### 6.2 Two-Phase Eligibility Gates

**Phase A — Pre-Lookup Request Eligibility (must ALL hold before touching `<state_dir>/page-cache/`)**:
1. `!ctx.is_authenticated()` (`--storage-state` absent — zero filesystem touch to `state_dir`).
2. `!options.no_cache` (`--no-cache` CLI / MCP `no_cache: true` absent).
3. `options.render` is `Auto` or `Http` (never `Cef`, `Cdp`, or `no_navigate`) AND `options.reveal == RevealPolicy::None` AND `options.scroll_steps == 0`.
4. No proxy configured (`ctx.config.proxy.is_none()`).
5. Target URL has no userinfo (`username().is_empty() && password().is_none()`) and is not loopback/private (`!is_local_or_private_host`, overridable only in hermetic unit tests via `RuntimeConfig`).
6. No Web Bot Auth signer applies to the target URL (`ctx.web_bot_auth_signer_for_url(&url)?.is_none()`).
7. Current `robots.txt` check (`--respect-robots`) passes **before** serving any cache hit (never serve a cached page that today's `robots.txt` disallows).

**Phase B — Post-Acquisition Admission (must ALL hold before writing `<state_dir>/page-cache/`)**:
1. Request ran over a cookie-free anonymous path (`!evidence.transport_used_cookies` — Cronet/reqwest/daemon `stateless_anonymous = true` with zero cookie jar attached).
2. `evidence.cache_evidence_complete == true` and `!evidence.had_set_cookie_any_hop` (rejects `Set-Cookie` on **any** hop, including intermediate redirects).
3. `status_code == 200` and `content_outcome == ContentOutcome::Complete`.
4. `raw_body.len() <= PAGE_CACHE_MAX_ENTRY_BYTES` (`16 MiB`).
5. `Cache-Control` contains neither `no-store` nor `private` (case-insensitive RFC 9111 directive parsing; conflicting/malformed directives fail closed to non-cacheable).
6. `Vary` header (if present) contains only supported fields (`Accept`, `Accept-Encoding`); `Vary: *` or any unknown `Vary` header (e.g., `Cookie`, `Authorization`, `User-Agent`, `Origin`) skips caching.
7. Every URL in a redirect/rewrite/mirror chain passed safety & policy checks (and final effective URI + `extract_base_url` are recorded in the entry so `--respect-robots` re-checks the stored representation URI on cache hit!).

### 6.3 Acquisition-Boundary Cache Key and Freshness

**Cache key** = SHA-256 hex digest of canonical JSON:
```rust
struct PageCacheKey {
    schema_version: u32,           // 1
    request_url: String,           // exact scheme + canonical host + port + path + exact query bytes (fragment stripped)
    source_mode: SourceMode,       // auto | none (distinguishes mirror/raw negotiation)
    apply_rewrites: bool,
    accept_header: String,         // effective Accept header sent
    accept_encoding: String,       // effective Accept-Encoding capability
    user_agent: String,            // effective User-Agent string
}
```

**Freshness & Conditional Revalidation (RFC 9111)**:
- Compute freshness lifetime from `Cache-Control: max-age=<N>` (else `Expires - Date` if both parse cleanly), subtract `Age` header if present, and clamp to `0..=PAGE_CACHE_MAX_TTL_SECS`. When no explicit freshness header is present, default to `PAGE_CACHE_DEFAULT_TTL_SECS` (`300s`). `Cache-Control: no-cache` or `max-age=0` stores the entry with `expires_at = now` (requires conditional revalidation before serving).
- Note on transport request headers: ordinary uncached requests send `Cache-Control: max-age=0` to bypass stale intermediate proxies; the local pagination cache is an explicit client-side read-through store controlled by `--no-cache`.
- **Fresh hit (`now < expires_at`)**: Enforce current `max_response_bytes`, re-check `--respect-robots` against `final_url` / `representation_url`, verify SHA-256 digest of stored bytes, return `AcquiredPage` with `cached = true` (and **do not** write hit latency into `site-cache.json` so fast local hits never skew network strategy routing!).
- **Stale hit with validator (`etag` or `last_modified`)**: Send conditional HTTP GET with `If-None-Match` / `If-Modified-Since` bound strictly to the stored representation URI (never forward old validators across a redirect to a different URI!).
  - On HTTP `304 Not Modified`: merge updated `Cache-Control` / `ETag` / `Last-Modified` / `Expires` / `Date` / `Age`, re-run Phase B admission (evict if `304` now declares `no-store`/`private`/`Set-Cookie`), refresh TTL, and serve cached bytes (`cached = true`).
  - On HTTP `200 OK`: replace cache entry if Phase B passes (or evict if no longer cacheable).
  - On missing/corrupt entry during `304`: retry unconditionally once under the remaining deadline.

### 6.4 Single-Record Atomic Storage, Locking, and Clearing

- **Single atomic file per entry** (`<state_dir>/page-cache/<key>.plebcache`): Binary framed record (`magic + version + header_len + JSON metadata header + raw entity bytes + trailing SHA-256`), written to a sibling temp file (`0o600`) and published via **one** atomic `rename()` inside a verified owner-only `0o700` directory (`openat`-anchored on Unix). Eliminates all `.bin`/`.json` split-brain races.
- **External interprocess lock + generation file**: Place `<state_dir>/page-cache.lock` and `<state_dir>/page-cache.gen` **outside** `<state_dir>/page-cache/` so `pleb session clear` acquires the lock, increments the generation, and removes `<state_dir>/page-cache/` atomically — any in-flight writer holding an older generation aborts its commit instead of resurrecting cleared entries!
- **True LRU eviction**: Maintain a small locked index or update entry mtime/atime on fresh hits while charging metadata + body + temp bytes against `PAGE_CACHE_MAX_TOTAL_BYTES` (`64 MiB`) and `PAGE_CACHE_MAX_ENTRIES` (`256`).
- **CLI & status**: Add `--no-cache` to `pleb fetch` (explicitly documented as bypassing the local pagination cache), `cached: bool` in JSON output, and `page_cache: { entries, bytes }` in `pleb status --json`.

---

## 7. Wave 4 — MCP Research Ergonomics and Linux CEF Parity

### 7.1 `pleb_fetch` MCP Request Forms and Safe Batching (`src/mcp.rs`)

Define **three explicit, mutually exclusive request forms** (preserving 100% backwards compatibility with existing single-URL and URL-less passive attach callers):

1. **Single navigation**: `url` present, `urls` absent, `no_navigate` false/absent. The delivered single-URL contract was extended in commit `513b6c7` with a 262,144-byte default and ceiling for MCP content and `Next-Offset` continuation. With `focus` and no explicit `max_bytes`, the default remains 16,000 bytes.
2. **Passive attach**: `no_navigate: true`, `urls` absent, optional `url` (origin assertion). Existing Milestone 7 contract unchanged.
3. **Public batch fetch**: `urls: string[]` (`1..=10` items), `url` absent, `no_navigate` false/absent.
   - **Preflight & authority bounds**: Validate every URL before launching any request; reject userinfo and local/private destinations (`is_local_or_private_host`) across the entire batch; enforce SSRF/private-IP guards at connection and redirect time.
   - **Disallowed amplification flags in batch mode**: Reject `stage_resources`, `reveal != none`, `scroll > 0`, and `render = cdp` in batch mode with JSON-RPC `-32602` (allow `resources: none|manifest`, `focus`, `expand`, `extract`, `format`, `no_cache`, `metadata_only`).
   - **Ordered, bounded output**: Execute with shared `Arc<RuntimeContext>` and return **exactly one item per input index in original input order** (converting any task panic/join error into an explicit item error rather than dropping it).
   - **Unicode & wire budgeting**: Reserve metadata space for all `N` items upfront, slice each item's extracted content by Unicode scalar char budget (`max_chars_per_url`, default `12_000`, clamped so total chars across items `<= MAX_MCP_BATCH_TOTAL_CHARS = 120_000`, respecting `max_bytes` when smaller), and enforce `MAX_MCP_BATCH_RESPONSE_BYTES = 256 KiB` over the final serialized MCP text envelope.

### 7.2 Offline `pleb_extract` MCP Tool (`src/mcp.rs`)

Add `pleb_extract` as the 6th MCP tool (updating exact tool-list assertions in `tests/mcp_and_setup_tests.rs`):
- **Input modes** (mutually exclusive; `-32602` if both or neither):
  - `content: string`: Textual inline input (HTML, Markdown, JSON, NDJSON, CSV, plain text) capped at `MAX_MCP_INLINE_EXTRACT_BYTES` (`1.5 MiB` decoded). Binary PDFs cannot be passed as JSON strings and must use `artifact_path`.
  - `artifact_path: string`: Accepts either a staged basename (`a1b2c3_report.pdf`) or a full path whose parent equals `<state_dir>/artifacts`. Opens **only the single-segment basename** relative to a pinned, owner-verified `0o700` `<state_dir>/artifacts` directory descriptor (`openat` with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`), then runs `fstat` on the **same FD** requiring `S_ISREG`, owner UID match, `st_nlink == 1`, private permissions, and a bounded `limit + 1` read (`DEFAULT_PDF_MAX_RESPONSE_BYTES` for PDF, `MAX_DATA_EXTRACT_BYTES` for data, `DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES` for HTML/text).
- **Base URL & offline guarantee**: Optional `url` must be credential-free `http://` or `https://` (when absent, relative links remain unexpanded without fabrication). Extraction performs **zero** network requests (never fetches base URL, subresources, or PDF URIs).
- **Recoverable oversized MCP frames**: Update `serve_io` in `src/mcp.rs` so an oversized JSON-RPC request line drains to newline and returns a clean JSON-RPC `-32600` error response without terminating the MCP server loop (verified by a subsequent `ping` succeeding).
- **Output cap**: Default `max_bytes` to `MAX_MCP_EXTRACT_OUTPUT_BYTES` (`256 KiB`) when omitted.

### 7.3 Linux CEF `v6-meta` Parity Fixes (`cef/renderer_linux.c`, `scripts/install-cef-linux.sh`)

Fix the three concrete Linux-only defects identified against macOS (`cef/renderer.m`) and `cef/protocol.h`:
1. Remove `--use-fake-ui-for-media-stream` from `cef/renderer_linux.c` (unnecessary media-permission UI override absent on macOS).
2. Remove the silent fallback in `cef/renderer_linux.c` that pointed `browser_subprocess_path` back at the renderer executable when `pleb-helper` was missing (which launched renderer subprocesses with `g_app` instead of `helper_core.h`'s render-process handler); fail loud with an explicit diagnostic if `pleb-helper` is absent.
3. Update `scripts/install-cef-linux.sh`'s early-success readiness check to verify `pleb-renderer` (`v6-meta` marker), `pleb-helper`, `libcef.so`, and required CEF runtime resources (`icudtl.dat`, `resources.pak`) before reporting installed.
4. Keep the portable C protocol/header harness in `tests/cef_protocol_tests.rs` and document the native Linux SDK build/loopback smoke verification (`ready`, `revealed_panels`, and XHR `datasets`).

---

## 8. Execution Order and Acceptance Gates

Execute strictly in dependency order on linear `main`:
1. **Wave 1 Commit**: Pure monolith split (`src/transport/cdp/`, `src/fetch/`).
2. **Wave Header Commit**: Byte-preserving `AcquiredPage`, `ContentOutcome::ImageOnlyDocument`, `UnsupportedContentReason`, `HttpCacheEvidence`, Daemon Protocol `v6`, `Arc<RuntimeContext>` in MCP, and `pdf_worker_executable`.
3. **Wave 2 Commit(s)**: Supervised `pdf_oxide` worker (`src/extract/pdf.rs`) + structured data extractor (`src/extract/data.rs`) + `pleb extract` binary PDF support + updated `ratchet_json_passthrough.html` + `tests/pdf_and_data_tests.rs`.
4. **Wave 3 Commit**: Single-record anonymous HTTP pagination cache (`src/policy/page_cache.rs`), Daemon `v6` conditional revalidation (`304`), `--no-cache`, `status --json`, `session clear`, and `tests/page_cache_tests.rs`.
5. **Wave 4 Commit**: MCP `pleb_fetch` batching + `pleb_extract` confined single-FD reader + recoverable MCP frame handling + `cef/renderer_linux.c` & `scripts/install-cef-linux.sh` fixes + docs/skill parity (`README.md`, `README-FULL.md`, `llms.txt`, `llms-full.txt`, `skills/pleb/SKILL.md`).
6. **Wave Barrier Subtraction Pass & Post-Implementation Audit**: Net-negative cleanup commit, post-implementation Astra audit, live PDF/JSON/CSV/cache verification, version bump, and host binary/skill sync.

### Standing and Milestone-Specific Acceptance Gates

- `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, and `cargo clippy --all-targets -- -D warnings` pass (`0` warnings).
- Full test suite passes **both** with `--features cronet` and without `--features cronet`, including updated `tests/mcp_and_setup_tests.rs` (6-tool list, URL-less passive attach, batch ordering/partial failures/budgets, `pleb_extract` single-FD confinement & oversized-line recovery), `tests/corpus_evaluation.rs` (`ratchet == 1.000`, `signal_density >= 0.522`, retaining malformed PDF binary case + adding valid PDF/JSON/CSV cases), `tests/cef_protocol_tests.rs`, `tests/daemon_tests.rs` (protocol `v6`, old-daemon rejection, pre-allocation frame limit, conditional `304`), `tests/pdf_and_data_tests.rs` (valid multi-page PDF, `--section "Page 2"` with internal headings, short `"Paid"` PDF staying `Complete`, image-only PDF `ImageOnlyDocument`, encrypted PDF exit `5`, stalled worker killed & reaped + immediate follow-up success, HTML-disguised-as-PDF, extensionless 16–20 MiB PDF, authenticated redaction sentinel tests, JSON/NDJSON/CSV bounds & escaping), and `tests/page_cache_tests.rs` (origin request-count `== 1` across repeated `--section`/`--focus`/`--offset`, `304` revalidation, `Set-Cookie` on intermediate redirect rejection, `private`/`no-store`/`Vary: *` bypass, `--respect-robots` enforcement on hit, `--storage-state` zero-touch proof, concurrent refresh/`session clear` generation race, and true LRU eviction).
- `cargo publish --dry-run` succeeds cleanly standalone and `Cargo.lock` confirms zero new C/native build dependencies from `pdf_oxide` (`default-features = false`) or `csv`.
- `untyped_error_matches == 0`.
