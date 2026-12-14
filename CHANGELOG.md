# Changelog

All notable changes to `pleb` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and starting with `1.0.0`, `pleb` adheres to binary-first [Semantic Versioning](https://semver.org/spec/v2.0.0.html) as specified in [STABILITY.md](STABILITY.md).

## [1.0.0-rc.3] — 2026-12-13

Third `1.0.0` release candidate, and the first published to the `MeSH-Inc/homebrew-tap` formula. Adds additive search capabilities within the frozen `1.0` contracts (see [docs/34-search-credit-budgets.md](docs/34-search-credit-budgets.md)).

### Added

- **Firecrawl search provider**: `--provider firecrawl` (`FIRECRAWL_API_KEY`, `pleb auth set firecrawl`) searches with `POST /v2/search` without scraping, and joins `auto` and `federated` routing.
- **Credit-aware search routing**: `auto` and `federated` weigh each metered provider's remaining credits (Brave `X-RateLimit-*` headers, Tavily `/usage`, Firecrawl `/v2/team/credit-usage`, and declared allowances). `pleb search --budget <balanced|free-only|ignore>` sets the policy; `pleb auth budget` refreshes and lists budgets, declares `--monthly`/`--once` allowances, marks `--paid` credits, and saves a default `--policy` that MCP `pleb_search` follows. `SearchProviderStatus` reports an additive `budget` object.

### Fixed

- **Multi-identifier `--focus` slicing** in code blocks and excerpts.

---

## [1.0.0-rc.2] — 2026-12-12

Second `1.0.0` release candidate and first `1.0.0` pre-release published to both `crates.io` and GitHub Releases. Incorporates all post-`rc.1` qualification and documentation fixes so the GitHub tag, Tier-1 archives, and `crates.io` tarball match byte-for-byte.

### Fixed

- **Linux `aarch64` build hygiene**: Eliminated the `unused_mut` warning in the Linux `aarch64` PDF `seccomp-BPF` filter (`src/extract/pdf.rs`) and ensured `.buildkite/scripts/ci-verify.sh` unsets `PLEB_RELEASE_RPATH` inside container test runs so `cargo test` resolves checkout `libcronet.so`.
- **Release packaging & notarization tooling**: Added `scripts/notarize-macos.sh`, verified Apple Developer ID notarization tickets via `xcrun notarytool` in `scripts/test-release.sh` (`--require-notarized`), and added `diffutils` + a Python fallback for `cmp` in AlmaLinux 9 container release smoke tests.
- **Documentation & package hygiene**: Corrected exit code `2` (`robots.txt` disallowed) vs. `4` (partial batch failure) in `CHANGELOG.md` and `docs/32-migration-0x-to-1.0.md`, updated `STABILITY.md`, `SECURITY.md`, `README.md`, and `build.rs` (`http1/rustls`), scrubbed local `file://` links from `docs/18-security-boundaries-citation-integrity-and-retrieval-scaling.md`, ignored local `docs/devlog.html`, and enabled GitHub Private Vulnerability Reporting on `MeSH-Inc/pleb`.

---

## [1.0.0-rc.1] — 2026-12-12

First `1.0.0` release candidate. See [docs/32-migration-0x-to-1.0.md](docs/32-migration-0x-to-1.0.md) for a complete upgrade walkthrough from `0.x` and [docs/33-v1-qualification-report.md](docs/33-v1-qualification-report.md) for qualification evidence.

### Breaking Changes

- **Binary-only `1.0` SemVer boundary (`S01`)**: `pleb`'s `[lib]` target modules are marked `#[doc(hidden)]` and excluded from SemVer guarantees; stability covers the `pleb` CLI binary, exit codes, Draft 2020-12 `pleb schema` contracts, `pleb mcp` JSON-RPC tools, `cite:` URI grammar, and durable `<state_dir>` formats.
- **Split CLI exit codes (`S04`)**: Non-`200` / error exit codes now distinguish invalid inputs (`6`: invalid URL, CLI argument, or citation), retryable network/timeout errors (`7`), and integrity/limit/unavailable-renderer errors (`8`: digest mismatch, response too large, evidence tamper/unsupported schema, CEF/CDP unavailable) from generic runtime errors (`1`), challenges/blocks/`robots.txt` denials (`2`), HTTP status errors (`3`), partial batch failures (`4`), and unsupported content types (`5`).
- **Completed `"reqwest"` → `"http1"` strategy rename (`S09`)**: Built-in fallback transport strategies, status output, and documentation now report `"http1"` instead of `"reqwest"` (legacy `"reqwest"` entries in `site-cache.json` normalize seamlessly on read).
- **Strict RFC 9309 `robots.txt` failure handling (`S10`)**: HTTP `429`, `5xx`, network errors, timeouts, and oversized `robots.txt` responses now fail closed (disallowed) without poisoning the 1-hour cache; `4xx` (other than `429`) continues to allow per RFC 9309. `pleb map --public-only` now rejects private/local seeds before sitemap discovery.
- **Refusal of credentialed proxy URLs in CEF (`S06`)**: Passing a proxy containing `user:pass@` credentials to `--render cef` now fails closed before launching `pleb-renderer` so proxy secrets never appear on process `argv`.
- **Explicit error on unsupported `Content-Encoding` (`S09`)**: `br`, `zstd`, or non-ASCII `Content-Encoding` responses on the built-in `http1` fallback now return a typed `ProtocolMismatch` error instead of passing raw compressed bytes to extractors.
- **Additive-open output schemas (`S04`)**: `pleb schema` output contracts permit additive future fields (`additionalProperties` open on outputs, explicit `"not": {"required": ["content"]}` on metadata-only output) while keeping input schemas strict (`additionalProperties: false`).

### Security

- **Secret & proxy redaction (`S06`)**: Redacted `Debug` implementations on `RuntimeConfig`, `ProxyConfig`, and `DaemonRequest` (including Web Bot Auth headers); scrubbed `PLEB_PROXY`, `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY` from child subprocesses.
- **Hardened `daemon.sock` (`S06`, `S12`)**: Mutual `peer_cred` UID verification on both daemon server and clients, `O_NOFOLLOW` + owner/mode checks on `daemon.lock` and `daemon.log`, `umask(0o077)` in `pleb daemon run`, symlink-refusing state directory cleanup, a 64-connection concurrency cap with immediate bounded error framing, and `4 MiB` `daemon.log` rotation.
- **Public-only MCP mode (`S05`)**: Added `pleb mcp --public-only` (`PLEB_MCP_PUBLIC_ONLY=1`) enforcing DNS-pinned public-IP egress on single-URL `pleb_fetch` and disabling passive `no_navigate` CDP attach and `--proxy`.
- **Pure-safe PDF parsing & worker isolation (`S13`)**: Removed the `"unsafe"` feature from `hayro-syntax` (eliminating two duplicate `fearless_simd` builds), added a cross-OS `512 MiB` parent RSS watchdog (`100 ms` polling, immediate `SIGKILL` + reap), and added a Linux (`x86_64`/`aarch64`) post-stdin `seccomp-BPF` syscall filter denying filesystem opens/mutations, sockets, `exec`, and child spawning before parsing PDF bytes.
- **Native dependency SHA-256 pinning (`S11`)**: Upgraded CEF macOS/Linux installers from SHA-1 to verified SHA-256 digests, added machine-readable `data/native-deps.json`, and enabled mirror-first Cronet downloads (`MeSH-Inc` release mirror with SHA-256 fallback).
- **Supply-chain policy (`S16`)**: Added `deny.toml` (`cargo-deny`), deterministic SPDX 2.3 SBOM generation (`scripts/generate-sbom.py`), Buildkite OIDC Cosign attestation, and exhaustive per-crate `THIRD_PARTY_NOTICES.md`.

### Added

- **Policy & release governance (`S01`–`S03`)**: `STABILITY.md`, `SECURITY.md`, `.buildkite/` multi-arch CI & signing pipeline (Tier-1: macOS `arm64`, Linux `x86_64` & `aarch64` via AlmaLinux 9 `glibc <= 2.34`), `scripts/render-homebrew-formula.py`, and `docs/31-native-deps-bump-runbook.md`.
- **Contract guarantees & snapshots (`S04`–`S05`)**: Typed `block_reason` across challenge errors, guaranteed 1-record-per-input `--jsonl` emission via compact `{"index":N,"omitted":true,...}` stubs on budget overflow, MCP `2025-11-25` default protocol support, and checked-in golden snapshots (`tests/golden/`).
- **Offline evidence verification (`S07`)**: Added `pleb evidence verify [collection]` (exits `0` intact, `8` on tamper or unsupported future schema), decoupled `extractor_version` (`"pleb-extract-e2"`), added pre-deserialization `schema_version` checks (`unsupported_schema_version`), and froze a `v0.10.0` backward-compatibility fixture.
- **Versioned site cache (`S08`)**: Upgraded `site-cache.json` to `{ schema_version: 1, entries }` with seamless upgrade from `v0.10.0`, safe fail-to-miss on future schema versions, and symlink refusal.
- **Fuzzing & conformance suites (`S09`, `S10`, `S13`)**: Added standalone `fuzz/` (`cargo-fuzz`) targets across all 6 parser boundaries, deterministic `tests/parser_fuzz_regression_tests.rs`, `tests/http1_conformance_tests.rs`, and `tests/egress_and_robots_tests.rs`.
- **Rollback-safe `pleb setup` (`S15`)**: `pleb setup` now attempts `mcp add` before destructive `mcp remove` (preserving existing working registrations on unrelated errors) and prints a plain-English summary with exact undo commands for `--hooks redirect`.

### Changed

- **Maintainable module architecture (`S15`)**: Split `src/mcp.rs` into `src/mcp/`, `src/fetch/acquire.rs` into `src/fetch/acquire/`, and extracted CLI helper modules (`src/auth_command.rs`, `src/cli_output.rs`, `src/skill_setup_command.rs`) from `src/main.rs`; renamed wave-numbered integration test files to domain names.

---

## [0.10.0] — Pre-1.0 Feature Complete Baseline

- Chromium 154 Cronet + owned pure-Rust async HTTP/1.1 (`rustls`) transport with RFC 6265bis cookie jar.
- Offscreen `CEF v6-meta` (`sandbox-v1`) and owned RFC 6455 WebSocket CDP/Kitesurf renderers (`--render cef|cdp`, passive `--no-navigate`, `--format axtree`).
- Local verifiable evidence store (`pleb evidence`) with `cite:` URIs, unit indexing, search, and diffing.
- Seven-tool stdio MCP server (`< 9,216 B` `tools/list`), Draft 2020-12 `pleb schema`, OpenAPI/PDF/structured-data/feed/transcript extraction, RFC 9421 Web Bot Auth, and multi-provider RRF search.
