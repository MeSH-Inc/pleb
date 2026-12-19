# Milestone 15 — Local Evidence Snapshots and Citation Handles

## 1. Purpose and Scope

Milestone 14 gave callers `acquired_sha256` and `--expect-sha256` to reject a follow-up read when an origin changes. It did not give callers a durable way to reopen what they previously read after the origin mutates, the ephemeral HTTP page cache (`64 MiB` / `256` entries) evicts, staged artifacts rotate (`256 MiB` LRU), or the host goes offline. Furthermore, `SectionMatch` tracks byte counts inside a transient union and omits its internal ranges from serialization, so neither a source digest nor a bare heading string uniquely identifies an exact quoted passage.

Milestone 15 introduces **Local Evidence Collections**: caller-owned, explicitly opted-in local stores under `<state_dir>/evidence/<collection>/` that:

1. **Deduplicate immutable acquired source bytes** once per collection by `acquired_sha256`.
2. **Persist canonical extraction projections, resolved projection options, and a gap-free UTF-8 passage unit index** alongside full provenance (`requested_url`, `final_url`, `representation_url`, `content_type`, `strategy`, `extractor_version`, `projection_recipe`, `projected_sha256`, `unit_index_sha256`).
3. **Mint independently replayable citation handles** (`cite:<collection>/<snapshot_id>#<locator>`) that reopen exact passages offline with granular cryptographic verification.
4. **Support offline lexical search and two-layer comparison** across saved snapshots — separating raw source-byte changes (`source_bytes_changed`) from projected document changes (`projected_text_changed`) and exact cited slice changes (`passage_changed`).
5. **Preserve strict local custody, authority, and budget invariants**: fresh unsigned anonymous public HTTP acquisitions (validated through `PublicFetchRequest`) and explicit CLI local imports only; explicit per-collection MCP exposure grants; external locking with manifest-atomic commits; survival across `pleb session clear`; zero telemetry; and fail-closed budget enforcement that never silently invalidates an existing citation.

### Explicit Non-Goals

- **No silent auto-pinning:** Ordinary `pleb fetch`, `pleb extract`, `pleb crawl`, and `pleb map` calls never write to `<state_dir>/evidence/`. Only explicit evidence operations write snapshots.
- **No authenticated, signed, or private-egress capture:** `--storage-state` / `--cookie-domain`, Web Bot Auth signing, `Authorization` / `Cookie` / `Set-Cookie` hops, `Cache-Control: no-store` / `private` responses, unsupported `Vary`, explicit `--proxy`, loopback/private hosts, and passive browser attach are excluded from network capture. Local documents from private workflows enter only via explicit CLI `pleb evidence import`.
- **No silent LRU eviction:** A full collection rejects new writes loudly (`budget_exceeded`, exit code `1`) rather than silently deleting previously cited evidence. Space is reclaimed only via explicit `pleb evidence delete`.
- **No query language or embedded planner:** Multi-hop discovery planning (`pleb query`) remains deferred until durable citations are proven end to end.
- **No daemon protocol or status schema changes:** All evidence operations execute in-process over local filesystem state and existing acquisition paths; daemon protocol `v6` requires zero new opcodes, and `pleb status --json` / `pleb_status` keep their closed schemas untouched (collection counts and budgets live exclusively in `pleb evidence list` so status never discloses collection names).

---

## 2. Unified Representation Handoff (Acquisition Prerequisite)

Before adding snapshot hooks, converge all eligible acquisition paths onto a two-stage internal handoff — **raw bytes + typed `ProjectionRecipe` BEFORE projection**, followed by the projected document — so ordinary HTTP, negotiated Markdown, Markdown mirrors, PDFs, and forge raw-source rewrites (`try_fetch_raw_source` in `src/fetch/acquire.rs`) share identical admission, digest verification, and deterministic offline re-extraction:

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectionRecipe {
    Html { base_url: Option<String> },
    RawForgeCode { filename: String, language: Option<String> },
    RawForgeMarkdown { raw_url: String, logical_url: String },
    MarkdownMirror { html_final_url: String, mirror_url: String },
    NegotiatedMarkdown { base_url: Option<String> },
    Pdf,
    StructuredData { content_type: Option<String>, base_url: Option<String> },
    PlainText { content_type: Option<String> },
}

pub(crate) struct AcquiredRepresentation {
    pub requested_url: String,
    pub final_url: String,
    pub representation_url: Option<String>, // Some(...) only when distinct from final_url
    pub status_code: u16,
    pub content_type: Option<String>,
    pub strategy: String,
    pub content_outcome: ContentOutcome,
    pub acquired_sha256: String,            // SHA-256 of raw_bytes before decoding
    pub raw_bytes: Vec<u8>,
    pub cache_evidence: HttpCacheEvidence,  // complete combined evidence across contributing hops
    pub recipe: ProjectionRecipe,
    pub navigational_links: Vec<(url::Url, Option<String>)>,
    pub pending_pdf_cache: Option<PendingPdfCacheCommit>,
}
```

- **Hash-before-decode invariant:** `acquired_sha256` is always the lowercase 64-hex SHA-256 of the exact acquired `raw_bytes` prior to BOM stripping or legacy charset decoding.
- **Same-version reproducibility invariant:** Running the canonical projector with `(raw_bytes, recipe, canonical_extract_options)` offline MUST reproduce the stored `<snapshot_id>.md` byte-for-byte for every `ProjectionRecipe` variant (including forge raw code filename/language fencing, forge raw Markdown base URLs, Markdown mirrors, and supervised PDF extraction).
- **Existing caller preservation:** Ordinary `fetch_document`, `fetch_document_with_links`, `expected_sha256`, and deferred `PendingPdfCacheCommit` behavior remain completely unchanged.

---

## 3. Admission and Custody Boundary

### 3.1 Fresh, Unsigned, Anonymous Network Captures (`origin_kind: "public_http"`)

`pleb evidence capture` MUST perform a fresh, unsigned, anonymous public acquisition — never trusting a warm `PageCache` hit (`CachedPageEntry` lacks original per-hop privacy and request-identity evidence):

1. **Public egress authority:** Constructs a validated `PublicFetchRequest` (`src/fetch/public.rs`) with `respect_robots: true` (honoring `robots.txt` on initial URL, redirects, raw-source, and mirror hops; documenting `RobotsCache`'s existing allow-when-robots-unreachable behavior). Rejects `ctx.is_authenticated()`, explicit `--proxy`, userinfo credentials, local/private hosts (unless `ctx.config.allow_local_mcp_batch_for_tests` is active in tests), forced CEF/CDP renderers, browser actions, `axtree`, and subresource staging/amplification.
2. **Independent fresh anonymous transport (decoupled from `cache_eligible`):**
   - Capture sets an explicit capture transport flag that **bypasses `PageCache` lookup, conditional validators, and `PageCache` insertion**, while independently setting `stateless_anonymous: true` and **suppressing Web Bot Auth signing prior to transmission** across every raw-source, retry, redirect, and mirror request.
   - The capture header path constructs a fresh request header set before transport and omits signers, cookies, and conditional validators.
3. **Strict per-hop privacy & cacheability checks (without ephemeral cache limits):**
   - Requires final `status_code == 200` and complete `HttpCacheEvidence` across all contributing hops (including both HTML and mirror hops on `markdown_mirror`).
   - Rejects any hop with outgoing credentials, cookie usage, `had_set_cookie_any_hop`, `Cache-Control: no-store`, `Cache-Control: private`, `Authorization`-dependent `Vary`, or `Vary` containing any header outside the live allowlist (`Accept`, `Accept-Encoding`). A header privacy veto terminates capture, including during raw-source and Markdown mirror acquisition.
   - Does **not** apply ephemeral `PageCache` TTL (`max-age=0` / missing freshness) or the `16 MiB` cache-entry ceiling to durable snapshots; durable limits are governed by transport body ceilings (`16 MiB` document / `20 MiB` PDF) and the collection budget.
4. **Complete document gate:** Rejects `ContentOutcome::IncompleteShell` and `ContentOutcome::ImageOnlyDocument` loudly (`incomplete_document`, exit code `1`). Partial/capped PDF extractions that still produce `ContentOutcome::Complete` persist their exact extraction warning on the `SnapshotRecord`.
5. **Optional digest precondition:** Accepts `--expect-sha256 <64-hex>` / `expected_sha256` and rejects mismatches with `FetchError::DigestMismatch` (exit code `1`) before writing to the collection.

### 3.2 Explicit Local Imports (`origin_kind: "local_import"`)

CLI-only `pleb evidence import <collection> <path|-> [--url <base>] [--content-type <mime>] [--max-collection-bytes <N>] [--allow-mcp-exposure]` pins caller-supplied local bytes:

- **Bounded single-FD reader:** Opens regular files with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (rejecting symlinks, FIFOs, sockets, devices, directories, and empty inputs) or reads `stdin` (`-`). Inspects a bounded prefix (`8 KiB`) for verified PDF detection (magic `%PDF-` + MIME/path agreement + HTML exclusion, matching `src/extract/mod.rs`), then reads up to `cap + 1` bytes from the **same open FD** (`DEFAULT_DOCUMENT_MAX_RESPONSE_BYTES = 16 MiB` for text/HTML/data; `DEFAULT_PDF_MAX_RESPONSE_BYTES = 20 MiB` for verified PDFs) so files growing after `fstat` fail loud with `response_too_large`.
- **Base URL & decoding:** Validates optional `--url` via `offline_base_url` (credential-free `http`/`https`, stored as `None` when omitted; zero network resolution). Computes `acquired_sha256` on original raw bytes before BOM/charset decoding (`src/extract/charset.rs`), documenting that non-UTF-8 text inputs decode via the shared charset decoder.
- **Supervised PDF & completeness gate:** Uses the supervised PDF worker (with timeout, kill, and reap) for PDF imports and `--reextract`. Applies an explicit non-PDF empty/shell rejection gate (HTML JS-shell classification + non-empty projected text requirement) so empty shells cannot be pinned as `Complete` on import.
- **MCP exclusion & custody boundary:** `import` is excluded from MCP `pleb_evidence`. Furthermore, CLI `import` is rejected into any collection with `mcp_access != "none"` unless `--allow-mcp-exposure` is passed explicitly, preventing private local files from becoming readable over MCP by accident.

---

## 4. On-Disk Layout, Locking, Commit Protocol, and Integrity

All evidence state lives under `<state_dir>/evidence/` (`0o700` directories, `0o600` regular files), completely separate from `clear_state_dir` session paths so `pleb session clear` wipes `page_cache` and search state without touching `<state_dir>/evidence/`:

```text
<state_dir>/evidence/
  .locks/
    _registry.lock                # global lock for collection registry and MCP exposure
    _mcp_exposed.json             # index of explicitly MCP-exposed collections
    <collection>.lock             # external per-collection flock (survives delete --all!)
  <collection>/
    manifest.json                 # authoritative versioned committed membership + budgets + mcp_access
    blobs/
      <64-hex-sha256>.blob        # immutable raw source bytes (stored once per collection)
    snapshots/
      <snapshot_id>.json          # immutable SnapshotRecord (provenance + unit index + digests)
      <snapshot_id>.md            # immutable canonical clean Markdown projection
```

### 4.1 External Locking and Atomic Commit Protocol

1. **Locks outside replaceable directories:** Every collection lock lives at `<state_dir>/evidence/.locks/<collection>.lock` (never inside `<collection>/`), eliminating Unix inode races between `delete --all` and concurrent `capture`/`read`.
   - Readers (`read`, `search`, `list`, `diff`) take `LOCK_SH` on the target collection lock(s); cross-collection `diff` acquires locks in strict lexicographical order `(min(a, b), max(a, b))` to prevent deadlock.
   - Mutators (`init`, `capture`, `import`, `delete`) take `LOCK_EX` on `<collection>.lock` (and `_registry.lock` when creating or removing a collection directory).
   - `<state_dir>/evidence/.locks/_mcp_exposed.json` maintains the explicit MCP exposure index under `_registry.lock`. MCP `list`, `read`, `search`, `diff`, `delete`, and `capture` authorize against the index before taking collection locks. Named requests for private (`mcp_access: "none"`) and absent collections return the same `evidence_access_denied`, preventing callers from inferring whether a private name exists. Global MCP `list` takes collection locks only for indexed names. MCP capture requires explicit CLI initialization with `pleb evidence init <collection> --mcp-access read-write`.
2. **Anchored FD operations:** Anchor every directory component (`evidence/`, `.locks/`, `<collection>/`, `blobs/`, `snapshots/`) from a verified `<state_dir>` directory FD using `openat` + `O_NOFOLLOW`, verifying owner UID, `0o700`/`0o600` mode, file type, `nlink == 1`, and size on opened FDs (never trusting path strings after validation).
3. **Single authoritative commit point (`manifest.json`):**
   - `manifest.json` (schema version `1`) stores: `schema_version`, `collection`, `mcp_access` (`"none"` | `"read_only"` | `"read_write"`), `max_total_bytes`, `max_snapshots`, `total_bytes`, `snapshots: BTreeMap<SnapshotId, ManifestSnapshotEntry>` (mapping each committed `snapshot_id` to its `acquired_sha256`, `record_sha256`, `projected_sha256`, `bytes_on_disk`, `captured_at_unix`, `final_url`).
   - **Capture/import commit order:**
     1. Write & `fsync` `blobs/<sha256>.blob` (if absent; if present, verify existing blob SHA-256 first) → `fsync` `blobs/` dir.
     2. Write & `fsync` `snapshots/<id>.md` and `snapshots/<id>.json` using `O_CREAT | O_EXCL` temp-then-link/rename collision-safe creation (never overwriting an existing ID) → `fsync` `snapshots/` dir.
     3. Atomically write, `fsync`, and rename `manifest.json` → `fsync` `<collection>/` dir.
   - **Single-snapshot delete commit order:**
     1. Atomically replace and sync `manifest.json` without `<snapshot_id>`, then sync the collection directory.
     2. Unlink `<snapshot_id>.json` and `<snapshot_id>.md` → `fsync` `snapshots/` dir.
     3. Unlink `blobs/<sha256>.blob` ONLY when zero remaining committed entries in `manifest.json` reference `<sha256>` → `fsync` `blobs/` dir.
   - **Whole-collection deletion:** Retire the collection directory and remove its exposure entry under the registry lock before reclaiming the retired directory.
   - **Crash recovery under `LOCK_EX`:** Before mutating, verify that every snapshot and blob *referenced* by `manifest.json` exists and is readable (failing closed with `integrity_mismatch` before any GC if a referenced file is missing or corrupt!). Then unlink any orphaned `.tmp-*` or unreferenced snapshot/blob files left by a prior crash and reconcile `total_bytes`.

### 4.2 Identifiers, Budgets, and Duplicate Behavior

- **Collection name (`CollectionName`):** `^[a-z0-9][a-z0-9_-]{0,63}$`.
- **Snapshot ID (`SnapshotId`):** `ev_<16-lowercase-hex>` derived from SHA-256 of `(acquired_sha256, projected_sha256, unit_index_sha256, final_url, representation_url, content_type, strategy, extractor_version, captured_at_unix, monotonic_sequence)`. Creation checks `manifest.snapshots` and filesystem existence so IDs never collide or reuse across delete/recreate.
- **Identical repeated captures:** Capturing the same unchanged URL twice creates two distinct `SnapshotRecord`s (each counting against `max_snapshots` and projection/record bytes) while deduplicating and sharing one verified `blobs/<sha256>.blob`.
- **Collection creation (`pleb evidence init`) & budgets:**
  - Defaults: `max_total_bytes = 256 MiB` (ceiling `1 GiB`), `max_snapshots = 2,048` (ceiling `16,384`), `max_units_per_snapshot = 4,096`, `mcp_access = "none"`.
  - Calling `init` on an existing collection with matching settings succeeds idempotently; calling `init` (or `capture`/`import` with `--max-collection-bytes`) with values conflicting against an existing collection's manifest fails loud with `invalid_input` (exit code `1`).
  - Before writing a snapshot, the lock holder computes exact on-disk delta (excluding already-present verified blob bytes). Exceeding `max_total_bytes` or `max_snapshots` fails loud with `budget_exceeded` (exit code `1`) and writes zero files.

### 4.3 Granular Integrity Reporting

The local `manifest.json` and `SnapshotRecord` form the trusted local metadata root inside `<state_dir>/evidence/`. Every `read` reports verification explicitly as structured booleans rather than one opaque string:

```json
"integrity": {
  "record_verified": true,
  "projection_verified": true,
  "unit_verified": true,
  "blob_verified": null
}
```

- Default `read` verifies `record_sha256` (against `manifest.json`), `projected_sha256` (against `<snapshot_id>.md`), and `unit_sha256` (against the addressed byte range), setting `blob_verified: null`.
- `read --verify-blob` (and every `diff --reextract` and `capture` blob deduplication reuse) additionally hashes `blobs/<sha256>.blob` against `acquired_sha256`, setting `blob_verified: true`.
- Any mismatch, missing file, symlink, or corrupt JSON fails loud with `integrity_mismatch` (exit code `1`).

---

## 5. Exact UTF-8 Projection Partition and Citation Handles

### 5.1 Canonical Extraction Options (Persisted)

Every snapshot runs one fixed, deterministic extraction configuration and persists it verbatim on `SnapshotRecord.extract_options`:

- The persisted fields are `scope: ExtractionScope::Clean`, `reveal: RevealPolicy::Auto` (`RevealPolicy::None` in snapshots saved before extractor epoch `3`, which re-extract under that recorded value), `format: DocumentFormat::Markdown`, `include_images: true`, `include_links: true`, `append_resources_manifest: false`, and `append_tools_manifest: false`. The projector uses the default extraction options for focus, section and resource filters, outline, offset, and output cap.
- `extractor_version = "pleb-extract-e<EXTRACTOR_EPOCH>"` (`EXTRACTOR_EPOCH = 3`; v0.10.0 stores recorded `"<CARGO_PKG_VERSION>+e<EXTRACTOR_EPOCH>"`).

### 5.2 Gap-Free, Non-Overlapping Byte Partition (`PassageUnit`)

Instead of deriving offsets from `split_sections`'s whitespace-normalized copies, the unit indexer partitions the **exact final post-sanitized UTF-8 bytes of `<snapshot_id>.md`** with zero gaps and zero overlaps (`unit[0].byte_start == 0`, `unit[i].byte_end == unit[i+1].byte_start`, `unit.last().byte_end == md.len()`):

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    Document,         // whole headingless document ("doc")
    Preamble,         // text before first heading ("sec:0" when preamble exists)
    MarkdownSection,  // ATX/Setext heading span in final .md ("sec:<0-based>")
    PdfContents,      // optional PDF Contents/outline prefix ("toc")
    PdfPage,          // physical PDF page boundary ("page:<1-based>")
    OpenApiUnit,      // Overview / Index / UnresolvedPaths / Operation / Schemas ("sec:<0-based>")
    OverflowTail,     // tail bytes when unit count hits 4,096 ("tail")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PassageUnit {
    pub locator: String,            // "doc" | "toc" | "sec:<0-based>" | "page:<1-based>" | "tail"
    pub kind: UnitKind,
    pub heading: String,
    pub heading_path: Vec<String>,  // ancestor headings, or OpenAPI method+path, or ["Page N"]
    pub alignment_key: String,      // stable cross-snapshot key (e.g. "page:3", "op:GET /pets", "h:retries/backoff#0")
    pub occurrence: u32,
    pub byte_start: usize,          // inclusive UTF-8 byte offset in final <snapshot_id>.md
    pub byte_end: usize,            // exclusive UTF-8 byte offset in final <snapshot_id>.md
    pub unit_sha256: String,        // SHA-256 of final_md[byte_start..byte_end]
}
```

- **Markdown:** Scans the final `.md` line-by-line (fence-aware, tracking ATX headings after normalization) so every preamble byte, separator, heading, and trailing newline belongs to exactly one `PassageUnit`.
- **OpenAPI:** Records exact byte spans of every rendered unit (`Overview`, `Index`, `UnresolvedPaths`, each `Operation`, `Schemas`) in `OpenApi::render` against the final trimmed/sanitized `.md`, using `op:<METHOD> <PATH>` / `schema:<NAME>` as `alignment_key`.
- **PDF:** Records physical 1-based page numbers (`#page:<N>`) at emission time in `src/extract/pdf.rs`, assigns optional table-of-contents prefix to `#toc`, leaves skipped empty-text pages unaddressable (reading `#page:<skipped>` fails loud with `not_found`), and stores any partial/capped PDF warning on `SnapshotRecord.warning`.
- **Overflow:** When a document exceeds `4,096` units, unit `4,096` captures the exact remaining bytes (`byte_start..md.len()`) under locator `tail`.

### 5.3 Citation Handle Grammar (`CitationHandle`)

```text
cite:<collection>/<snapshot_id>
cite:<collection>/<snapshot_id>#doc
cite:<collection>/<snapshot_id>#toc
cite:<collection>/<snapshot_id>#tail
cite:<collection>/<snapshot_id>#sec:<ascii-uint>
cite:<collection>/<snapshot_id>#page:<ascii-positive-uint>
cite:<collection>/<snapshot_id>#<locator>@<ascii-uint>..<ascii-uint>
```

- Strict ASCII decimal digits only (`checked_add` / `usize::from_str` with no `+`/`-`/leading garbage), 0-based `sec:<n>`, `>= 1` `page:<n>`.
- `#doc` (and bare `cite:<collection>/<snapshot_id>`) always resolves to the entire `<snapshot_id>.md` (`0..md.len()`).
- `@<start>..<end>` selects an exact half-open UTF-8 char-boundary byte range *relative to the addressed unit* (`start < end <= unit_bytes`). Invalid UTF-8 boundaries or out-of-range offsets fail loud with `invalid_citation` (exit code `1`).
- **Composition with `read --offset` and `--max-bytes`:** `read` first resolves the citation handle to its exact cited slice `S`, then applies `--offset` and `--max-bytes` *within `S`* (UTF-8-safe continuation via `next_offset`, keeping any truncation notice or Markdown fence closure strictly *outside* the reported `cited_bytes` / `slice_sha256`!).
- **Shell examples:** Always single-quote handles containing `#` in shell docs (e.g. `pleb evidence read 'cite:audit/ev_0123456789abcdef#sec:2@0..320'`).

---

## 6. Operations, CLI Contract, and Semantics

All CLI operations live under `pleb evidence <subcommand>` and emit plain Markdown on `stdout` by default or schema-validated JSON with `--json`:

| Subcommand | Purpose | Network | Mutates |
| :--- | :--- | :---: | :---: |
| `pleb evidence init <collection> [--max-bytes <N>] [--max-snapshots <M>] [--mcp-access none\|read-only\|read-write]` | Create collection with explicit budgets and MCP access grant | No | Yes |
| `pleb evidence capture <collection> <url> [--expect-sha256 <hex>] [--max-collection-bytes <N>]` | Fresh unsigned anonymous public capture via `PublicFetchRequest` | Yes (public HTTP) | Yes |
| `pleb evidence import <collection> <path\|-> [--url <base>] [--content-type <mime>] [--max-collection-bytes <N>] [--allow-mcp-exposure]` | Offline bounded single-FD import of caller-supplied local file/stdin | No | Yes |
| `pleb evidence read <citation> [--max-bytes <N>] [--offset <N>] [--verify-blob]` | Offline replay of cited passage/slice with provenance and granular integrity | No | No |
| `pleb evidence search <collection> "<query>" [--limit <N>] [--max-bytes <N>]` | Offline lexical BM25 search across indexed units returning `cite:...` handles | No | No |
| `pleb evidence diff <left_ref> <right_ref> [--reextract] [--max-bytes <N>]` | Pairwise diff of two qualified handles (`cite:...`) or snapshots (`<collection>/<id>`) | No | No |
| `pleb evidence diff --collection <C> --url <U> [--reextract] [--max-bytes <N>]` | Compare latest two snapshots for canonicalized URL `<U>` in collection `<C>` | No | No |
| `pleb evidence list [collection]` | List collections (with budgets & `mcp_access`) or snapshots in `<collection>` | No | No |
| `pleb evidence delete <collection> <snapshot_id\|--all>` | Delete one snapshot (with unreferenced blob GC) or remove entire collection | No | Yes |

### 6.1 Offline Search Semantics (`pleb evidence search`)

- Tokenizes query with `src/extract/focus.rs::tokenize_terms`; blank or zero-token queries fail loud with `invalid_input` (exit code `1`).
- **Strict lexical overlap requirement:** A unit is eligible to rank ONLY when it contains at least one normalized query token (removing `focus.rs`'s unconditional lead boost on zero-hit units!). Returns explicit `match_outcome: "matched"` with non-empty `matches`, or `match_outcome: "no_match"` with `matches: []`.
- **Bounded memory & deterministic ties:** Streams snapshots in sorted `SnapshotId` order, computes corpus DF/IDF in a lightweight pass (or bounded per-unit token pass without retaining all projection strings in RAM simultaneously), and breaks ties deterministically by `(score desc, snapshot_id asc, unit_index asc)`.
- Default `--limit 8` (short form `-n`, max `50`); each hit returns `citation`, `snapshot_id`, `url`, `representation_url`, `acquired_sha256`, `heading_path`, `score`, `snippet`, and `unit_bytes`.

### 6.2 Two-Layer Comparison Semantics (`pleb evidence diff`)

1. **Literal handle diff (`diff 'cite:c/ev_0123456789abcdef#sec:2@0..120' 'cite:c/ev_fedcba9876543210#sec:3@0..120'`):**
   - Resolves both exact slices verbatim and compares `left_slice_sha256` vs `right_slice_sha256`.
   - Reports `comparison_mode: "stored"` (or `"reextracted"` with `--reextract`), `left_citation`, `right_citation`, `source_bytes_changed`, `projected_text_changed`, `passage_changed`, `extractor_version_changed`, and bounded line diff.
2. **Whole-snapshot alignment (`diff c/ev_0123456789abcdef c/ev_fedcba9876543210` or `diff --collection c --url <U>`):**
   - Aligns units across snapshots by `alignment_key` (physical PDF page, OpenAPI method+path, or `(normalized_heading_path, occurrence)`), listing `changed_units`, `added_units`, `removed_units`, `ambiguous_units` (when duplicate headings cannot be uniquely paired), and `unchanged_unit_count`.
   - `--collection C --url U` normalizes `U` via `parse_http_url`, orders matching snapshots by `(captured_at_unix, snapshot_id)`, compares the latest two, and fails with `not_found` (exit code `1`) if fewer than two captures exist.
3. **`--reextract` mode:** Re-runs the current extractor (including supervised PDF worker when `recipe == Pdf`) over both verified raw blobs in memory without mutating stored files, explicitly marking `comparison_mode: "reextracted"` so callers separate upstream edits from local extractor upgrades.

---

## 7. Offline Machine Contracts and MCP Integration

### 7.1 `pleb schema evidence`

Adds `SchemaOperation::Evidence` to `src/schema.rs`, exporting self-contained Draft 2020-12 schemas for:
- `mcp_input` (`pleb_evidence`, `additionalProperties: false`, per-action validation),
- `outputs` (`init`, `capture`, `import`, `read`, `search`, `diff`, `list`, `delete`, plus `mcp_structured`),
- `errors` (using the existing closed canonical CLI error envelope `{ error, kind, exit_code, block_reason? }` with zero non-schema extra fields; typed `kind` values: `"budget_exceeded"`, `"integrity_mismatch"`, `"invalid_citation"`, `"not_found"`, `"incomplete_document"`, `"evidence_access_denied"`, `"evidence_error"`, plus preserved upstream `FetchError` kinds/exit codes such as `"robots_disallowed"`, `"challenge"`, `"http_error"`, `"digest_mismatch"`, `"unsupported_content_type"`).

### 7.2 MCP Collection Authority and 7-Tool Catalog Budget (`< 9,216` Bytes)

1. **Collection-level MCP access control (`mcp_access`).**
   - `"none"` is the CLI default and keeps collections private. `"read_only"` permits MCP `list`, `read`, `search`, and `diff`. `"read_write"` additionally permits `capture` and single-snapshot `delete`.
   - MCP `list`, `read`, `search`, `diff`, `delete`, and `capture` authorize against `.locks/_mcp_exposed.json` under `_registry.lock`. Named operations return uniform `evidence_access_denied` for both private and absent collections. Global MCP `list` never locks private collections. Cross-collection `diff` checks both operands.
   - MCP `pleb_evidence` with `action: "capture"` requires an existing `"read_write"` collection created explicitly with `pleb evidence init <collection> --mcp-access read-write`. MCP has no collection-creation operation. Initialization, local `import`, and `delete --all` are CLI-only.
2. **7-tool `tools/list` budget.** The measured catalog is 8,812 bytes against a strict ceiling of 9,216 bytes. The `pleb_evidence` descriptor is 642 bytes against a maximum of 950 bytes, with concrete JSON Schema types on all 15 properties and zero `#/properties/` references.
3. **Wire fitting & errors:**
   - Every `pleb_evidence` response fits strictly inside `262,144` bytes (including JSON escaping, actual request ID, and newline); `capture` and `read` structured metadata caps at `65,536` bytes.
   - Exact cited text appears once in `content[0].text` (single-copy design consistent with Milestone 14); `read` supports UTF-8-safe continuation (`next_offset`); `search`/`list`/`diff` report `omitted_*` counts when wire-trimmed, including `omitted_line_diff_bytes` for literal diffs; `capture`/`delete` preflight a bounded receipt before mutating disk; legacy non-`2025-06-18` sessions receive deterministic text-only output.
   - Invalid MCP arguments/action combinations return JSON-RPC `-32602`; valid operations that fail return `isError: true` with the closed canonical error envelope.

---

## 8. Implementation Waves (Dependency Order)

Follow `AGENTS.md` Tier 3 Wave protocol on linear `main`.

> [!IMPORTANT]
> **Sequencing with Milestone 16 ([16-typed-option-contract.md](16-typed-option-contract.md)):** Wave 0 (structural slimming and test consolidation) lands first. **Waves 1–4 are explicitly held until Milestone 16 Waves 1–2 land**, so `SnapshotRecord` persists the final Milestone 16 `ExtractOptions` field names (`scope`, `reveal`) and `pleb_evidence` is declared using Milestone 16's typed `src/arguments/` machinery rather than hand-written schema builders.

### Wave 0 — Structural Slimming and Test Consolidation (`0.8.0` Prerequisite)
- Add `tests/common/mod.rs` (create-at-`0o700` temp-dir allocator + shared JSON-line RPC framing) and consolidate compatible CLI/MCP/schema integration targets (`cli_tests`, `extract_cli_tests`, `mcp_and_setup_tests`, `schema_tests`) into one target (`20 → 17` targets, removing 3 static `libcronet.a` links while preserving `--test cli_tests`, `corpus_evaluation`, `unblock_canary_tests`, and `cef_protocol_tests`).
- Unify page-cache commit/evict onto one zero-clone owner borrowing `&[u8]`, unify `FetchOutput` assembly, and retire unused `FetchedNavigationDocument.discovered_links` and uncalled `extract::focus::extract_section`.
- Generate `reveal_script.h` from canonical `cef/reveal_script.js` in `scripts/install-cef-mac.sh` and `scripts/install-cef-linux.sh` (removing `730` tracked duplicate lines), preserving byte-parity testing in `tests/cef_protocol_tests.rs`.
- ~~Move search/traversal limits onto their domain modules and batch-option lists onto `src/schema.rs` to eliminate circular `schema.rs` ↔ `mcp.rs` imports.~~ Covered by Milestone 16: each limit is a `Bounded` alias in `src/arguments/`, and the batch-option lists are derived from the argument groups' generated schemas.

### Wave 1 — Unified Representation Handoff & Core Evidence Store
- Introduce `ProjectionRecipe` + `AcquiredRepresentation` across `src/fetch/acquire.rs` and `src/fetch/mod.rs` (including fresh unsigned anonymous capture transport decoupled from `cache_eligible`).
- Implement `src/evidence/mod.rs`, `src/evidence/store.rs`, `src/evidence/citation.rs`, and `src/evidence/index.rs`:
  - `CollectionName`, `SnapshotId`, `CitationHandle`, `PassageUnit`, `SnapshotRecord`, `CollectionManifest`, `McpAccess`, `EvidenceError`.
  - External `.locks/<collection>.lock`, `openat`/`O_NOFOLLOW` anchored FDs, `fsync`-ordered manifest commit protocol, crash recovery, fail-closed budget accounting, granular integrity reporting, and reference-counted blob GC.
  - Exact final-UTF-8 unit indexer for Markdown, OpenAPI, and PDFs (physical pages + `#toc` + `#tail`).
- Unit tests covering symlink/FD tampering, crash recovery with orphaned `.tmp-*` vs corrupt referenced files, external lock survival across `delete --all`, collision-safe IDs, shifted headings, sliced quotes, skipped PDF pages, and shared-blob GC.

### Wave 2 — Evidence Operations & CLI Subcommand
- Implement `init`, `capture`, `import` (single-FD `cap+1` bounded reader + completeness gate + MCP exposure guard), `read`, `search` (lexical-overlap BM25 + bounded memory + deterministic ties), `diff` (literal handle diff, cross-snapshot alignment, `--collection --url`, `--reextract`), `list`, and `delete`.
- Wire `pleb evidence <subcommand>` into `src/main.rs` with plain Markdown and `--json` outputs.
- Integration tests in `tests/evidence_tests.rs` pinning the golden end-to-end flow, `pleb session clear` survival, warm-cache-then-newly-private origin + configured Web Bot Auth signer rejection, and every negative custody/budget/privacy gate.

### Wave 3 — Machine Contracts, `pleb_evidence` MCP Tool, and Parity
- Add `SchemaOperation::Evidence` to `src/schema.rs`, register `pleb_evidence` in `src/mcp.rs` with `mcp_access` enforcement and negotiated `2025-06-18` `structuredContent` wire fitting, raise the 7-tool `tools/list` ceiling to `< 9,216` bytes, and update `tests/cli_tests/schema.rs`, `tests/cli_tests/mcp_and_setup.rs`, `tests/cli_tests/cli.rs`, and `scripts/test-release.sh` in lockstep.

### Wave 4 — Documentation, Skill Sync, and Subtraction Pass
- Update `README.md`, `README-FULL.md`, `llms.txt`, `llms-full.txt`, and `skills/pleb/SKILL.md`.
- Run one whole-repo Subtraction Pass removing any duplicated FD/hashing/locking/BM25 helpers across `src/evidence/`, `src/policy/page_cache.rs`, and `src/extract/focus.rs`.
- Verify full Cronet + default test matrices, Clippy (`-D warnings`), `ratchet == 1.000`, `untyped_error_matches == 0`, and packaged release smokes.

---

## 9. Acceptance Criteria

Milestone 15 is complete when all of the following hold:

1. **Offline replay after origin mutation & `pleb session clear`:** A passage captured from a public HTTP server reopens identically via `pleb evidence read <citation> --verify-blob --json` after the origin mutates, `pleb session clear` wipes `page_cache`, and the origin server is shut down, reporting `integrity: { record_verified: true, projection_verified: true, unit_verified: true, blob_verified: true }` and exact provenance.
2. **Fresh anonymous capture isolation:** A URL with a warm public `PageCache` entry that subsequently switches to `Cache-Control: private` or `Set-Cookie` is rejected by `pleb evidence capture`; an active Web Bot Auth signer is suppressed before transmission on every capture hop.
3. **Exact slice vs. cross-snapshot diff:** Diffing explicit `@start..end` handles compares exact resolved slices (`passage_changed: false` when only another sentence in the same unit changed); whole-snapshot diff aligns shifted headings by `alignment_key` and separates `source_bytes_changed`, `projected_text_changed`, and `passage_changed`, with `--reextract` reproducing same-version stored projections byte-for-byte across HTML, Markdown mirror, forge raw-source, OpenAPI, and PDF strategies.
4. **Honest offline search:** `pleb evidence search` requires real query-token overlap, returning `match_outcome: "matched"` with deterministic ranked `cite:...` handles for present terms and `match_outcome: "no_match"` with empty `matches` for absent terms.
5. **Fail-closed custody, MCP authority, crash safety, and budgets:** Private/authenticated/incomplete captures fail loud with zero files written; CLI `import` cannot land in an MCP-visible collection without `--allow-mcp-exposure`; `mcp_access: "none"` collections stay invisible to MCP; external locking survives `delete --all`; crash recovery reclaims orphaned temp files while failing closed on corrupt referenced files; full collections reject writes with `budget_exceeded` without invalidating existing citations.
6. **Cross-surface contract parity:** `pleb schema evidence` validates real CLI and negotiated `2025-06-18` MCP `pleb_evidence` payloads; 7-tool `tools/list` stays `< 9,216` bytes with zero `#/properties/` pointers; all standing gates (`ratchet == 1.000`, `untyped_error_matches == 0`, Cronet + default Clippy and test suites) pass.
