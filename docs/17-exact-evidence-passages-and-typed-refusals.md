# Milestone 17: Exact Evidence Passages and Typed Privacy Refusals

## 1. Objective and Scope

Milestone 17 delivers the `v0.9.0` evidence-retrieval and capture-diagnostics upgrade on top of Milestone 15 (Local Evidence Snapshots and Citations) and Milestone 16 (Typed Option Contract):

1. **Wave 1 — Typed, redacted public-capture refusals and explicit capture mode:** Preserve the exact fail-closed anonymous-public admission boundary in `src/policy/page_cache.rs` while replacing its opaque Boolean refusal with a typed category enum (`PublicCaptureRefusal`) covering every existing veto (including authenticated/signed requests), carried chronologically across contributing hops and across the daemon v6 wire without leaking cookie values, raw headers, or sensitive redirect URLs. Replace implicit `capture_client.is_some()` mode flags across `src/fetch/acquire.rs` and `src/fetch/representation.rs` with an explicit capture-mode struct while preserving distinct GET/HTTP1.1/robots client roles.
2. **Wave 2 — Exact passage retrieval (`snippet_citation`) and memory-bounded single-pass search:** Upgrade `pleb evidence search` (CLI and MCP) so every non-empty displayed excerpt is paired with a schema-typed, byte-exact slice handle `snippet_citation` (`cite:<collection>/<snapshot_id>#<locator>@<start>..<end>`) alongside whole-unit `citation`, chosen by a provably optimal fully-contained-occurrence dense-window algorithm with a single verified disk-read pass for typical collections and strictly bounded working memory for large collections.

### Non-Goals and Preserved Boundaries

- **Zero policy weakening:** Keep every existing anonymous-public capture veto intact (`transport_used_cookies`, `authenticated_request`, `incomplete_headers`, `set_cookie`, `unsupported_vary`, `no_store`, `private`, and `invalid_cache_control`). Deliberate local exceptions continue to flow through `pleb fetch` + `pleb evidence import` (`local_import` provenance).
- **Zero wire-catalog growth:** Add zero new MCP tools and zero new MCP input parameters. The complete seven-tool `tools/list` JSON-RPC response line (including trailing newline and a 1,024-byte JSON string request ID) stays strictly under `9,216` bytes (`8,730` bytes baseline at `v0.8.1`), and `pleb_evidence` stays `<= 950` bytes (`940` bytes baseline) with all 15 properties typed.
- **Zero storage or daemon wire breakage:** `manifest.json`, `snapshots/<id>.json`, and `PageCacheRecordHeader` remain on schema version `1` with zero disk migration. Daemon protocol stays at v6 by retaining `disqualified_any_hop: bool` on `HttpCacheEvidence` alongside an optional `first_refusal: Option<PublicCaptureRefusal>`.
- **Standing gates:** `untyped_error_matches == 0` in `src/transport/` and `src/daemon/`, `ratchet == 1.000` (`83/83`), `baseline_signal_density >= 0.522`, and `tests/cli_tests/documentation.rs` remain green.

---

## 2. Wave 1 — Typed Redacted Privacy Refusals and Explicit Capture Mode

### 2.1 `PublicCaptureRefusal` (`src/policy/page_cache.rs`)

Define an eight-variant typed refusal covering every existing admission veto:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicCaptureRefusal {
    TransportUsedCookies,
    AuthenticatedRequest,
    IncompleteHeaders,
    SetCookie,
    UnsupportedVary,
    NoStore,
    Private,
    InvalidCacheControl,
}
```

- **Per-hop precedence** (`classify_single_hop_refusal(evidence: &HttpCacheEvidence) -> Option<PublicCaptureRefusal>`):
  1. `evidence.transport_used_cookies` -> `Some(TransportUsedCookies)`
  2. `!evidence.cache_evidence_complete` -> `Some(IncompleteHeaders)`
  3. `evidence.had_set_cookie_any_hop` -> `Some(SetCookie)`
  4. `!is_vary_supported(&evidence.vary)` -> `Some(UnsupportedVary)`
  5. `evaluate_cache_control(&evidence.cache_control).refusal` -> `NoStore`, `Private`, or `InvalidCacheControl`
- **Chronological precedence across hops** (`classify_hop_evidence_refusal(evidence: &HttpCacheEvidence) -> Option<PublicCaptureRefusal>`):
  1. `evidence.first_refusal` (already recorded from an earlier hop or request-level disqualification such as signed Web Bot Auth or URL userinfo credentials) wins first.
  2. Otherwise `classify_single_hop_refusal(evidence)`.
  3. Otherwise if `evidence.disqualified_any_hop` is `true` (legacy daemon v6 frame without `first_refusal`), return `Some(IncompleteHeaders)` so fail-closed eligibility is never lost across mixed v6 frames.
- `is_hop_evidence_disqualifying(evidence)` delegates to `classify_hop_evidence_refusal(evidence).is_some()`, keeping the admission truth table identical for both `PageCache` and evidence capture.

### 2.2 Quote-Aware `Cache-Control` Refusal Precedence

Update `evaluate_cache_control` in `src/policy/page_cache.rs` so directive scanning completes across all `Cache-Control` header fields rather than returning early on the first refusal:
- Track `saw_no_store: bool`, `saw_private: bool`, and `saw_invalid: bool` across all fields.
- Quoted directive values (including escaped quotes and commas such as `ext="private,no-store"`) are skipped accurately without falsely matching `private` or `no-store`.
- An unterminated quoted string marks `saw_invalid = true` and treats the remainder of that header field as opaque without aborting subsequent header fields.
- Malformed or conflicting `max-age` values mark `saw_invalid = true` (sticky) while continuing to scan remaining directives and header fields.
- Final precedence after scanning all fields: `NoStore` > `Private` > `InvalidCacheControl` > `None` (`cacheable = refusal.is_none()`).
- Preserve exact existing behavior for empty list elements, numeric overflow clamping, and `no-cache` (`cacheable = true`, `must_revalidate_immediately = true` — passes evidence capture while `PageCache` still requires a validator for zero TTL).

### 2.3 Multi-Hop Accumulation, Wire Compatibility, and Request-Level Vetoes

- On `HttpCacheEvidence` (`src/transport/mod.rs`):
  - Keep `#[serde(default)] pub disqualified_any_hop: bool` on the daemon v6 wire.
  - Add `#[serde(default, skip_serializing_if = "Option::is_none")] pub first_refusal: Option<PublicCaptureRefusal>`.
  - Add helper `pub fn record_refusal(&mut self, refusal: PublicCaptureRefusal)` that sets `self.first_refusal.get_or_insert(refusal)` and `self.disqualified_any_hop = true`.
- Update all request-level disqualification sites (signed Web Bot Auth in `src/transport/web_bot_auth.rs`, URL credentials in `src/transport/mod.rs`, and acquisition-level vetoes in `src/fetch/acquire.rs`) to call `record_refusal(PublicCaptureRefusal::AuthenticatedRequest)` (or the exact applicable refusal), never leaving `disqualified_any_hop = true` without a typed refusal.
- Update `combine_evidence(current, previous)` in `src/fetch/representation.rs` (and raw-source retry / meta-refresh / Markdown-mirror hops in `src/fetch/acquire.rs`) to compute `first_refusal = classify_hop_evidence_refusal(previous).or_else(|| classify_hop_evidence_refusal(current))` and set `disqualified_any_hop = first_refusal.is_some()` while preserving final-response freshness headers (`etag`, `last_modified`, `cache_control`, `expires`, `date`, `age_secs`, `vary`).

### 2.4 Typed Transport Error, Cronet Slot, and Redacted Diagnostics

- Add `PublicCaptureDisallowedError { pub(crate) refusal: PublicCaptureRefusal }` in `src/transport/mod.rs`, mapped by `transport_error_kind` to `Some(TransportErrorKind::PublicCaptureDisallowed)` (zero string sniffing; `untyped_error_matches == 0`).
- Display formatting emits only the bounded redacted category (never echoing cookie names/values, raw header values, or redirect `Location` URLs):
  - `transport_used_cookies`: `"public capture refused (transport_used_cookies): transport used cookies"`
  - `authenticated_request`: `"public capture refused (authenticated_request): request carried credentials or signature"`
  - `incomplete_headers`: `"public capture refused (incomplete_headers): response lacked complete anonymous public cache headers"`
  - `set_cookie`: `"public capture refused (set_cookie): response set a cookie"`
  - `unsupported_vary`: `"public capture refused (unsupported_vary): response varies on unsupported request headers"`
  - `no_store`: `"public capture refused (no_store): response forbids storage (no-store)"`
  - `private`: `"public capture refused (private): response is marked private"`
  - `invalid_cache_control`: `"public capture refused (invalid_cache_control): response had malformed or conflicting Cache-Control directives"`
- **Reqwest & Cronet propagation:**
  - In `src/transport/mod.rs` (`execute_reqwest_get`), check `classify_definitive_challenge_headers` first, then `classify_hop_evidence_refusal(&cache_evidence)`; for non-`403`/`503` responses return `PublicCaptureDisallowedError { refusal }` immediately before reading the body, and for `403`/`503` preserve the refusal if body streaming fails so body-confirmed challenges can still win when the body completes.
  - In `src/transport/cronet.rs`, replace the Boolean `public_capture_veto` flag with a per-attempt write-once `Mutex<Option<PublicCaptureRefusal>>` shared between callbacks and the awaiting task, recorded before `cancel_state_request` in both `on_redirect_received` and `on_response_started`, returning `PublicCaptureDisallowedError { refusal }` ahead of retry handling while keeping `ChallengeTransportError` first and preserving `403`/`503` body-confirmed challenge classification.
  - In `src/fetch/acquire.rs`: `execute_acquisition_get` and `map_transport_error` preserve and downcast `PublicCaptureDisallowedError` directly into `FetchError::InvalidInput(error.to_string())` (never replacing it with a generic constant). Public error kind stays `invalid_input` (exit code `1`).
  - Update the hardcoded literal assertion at `tests/evidence_tests.rs:968` to assert the exact `set_cookie` message in the same step while retaining its single-request and zero-store-write assertions.

### 2.5 Explicit Capture Mode (`src/fetch/acquire.rs`, `src/fetch/representation.rs`)

Replace implicit `capture_client: Option<&TransportClient>` mode detection with an explicit internal `AcquisitionMode<'a>`:

```rust
#[derive(Clone, Copy)]
pub(super) enum AcquisitionMode<'a> {
    Standard,
    PublicEvidenceCapture {
        robots_client: &'a crate::transport::TransportClient,
    },
}
```

- Preserves distinct client roles: `PublicEvidenceCapture { robots_client }` supplies the cookieless robots client, fresh unsigned request headers, `require_public_capture_headers: true`, and `no_cache`, while the actual GET path continues to select its explicit transport (DNS-pinned reqwest for public egress, cookieless reqwest for permitted localhost tests, or HTTP/1.1 fallback where applicable) and keeps strict evidence capture off the daemon route.
- Centralizes hop admission checking via a single helper `require_public_capture_evidence(evidence: &HttpCacheEvidence) -> Result<(), FetchError>` returning `FetchError::InvalidInput(PublicCaptureDisallowedError { refusal }.to_string())` on refusal.

---

## 3. Wave 2 — Exact Passage Retrieval and Memory-Bounded Search

### 3.1 Single-Pass Collection Search with Bounded Working Memory (`src/evidence/search.rs`)

Current `search_evidence_collection_with_access` reads and SHA-256-verifies every snapshot projection twice whenever at least one unit matches.

Refactor to bound both disk I/O and peak heap memory simultaneously:
- Define `const INLINE_SNIPPET_CANDIDATE_CAP: usize = 128;` (maximum inline snippet memory `<= 128 * 320 B ~= 40 KiB`).
- **Pass 1 (single verified scan over `manifest.snapshots` in `BTreeMap` order):**
  - Read and SHA-256-verify each snapshot **once** (`locked.read_snapshot_and_projection(&snapshot_id, false)?`).
  - For each unit (`unit_index`, `unit`):
    - Scan `passage = &read.projection[unit.byte_start..unit.byte_end]` once via `for_each_term`.
    - Update `searched_units`, `total_length`, and `document_frequencies`.
    - Preserve exact BM25 parity: count all emitted tokens toward `unit_length`, each matched term once per unit toward `document_frequencies`, every occurrence toward per-unit `frequencies` in first-seen term order, and evaluate `heading_match` only when a heading or ancestor heading term also matched `passage`.
    - If the unit matched at least one query term:
      - Store snapshot metadata once in `Vec<MatchedSnapshotMeta>` (snapshot ID, URLs, `acquired_sha256`, `entry`).
      - Push a compact `MatchedUnitScore` (`snapshot_idx: usize`, `unit_index: usize`, `unit_length: usize`, `heading_match: bool`, `term_frequencies: Vec<(usize, usize)>` in first-seen order).
      - While `candidates.len() <= INLINE_SNIPPET_CANDIDATE_CAP`, also compute `(snippet, snippet_range)` inline from `passage` right now and store `InlineExcerpt` (`locator`, `heading`, `heading_path`, `unit_bytes`, `snippet`, `snippet_range`). If `candidates.len()` exceeds `INLINE_SNIPPET_CANDIDATE_CAP`, immediately drop the inline excerpt vector (`inline_excerpts = None`) so heap memory never grows with snippet/heading strings across large collections!
  - Drop `read.projection` before moving to the next snapshot.
- **Ranking and Excerpt Materialization:**
  - If no query term matched (`candidates.is_empty()`), return `NoMatch` immediately (1 pass, 0 extra reads).
  - Compute `average_length` and `inverse_frequencies` (`bm25_idf`), score each `MatchedUnitScore` using the exact existing BM25 + `1.6x` heading-boost formula rounded to 6 decimals, and retain the top `limit` (`<= 50`) winners in deterministic `(score desc, snapshot_id asc, unit_index asc)` order.
  - If `inline_excerpts` remained active (`total_matches <= 128`), assemble `EvidenceSearchHit` directly with **zero second disk reads** (strictly 1 verified read per snapshot).
  - If `inline_excerpts` was dropped (`total_matches > 128`), re-read **only the distinct winning snapshots** (`<= limit <= 50` out of up to `5,000`) to extract exact `(snippet, snippet_citation)` and metadata for only those winning units.

### 3.2 Provably Optimal Fully-Contained-Occurrence Window Selection

`select_snippet_window(passage: &str, occurrences: &[(usize, usize, usize)], maximum: usize) -> (String, Option<(usize, usize)>)`:

1. `occurrences` holds `(start_byte, end_byte, term_index)` emitted by `for_each_term(passage, |offset, term| ...)` where `end_byte = offset + term.len()` (exact ASCII byte end). Deduplicate identical `(start, end, term_index)` triples and sort by `(start, end, term_index)`.
2. If `maximum == 0` or `occurrences.is_empty()`, return `(String::new(), None)`.
3. Partition into **fitting occurrences** (`occ.1 - occ.0 <= maximum`):
   - **If at least one occurrence fits in `maximum`:**
     - Define coverage of a byte interval `[s, e]` (`e - s <= maximum`) strictly as the number of distinct `term_index` values having at least one fitting occurrence **fully contained** in `[s, e]` (`occ.start >= s && occ.end <= e`).
     - For each unique candidate start `s` among fitting occurrences:
       - Gather all fitting occurrences with `occ.start >= s && occ.end <= s + maximum`, ordered by `occ.end` ascending.
       - Scan in ascending `occ.end` order, tracking distinct `term_index` count; record the earliest `e = occ.end` that achieves the maximum distinct count for start `s`.
       - Select the globally best `(s, e)` maximizing:
         1. Highest distinct term count covered;
         2. Tie-breaker 1: smallest tight span length `e - s`;
         3. Tie-breaker 2: earliest start `s`.
     - Expand winning `[span_start, span_end]` to at most `maximum` bytes:
       - `slack = maximum - (span_end - span_start)`, `lead = (slack / 4).min(span_start)`.
       - `raw_start = ceil_char_boundary(passage, span_start - lead)`.
       - `raw_end = floor_char_boundary(passage, raw_start.saturating_add(maximum)).min(passage.len())`.
       - If `raw_end < span_end` (multibyte boundary shrinkage), clamp to `raw_start = span_start`, `raw_end = floor_char_boundary(passage, raw_start.saturating_add(maximum)).min(passage.len())`.
   - **Fallback when NO occurrence fits in `maximum`** (every matched token is longer than `maximum > 0`):
     - Anchor deterministically at the earliest occurrence's `start = occurrences[0].0`:
     - `raw_start = start` (exact ASCII boundary), `raw_end = floor_char_boundary(passage, start.saturating_add(maximum)).min(passage.len())`.
4. Trim whitespace and adjust exact byte offsets:
   - `raw = &passage[raw_start..raw_end]`
   - `leading_ws = raw.len() - raw.trim_start().len()`
   - `trimmed = raw.trim()`
   - If `trimmed.is_empty()`, return `(String::new(), None)`.
   - Otherwise `slice_start = raw_start + leading_ws`, `slice_end = slice_start + trimmed.len()`, returning `(trimmed.to_owned(), Some((slice_start, slice_end)))`.

**Core byte-identity invariant:** Whenever `Some((slice_start, slice_end))` is returned, `slice_start < slice_end <= passage.len()`, both offsets are UTF-8 char boundaries, `&passage[slice_start..slice_end] == snippet`, and `snippet.len() <= maximum`. For all five locator forms (`doc`, `toc`, `tail`, `sec:N`, `page:N`), `slice_start..slice_end` is relative to `passage` (`unit.byte_start..unit.byte_end`), which `CitationHandle::resolve_range` resolves identically (for `doc`, generated unit starts at byte `0`).

### 3.3 Strongly-Typed `SnippetCitation`, Output Schema, CLI, and MCP Wire Coupling

- Add a dedicated `SnippetCitation` newtype in `src/evidence/citation.rs` wrapping `CitationHandle` with a guaranteed `slice: Some(ByteSlice)`:
  - Serializes as a JSON string (`cite:<collection>/<snapshot_id>#<locator>@<start>..<end>`).
  - Implements `Display` and `JsonSchema` with an explicit slice-required regex pattern:
    `^cite:[a-z0-9][a-z0-9_-]{0,63}/ev_[0-9a-f]{16}#(?:doc|toc|tail|sec:[0-9]+|page:0*[1-9][0-9]*)@[0-9]+\.\.[0-9]+$`
  - Register this pattern in `tests/common/mod.rs` schema pattern matcher so `schema_accepts` strictly rejects missing, malformed, and unsliced (`#sec:1`) values for `snippet_citation`.
- Add `pub snippet_citation: Option<SnippetCitation>` to `EvidenceSearchHit` in `src/evidence/search.rs` (always serialized as `string` or explicit `null`, required property in `evidence_output_schema::<EvidenceSearchOutput>()`).
  - Invariant: `hit.snippet.is_empty() == hit.snippet_citation.is_none()`.
- **CLI plain-text output (`src/evidence_command.rs`):** Print `hit.snippet_citation` (via `Display`) when present, else `hit.citation`, in the search header line. Byte-identity is defined on the snippet value (`--json` `content` on `evidence read` equals `hit.snippet`, and MCP read text body after its header equals `hit.snippet`).
- **MCP wire fitting (`src/mcp.rs::fit_evidence_prefix`):** When wire-budget pressure clears `first["snippet"] = json!("")`, also set `first["snippet_citation"] = Value::Null` so `snippet_citation` remains explicitly present as `null` whenever `snippet` is cleared, and omitted/retained atomically with `snippet`.
- **Docs (`README-FULL.md`, `llms-full.txt`, `skills/pleb/SKILL.md`):** Document `snippet_citation`, typed public-capture refusal categories, and add `docs/17-exact-evidence-passages-and-typed-refusals.md` to the architecture spec index in `README-FULL.md`.

---

## 4. Verification and Acceptance Criteria

1. **Wave 1 verification:**
   - Unit tests for `evaluate_cache_control` covering both directive orders (`private, no-store` vs `no-store, private`), quoted commas/escapes (`ext="private,no-store"`), unterminated quotes, malformed/conflicting `max-age` followed by valid refusals, and `no-cache` admissibility.
   - Unit and localhost tests covering every `PublicCaptureRefusal` variant across direct responses, redirects, signed Web Bot Auth / credentialed URLs, and Markdown mirrors, verifying chronological earliest-refusal preservation, daemon v6 wire compatibility (`disqualified_any_hop` + optional `first_refusal`), native Cronet callback veto tests (`#[cfg(feature = "cronet")]`), zero cookie/header/URL leakage, and `ChallengeTransportError` precedence on `403`/`503`.
   - Update `tests/evidence_tests.rs:968` to assert the exact `set_cookie` message.
2. **Wave 2 verification:**
   - Exhaustive $O(n^2)$ interval oracle unit test comparing `select_snippet_window` across nested/overlapping identifiers (`aa_aa_cc_aa` with `maximum = 5`), repeated leading terms, multi-term clusters, oversized tokens (`maximum < token.len()`), and multibyte UTF-8.
   - End-to-end CLI JSON and MCP readback tests verifying every emitted `snippet_citation` reopens byte-for-byte (`content == hit.snippet`) across nonzero-start `sec:N`, `page:N`, `tail`, and `doc` locators.
   - BM25 ranking parity test, single-pass read-count test (both matched and no-match cases), and a large-collection stress test (`> 128` matching units with small `limit`) verifying exact results and bounded excerpt memory.
   - Schema & MCP wire tests verifying `SnippetCitation` pattern enforcement (rejecting missing, malformed, and unsliced handles) and verifying `fit_evidence_prefix` with a schema-complete hit retains both handles when fitting and sets explicit `snippet_citation: null` + `snippet: ""` when trimmed in both structured (`2025-06-18`) and legacy text modes.
3. **Standing gates:**
   - `cargo fmt --check`, Cronet + default `cargo clippy --all-targets -- -D warnings`, full Cronet + default test matrices, `ratchet == 1.000` (`83/83`), `baseline_signal_density >= 0.522`, `untyped_error_matches == 0`, complete `tools/list` line with max 1,024-byte JSON ID strictly `< 9,216` bytes (`<= 8,730` bytes — `+0` bytes over `v0.8.1`), `pleb_evidence <= 950` bytes (`<= 940` bytes), and `tests/cli_tests/documentation.rs` passing.
