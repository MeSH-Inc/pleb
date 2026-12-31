# `pleb` Stability Charter & Support Matrix

This document defines the **`1.0.0` compatibility contract**, SemVer policy, platform support tiers, and deprecation rules for `pleb` (Memory Sync Hub LLC).

**Stable since 1.0.0.** The published CLI, machine schemas, MCP server, durable formats and citation grammar follow the compatibility rules below. The [architecture review](docs/73-architecture-and-qualification.md) and [qualification record](https://github.com/MeSH-Inc/pleb/blob/main/docs/77-architecture-qualification.md) document the original contract freeze at `84c7280`.

---

## 1. Product Promise & Permanent Invariants

`pleb` is a **local, zero-telemetry, browser-grade web acquisition, extraction, search, MCP server, and verifiable local evidence engine** for humans and AI agents.

Across every `1.x` release, the following invariants are permanent:

1. **Zero telemetry & zero phone-home:** `pleb` never sends analytics, crash reports, or background version/update checks. All network egress is attributable to an explicit user/agent request, configured search provider, requested browser renderer, or explicit installer script.
2. **No anti-bot evasion:** `pleb` never solves CAPTCHAs, clicks synthetic anti-bot challenges, or executes evasion scripts. Active bot challenges fail fast with exit code `2`, a typed `block_reason`, and zero duplicate renderer retries.
3. **Fail-closed security & custody boundaries:** Public-only acquisitions enforce DNS-pinned globally reachable egress, refuse `Set-Cookie` / non-public responses from entering public evidence or the anonymous page cache, and keep authenticated `--storage-state` sessions strictly isolated from persistent state.
4. **Bounded execution:** Inputs, HTTP bodies, rendered HTML, RPC frames, crawls, evidence collections, and parser traversals enforce explicit resource limits.
5. **Honest completeness:** `pleb` never promises every website can be fetched; it promises deterministic reporting of acquisition vs. completeness (`complete`, `incomplete_shell`, `image_only_document`) and actionable failure classifications.

---

## 2. Compatibility Classification (SemVer Scope)

`pleb 1.0.0` follows **binary-first Semantic Versioning**: SemVer guarantees apply to the CLI binary, machine schemas, MCP server, durable on-disk formats, and `cite:` citation grammar — **not** to the internal Rust library target.

| Surface | Class | Patch (`1.0.x`) | Minor (`1.x.0`) | Major (`2.0.0`) |
| :--- | :--- | :--- | :--- | :--- |
| **CLI commands, flags, defaults & aliases** | **Frozen** | Bug fixes preserving documented behavior | Additive commands/flags/aliases; documented deprecations | Removal, rename, or incompatible default change |
| **Exit codes (`0`–`8`, `130`)** | **Frozen** | Preserve existing code meanings | Preserve existing codes; new distinct error classes only under documented rules | Renumbering or changing meaning of existing codes |
| **JSON/JSONL error envelopes & `kind` / `block_reason`** | **Frozen** | Preserve existing `kind` & `block_reason` | Additive `kind` / `block_reason` variants & optional fields | Removing/renaming existing fields or breaking types |
| **`pleb schema` Draft 2020-12 contracts** | **Frozen** | Preserve schemas | Strict inputs (`additionalProperties: false`); additive-open output objects | Breaking input/output schema changes (bumps `contract_version`) |
| **Control-command `--json` (`auth`, `daemon`, `session`, `skill`, `setup`, `stats`, `fetch --raw -o FILE --json`)** | **Frozen** | Preserve JSON shape | Additive optional fields | Breaking shape changes |
| **MCP server (`pleb mcp`, 7 tools, annotations, `< 12,288 B` catalog)** | **Frozen** | Bug fixes | Additive optional parameters within `< 12,288 B` wire cap (plus `--profile core` under `< 4,096 B`); newer MCP protocol revisions | Removing/renaming tools or breaking required inputs |
| **Evidence `cite:` URI grammar & archived replay** | **Frozen (Strongest)** | Byte-identical replay of stored projections | Byte-identical replay of stored projections | Permanent reader or explicit migration required |
| **Evidence store format (`<state_dir>/evidence/`)** | **Durable / Forward-Migratable** | Backward-readable | Backward-readable; explicit `unsupported_schema_version` on unknown future versions | Explicit documented migration with backup requirements |
| **Credential vault (`credentials.enc` / `credentials.json` / `PLEB_CREDENTIALS`)** | **Durable** | Backward-readable | Backward-readable; additive credential slots | Explicit documented migration / export-reimport path |
| **User config (`site-rules.json`, `search-credits.json`, `search-v2.active`, `onboarding.json`) & documented env vars** | **Durable** | Preserve semantics | Additive fields/vars | Incompatible config schema or env var removal |
| **Live extraction prose / Markdown heuristics** | **Quality-Improving** | Deterministic bug fixes | Structural extraction quality & coverage improvements | Redesign of output projection semantics |
| **Usage ledger (`stats/YYYY-MM.json`, `stats/config.json`)** | **Durable** | Backward-readable | Backward-readable; additive counters/fields | Explicit migration or reset |
| **Opt-in acquisition history (`<state_dir>/history/`)** | **Durable / Forward-Migratable** | Backward-readable | Backward-readable; preserves unknown future-version lines byte-for-byte | Explicit documented migration or reset |
| **Disposable caches & diagnostics (`page-cache/`, `search-cache/`, `site-cache.json`, `data/`, `cef-cache/`, `artifacts/`, `stats/failures.jsonl`)** | **Disposable** | Safe invalidation permitted | Safe invalidation / schema bump permitted | Safe invalidation permitted |
| **Internal IPC (`daemon.sock`, CEF `v6-meta`, `--internal-pdf-extract`)** | **Private** | Coordinated internal updates (auto-restart via `PLEB_BUILD_ID`) | Coordinated internal updates | Coordinated internal updates |
| **Rust `[lib]` target (`src/lib.rs`)** | **Private / Unstable** | No Rust API SemVer guarantee (`#[doc(hidden)]` internal test plumbing) | Breaking internal refactors allowed freely | N/A (a separate curated SDK crate may be introduced in `1.x`) |
| **Upstream-tracking integrations (CDP/Kitesurf, RFC 9421 Web Bot Auth, external search APIs)** | **Tracking-Upstream** | Interop & bug fixes | Track upstream spec/provider revisions with honest diagnostics | Breaking behavior only when upstream removes compatibility |

### Two Core Evidence & Extraction Rules
1. **Archived evidence is immutable across upgrades.** Upgrading `pleb` never rewrites stored projections or alters existing `cite:` byte ranges; re-extraction happens only when explicitly requested (`pleb evidence diff --reextract`).
2. **Live extraction may improve in `1.x`.** `pleb` freezes determinism for a given binary version and options, structured metadata semantics, and historical evidence replay — not every Markdown byte emitted from live HTML/PDFs.

---

## 3. Contracts for `1.0.0`

These guarantees include the changes since `1.0.0-rc.17`. Breaking a frozen contract requires a major release. Repeat the [qualification checks](docs/73-architecture-and-qualification.md) when a change affects a guarantee.

- **Schema catalog 2.** Read `contract_version` from `pleb schema`. Version 2 requires `scope` in crawl output, `pdf_sandbox` in status, and `free`, `spent` and `reserved` in search budget status. These fields did not exist on every version 1 record. Check the [executable examples](tests/golden/contracts-v2.json) or run `python3 -B -S -O scripts/check-contract-examples.py --pleb-bin PATH` in a checkout. The examples retain real response fields and substitute a stable snapshot ID for the per-import ID. Storage versions, extractor versions and MCP protocol dates advance independently.
- **Archive interpretation.** Existing byte citations continue to read the saved projection. New snapshots bind a versioned relationship index to the source, projected bytes, extraction recipe and extractor. Table selectors use one-based public coordinates. Cell citations use zero-based, half-open UTF-8 ranges in the same document. Earlier captures without an index report `unarchived`. See [structured reads](docs/74-structured-document-reads.md).
- **Local search allowances.** Automatic and federated routing reserve known allowances under balanced and free-only. Free-only requires both confirmed free status and a known spendable balance for metered providers. Pending reservations survive restarts and session clear. Upgrade all writers together using the [migration guide](docs/32-migration-0x-to-1.0.md).
- **Manifest membership.** An unexplained intact snapshot stays private. Preserve verified reads and suspend writes to its collection pending a local recovery decision.

- **Split Exit Codes *(S04)*:** `0` success · `1` general/internal runtime error or non-retryable TLS certificate failure (`kind: "transport"`, was `7` in `1.0.0`) · `2` blocked / active challenge / `robots.txt` disallowed · `3` HTTP 4xx/5xx error · `4` partial batch success · `5` unsupported content/binary/password-protected PDF · `6` invalid CLI usage/input/arguments · `7` timeout / retryable transport error · `8` integrity/digest mismatch, response size limit exceeded, or required renderer (`cef`/`cdp`) unavailable · `130` interrupted (SIGINT).
- **Streaming JSONL.** The default `pleb fetch --jsonl` budget preserves one JSONL record per accepted input. Check `omitted` first. A compact record always includes `omitted: true` and the zero-based `index`. Failures retain `kind`. Fields such as `ok`, `truncated` and `url` depend on available space.
- **Additive-Open Output Schemas & `"http1"` Transport Name *(S04, S09)*:** Input schemas retain `"additionalProperties": false`; output objects allow additive fields across `1.x` (while internal tests enforce exact emitted keys). The owned Rust HTTP/1.1 fallback reports `"http1"` instead of legacy `"reqwest"` (while historical `0.10` evidence/cache records containing `"reqwest"` remain readable).
- **MCP Revisions & Authority *(S05)*:** `pleb mcp` supports `2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25` (stateless `2026-07-28` deferred to a later `1.x` release), stays strictly `< 12,288 B` on max-ID `tools/list` (`--profile core` exposes a 3-tool fetch/search/status surface strictly `< 4,096 B`), keeps single-URL `pleb_fetch` able to reach explicit local/LAN dev servers (public→private redirects blocked; batch/crawl/map/evidence strictly `public_only`), and adds opt-in `pleb mcp --public-only` (`PLEB_MCP_PUBLIC_ONLY=1`).
- **RFC 9309 `robots.txt` Compliance *(S10)*:** When robots enforcement is active (`crawl`, `map`, `evidence capture`, or `--robots respect`), `2xx` parses up to 512 KiB, `4xx` (except `429`) allows, and `5xx` / `429` / network failures fail closed (disallow).
- **Default Harness Hooks *(S15)*:** `pleb setup` configures supported harnesses (`claude`, `codex`, `antigravity`, `opencode`, `gemini`, `cursor`, `claude-desktop`) and retains `--hooks redirect` as default for Claude Code (`WebFetch`/`WebSearch`) and Antigravity (`search_web`), printing an explicit plain-English summary of the `PreToolUse` redirect plus exact `--hooks fallback` and `--remove` undo commands; opt-in `--allow-read-tools` adds narrow read-only tool allow rules (never `pleb_evidence`). `pleb hook claude-webfetch`, `pleb hook claude-websearch`, and `pleb hook antigravity-websearch` preserve their `PreToolUse` / fallback JSON contracts across `1.x`.

---

## 4. Platform, Toolchain & Distribution Support Matrix

| Target Triple | Support Tier | Default `http1` | Prebuilt Cronet | Optional CEF Renderer | Verified Channels | OS / Runtime Floor |
| :--- | :--- | :---: | :---: | :---: | :--- | :--- |
| `aarch64-apple-darwin` | **Tier 1** | Yes | Yes (static `libcronet.a`) | Yes (`install-cef-mac.sh`) | Homebrew, GitHub Releases (notarized), `crates.io` | macOS 14.0+ (Apple Silicon) |
| `x86_64-unknown-linux-gnu` | **Tier 1** | Yes | Yes (`$ORIGIN` `libcronet.so`) | Yes (`install-cef-linux.sh`) | Homebrew, GitHub Releases, `crates.io` | Linux `glibc >= 2.34` (AlmaLinux 9 builder: covers Ubuntu 22.04+, Debian 12+, AL2023, RHEL/Alma 9+) |
| `aarch64-unknown-linux-gnu` | **Tier 1** *(promoted in S03)* | Yes | Yes (`$ORIGIN` `libcronet.so`) | Yes (`install-cef-linux.sh`) | Homebrew, GitHub Releases, `crates.io` | Linux `glibc >= 2.34` (AlmaLinux 9 builder) |
| `x86_64-apple-darwin` | **Tier 2 (Source-only)** | Yes | No (no upstream static lib) | No (use `--cdp-url`) | Homebrew source fallback, `crates.io` | macOS 14.0+ (Intel) |
| Windows (`*-pc-windows-*`) | **Explicit Non-Goal** | No | No | No | Unsupported — use **WSL2** (Linux Tier 1) | N/A (`evidence/` & `daemon.sock` require Unix primitives) |
| Linux `musl` / BSDs | **Unsupported / Best-Effort** | Untested | No | No | Source build (`crates.io`) without warranty | N/A |

### Toolchain & MSRV Policy
- **MSRV:** Rust **`1.92`** (`Cargo.toml` `rust-version = "1.92"`).
- **MSRV Bumps:** Because `pleb` is a binary-first CLI (not a transitive library dependency), MSRV may be raised in a **minor (`1.x.0`)** release when justified by security or ecosystem requirements, documented in `CHANGELOG.md`, and verified on Buildkite prior to release. MSRV will not be raised in a patch (`1.0.x`) release unless required by a critical security fix.

---

## 5. Deprecation & Upgrade Policy

- **Deprecations:** Any CLI flag, subcommand, or output behavior scheduled for removal in `2.0.0` will be documented as deprecated for at least one minor release with a clear stderr notice (non-JSON modes) and migration alternative.
- **Upgrading from 0.x or a pre-GA build**
  - Follow the [coordinated migration guide](docs/32-migration-0x-to-1.0.md) before using metered search with existing state. A `fresh` or `current` preview needs no conversion. For `ready` or `resume`, stop all writers, make a private backup and upgrade them together. A daemon restart alone cannot retire idle clients.
  - `evidence/`, `credentials.enc`, `credentials.json`, and `site-rules.json` survive upgrade intact.
  - Disposable caches (`page-cache/`, `site-cache.json`) safely invalidate on schema mismatch.
  - Running `daemon.sock` processes restart automatically on next invocation via compile-time `PLEB_BUILD_ID` mismatch.
  - Optional local CEF renderers report protocol/sandbox status via `pleb status --json` and rebuild cleanly via `install-cef-*.sh --force` when needed.
  - Breaking pre-1.0 contract adjustments (split exit codes `6`/`7`/`8` and `"reqwest"` → `"http1"` strategy rename) are explicitly enumerated in the `0.x → 1.0` migration guide ([docs/32-migration-0x-to-1.0.md](docs/32-migration-0x-to-1.0.md)).
