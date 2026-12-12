# Milestone 29: `pleb 1.0.0` Foundation — Phase 0 (Charter, Crate Boundary & Buildkite Release Infrastructure)

## 1. Purpose and Program Overview

Following the SREP01–08 ergonomics climbs (culminating in Milestone 28 Wave I), `pleb` is conceptually feature-complete. Cutting an honest **`1.0.0`** release is now a dedicated stabilization, contract-freeze, security/durability, multi-architecture Buildkite distribution, and sealed-holdout verification program organized into **16 sub-projects (`S01`–`S16`) across 5 phases**:

| Phase | Sub-Projects | Goal |
| :--- | :--- | :--- |
| **Phase 0 (This Spec)** | `S01` Charter & `SECURITY.md` · `S02` Binary-Only Crate Boundary · `S03` Buildkite Multi-Arch Pipeline & AlmaLinux 9 Builder | Lock the `1.0.0` SemVer promise, hide internal Rust API/FFI leaks, and establish clean-host qualification across `macOS arm64`, `Linux x86_64`, and `Linux aarch64`. |
| **Phase 1** | `S04` CLI, Split Exit Codes (`6`/`7`/`8`), 1-Record-Per-Input JSONL & Additive-Open Schemas · `S05` MCP `2025-11-25`, `--public-only` & `< 9,216 B` Catalog Freeze | Freeze machine and human interfaces with checked-in golden snapshots and independent Draft 2020-12 validation. |
| **Phase 2** | `S06` Proxy Secret Hygiene, FS Safety & Socket Peer-Creds · `S07` Evidence Durability, `unsupported_schema_version`, Decoupled Epoch & `verify` · `S08` Vault, Cache & `--storage-state` Fidelity | Eliminate credential leaks and guarantee byte-identical `0.10 → 1.0` durable-state upgrades. |
| **Phase 3** | `S09` Owned HTTP/1.1 Qualification & `"http1"` Rename · `S10` Public Egress, RFC 9309 Strict Robots & Acquisition Matrix · `S11` `MeSH-Inc` Cronet Mirror, FFI Safety & Daemon Caps · `S12` CEF SHA-256, Live Sandbox (mac/Linux) & CDP/WBA Interop · `S13` Parser Fuzzing & PDF Watchdog + Linux `seccomp`/Landlock | Qualify all owned networking/parsers, native Chromium provenance, and cross-OS browser/PDF isolation. |
| **Phase 4** | `S14` 12–15 Task Sealed Unseen Holdout (`>= 80 SEI`, 0 Disqualifications) & 24h Soak · `S15` Targeted Hub Split (`mcp.rs`, `main.rs`, `fetch/acquire.rs`) & Setup Polish · `S16` Apple Developer ID Notarization, Buildkite OIDC Cosign/SLSA, SBOM, Docs Truth & 7-Day `v1.0.0-rc.1` Soak | Prove real-world generalization, polish high-churn hubs, sign/notarize artifacts, reconcile all docs, and soak `rc.1` before GA. |

---

## 2. Phase 0 Scope (`S01`–`S03`)

### `S01`: Stability Charter & Security Policy
- **Files:** `STABILITY.md`, `SECURITY.md`, `docs/29-v1-foundation.md`.
- **Locked decisions encoded:**
  - Binary-only `1.0` SemVer (`src/lib.rs` `#[doc(hidden)]` internal test plumbing).
  - Tier-1 prebuilt Cronet: `macOS arm64`, `Linux x86_64`, `Linux aarch64` (AlmaLinux 9 digest-pinned builder, `glibc <= 2.34`); Tier-2 source-only `macOS x86_64`; Windows explicit non-goal (WSL2).
  - Split exit codes (`6` usage/input, `7` timeout/retryable transport, `8` integrity/size/missing renderer), 1-record-per-input JSONL, additive-open output schemas, `"reqwest"` → `"http1"` rename, MCP `2025-11-25` + `--public-only`, RFC 9309 strict robots, Linux `0o600` `credentials.json`, `--hooks redirect` default with clear undo summary, targeted hub split, and 12–15 task sealed holdout (`>= 80 SEI`) + 7-day RC soak.
- **Acceptance:** `STABILITY.md` and `SECURITY.md` committed at repository root (included in crates.io tarballs and GitHub Releases).

### `S02`: Binary-Only Rust Crate Boundary
- **Files:** `src/lib.rs`, `src/transport/mod.rs`, `src/context.rs`, `tests/cli_tests/documentation.rs` (or dedicated boundary test).
- **Changes:**
  1. Rewrite `src/lib.rs` crate-level documentation to explicitly declare binary-only `1.0` SemVer (removing stale `0.1.x` stability and `reqwest` claims) and point readers to `STABILITY.md`, `pleb schema`, and `pleb mcp`.
  2. Mark all 17 top-level `pub mod` declarations in `src/lib.rs` with `#[doc(hidden)]` so `docs.rs/pleb` documents zero internal modules and `cargo-semver-checks` treats them as private test/binary plumbing.
  3. Restrict raw native FFI & internal transport implementation modules in `src/transport/mod.rs`: change `pub mod cronet;` → `mod cronet;`, `pub mod cronet_ffi;` → `mod cronet_ffi;`, and `pub mod http1;` → `pub(crate) mod http1;` (making `RuntimeContext::http_client` `pub(crate)` if no external tests call it).
  4. Mark `allow_local_page_cache_for_tests` and `allow_local_mcp_batch_for_tests` on `RuntimeConfig` (`src/context.rs`) with `#[doc(hidden)]` and clear internal-only comments (preserving all 102 `RuntimeConfig { .. }` test literals without churn while keeping them absent from public docs).
- **Acceptance:**
  - `cargo doc --no-deps --features cronet` and `cargo doc --no-deps` succeed with zero warnings and emit no public module documentation under `pleb`.
  - `cargo clippy --all-targets -- -D warnings` and `cargo clippy --all-targets --features cronet -- -D warnings` pass.
  - Full test suite passes with default and `--features cronet` profiles.

### `S03`: In-Repo Buildkite Multi-Arch Pipeline & AlmaLinux 9 Container Builder
- **Files:** `.buildkite/pipeline.yml`, `.buildkite/scripts/build-and-test.sh`, `.buildkite/scripts/release.sh`, `packaging/containers/Containerfile.linux-release`, `scripts/package-release.sh`, `scripts/test-release.sh`, `packaging/homebrew/pleb.rb`, `rust-toolchain.toml`.
- **Design:**
  - Replace EOL `docker.io/library/rust:1-bullseye` (Debian 11 LTS ended August 31, 2026) in `scripts/package-release.sh` with a pinned **AlmaLinux 9** builder (`glibc 2.34`, multi-arch `linux/amd64` + `linux/arm64`, supported through May 2032, Rust `1.92` / pinned toolchain) and update release smoke glibc ceiling to `--max-glibc 2.34` (while continuing to assert `$ORIGIN` and zero checkout paths).
  - Add `Linux aarch64` prebuilt Cronet URL/SHA-256 block to `packaging/homebrew/pleb.rb` (ready for first qualified `aarch64-unknown-linux-gnu` release).
  - Author `.buildkite/pipeline.yml` targeting self-hosted/existing queues (`macos-arm64`, `linux-x86_64`, `linux-aarch64`, and an isolated tag-only `release-signing` queue):
    - Every push to `main` (fork PRs blocked from auto-execution): `cargo fmt --check`, `cargo clippy` (default + `--features cronet`), `cargo test --locked` (default + `--features cronet`), MSRV `1.92` build check, `corpus_evaluation`, and `cargo doc` check across all 3 Tier-1 targets (Linux running inside fresh pinned AlmaLinux 9 containers).
    - Tag builds (`v*`) / manual release dispatch: build & smoke-test all 3 Tier-1 archives, run live CEF sandbox qualification on each target, sign & notarize macOS binary (Developer ID + `notarytool` on the isolated signing queue), generate Buildkite OIDC Sigstore `cosign` bundles + SLSA provenance + SPDX SBOM, and stage GitHub Release + Homebrew formula updates.
- **Acceptance:** Pipeline YAML validates cleanly, `scripts/package-release.sh` supports the AlmaLinux 9 container path on both `x86_64` and `aarch64`, and `rust-toolchain.toml` pins the declared toolchain cleanly.

---

## 3. Coordination & Standing Gates

- **Wave I2 / SREP08 Handoff:** Phase 0 touches zero files in `src/extract/` or `tests/corpus/`, develops in an isolated `git worktree` with external `CARGO_TARGET_DIR`, rebases linearly onto `main` after Wave I2 lands, and defers host `cargo install` until SREP08 completes.
- **Standing Non-Regression Gates (unchanged):** `ratchet == 1.000`, `baseline_signal_density >= 0.522`, `untyped_error_matches == 0`, `tools/list < 9,216 B` (with 1,024-byte ID), zero CAPTCHA/challenge evasion, and `tests/cli_tests/documentation.rs` green.
