# Milestone 18: Security Boundaries, Citation Integrity, and Retrieval Scaling

## 1. Objective and Scope

Milestone 18 addresses the high- and medium-severity security, durability, evidence-integrity, extraction, and runtime-scaling defects identified in the post-Milestone 17 Astra stakeout audits across two strictly file-disjoint parallel waves:

1. **Wave 1 — Credential/Origin Isolation and Re-Extracted Citation Integrity**
   - **Slot 1 (Search & Auth Security):** Bind search-provider HTTP requests to their configured origin so custom API-key headers (`X-Subscription-Token`, `X-API-KEY`, `x-api-key`) can never cross origins on redirect, and cap decoded search-provider success bodies before parsing. Make macOS Keychain vault master-key creation atomic (create-once without overwrite) and make Web Bot Auth JWK + agent identity rotation atomic inside a single locked credential map update.
   - **Slot 2 (Evidence Re-Extraction Citation Integrity):** Fix `evidence diff --reextract` so literal `CitationHandle` locators and byte offsets are always resolved against the verified stored partition first, mapped unambiguously onto the re-extracted passage when possible, and reported explicitly when mapping is ambiguous or fails—never silently resolving an old locator against a renumbered passage index.
2. **Wave 2 — Acquisition/Daemon/CEF Hardening and Native Markdown/Retrieval Scaling**
   - **Slot 1 (Policy, Acquisition, Daemon & CEF Error Preservation):** Tighten public DNS egress IPv4 filtering to reject RFC 2544 benchmarking (`198.18.0.0/15`) and other non-globally-reachable ranges; validate unquoted `Cache-Control` extension directive values against RFC 9110 `tchar`; preserve confirmed challenges (exit code `2`) ahead of raw-source/mirror probe discard and HTTP/1.1 fallback error selection; reap spawned daemon child processes and align `daemon stop` wait budgets with server drain and renderer teardown; preserve `CefProtocolError` (`TransportErrorKind::ProtocolMismatch`) when attaching renderer stderr context.
   - **Slot 2 (Native Markdown, `--focus` Linearization, Unicode Search, & Docs Parity):** Make the shared Markdown heading scanner skip HTML comments (`<!-- ... -->`) and raw HTML blocks; apply `--no-links` and `--no-images` to reference-style Markdown links/images while retaining only definitions needed by surviving uses; remove quadratic trial-rendering in `--focus`; upgrade evidence search tokenization to support non-ASCII scripts while carrying exact original UTF-8 byte ranges for `snippet_citation`; resolve the `--raw` host-rewrite contradiction in `README-FULL.md`.

### Non-Goals and Preserved Boundaries

- **Native CEF sandboxing** (`cef/renderer.m`, `cef/renderer_linux.c`, `scripts/install-cef-{mac,linux}.sh`, helper bundles) is explicitly deferred to Milestone 19 so pure-Rust hardening lands cleanly without native packaging coupling.
- **Zero wire-catalog or schema breakage:** Add zero new MCP tools or parameters (`tools/list` strictly `< 9,216` bytes, `pleb_evidence <= 950` bytes), keep `manifest.json`, `snapshots/<id>.json`, `PageCacheRecordHeader`, and daemon v6 wire compatibility intact.
- **Standing gates:** `ratchet == 1.000`, `untyped_error_matches == 0` in `src/transport/` and `src/daemon/`, zero CAPTCHA/challenge evasion, and `tests/cli_tests/documentation.rs` green.

---

## 2. Wave 1 — Strictly Disjoint Parallel Slots

### 2.1 Wave 1 / Slot 1 — Search Origin Binding, Response Cap, and Atomic Credentials

**Owned files:** `src/context.rs`, `src/search/providers.rs`, `src/auth.rs`, `tests/search_tests.rs`, `tests/auth_tests.rs`, `tests/web_bot_auth_tests.rs`.

#### A. Origin-Locked Search Client and Bounded Response Bodies (`src/context.rs`, `src/search/providers.rs`)
- Add a dedicated search HTTP client builder or helper (or configure `RuntimeContext::search_http_client(&self)` while keeping `http_client(&self)` if other callers need general redirects—check all callers of `http_client()` in `src/` and prefer the cleanest single policy if search is its only caller).
- Enforce a `reqwest::redirect::Policy::custom` policy on search-provider requests that compares `(scheme, host, port_or_known_default)` between the first request URL (`attempt.previous().first()`) and `attempt.url()`:
  - If the redirect stays on the **exact same origin** and hop count `< 5`, allow `attempt.follow()`.
  - If the redirect changes **scheme, host, or port** (cross-origin), immediately refuse via `attempt.error(...)` with a clear origin-change error **before** sending any follow-up request so `X-Subscription-Token`, `X-API-KEY`, `x-api-key`, and `Authorization` headers are never transmitted to another origin.
- In `execute_provider_request` (`src/search/providers.rs`):
  - Enforce a hard maximum decoded body size (`const MAX_SEARCH_RESPONSE_BYTES: usize = 4 * 1024 * 1024;`, 4 MiB) by streaming chunks via `resp.chunk().await` (checking `Content-Length` upfront when present as a fast reject, and enforcing the byte cap on the streamed chunks because compressed responses can expand beyond `Content-Length`).
  - On cap exceeded, return `ProviderFailure` with status `Some(status_code)` and a bounded diagnostic message (`"<provider> search response exceeded <N> byte limit"`), never buffering an unbounded response.
  - Decode UTF-8 lossily or strictly (matching prior `resp.text()` behavior for valid UTF-8 JSON/HTML) only after the bounded buffer completes.

#### B. Create-Once Keychain Master Key and Atomic Credential Rotation (`src/auth.rs`)
- In macOS `keychain_set_vault_key` / `keychain_get_or_create_vault_key` (`src/auth.rs`):
  - Introduce create-once semantics (`add-generic-password` **without** `-U`) for creating the shared `KEYCHAIN_VAULT_ACCOUNT` item.
  - Recognize macOS Keychain duplicate-item exit code (`ERR_SEC_DUPLICATE_ITEM = 45`) and on duplicate-item immediately re-read the winning key via `keychain_get_vault_key()?` instead of overwriting the existing master key.
  - Extend `VaultKeyStore` (used by unit tests to inject mock stores without touching the real macOS Keychain) with `create_key_if_absent(&self, candidate: &[u8]) -> Result<ZeroizingBytes>` (or equivalent atomic compare-and-create contract) so concurrent first-use races across two separate `state_dir` paths are deterministically unit-tested in `src/auth.rs` / `tests/auth_tests.rs`.
- In `generate_web_bot_auth_identity` (and any multi-key credential rotation in `src/auth.rs`):
  - Replace the two sequential `set_credential` calls (`WebBotAuthJwk`, then `WebBotAuthAgent`) with a single atomic multi-entry vault/file update (`set_credentials_atomic` / `vault_set_many_with_store`) performed under one `acquire_private_lock` hold and a single `write_private_file_atomic` commit.
  - If the atomic write fails (for example, injected I/O or vault seal error), neither the JWK nor the agent identity changes, preserving the prior paired credentials intact.

#### C. Wave 1 / Slot 1 Verification Tests
- `tests/search_tests.rs`: loopback tests for (1) cross-origin redirect from a mock Brave/Serper/Exa provider failing before hitting the second host (asserting zero requests received by the second origin and no leaked API key), (2) same-origin redirect succeeding, and (3) oversized search response body (`> MAX_SEARCH_RESPONSE_BYTES`) failing cleanly with bounded failure.
- `tests/auth_tests.rs` & `tests/web_bot_auth_tests.rs`: (1) concurrent/raced first-use across two separate state dirs sharing a mock `VaultKeyStore` preserves the winning key so both vaults decrypt cleanly, and (2) failed Web Bot Auth rotation preserves the original JWK + agent pair atomically.

---

### 2.2 Wave 1 / Slot 2 — Re-Extracted Citation Identity Preservation

**Owned files:** `src/evidence/diff.rs`, `src/evidence/tests.rs`, `tests/evidence_tests.rs`.

#### A. Stored-Partition-First Resolution in `evidence diff --reextract` (`src/evidence/diff.rs`)
- Preserve the verified stored `record.units` and stored `projection` alongside the freshly re-extracted `reextracted_projection` and `reextracted_units` inside `DiffSnapshot` (rather than clobbering `record.units` in place at line 405).
- When `evidence diff --reextract` compares a literal `CitationHandle` (whole-unit or `@start..end` slice):
  1. Resolve the handle **first** against the verified stored `(stored_projection, stored_units)` to obtain the exact authoritative stored unit and exact stored passage text (`stored_slice`).
  2. Map that stored unit to the re-extracted units deterministically:
     - First try exact `alignment_key` match (when unique in `reextracted_units`), then exact normalized text match if the heading/section numbering shifted (as in historical Setext heading reindexing) and uniquely identifies a single re-extracted unit.
     - For `@start..end` byte-range handles: apply the exact stored byte slice only when the mapped re-extracted unit's text is identical at that range or unambiguously contains the exact `stored_slice` at a single occurrence (adjusting offsets cleanly); if the stored unit cannot be mapped unambiguously (zero matches or multiple ambiguous matches), fail explicitly with a descriptive `EvidenceError` explaining that citation identity could not be preserved across re-extraction rather than returning a digest/diff for unrelated text.
  3. Ensure every durable `CitationHandle` emitted in diff output (including whole-snapshot diff summaries) resolves back to the exact bytes it identifies in the snapshot it references (never emitting a re-extracted-only locator disguised as a stored snapshot handle that fails or points elsewhere when reopened via `evidence open`).

#### B. Wave 1 / Slot 2 Verification Tests
- `src/evidence/tests.rs` & `tests/evidence_tests.rs`:
  - Pin the historical Setext heading renumbering case (`# Lead`, multiline Setext heading, `# Beta` where stored partition indexed `sec:1` as `Beta` while HEAD indexes `sec:1` as the Setext heading): verify `evidence diff --reextract` never silently resolves `sec:1` to the Setext heading's bytes, either mapping unambiguously to `Beta` or failing explicitly when ambiguous.
  - Verify every durable `cite:...` handle returned in whole-snapshot and passage re-extracted diffs reopens via `evidence open` to the exact expected bytes (or clearly distinguishes ephemeral re-extracted units without emitting broken stored handles).

---

## 3. Wave 2 — Strictly Disjoint Parallel Slots (After Wave 1 Lands on `main`)

### 3.1 Wave 2 / Slot 1 — Public Egress, `Cache-Control`, Terminal Challenges, Daemon Lifecycle, and CEF Typed Errors

**Owned files:** `src/policy/source.rs`, `src/policy/page_cache.rs`, `src/transport/mod.rs`, `src/transport/cef.rs`, `src/fetch/acquire.rs`, `src/daemon/client.rs`, `src/daemon/server.rs`, `tests/policy_tests.rs`, `tests/fetch_tests.rs`, `tests/daemon_tests.rs`, `tests/cef_protocol_tests.rs`.

#### A. Globally Reachable Public Egress Predicate (`src/policy/source.rs`, `src/transport/mod.rs`)
- Add `pub fn is_globally_reachable_ip(ip: IpAddr) -> bool` (or tighten `is_private_v4` / `is_local_or_private_ip` with an explicit public-egress helper) rejecting all non-globally-reachable IPv4/IPv6 ranges per IANA Special-Purpose Address Registries, explicitly including:
  - IPv4 `198.18.0.0/15` (RFC 2544 benchmarking), `192.0.0.0/24` (IETF protocol assignments), `192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24` (TEST-NET documentation ranges), `192.88.99.0/24` (6to4 relay anycast), `0.0.0.0/8`, `100.64.0.0/10`, `10/8`, `127/8`, `169.254/16`, `172.16/12`, `192.168/16`, `224.0.0.0/4+`.
  - IPv6 IPv4-mapped/compatible addresses delegated to the IPv4 check, loopback, unspecified, ULA (`fc00::/7`), link-local (`fe80::/10`), multicast (`ff00::/8`), documentation (`2001:db8::/32`), benchmarking (`2001:2::/48`), discard (`100::/64`), Teredo/6to4/NAT64 local-use (`64:ff9b:1::/48`).
- Apply this predicate to URL literals and **every** resolved DNS answer on every hop (preserving mixed-answer rejection where any non-public answer rejects the hop).

#### B. RFC 9110 `tchar` Validation for Unquoted `Cache-Control` Values (`src/policy/page_cache.rs`)
- In `parse_cache_control_value` (`src/policy/page_cache.rs:331`), reject any unquoted directive value containing a byte where `!is_tchar(byte)` (so values such as `ext=a/b` or `ext=a;b` mark `saw_invalid = true` -> `PublicCaptureRefusal::InvalidCacheControl`), while preserving valid quoted strings (`ext="a/b"`, escaped quotes/commas) and keeping `NoStore > Private > InvalidCacheControl` precedence intact.

#### C. Terminal Challenge Preservation Across Ordinary Probes and HTTP/1.1 Fallback (`src/fetch/acquire.rs`)
- In raw-source and Markdown-mirror probes (`probe_is_binary_or_html` / `try_raw_source` / mirror probe paths) and in HTTP/1.1 fallback (`src/fetch/acquire.rs:1554`):
  - Run `reject_probe_challenge` (header-confirmed or body-confirmed challenge classification) unconditionally—not only when `evidence_capture` is true—before discarding a probe as `!usable` (`Ok(None)`) or replacing an HTTP/1.1 `403`/`503` challenge response with `primary_err`.
  - Confirmed bot challenges terminate acquisition immediately with `FetchError::Challenge` (exit code `2`) and zero duplicate CEF retries.

#### D. Daemon Child Reaping and Drain-Aligned Stop (`src/daemon/client.rs`, `src/daemon/server.rs`)
- In `spawn_detached_daemon` (`src/daemon/client.rs:423`): capture the spawned `std::process::Child` and hand it to a lightweight named background reaper thread (`std::thread::Builder::new().name("pleb-daemon-reaper".into()).spawn(move || { let _ = child.wait(); })`) so a long-lived parent (`pleb mcp`, integration tests) never leaves zombie daemon processes when the daemon exits.
- In `daemon_stop` (`src/daemon/client.rs:60`): align the post-shutdown wait window with `DRAIN_TIMEOUT` (`5s`) plus renderer teardown headroom (e.g., `Duration::from_secs(8)`), polling until the daemon lock is released and the socket file is removed so active request draining during shutdown never triggers a false timeout error.

#### E. Preserve Typed `CefProtocolError` Through Startup Diagnostics (`src/transport/cef.rs`)
- In `spawn_renderer` (`src/transport/cef.rs:509`): stop flattening `e` with `e.to_string()`. Attach the renderer stderr tail using `e.context(...)` (or a thin wrapper preserving `#[source]`) so `transport_error_kind(&err)` continues to downcast `CefProtocolError` -> `Some(TransportErrorKind::ProtocolMismatch)` and `src/fetch/acquire.rs:2882` never relaunches an incompatible renderer binary a second time.

---

### 3.2 Wave 2 / Slot 2 — Native Markdown Headings & Refs, `O(N)` `--focus`, Unicode Search, and Docs Parity

**Owned files:** `src/extract/focus.rs`, `src/extract/native_markdown.rs`, `src/evidence/search.rs`, `src/evidence/tests.rs`, `tests/extract_tests.rs`, `tests/corpus/`, `README-FULL.md`.

#### A. HTML-Comment-Aware Shared Markdown Heading Scanner (`src/extract/focus.rs`, `src/extract/native_markdown.rs`)
- Extend `heading_boundaries` in `src/extract/focus.rs` (consumed by `--outline`, `--section`, `--focus`, native Markdown title extraction, and `src/evidence/index.rs`) to track multiline HTML comments (`<!-- ... -->`) and raw HTML blocks outside fenced code blocks:
  - Ignore ATX and Setext heading syntax inside HTML comments (while preserving literal `<!--` inside fenced code blocks as normal code, never starting a comment).
  - Handle single-line comments (`<!-- # hidden -->`), multiline comments, and a real heading immediately following `-->` on the next line.
  - Ensure section byte ranges do not slice through the middle of an HTML comment leaving dangling `<!--` or `-->` delimiters in selected sections where avoidable, or cleanly exclude commented lines from heading/title candidates.
- Add frontier→ratchet regression fixtures/tests in `tests/extract_tests.rs` and `tests/corpus/` (strictly preserving `ratchet == 1.000` and `baseline_signal_density >= 0.522`).

#### B. Reference-Style Markdown `--no-links` and `--no-images` (`src/extract/native_markdown.rs`)
- Collect reference link definitions (`[label]: url`) in a pre-pass (outside fenced code blocks and HTML comments) before rewriting inline segments.
- In `rewrite_inline_segment`, handle full (`[text][label]`, `![alt][label]`), collapsed (`[label][]`, `![label][]`), and shortcut (`[label]`, `![label]`) reference links/images when `label` matches a collected definition:
  - When `include_images == false`, strip reference images (`![alt][pic]` -> empty, matching inline image stripping).
  - When `include_links == false`, unwrap reference links to their display text (`[guide][docs]` -> `guide`, matching inline link unwrapping).
  - Track which normalized reference labels are still referenced by surviving links or images; in the definition pass, retain **only** definitions referenced by at least one surviving use (and drop unused or stripped definitions cleanly, handling definitions shared by both a link and an image when only one flag is disabled).

#### C. `O(N)` `--focus` Selection (`src/extract/focus.rs`)
- Eliminate quadratic trial-rendering in `focus_markdown` (`src/extract/focus.rs:447,539,601`):
  - Precompute section metadata once in `O(N)`: parent heading index per section, normalized omitted-heading labels, and rendered byte contributions (body + omitted-marker + separator deltas).
  - Select ranked sections incrementally in `O(N log N)` / `O(N)` by updating active section membership and running byte budget without re-rendering the entire document per candidate.
  - Render the final selected Markdown exactly once at the end, preserving deterministic section ordering, ancestor heading inclusion, omission markers, and strict `output.len() <= budget` compliance.
- Add a deterministic scaling/regression test in `tests/extract_tests.rs` verifying exact budget compliance and fast execution on an 800-section synthetic manual.

#### D. Unicode Tokenization with Original UTF-8 Byte Ranges (`src/extract/focus.rs`, `src/evidence/search.rs`)
- Upgrade `for_each_term` (or add `for_each_term_span` used by both `focus.rs` and `src/evidence/search.rs`) so it:
  - Accepts Unicode alphanumeric characters (`ch.is_alphanumeric()`) in addition to ASCII identifier connectors (`_`, `-`, `.`, `:`, `/`, `+`, `=`), enabling CJK (`東京`), accented Latin (`café`, `Straße`), Cyrillic, and mixed-script queries.
  - Emits `(byte_start, byte_end, normalized_term)` carrying the **original UTF-8 byte range** in the source string rather than inferring `byte_end = byte_start + normalized.len()` (which breaks when Unicode `to_lowercase()` changes byte length, e.g., `İ` or `ẞ`/`ß` or multi-byte scripts).
  - For scripts without whitespace word boundaries (e.g., Han/Hiragana/Katakana/Hangul runs), emit the full contiguous run and bounded n-grams or exact substring-aligned tokens as appropriate so both exact CJK queries (`東京`) and multi-character CJK phrases match reliably without exploding token counts.
- Update `src/evidence/search.rs` to use the exact `(byte_start, byte_end)` spans for BM25 matching and `snippet_citation` dense-window selection, verifying byte-exact replay through `CitationHandle::resolve_range`.

#### E. Documentation Parity Fix (`README-FULL.md`)
- Update [README-FULL.md:343](file:///Users/fluffypro/apps/pleb/README-FULL.md#L343) so it agrees with [README-FULL.md:704](file:///Users/fluffypro/apps/pleb/README-FULL.md#L704) and `src/fetch/mod.rs:1668` (`--raw` skips both raw-source rewrites/negotiation **and** host rewrites).

---

## 4. Verification & Review Gates

After each wave finishes in its isolated worktrees (`CARGO_TARGET_DIR=/Volumes/rabbitx10/build/pleb-workers/slot-{1,2}`):
1. Parent inspects `git diff` in each slot, verifies strict path disjointness, rebases linearly onto `main`, and removes temporary worktrees.
2. Parent executes `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, and `cargo test --features cronet` (full loopback, daemon, Cronet, corpus ratchet, and documentation suites).
3. After Wave 2 lands, run **2 split-lens Astra diff reviews** over the Milestone 18 diff range:
   - Lens A: Security, credential/origin isolation, DNS/IPv4/IPv6 egress, daemon lifecycle, CEF error taxonomy.
   - Lens B: Evidence citation identity, Markdown parsing edge cases, `--focus` budget invariants, Unicode byte-offset soundness.
4. Apply any deduplicated findings via `1` targeted Sol pass (or direct parent fix), re-run the full parent verification suite, push `main`, and run `cargo install --path . --features cronet --locked`.
