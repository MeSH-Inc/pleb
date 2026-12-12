# `pleb 1.0.0-rc.1` Pre-Release Qualification Report

**Date:** 2026-12-12  
**Qualified Commit Baseline:** `7cbb1b2` (linear `main`, pre-version-bump)  
**Host Binary:** `pleb` (`--features cronet`, Chromium `154.0.8037.49`, macOS `arm64`)

---

## 1. Automated Gate Matrix

| Gate | Command / Scope | Result |
| :--- | :--- | :---: |
| Formatting | `cargo fmt --check` | PASS |
| Rustdoc (default & Cronet) | `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps [--features cronet] --locked` | PASS |
| Clippy (default & Cronet) | `cargo clippy --all-targets [--features cronet] --locked -- -D warnings` | PASS |
| MSRV `1.92.0` (default & Cronet) | `cargo +1.92.0 check --all-targets [--features cronet] --locked` | PASS |
| Supply Chain (`cargo-deny`) | `cargo deny check` (advisories, bans, licenses, sources; 6 `RUSTSEC-2026-*` advisories patched) | PASS |
| `.crate` Package Hygiene | `cargo package --list --allow-dirty` (zero `research/`, `bench/`, `fuzz/`, `lib/`, `docs/devlog.html`) | PASS |
| Full Cronet Suite | `347` lib + `9` bin + all integration suites + isolated table scaling test | PASS (0 failures) |
| Pure-Rust `http1` Suite | `cli_tests`, `corpus_evaluation`, `http1_conformance_tests`, `egress_and_robots_tests`, `parser_fuzz_regression_tests`, `auth_storage_state_tests` | PASS (0 failures) |
| Live macOS CEF Sandbox (`v6-meta`) | `cargo test --features cronet --locked --test cef_protocol_tests -- --ignored` | PASS (`2/2`) |
| Standing Non-Regression Gates | `ratchet == 1.000` (`127/127` contracts), `untyped_error_matches == 0`, `tools/list == 8,130 B < 9,216 B` | PASS |
| Cronet Mirror (`MeSH-Inc`) | GitHub release `native-cronet-154.0.8037.49` (`darwin_arm64`, `linux_amd64`, `linux_arm64` SHA-256 + `HTTP 200`) | PASS (`3/3`) |
| Daemon + MCP Soak (20s smoke) | `scripts/soak-daemon-mcp.sh --duration-secs 20` (`1,008` CLI fetches, `252` MCP sessions, `active_end=0`, RSS `19.2 -> 17.2 MiB`) | PASS |

---

## 2. Sealed 15-Task Unseen Public Holdout (`S14`)

Executed unmodified against live public URLs in an isolated temporary state directory (`PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`) with **zero `src/` tuning** on holdout outcomes.

| ID | Task | Strategy / Surface | Latency | Result | Observed Evidence |
| :---: | :--- | :--- | :---: | :---: | :--- |
| H01 | `fetch https://www.rfc-editor.org/rfc/rfc9309.html --focus "Caching"` | Cronet CLI `--focus` | 451 ms | PASS | `rc=0`, `4,024 B`, `complete` |
| H02 | `fetch https://sqlite.org/wal.html --section "How WAL Works"` | Cronet CLI `--section` | 554 ms | PASS | `rc=0`, `9,227 B`, `matched=true` |
| H03 | `fetch https://www.w3.org/WAI/ER/tests/xhtml/testfiles/resources/pdf/dummy.pdf` | Pure-safe PDF worker | 129 ms | PASS | `rc=0`, `complete`, `"Dummy PDF file"` |
| H04 | `fetch https://petstore3.swagger.io/api/v3/openapi.json --outline` | OpenAPI 3.0 projection | 460 ms | PASS | `rc=0`, `765 B` operation outline |
| H05 | `fetch https://blog.rust-lang.org/feed.xml --max-entries 5` | Atom feed digest | 127 ms | PASS | `rc=0`, `1,977 B`, `title="Rust Blog"` |
| H06 | `fetch https://api.github.com/repos/MeSH-Inc/pleb` | Structured JSON projection | 301 ms | PASS | `rc=0`, `6,576 B` |
| H07 | `fetch https://raw.githubusercontent.com/MeSH-Inc/pleb/main/STABILITY.md` | Native Markdown | 303 ms | PASS | `rc=0`, `11,353 B` |
| H08 | `evidence init/capture/read --verify-blob/verify` (`example.com` + `rfc-editor.org` Set-Cookie check) | Evidence store + offline verifier | 556 ms | PASS | `rfc-editor.org` refused `set_cookie` (`rc=6` + offline import hint); `example.com` captured (`pleb-extract-e2`, `http1`), verified `blob_verified=true`, `pleb evidence verify` `ok=true` |
| H09 | `map https://sqlite.org/ --limit 5` | RFC 9309 `map` | 736 ms | PASS | `rc=0`, `5` URLs, `stop_reason=result_limit_reached` (invalid `--max-pages` flag rejected with `rc=6` in `9 ms`) |
| H10 | `crawl https://example.com/ --depth 1 --max-pages 3` | RFC 9309 `crawl` | 160 ms | PASS | `rc=0`, `1` page, `frontier_exhausted` |
| H11 | 3-URL stdin `fetch - --jsonl` (`example.com`, `iana.org`, `sqlite.org`) | JSONL 1:1 batch | 182 ms | PASS | `rc=0`, `3/3` `ok=true` records |
| H12 | Live HTTP 404 (`rfc-editor.org/rfc/rfc999999-does-not-exist.html`) | Typed HTTP error | 298 ms | PASS | `rc=3`, `kind=http_error`, recovery `hint` present |
| H13 | Invalid scheme `ftp://` + `--expect-sha256` mismatch | Split exit codes `6` & `8` | 37 ms | PASS | `ftp://` -> `rc=6 (invalid_url)`; digest mismatch -> `rc=8 (digest_mismatch)` |
| H14 | `mcp --public-only` live `2025-11-25` session (`initialize`, `tools/list`, public fetch, `127.0.0.1` fetch, `pleb_evidence list`) | MCP `2025-11-25` + `--public-only` | 269 ms | PASS | `tools/list == 8,130 B < 9,216 B`, `structuredContent` present, `127.0.0.1` blocked |
| H15 | `search --provider duckduckgo -n 3 "RFC 9309 robots exclusion protocol"` | Zero-key search | 771 ms | PASS | `rc=0`, `3` results returned |

**Holdout Result:** **15 / 15 PASS (100.0%)**.

---

## 3. RC Soak & GA Promotion Criteria

Before promoting `v1.0.0-rc.1` to `v1.0.0`:
1. Execute Buildkite Tier-1 multi-arch qualification (`macos-arm64`, `linux-x86_64` AlmaLinux 9, `linux-aarch64` AlmaLinux 9) and verify zero regressions.
2. Run 24-hour soak via `bash scripts/soak-daemon-mcp.sh --duration-secs 86400`.
3. Complete 7-day `v1.0.0-rc.1` soak with zero unresolved P0/P1 defects, then tag `v1.0.0`, publish Buildkite-attested archives (`SHA256SUMS` + Sigstore Cosign `.bundle` + `pleb.sbom.json`), publish `pleb 1.0.0` to `crates.io`, and update `MeSH-Inc/homebrew-tap` via `scripts/render-homebrew-formula.py`.
