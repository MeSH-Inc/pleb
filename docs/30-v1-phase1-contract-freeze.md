# Milestone 30: `pleb 1.0.0` Phase 1 — Machine, CLI & MCP Contract Freeze (`S04` + `S05`)

## 1. Objective and Scope

Phase 1 freezes the externally observable CLI, exit-code, JSONL, Draft 2020-12 schema, and MCP wire contracts defined in `STABILITY.md` ahead of `1.0.0-rc.1`:

- **`S04` — CLI, Split Exit Codes, Typed `block_reason`, 1-Record-Per-Input JSONL & Additive-Open Schemas:**
  1. **Split Exit Codes (`0`–`8`, `130`):** Carve distinct failure categories out of catch-all exit code `1` so shell pipelines and agents can branch cleanly on `$?` without parsing JSON:
     - `0`: success
     - `1`: general/internal runtime error (I/O, storage, auth/keychain, heterogeneous all-failed batch, evidence `NotFound` / `IncompleteDocument` / `AccessDenied` / `Storage`)
     - `2`: origin block, active bot challenge, `robots.txt` refusal (or Claude Code `PreToolUse` redirect hook)
     - `3`: HTTP 4xx/5xx error (`FetchError::HttpError`)
     - `4`: partial batch success
     - `5`: unsupported content type / binary / encrypted PDF (`FetchError::UnsupportedContentType`)
     - `6`: invalid CLI usage / arguments / invalid URL / invalid citation syntax (`Cli::try_parse`, `CliError::invalid_input`, `FetchError::InvalidInput` / `InvalidUrl`, `EvidenceError::InvalidInput` / `InvalidCitation`)
     - `7`: timeout or retryable transport error (`FetchError::Timeout`, `FetchError::Transport` with `TransportErrorKind::Timeout | Network`)
     - `8`: integrity/digest mismatch, response or collection size limit exceeded, or required renderer (`cef` / `cdp`) unavailable (`FetchError::DigestMismatch`, `FetchError::ResponseTooLarge`, `FetchError::CefUnavailable`, `FetchError::CdpUnavailable`, `TransportErrorKind::ResponseTooLarge`, `EvidenceError::IntegrityMismatch`, `EvidenceError::BudgetExceeded`)
     - `130`: interrupted (`SIGINT`)
  2. **Typed `block_reason` on Challenges (Zero Substring Sniffing):** Carry `block_reason: BlockReason` explicitly on `ResponseClassification::Challenge` (`src/policy/classify.rs`) and `FetchError::Challenge` (`src/fetch/mod.rs`) so `FetchError::block_reason()` matches typed data directly with zero `.contains("cloudflare")` text inspection.
  3. **1-Record-Per-Input Streaming JSONL (`src/main.rs`):** Eliminate silent record dropping when the default `32 KiB` batch JSONL stdout budget fills. Content bytes remain bounded under `32 KiB`, and every overflow item emits a compact schema-valid `{"index":N,"omitted":true,"ok":...,"truncated":true,"url":...}` JSONL stub (printing the stderr budget warning once) so `emitted_records == accepted_inputs` always holds.
  4. **Additive-Open Output Schemas + Strict Internal Tests + Golden Snapshots (`src/schema.rs`, `tests/`):**
     - Retain `"additionalProperties": false` strictly on all **input** schemas (`src/schema.rs`).
     - Remove `"additionalProperties": false` from **output** object schemas so `1.x` additive optional fields never break strict Draft 2020-12 consumer validators, while adding `schema_accepts_strict` in `tests/common/mod.rs` so our own tests still fail on undocumented emitted keys.
     - Check in golden contract snapshots (`tests/golden/schema_all.json`, `tests/golden/cli_help.txt`, `tests/golden/mcp_tools_list.json`) refreshed via `PLEB_UPDATE_GOLDENS=1`.
- **`S05` — MCP `2025-11-25`, `pleb mcp --public-only`, and `< 9,216 B` Catalog Freeze:**
  1. **MCP `2025-11-25` Revision Support (`src/mcp.rs`):** Add `"2025-11-25"` to `SUPPORTED_PROTOCOLS` (`DEFAULT_PROTOCOL = "2025-11-25"`), emit `structuredContent` for `"2025-11-25"` and `"2025-06-18"`, and verify negotiation/fallback across all four supported revisions (`2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`). Stateless `2026-07-28` stays deferred to `1.1.0`.
  2. **Opt-In `pleb mcp --public-only` (`src/cli.rs`, `src/context.rs`, `src/mcp.rs`):** Add `--public-only` (`env = "PLEB_MCP_PUBLIC_ONLY"`) to `Command::Mcp`. When enabled, single-URL `pleb_fetch` runs through `PublicFetchRequest` (DNS-pinned globally reachable egress only, rejecting localhost/LAN/private IPs, userinfo, and passive loopback CDP attach), while default `pleb mcp` retains local dev-server compatibility for single-URL `pleb_fetch`.
  3. **Catalog Wire Cap Preserved:** Complete max-ID (`1,024`-byte JSON-RPC ID) `tools/list` response remains strictly `< 9,216` bytes with zero `outputSchema` and all 7 tool annotations intact.

---

## 2. Standing Verification Gates

Every Phase 1 commit lands linearly on `main` with:
- `cargo fmt --check`
- `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` (default + `--features cronet`)
- `cargo clippy --all-targets -- -D warnings` (default + `--features cronet`)
- `PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 cargo test --features cronet --locked`
- `ratchet == 1.000`, `baseline_signal_density >= 0.522`, `untyped_error_matches == 0`
- `tests/cli_tests/documentation.rs` and checked-in golden contract snapshots green
