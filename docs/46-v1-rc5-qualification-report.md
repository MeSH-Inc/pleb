# `pleb 1.0.0-rc.5` Pre-Release Qualification Report

**Date:** 2026-12-15  
**Prerelease Tag:** `v1.0.0-rc.5` (`c98a97e`, https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.5)  
**Delta Qualified:** Zero-waiver WebMainBench Wave 2 extraction hill-climb (`A20`–`A23`, verified at Barrier 2 on `6,220` open pages and `434` fine-subset pages in [docs/35-hillclimb-record-and-sota-comparison.md](35-hillclimb-record-and-sota-comparison.md)), BM25 stopword filtering and light inflectional stemming in `--focus` (`54cf1f1`), net-negative `src/extract/` subtraction pass (`36bfb5d`, `−55` prod LOC), plus upgraded evaluation harnesses and post-rc.5 roadmap docs (`docs/44`, `docs/45`).  
**Verified Tier-1 Targets:** `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu` (AlmaLinux 9, `glibc <= 2.34`), `aarch64-unknown-linux-gnu` (AlmaLinux 9, `glibc <= 2.34`)

---

## 1. Automated Gate Matrix

| Gate | Command / Scope | Result |
| :--- | :--- | :---: |
| Formatting | `cargo fmt --check` | PASS |
| Rustdoc (default & Cronet) | `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps [--features cronet] --locked` | PASS |
| Clippy (macOS `arm64`, Linux `aarch64`, Linux `x86_64`) | `cargo clippy --all-targets [--features cronet] --locked -- -D warnings` | PASS |
| MSRV `1.92.0` (default & Cronet) | `RUSTUP_TOOLCHAIN=1.92.0 cargo check --all-targets [--features cronet] --locked` | PASS |
| Supply Chain (`cargo-deny`) | `cargo deny check` (`advisories ok, bans ok, licenses ok, sources ok`) | PASS |
| `crates.io` Publish | `cargo publish --locked` (`358` files, `2.0 MiB` compressed `.crate`, published `pleb v1.0.0-rc.5`) | PASS |
| Full macOS Cronet Suite | `573` lib + `17` bin + `86` `cli_tests` + all 20 integration suites, `0` warnings | PASS |
| Live macOS CEF Sandbox (`v6-meta`) | `cargo test --features cronet --locked --test cef_protocol_tests -- --ignored` | PASS (`2/2`) |
| Real Linux `aarch64` Kernel Qualification (AlmaLinux 9) | `extract::pdf`, `pdf_and_data_tests` (`13`, `AUDIT_ARCH_AARCH64` `seccomp-BPF` + `/proc` RSS watchdog), `daemon_tests` (`21`, `SO_PEERCRED`), `auth_tests` (`12`), `egress_and_robots_tests` (`3`), `http1_conformance_tests` (`4`), `parser_fuzz_regression_tests` (`4`), `corpus_evaluation` (`3`) | PASS (`113/113`) |
| Real Linux `x86_64` Kernel Qualification (AlmaLinux 9) | Same full Linux suite under Rosetta `x86_64` (`AUDIT_ARCH_X86_64` `seccomp-BPF` + `/proc` RSS watchdog) | PASS (`113/113`) |
| Standing Non-Regression Gates | `ratchet=163/163 (1.000)` (plus `4` open `frontier`, corrected after release), `untyped_error_matches == 0`, MCP `--profile full` `< 12,288 B` (`11,312 B`), `--profile core` `< 4,096 B` (`2,359 B`) | PASS |
| WebMainBench Barrier 2 (`--split open`, `36bfb5d`) | `6,220` open ROUGE (`0.7323` climb, `0.6842` published, `0.6451` clean), holdout `+0.0043` `[+0.0023, +0.0064]` (`58.9%` transfer vs `+0.0073` dev), holdout tail `442 -> 383` (`-59`), open fine `434` pages `overall 0.5529 -> 0.5729` (all 6 metrics rose: `table_TEDS 0.6000`, `table_edit 0.4005`, `text_edit 0.7963`, `code_edit 0.7978`, `formula_edit 0.2701`), Scrapinghub `0.912` (`0.9115`), `0` waivers, `0` discounts, `0` holdout/vault pages opened | PASS |
| Offline SREP Retrieval & Harness Suites | `bench/task_eval/retrieval.py` (`original` `9/9`, `question` `8/9` up from `7/9`, `default_original_cli/mcp` `9/9`, `default_question_cli/mcp` `8/9`, `outline_then_sections` `9/9`, `absent`/`present` CLI+MCP `24/24`) + `22/22` Python harness unit tests (`18` `task_eval` + `4` `webmainbench`) | PASS |
| Daemon + MCP Stress Soak (60s) | `scripts/soak-daemon-mcp.sh --duration-secs 60 --pleb-bin target/release/pleb` (`2,904` CLI fetches + `726` MCP sessions = `3,630` ops, single daemon PID `79572`, `active_end=0`, RSS `19,328 -> 17,264 KiB`, `0` errors) | PASS |
| 3-Platform Homebrew Formula & Tap | `scripts/render-homebrew-formula.py` + `ruby -c` + `MeSH-Inc/homebrew-tap` `Formula/pleb.rb` (`35c7a0dd3589bf3cd0bcfcd477b6366400697fad`) | PASS |

---

## 2. AddressSanitizer + libFuzzer Campaign (7 Targets)

Executed all 7 targets on `v1.0.0-rc.5` under nightly ASan + libFuzzer (`-print_final_stats=1`):

| Fuzz Target | Duration | Executions | Exec/s | Coverage Units | Slowest Unit | Crashes / Panics |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `fuzz_html_extract` | 20 s | 72,941 | 3,473 | 2,051 | 0 s | 0 |
| `fuzz_markdown_and_data` | 20 s | 60,523 | 2,882 | 2,773 | 0 s | 0 |
| `fuzz_citation_and_cache` | 15 s | 55,978 | 3,498 | 2,172 | 0 s | 0 |
| `fuzz_feed_and_sitemap` | 10 s | 50,987 | 4,635 | 828 | 0 s | 0 |
| `fuzz_pdf_worker` | 10 s | 52,254 | 4,750 | 804 | 0 s | 0 |
| `fuzz_http1_head` | 10 s | 55,073 | 5,006 | 381 | 0 s | 0 |
| `fuzz_ws_frame` | 10 s | 46,452 | 4,222 | 46 | 0 s | 0 |
| **Total** | **95 s** | **394,208** | — | **9,055** | **0 s** | **0** |

---

## 3. Tier-1 Release Archives (`v1.0.0-rc.5`)

All 3 archives passed every stage of `scripts/test-release.sh` (SHA-256, layout, native linkage / `--max-glibc 2.34`, `cronet_enabled == true`, skill parity, HTML + PDF worker + daemon smoke, offline schema, and MCP `2025-11-25` wire bounds):

| Target | Archive | Size | Max GLIBC / Signing | SHA-256 |
| :--- | :--- | :---: | :--- | :--- |
| macOS `arm64` | `pleb-v1.0.0-rc.5-aarch64-apple-darwin.tar.gz` | 8.03 MiB (`8,417,145 B`) | Developer ID (`5APA84WTW9`), Hardened Runtime, Apple timestamp, **Apple Notarized** (`Accepted`, job `22fbfe26-f462-41a6-b8f3-efffefd4a21e`, CDHash `c8795bd71f738a56018fbe5028d98a8d028a4739`), `test-release.sh --require-notarized` PASS | `d5817a83e24cf3c042f7a8310cdd13f5651fd970df79acb3ddceac2e357afbb4` |
| Linux `aarch64` | `pleb-v1.0.0-rc.5-aarch64-unknown-linux-gnu.tar.gz` | 9.15 MiB (`9,591,239 B`) | `pleb`: `GLIBC_2.34`, `libcronet.so`: `GLIBC_2.17`, `test-release.sh --max-glibc 2.34` PASS | `578a45fe39330503a33342bce8c887a48a04bad8b03594fc7add0b2d4b3fc602` |
| Linux `x86_64` | `pleb-v1.0.0-rc.5-x86_64-unknown-linux-gnu.tar.gz` | 9.44 MiB (`9,894,932 B`) | `pleb`: `GLIBC_2.34`, `libcronet.so`: `GLIBC_2.17`, `test-release.sh --max-glibc 2.34` PASS | `b7336f5a049902d6cb25c4d2cc6d44d0b12d2cb300c184c02b95e93a0454656d` |
| Source Tag | `v1.0.0-rc.5.tar.gz` | — | GitHub annotated tag archive | `eb63eb8982370e61a4cc20c6b113597d9b89cbec95665a2b64cb02234ba852f0` |
| SBOM | `pleb-v1.0.0-rc.5.sbom.json` | 97 KiB (`98,882 B`) | SPDX 2.3 (`145` packages) | `848455b436ca8d9bd3293995adf5c5e6bd25431d3609443b960b7f01abacbbd0` |

---

## 4. Live 16-Task Unseen Public Holdout

Executed in isolated temporary state directories (`PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`): **16 / 16 PASS (100.0%)**, covering `H01`–`H15` from `docs/33` (RFC 9309 `--focus`, SQLite WAL `--section`, W3C `dummy.pdf`, Petstore OpenAPI `--outline`, Rust Blog Atom feed, GitHub API JSON, raw Markdown `STABILITY.md`, `evidence init/capture/verify`, SQLite `map --limit 5`, `example.com` `crawl --max-pages 1`, 3-URL JSONL batch, HTTP 404 exit `3`, split exit codes `6` & `8`, MCP `2025-11-25` `--public-only` full `11,312 B` & `--profile core` `2,359 B`, zero-key DuckDuckGo search) plus `H16` (`--find` present `1` match + absent `certified_absent: true`).

---

**Correction after replay.** H13 previously recorded exit 7 for the
digest mismatch. The released binary returned 8 with `digest_mismatch`
on the [original H13 input](33-v1-qualification-report.md). Both
the invalid scheme and the digest case were repeated in the
[combined rc.6 qualification](49-rc6-qualification.md). Its wire
measurements charge one compact reply line including LF. The live
search result count can vary between runs.

## 5. Original handoff for `v1.0.0` GA

**Post-release update.** The [rc.6 integration record](47-rc6-integration.md) supersedes this handoff. The release tree has 163 passing ratchet contracts and four frontier failures, including both wrapped-paragraph cases. The original report counted two frontier failures. The live MCP figures above are observations from that run. Use the measured maximum-ID response sizes in the integration record for capacity planning.

Follow the handoff checklist in [docs/44-post-rc5-engineering-roadmap.md](44-post-rc5-engineering-roadmap.md) (`G1`–`G2`: environment-independent help snapshot, max-ID MCP catalog bounds check, passive soak of installed `v1.0.0-rc.5`), then cut `v1.0.0` GA using this identical qualification, notarization, and 3-channel publication flow.
