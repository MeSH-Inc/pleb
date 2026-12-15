# `pleb 1.0.0-rc.4` Pre-Release Qualification Report

**Date:** 2026-12-15  
**Prerelease Tag:** `v1.0.0-rc.4` (`8de243a`, https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.4)  
**Delta Qualified:** 109 commits since `v1.0.0-rc.3` (including `docs/40` `only-cli/oc` adoption, `docs/41` pre-GA defaults & MCP tightening, Exa `lite` + search onboarding, 10 `xhigh` hardening rounds, and `docs/42` 4-wave extraction parser consolidation & completeness ledger).  
**Verified Tier-1 Targets:** `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu` (AlmaLinux 9, `glibc <= 2.34`), `aarch64-unknown-linux-gnu` (AlmaLinux 9, `glibc <= 2.34`)

---

## 1. Automated Gate Matrix

| Gate | Command / Scope | Result |
| :--- | :--- | :---: |
| Formatting | `cargo fmt --check` | PASS |
| Rustdoc (default & Cronet) | `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps [--features cronet] --locked` | PASS |
| Clippy (macOS `arm64`, Linux `aarch64`, Linux `x86_64`) | `cargo clippy --all-targets [--features cronet] --locked -- -D warnings` | PASS |
| MSRV `1.92.0` (macOS & Linux, default & Cronet) | `RUSTUP_TOOLCHAIN=1.92.0 cargo check --all-targets [--features cronet] --locked` (`pulldown-cmark 0.13.6`, `quick-xml 0.42.0`, `bitflags 2.11.0`) | PASS |
| Supply Chain (`cargo-deny`) | `cargo deny check` (`advisories ok, bans ok, licenses ok, sources ok`) | PASS |
| `crates.io` Publish | `cargo publish --locked` (`345` files, `2.0 MiB` compressed `.crate`, published `pleb v1.0.0-rc.4`) | PASS |
| Full macOS Cronet Suite | `572` lib + `17` bin + `86` `cli_tests` + all 20 integration suites, `0` warnings | PASS |
| Live macOS CEF Sandbox (`v6-meta`) | `cargo test --features cronet --locked --test cef_protocol_tests -- --ignored` | PASS (`2/2`) |
| Real Linux `aarch64` Kernel Qualification (AlmaLinux 9) | `extract::pdf` (`53`), `pdf_and_data_tests` (`13`, `AUDIT_ARCH_AARCH64` `seccomp-BPF` + `/proc` RSS watchdog), `daemon_tests` (`21`, `SO_PEERCRED`), `auth_tests` (`12`), `egress_and_robots_tests` (`3`), `http1_conformance_tests` (`4`), `parser_fuzz_regression_tests` (`4`), `corpus_evaluation` (`1`) | PASS (`111/111`) |
| Real Linux `x86_64` Kernel Qualification (AlmaLinux 9) | Same full Linux suite under Rosetta `x86_64` (`AUDIT_ARCH_X86_64` `seccomp-BPF` + `/proc` RSS watchdog) | PASS (`111/111`) |
| Standing Non-Regression Gates | `ratchet=154/154 (1.000)`, `untyped_error_matches == 0`, MCP `--profile full` `< 12,288 B` (`11,312 B` live / `10,357 B` catalog), `--profile core` `< 4,096 B` (`2,359 B`) | PASS |
| Offline SREP Retrieval & Harness Suites | `bench/task_eval/retrieval.py` (`original` `9/9` at `9,363` tok, `question` `7/9` at `13,723` tok, `outline_then_sections` `9/9`, `absent`/`present` CLI+MCP `24/24`) + `23/23` Python harness unit tests | PASS |
| Daemon + MCP Stress Soak (60s) | `scripts/soak-daemon-mcp.sh --duration-secs 60` (`2,748` CLI fetches + `687` MCP sessions = `3,435` ops, single daemon PID, `active_end=0`, RSS `19,344 -> 16,080 KiB`, `0` errors) | PASS |
| 3-Platform Homebrew Formula & Tap | `scripts/render-homebrew-formula.py` + `ruby -c` + `MeSH-Inc/homebrew-tap` `Formula/pleb.rb` updated & verified | PASS |

### Defects Caught & Fixed During Pre-RC4 Qualification
1. **Bare-CR (`\r`) CommonMark setext-heading panic (`f2b0ff0`):** `fuzz_citation_and_cache` uncovered a slice panic (`byte range starts at 5 but ends at 0`) on `<<\r=\r=\r=` because `pulldown-cmark` splits lines on bare `\r` per CommonMark §2.2 while `focus.rs`/`cmark.rs`/`native_markdown.rs` searched only for `\n`. Fixed across all Markdown offset-to-line-boundary helpers (`cmark::line_start_at`, `cmark::line_end_after`, monotonic `heading_boundaries`) with permanent deterministic regressions in `tests/parser_fuzz_regression_tests.rs`.
2. **Stale `9216` / `1300` MCP catalog caps in release scripts (`f2b0ff0`):** Updated `scripts/soak-daemon-mcp.sh` and `scripts/test-release.sh` to match the `12,288 B` / `1,536 B` caps frozen in `docs/41` and `tests/cli_tests/schema.rs`.

---

## 2. AddressSanitizer + libFuzzer Campaign (7 Targets)

Added `fuzz_markdown_and_data` (`fuzz/fuzz_targets/fuzz_markdown_and_data.rs`) covering `pulldown-cmark` extraction/focus/`--find`/`--offset`, `serde_json` `raw_value` JSON/NDJSON/CSV distillation, and VTT/SRT/`quick-xml` TimedText transcripts, and executed all 7 targets under nightly ASan + libFuzzer (`-print_final_stats=1`):

| Fuzz Target | Duration | Executions | Exec/s | Coverage Units | Slowest Unit | Crashes / Panics |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `fuzz_citation_and_cache` | 20 s | 74,280 | 3,537 | 2,434 | 0 s | 0 |
| `fuzz_markdown_and_data` | 20 s | 62,620 | 2,981 | 2,956 | 0 s | 0 |
| `fuzz_feed_and_sitemap` | 15 s | 74,609 | 4,663 | 1,055 | 0 s | 0 |
| `fuzz_html_extract` | 10 s | 34,732 | 3,157 | 1,256 | 0 s | 0 |
| `fuzz_pdf_worker` | 10 s | 53,554 | 4,868 | 845 | 0 s | 0 |
| `fuzz_http1_head` | 10 s | 55,653 | 5,059 | 341 | 0 s | 0 |
| `fuzz_ws_frame` | 10 s | 54,820 | 4,983 | 55 | 0 s | 0 |
| **Total** | **95 s** | **410,268** | — | **8,942** | **0 s** | **0** |

---

## 3. Tier-1 Release Archives (`v1.0.0-rc.4`)

All 3 archives passed every stage of `scripts/test-release.sh` (SHA-256, layout, native linkage / `--max-glibc 2.34`, `cronet_enabled == true`, skill parity, HTML + PDF worker + daemon smoke, offline schema, and MCP `2025-11-25` wire bounds):

| Target | Archive | Size | Max GLIBC / Signing | SHA-256 |
| :--- | :--- | :---: | :--- | :--- |
| macOS `arm64` | `pleb-v1.0.0-rc.4-aarch64-apple-darwin.tar.gz` | 8.03 MiB (`8,417,469 B`) | Developer ID (`5APA84WTW9`), Hardened Runtime, Apple timestamp, **Apple Notarized** (`Accepted`, job `5bb8f60a-c027-4218-aecf-dafc9afd8d74`, CDHash `1c5fc4855dc4492e28bf9e7ccee3828ede27da44`), `test-release.sh --require-notarized` PASS | `49e0fdc92869bb628702fa056c868e2b31a29dfd08d28fba5a5ab943d14ddc83` |
| Linux `aarch64` | `pleb-v1.0.0-rc.4-aarch64-unknown-linux-gnu.tar.gz` | 9.07 MiB | `pleb`: `GLIBC_2.34`, `libcronet.so`: `GLIBC_2.17`, `test-release.sh --max-glibc 2.34` PASS | `d80cea4c2b70162242d6ba5295e3cd2fd57e0e224c7f4bc9657ff23ab2fac44e` |
| Linux `x86_64` | `pleb-v1.0.0-rc.4-x86_64-unknown-linux-gnu.tar.gz` | 9.44 MiB (`9,895,278 B`) | `pleb`: `GLIBC_2.34`, `libcronet.so`: `GLIBC_2.17`, `test-release.sh --max-glibc 2.34` PASS | `83cb20bed2e6a5f5a9694ba91fe0c6cc53de78d829f81cbc0fc6457577e1d6ee` |
| Source Tag | `v1.0.0-rc.4.tar.gz` | — | GitHub annotated tag archive | `046cc8857b5fa9bd73f34c9312b3b3a6a1c9355ad0e18c1d102e6c00b92f7760` |
| SBOM | `pleb-v1.0.0-rc.4.sbom.json` | 97 KiB | SPDX 2.3 (`145` packages) | `2c6ead7590ee7627de34399b43619cd59b8ff87582adde3eafac1fdc6b3e8027` |

---

## 4. Live 16-Task Unseen Public Holdout

Executed in an isolated temporary state directory (`PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`): **16 / 16 PASS (100.0%)**, covering `H01`–`H15` from `docs/33` (RFC 9309 `--focus`, SQLite WAL `--section`, W3C `dummy.pdf`, Petstore OpenAPI `--outline`, Rust Blog Atom feed via `quick-xml`, GitHub API JSON via `raw_value`, raw Markdown `STABILITY.md` via `pulldown-cmark`, `evidence init/capture/verify`, SQLite `map --limit 5`, `example.com` `crawl`, 3-URL JSONL batch, HTTP 404 exit `3`, split exit codes `6` & `8`, MCP `2025-11-25` `--public-only` full `11,312 B` & `--profile core` `2,359 B`, zero-key DDG search) plus `H16` (`--find` present `1` match + absent `certified_absent: true`).

---

## 5. Remaining Step for `v1.0.0` GA

Short passive dogfood soak of installed `v1.0.0-rc.4` with zero P0/P1 regressions, followed by cutting `v1.0.0` GA using this identical qualification, signing/notarization, and 3-channel publication flow.
