# `pleb 1.0.0-rc.1` Pre-Release Qualification Report

**Date:** 2026-12-12  
**Prerelease Tag:** `v1.0.0-rc.1` (https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.1)  
**Verified Tier-1 Targets:** `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu` (AlmaLinux 9, `glibc <= 2.34`), `aarch64-unknown-linux-gnu` (AlmaLinux 9, `glibc <= 2.34`)

---

## 1. Automated Gate Matrix

| Gate | Command / Scope | Result |
| :--- | :--- | :---: |
| Formatting | `cargo fmt --check` | PASS |
| Rustdoc (default & Cronet) | `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps [--features cronet] --locked` | PASS |
| Clippy (macOS `arm64`, Linux `aarch64`, Linux `x86_64`) | `cargo clippy --all-targets [--features cronet] --locked -- -D warnings` | PASS |
| MSRV `1.92.0` (macOS & Linux, default & Cronet) | `cargo +1.92.0 check --all-targets [--features cronet] --locked` | PASS |
| Supply Chain (`cargo-deny`) | `cargo deny check` (0 advisories after patching 6 `RUSTSEC-2026-*`, 0 banned crates, 0 license violations) | PASS |
| `crates.io` Packaging & Dry-Run | `cargo publish --dry-run --locked --allow-dirty` (`347` files, `1.9 MiB` compressed `.crate`, zero forbidden paths) | PASS |
| Full macOS Cronet & Pure-Rust Suites | `347` lib + `9` bin + all integration suites + isolated scaling test + pure-Rust `http1` suites | PASS (0 failures) |
| Live macOS CEF Sandbox (`v6-meta`) | `cargo test --features cronet --locked --test cef_protocol_tests -- --ignored` | PASS (`2/2`) |
| Real Linux `aarch64` Kernel Qualification (AlmaLinux 9) | `extract::pdf` (`49`), `pdf_and_data_tests` (`11`, real `seccomp-BPF` + `/proc` RSS watchdog), `daemon_tests` (`20`, `SO_PEERCRED`), `auth_tests` (`12`, `0o600`), `egress_and_robots_tests` (`3`), `http1_conformance_tests` (`4`), `parser_fuzz_regression_tests` (`4`), `corpus_evaluation` (`1`) | PASS (`104/104`) |
| Real Linux `x86_64` Kernel Qualification (AlmaLinux 9) | Same full Linux suite on `x86_64` (`AUDIT_ARCH_X86_64` `seccomp-BPF` + `/proc` RSS watchdog) | PASS (`104/104`) |
| Standing Non-Regression Gates | `ratchet == 1.000` (`127/127` contracts), `untyped_error_matches == 0`, `tools/list == 8,130 B` (max-ID `9,153 B < 9,216 B`) | PASS |
| Cronet Mirror (`MeSH-Inc`) | GitHub release `native-cronet-154.0.8037.49` (`darwin_arm64`, `linux_amd64`, `linux_arm64` SHA-256 + `HTTP 200`; verified live inside both Linux containers) | PASS (`3/3`) |
| Daemon + MCP Stress Soak (10m) | `scripts/soak-daemon-mcp.sh --duration-secs 600` (`30,620` CLI fetches + `7,655` MCP sessions = `38,275` ops, single daemon PID, `active_end=0`, RSS `19,168 -> 20,400 KiB` / `+1.2 MiB`, `0` errors) | PASS |
| 3-Platform Homebrew Formula Render | `scripts/render-homebrew-formula.py` with real `v1.0.0-rc.1` SHA-256s + `ruby -c` | PASS |

---

## 2. AddressSanitizer + libFuzzer Campaign (`S13`)

Executed with `cargo +nightly fuzz run <target> -- -max_total_time=10 -print_final_stats=1` across all 6 parser boundaries:

| Fuzz Target | Executions | Exec/s | Coverage Units | Slowest Unit | Crashes / Panics |
| :--- | :---: | :---: | :---: | :---: | :---: |
| `fuzz_http1_head` | 62,694 | 5,699 | 357 | 0 s | 0 |
| `fuzz_ws_frame` | 62,249 | 5,659 | 43 | 0 s | 0 |
| `fuzz_html_extract` | 44,374 | 4,034 | 1,173 | 0 s | 0 |
| `fuzz_feed_and_sitemap` | 57,111 | 5,191 | 933 | 0 s | 0 |
| `fuzz_citation_and_cache` | 48,060 | 4,369 | 1,321 | 0 s | 0 |
| `fuzz_pdf_worker` | 59,699 | 5,427 | 1,029 | 0 s | 0 |
| **Total** | **334,187** | — | **4,856** | **0 s** | **0** |

---

## 3. Tier-1 Release Archives (`v1.0.0-rc.1`)

All 3 archives passed every stage of `scripts/test-release.sh` (SHA-256, layout, native linkage / `--max-glibc 2.34`, `cronet_enabled == true`, skill parity, HTML + PDF worker + daemon smoke, offline schema, and MCP `2025-11-25` wire bounds):

| Target | Archive | Size | Max GLIBC / Signing | SHA-256 |
| :--- | :--- | :---: | :--- | :--- |
| macOS `arm64` | `pleb-v1.0.0-rc.1-aarch64-apple-darwin.tar.gz` | 7.60 MiB | Developer ID (`5APA84WTW9`), Hardened Runtime, Apple timestamp, **Apple Notarized** (`Accepted`, job `dda087ef-698f-4e42-841e-5f21fd540474`, CDHash `6113f2a2fd82f7474c4f60f9b66d85e03612454b`, `issues: null`) | `1ec791b1727dda15f96aeef5c134faed6494264963f21f60c443a3c1542c997e` |
| Linux `aarch64` | `pleb-v1.0.0-rc.1-aarch64-unknown-linux-gnu.tar.gz` | 8.69 MiB | `pleb`: `GLIBC_2.34`, `libcronet.so`: `GLIBC_2.17` | `e7cc5bb3a3062b02def6191ea5a01b4d208f0c54207c2d24daa59921d06e2f76` |
| Linux `x86_64` | `pleb-v1.0.0-rc.1-x86_64-unknown-linux-gnu.tar.gz` | 8.96 MiB | `pleb`: `GLIBC_2.34`, `libcronet.so`: `GLIBC_2.17` | `20085f05939d56c2e4445b8db7a2cb3ececa6e141e452768631680ec4f0cf94b` |
| SBOM | `pleb-v1.0.0-rc.1.sbom.json` | 95.3 KiB | SPDX 2.3 (`143` packages) | Attached to `v1.0.0-rc.1` |

---

## 4. Sealed 15-Task Unseen Public Holdout (`S14`)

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

## 5. Remaining Gates for `v1.0.0` GA

1. **Passive RC Dogfooding Soak:** 10-minute automated stress soak completed (`38,275` total ops, `0` errors, flat RSS `+1.2 MiB`). Passive 3-day dogfooding soak of installed `v1.0.0-rc.1` is underway (`2026-12-12` -> `2026-12-15`) with zero unresolved P0/P1 defects required before GA.
2. **GA Cut (`v1.0.0`):** Bump `Cargo.toml` / `CHANGELOG.md` to `1.0.0`, package + sign + notarize `aarch64-apple-darwin` (using saved Keychain profile `pleb-notary`) and package Linux `x86_64` & `aarch64` AlmaLinux 9 (`glibc <= 2.34`) archives, tag `v1.0.0`, publish GitHub Release (`SHA256SUMS`, `.sha256`, SPDX 2.3 SBOM), run `cargo publish --locked`, and update `MeSH-Inc/homebrew-tap` via `scripts/render-homebrew-formula.py`. *(Keyless Buildkite OIDC Sigstore Cosign bundles activate automatically once `.buildkite/pipeline.yml` queues are connected.)*
