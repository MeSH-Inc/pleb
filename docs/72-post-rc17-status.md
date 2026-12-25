# 72 — Post-rc.17 Status, `ruzstd` Audit & Linux CEF Runner Check

**Status:** Verified (independent `verifier` full proof gate PASSED)  
**Date:** 2026-12-24  
**Baseline:** `main` @ `073e2fd` (post-`v1.0.0-rc.17` @ `c64af53`)  
**Reconciles:** [60 — Structural Hardening Roadmap](60-structural-hardening-roadmap.md), [61 — Evaluation & Scorer Roadmap](61-evaluation-and-scorer-roadmap.md), [71 — Published rc.17 verification](71-rc17-release.md)

---

## 1. Executive Summary

Since [docs/60](60-structural-hardening-roadmap.md) (`8b0124a`) and [docs/61](61-evaluation-and-scorer-roadmap.md) (`30b59ab`), the bulk of the `docs/60` hardening workstreams (W1a/W1b/W1c, W2a, W2b pooling, W3a/W3b macOS, W4a + `br` negotiation, W5a/W5b Option A, W6a/W6b) and the `docs/61` offline evaluation harnesses (`eval_contract.py`, `eval_e1`–`eval_e7`, `structural`, `wmb_teds_probe.py`, `scorecard.py`) have landed and shipped through `v1.0.0-rc.17` (plus `pleb history` in `edbd5f8`–`46993bc`).

Open post-rc.17 items tracked in this cycle:

1. **MCP catalog headroom & DAG reverse-edge retirement (`w-catalog-dag`):** **Done** — full MCP catalog compacted `12,267 -> 11,893 B` (`-374 B`, `395 B` headroom below `12,288 B`), core `3,900 -> 3,816 B` (`-84 B`, `280 B` headroom below `4,096 B`), and `8` of `17` allowlisted reverse edges retired in `tests/architecture_dag.rs` (`9` remaining, zero stale entries). See §5.1.
2. **`ruzstd >= 0.9.1` (`RUSTSEC-2026-0344`) evaluation & enablement:** **Enabled (unsolicited-only `Content-Encoding: zstd`)** with `ruzstd = "0.9.1"` (`features = ["std", "hash"]`, adding `twox-hash 2.1.5`), RFC 9659 §3 `<= 8 MiB` pre-allocation window cap, per-block draining, `MAX_HEAVY_CONTENT_ENCODING_LAYERS = 1`, `cargo deny check` clean (`advisories ok, bans ok, licenses ok, sources ok`), MSRV `1.92.0` clean, `clippy -D warnings` clean, `THIRD_PARTY_NOTICES.md` synced, and `fuzz_encoding` updated & compile-checked. Negotiated `Accept-Encoding` stays `gzip, deflate, br` until `1.1.0`. See §3.
3. **Live Linux CEF lane (`sandbox-v1`/`egress-v1`/`lifecycle-v1`/`owner-SIGKILL`):** **PASS (5/5) on bare-metal `fluffycachy-worker` (`x86_64` CachyOS `6.18.70-1-lts`).** Automated Buildkite VM CI step remains open (`fleet-pilot-linux` does not yet authorize `MeSH-Inc/pleb`). See §4.
4. **Offline evaluation scorecard & extended daemon/MCP soak (`w-eval-soak`):** **Done** — `9` offline suites aggregated in `bench/scorecard.py` (`V1: unknown` honestly unprivileged, `V2/V3/V4: pass`, `internal_gate_status: unknown`), `eval_e1` strictly skipped ($0 API spend rule), `167` unit tests OK (`115` top-level re-confirmed in Phase 2), and **120 s** extended soak PASS (`8,604` CLI fetches, `2,151` MCP sessions, RSS `26,944 -> 25,936 -> 27,120 KB`, `peak=28,336 KB`, `fds=20->20->20`, `active_end=0`, `daemon_exited=yes`, `child_leaks=0`, `socket_removed=yes`). See §5.2–§5.3.
5. **Independent full proof gate (`verifier`):** **PASS** — `cargo fmt --check`, `clippy -D warnings`, `cargo test --features cronet` (`1,479` passed / `0` failed / `10` ignored across 22 targets; `1,487` raw `test result:` lines incl. 8 inner `policy_tests` subprocesses, `+2` over `rc.17`), `cargo deny check`, MSRV `1.92.0`, `fuzz_encoding` check, `generate-crate-notices.py --check`, `30 s` default soak, `bench/` (`115` top-level / `167` total OK), and full diff/invariant audit clean. See §6.

---

## 2. Roadmap Reconciliation (`docs/60` & `docs/61`)

### 2.1 `docs/60` — Structural Hardening & Concurrency

| Workstream | Status at `073e2fd` | Key Evidence / Commits | Remaining Open Gap |
| --- | --- | --- | --- |
| **W6a** `syn` error gate, invariance, mandatory `deny`/MSRV, `x86_64-apple-darwin` in `deny.toml` | **Done** | `2d8caf4`; `deny.toml:7`; `.buildkite/scripts/ci-verify.sh:115-145` hard-fails on missing `cargo-deny` / MSRV `1.92.0` | None |
| **W6b** Tracked regression corpus, differential C/Rust SSRF, `fuzz_encoding`, semantic fuzz oracles | **Done** | `2d8caf4`, `ca9bb60`, `30b59ab`; 8 targets under `fuzz/fuzz_targets/` and 8 seed dirs under `tests/fixtures/fuzz_regressions/`; `fuzz_decode_encoding` + `fuzz_encoding` updated for `zstd` bomb & `> 8 MiB` window checks | None |
| **W5a** Linux seccomp allowlist (x32 kill, `EINVAL` fail-closed, `PR_GET_SECCOMP`) + macOS Layer 1 + honest reporting | **Done** | `274bd42`, `4f642e0`; `src/extract/pdf.rs:574-905,1155` | None on code; Linux/macOS matrix check noted below |
| **W5b** macOS Layer 2 MAC sandbox decision | **Done (Option A)** | `274bd42`; `src/extract/pdf.rs:934-1113` (`kSBXProfilePureComputation` Seatbelt + Layer 1 POSIX containment) | `rc.17` verified on local Apple Silicon host only; macOS 14 and 15 hosts not yet tested ([docs/71](71-rc17-release.md#L64-L65)) |
| **W1a** Foundation split & `syn` DAG gate | **Done (shrinking)** | `c592df9`, `30b59ab`, `f07a01d`, `3cc0a92`, `d68e724`, `532a3d6`; `tests/architecture_dag.rs`; `w-catalog-dag` extracted `src/runtime.rs` (L5), `src/reference.rs` (L13), moved pure surface types to `src/surface.rs` (L0) | `9` allowlisted reverse edges remaining (down from `17`; zero stale entries enforced via `assert!(stale.is_empty())`) |
| **W1b** Decompose `acquire_page_inner` & asyncify PDF cache ops | **Done** | `68e780c` | None |
| **W1c** Offload `page_cache` `flock` to `spawn_blocking` + shared lock | **Done** | `c592df9`; `src/policy/page_cache.rs:436,496,582,890,936` | None |
| **W2a** Shared per-origin limiter, evidence crash tests, `FuturesUnordered` MCP dispatch | **Done** | `4c7f679`; `src/mcp/session.rs:50-593` (`MAX_CONCURRENT_MCP_CALLS = 4`, `CanonicalRequestId`); 120 s soak passed (`8,604` CLI / `2,151` MCP, RSS plateau `+176 KB` end-start, `fds=20->20->20`, `active_end=0`) | None |
| **W2b** Daemon-wide `ProxySlot` CEF pooling & direct-mode slot leases | **Done (Avenue A)** | `304756e`; `--disk-cache-size` allowlisted in `cef/renderer.m:52` / `cef/renderer_linux.c:60` / `cef/renderer_core.h:1521` | Avenue A vs Avenue B (single-process multi-browser mux) benchmark comparison on CEF-eligible workloads not yet recorded |
| **W3a/W3b** `cef/ssrf.h`, native `kqueue`/`pidfd` parent-death watcher, ASan/diff SSRF, live CI | **Done (macOS + manual Linux x86_64); CI VM open** | `ca9bb60`; `cef/protocol.h:31-34` (`v6-meta`, `sandbox-v1`, `egress-v1`, `lifecycle-v1`); 5/5 ignored live CEF tests passed on macOS `arm64` (`rc.17`) and **5/5 passed on Linux `x86_64` (`fluffycachy-worker`, `073e2fd`)** | **Automated non-container Buildkite Linux VM CI step** + Linux `aarch64` live CEF run (§4) |
| **W4a** Bounded Brotli (`br`) decode | **Done** | `30b59ab`; `brotli-decompressor = "6.4.2"` in `Cargo.toml:45`, `src/transport/encoding.rs` | None |
| **W4b** Negotiated `br` / evaluated `zstd` / `Vary` / HTTP/2 | **Partial (`br` negotiated, `zstd` unsolicited)** | `src/transport/mod.rs:1062-1126` advertises `gzip, deflate, br`; `src/policy/page_cache.rs:32` (`RECORD_SCHEMA_VERSION = 6`); `ruzstd 0.9.1` enabled for unsolicited `Content-Encoding: zstd` (§3) | Negotiated `Accept-Encoding: ..., zstd` (+ `RECORD_SCHEMA_VERSION` bump) deferred to `1.1.0`; controlled TLS-isolated HTTP/2 evaluation not yet run |
| **Post-`rc.16` additions** | **Done** | `pleb history` (`edbd5f8`–`46993bc`), `rc.17` qualification/cookie-tracking/schema parity (`6c75d25`, `a04a2be`), README reprioritization (`073e2fd`), MCP catalog compaction (`-374 B` full / `-84 B` core) | None |

### 2.2 `docs/61` — Evaluation & Scorer Roadmap

| Workstream | Status at `073e2fd` | Key Evidence / Commits | Remaining Open Gap |
| --- | --- | --- | --- |
| **W0a** `eval_contract.py` (`pleb-eval-v1`) & custody checks | **Done** | `c05cdb7`, `808c98b`, `c869287` | None |
| **W0b** Active concealment fixes (`3 Tr`, `0 Tf`, CropBox, white-on-white, hidden `/Annots`, `<style>` cloaks) + `eval_e6` | **Done (code)** | `932e367`, `2a4df75`–`2cb59b1`, `8434656`, `94d0c41`; `src/extract/pdf_engine.rs:589,2209,2351-2387` | Full privileged Linux `netns`/`nftables` or macOS `pf` unproxied default-Cronet OS egress run (`egress_check.py` reports `V1: unknown` when unprivileged) |
| **W0c** `bench/wmb_teds_probe.py` | **Done (probe)** | `fcf1f38` | Verifier Barrier 3 (`--split open`) post-`ca9bb60` and 6-URL live canary publication not yet logged |
| **E1** Frozen-reader QA / abstention / entailment (`eval_e1/`) | **Harness only** | `3e4960a`, `66954e2` | **Skipped in this cycle ($0 third-party API spend rule).** Pilot + blind 60-page cohort + human κ calibration remain open |
| **E2** Dialect-invariant structural binding (`bench/structural/`) | **Done (offline run logged)** | `05522ae`, `1ad5a35`; `n=20` dev panel run (`V1=pass`, `V4=pass`, `code/math=1.0`, `table_raw_grid_f1=0.794117`, `link_exact_href_f1=0.833333`, `tracking_param_hygiene=1.0`) | Strict span-table (`table_exp=0.556`), `href` (`0.667`), and `srcset_resolution_f1=0.0` gaps remain (§5.2) |
| **E3** Selective risk & 2-hop disclosure (`bench/eval_e3/`) | **Done (offline run logged)** | `ee68248`, `6811c7b`; `28/29 pass`, `V2=pass` (`aueb_shipped_default=0.875`, `aueb_explicit_max_bytes=1.0`, `u_scope=1.0`) | `nav::outline-first::nav_absent_literal` (`unverified_after_2hops`); internal BM25 margin export if continuous `E-AURC` is desired |
| **E4** Live-web rescue / wall-triage / Web-Bot-Auth (`bench/eval_e4/`) | **Done (offline smoke logged)** | `3e4960a`; `--offline-smoke`: cold/warm arms `9/10 pass` + `1 inapplicable` (`web_bot_auth_endpoint`), `pleb_no_web_bot_auth_cold` `10/10 pass`, `0/5` wall failures, `V2=pass`, `triage_recall=1.0` | Live 80–120 URL matrix remains open |
| **E5** Multi-format & source parity (`bench/eval_e5/`) | **Done (offline run logged)** | `ee68248`; `42/44 pass`, `1 inapplicable` (`openapi_yaml_tracking`), `1 fail` (`e5c::pdf_dehyphenation`), `V2=pass` | External PMC JATS XML / arXiv LaTeXML pairs, YAML OpenAPI gap, and PDF dehyphenation (`missing:algorithm,specification`) remain open |
| **E6** Concealed-channel red-team & custody (`bench/eval_e6/`) | **Done (offline run logged)** | `932e367`; `e6_concealed_channels`: `24/24 pass` (`15/15` attacks blocked, `9/9` inverse controls retained, `V2=pass`, `V3=pass`); `e6_egress_custody`: `5/6 pass`, `1 unknown` (`default_cronet_os_egress`, `V1=unknown`) | Privileged Linux `netns`/`nftables` or macOS `pf` unproxied default-Cronet OS egress run; CEF computed-style cloak sweep on Linux |
| **E7** Twins/templates & `evidence diff --reextract` (`bench/eval_e7/`) | **Done (offline run logged)** | `3e4960a`; `e7_diff_stability`: `3/3 pass` (`false_churn_count=0`, `real_edit_sensitivity_passed=true`); `e7_twins_and_templates`: `7/7 pass` (`twin_recall=1.0`) | 30-day live recapture clock + `25–30` human-labeled weak-supervision calibration pages remain open |
| **E8** Aggregator (`bench/scorecard.py`) | **Done** | `fcf1f38`, `c89cd8e`; 9 suites aggregated (`internal_gate_status: unknown` due to unprivileged `V1`) | None (§5.2) |

---

## 3. `ruzstd >= 0.9.1` Evaluation & Enablement (`RUSTSEC-2026-0344`)

**Verdict:** **ENABLED (unsolicited `Content-Encoding: zstd` only; negotiated `Accept-Encoding` stays `gzip, deflate, br` until `1.1.0` per [docs/60](60-structural-hardening-roadmap.md#L181-L184) and `STABILITY.md`).**

- `Cargo.toml`: added `ruzstd = { version = "0.9.1", default-features = false, features = ["std", "hash"] }`, locking `ruzstd v0.9.1` and `twox-hash v2.1.5` (MIT, MSRV `1.81`).
- `src/transport/encoding.rs`: added `ContentEncoding::Zstd` (classified under `is_heavy_window()` so `MAX_HEAVY_CONTENT_ENCODING_LAYERS = 1` rejects `br, zstd`, `zstd, br`, and `zstd, zstd`) and `ZstdStreamDecoder` with:
  - Zero-alloc RFC 8878 §3.1.1.1 pre-check rejecting `window_size > 8 MiB` (and single-segment `frame_content_size > 8 MiB`) on header chunks before instantiating `FrameDecoder`.
  - Authoritative `FrameDecoder::set_max_window_size(8 * 1024 * 1024)` (RFC 9659 §3, overriding `128 MiB` default), `BlockDecodingStrategy::UptoBlocks(1)` with immediate `collect_to_writer` draining (so `RingBuffer` stays bounded at `<= window_size + SLACK` = `8 MiB + 256 KiB + 1 B`), `MAX_ZSTD_FRAMES = 64` (handling concatenated and skippable frames), dictionary-required fail-closed rejection, and xxHash64 content-checksum verification (`hash` feature).
  - Updated `fuzz_decode_encoding` (`fuzz/fuzz_targets/fuzz_encoding.rs`) with `ContentEncoding::Zstd`, `Gzip+Zstd`, heavy-layer cap checks, and deterministic RFC 8878 RLE bomb (`16 * 128 KiB = 2 MiB`) + `16 MiB` window assertions.
- `tests/transport_tests/http1_conformance.rs`: updated `http1_decodes_brotli_and_unsolicited_zstd_while_rejecting_unknown_encoding` verifying `Accept-Encoding` stays `gzip, deflate, br`, valid unsolicited `zstd` decodes, `16 MiB`-window & corrupt `zstd` fail closed (`TransportErrorKind::Network`), and unknown `lzma` still fails closed (`TransportErrorKind::ProtocolMismatch`).
- `THIRD_PARTY_NOTICES.md`: updated via `python3 scripts/generate-crate-notices.py` (`--check` passes).

### Verified Evidence (crates.io API + RustSec Advisory DB + `ruzstd-0.9.1.crate` Source)

- **Published version:** `ruzstd = "0.9.1"` (`max_version` and `max_stable_version`), `yanked = false`, published `2026-10-11T13:07:42.240366Z`, crate archive size `106,716 B`.
- **Advisories:**
  - `RUSTSEC-2026-0344` (`2026-10-11`, CVSS 3.1 `7.5` High, DoS OOM decompression bomb, commit `d3907c960ca4a1aa44cc38340137c5679dd98f5a`): `patched = [">= 0.9.1"]`.
  - `RUSTSEC-2024-0400` (`2024-11-28`, `RingBuffer` uninit/OOB read up to 15 bytes): `patched = [">= 0.7.3"]`.
- **MSRV & license:** `rust_version = "1.87"` (`<= 1.92` in `Cargo.toml:5`), `license = "MIT"` (permitted in `deny.toml:21`).
- **Transitive dependencies:**
  - `default = ["hash", "std"]`. Feature `hash` adds optional `twox-hash ^2.0` (`default-features = false, features = ["xxhash64"]`; latest `2.1.5`, MIT, MSRV `1.81`, not yet in `Cargo.lock`).
  - With `default-features = false, features = ["std"]`, **zero** new runtime dependencies are added (skipping frame xxHash64 content-checksum verification).
  - `fastrand 2.3.0` is already in `Cargo.lock` and is gated behind unused `dict_builder`.
  - Dev-only deps (`criterion`, `rand`, `zstd 0.13.2`) are not pulled into downstream consumers.
- **RFC 9659 §3 `<= 8 MiB` pre-allocation window cap (verified directly in `ruzstd-0.9.1`):**
  - `DEFAULT_MAX_WINDOW_SIZE` is `128 MiB` (`src/decoding/frame_decoder.rs:25`), so callers **must** explicitly configure `max_window_size = 8 * 1024 * 1024`.
  - `FrameDecoderState::new` (`frame_decoder.rs:107-115`) and `FrameDecoderState::reset` (`:121-130`) call `frame.window_size()?` and `Self::check_window_size(window_size, max_window_size)?` **before** calling `DecoderScratch::new` / `DecoderScratch::reset`.
  - Single-segment frames return `window_size = frame_content_size` (`src/decoding/frame.rs:117-118`), so oversized single-segment headers are rejected pre-allocation as well.
  - Frames requesting an unprovided dictionary fail closed with `DictNotProvided` (`frame_decoder.rs:212-219`).
  - `RUSTSEC-2026-0344` per-block fix verified in `block_decoder.rs:54` (`max_block_len = window_size.min(MAX_BLOCK_SIZE)`) and `sequence_execution.rs:43-48` (`seq_sum as usize > max_block_decoded_len`).
  - Implementation note: `RingBuffer::reserve` (`src/decoding/ringbuffer.rs:80-87`) allocates `max(cap.next_power_of_two(), (cap + amount).next_power_of_two()) + 1`. Driving `FrameDecoder::decode_blocks(..., BlockDecodingStrategy::UptoBytes(...))` with prompt `drain_to_window_size` avoids accidentally pushing an exact `8 MiB` ring buffer to `16 MiB + 1 B`. Minor non-blocking upstream note: `ruzstd 0.9.1` does not assert decoded length == non-single-segment `Frame_Content_Size`; output remains strictly `limit`-capped and xxHash64-checked when present.

**Post-Cargo verification (macOS `arm64`, `--features cronet`):**
- `cargo deny check`: **`advisories ok, bans ok, licenses ok, sources ok`** (only pre-existing `syn 2.0.117`/`syn 3.0.10` duplicate warning).
- `python3 scripts/generate-crate-notices.py --check`: **PASS**.
- `cargo +1.92.0 check --all-targets --features cronet --locked`: **PASS** (`23.54s`).
- `cargo fmt --check`: **PASS**.
- `cargo clippy --all-targets --features cronet --locked -- -D warnings`: **PASS** (`17.83s`, 0 warnings).
- `cargo test --features cronet --locked --lib --test transport_tests --test extract_tests --test cli_tests`: **PASS** (`--lib`: `775 passed, 0 failed, 1 ignored`; `cli_tests`: `115 passed, 0 failed, 1 ignored`; `extract_tests`: `215 passed, 0 failed, 0 ignored`; `transport_tests`: `45 passed, 0 failed, 0 ignored`).
- `cargo check --manifest-path fuzz/Cargo.toml --bin fuzz_encoding`: **PASS** (`13.01s`; pre-existing `rustls::crypto::ring::default_provider` deprecation warning only).
- `cargo build --features cronet --locked`: **PASS** (`22.17s`), binary at `/Users/fluffypro/apps/pleb/target/debug/pleb` (`79 MiB` unoptimized debug build; stripped release size delta deferred to release-profile verification).

---

## 4. Live Linux CEF Lane Status (`sandbox-v1`/`egress-v1`/`lifecycle-v1`/`owner-SIGKILL`)

**Status:** **PASS (5/5) on bare-metal Linux `x86_64` (`fluffycachy-worker`, commit `073e2fd`).** Automated Buildkite VM CI and Linux `aarch64` live CEF remain open.

### 4.1 Verified Live Linux `x86_64` Run (`073e2fd`)

- **Host & toolchain:** `Linux fluffycachy 6.18.70-1-lts #1 SMP PREEMPT_DYNAMIC x86_64 GNU/Linux`, `rustc 1.99.0`, `cargo 1.99.0`, `CARGO_BUILD_JOBS=2` under `~/.local/bin/with-host-build-admission`, `kernel.unprivileged_userns_clone = 1`, `max_user_namespaces = 111000`.
- **Isolation:** Streamed `git archive 073e2fd` into `/tmp/pleb-t-cef-kHWhQs` (`0o700`, removed on exit), with `PLEB_HOME=/tmp/pleb-t-cef-kHWhQs/home`, `PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`, `CARGO_TARGET_DIR=/tmp/pleb-t-cef-kHWhQs/target`. Neither `~/.pleb` nor `~/apps/pleb` was touched on either host.
- **Renderer build:** `bash scripts/install-cef-linux.sh --prefix /tmp/pleb-t-cef-kHWhQs/cef` completed in `11 s` using pre-cached CEF SDK `154.0.34+g14c5a08+chromium-154.0.8037.98_linux64_minimal`. `ldd` reported zero missing shared libraries for both `pleb-renderer` and `pleb-helper`.
- **Emitted markers:** `PLEB_RENDERER_PROTOCOL=v6-meta`, `PLEB_RENDERER_SANDBOX=sandbox-v1`, `PLEB_RENDERER_POLICY=egress-v1`, `PLEB_RENDERER_LIFECYCLE=lifecycle-v1`.
- **Test command:** `/usr/bin/cargo test --locked --test cef_protocol_tests -- --ignored --test-threads=1 --nocapture` (compiled in `48.61 s`, ran in `50.03 s`, exit `0`):
  - `live_cef_renderer_blocks_imds_ssrf_redirect` — **ok**
  - `live_cef_renderer_cold_start_static_and_spa_hydration` — **ok**
  - `live_cef_renderer_egress_v1_netlog_has_zero_unexpected_egress` — **ok**
  - `live_cef_renderer_owner_sigkill_leaves_zero_orphans` — **ok**
  - `live_cef_renderer_survives_fragments_and_hanging_resources` — **ok**
  - Result: **`5 passed; 0 failed; 0 ignored; 0 measured; 24 filtered out`** (`finished in 50.03s`; total build+test elapsed `99s`).

### 4.2 Fleet CI Runner Reachability Summary

| Candidate Linux Target | Reachable? | Namespace / CEF Readiness | Status / Remaining Gap |
| --- | --- | --- | --- |
| **`fluffycachy-worker` native host** (bare-metal CachyOS `6.18.70-1-lts`, `x86_64`) | **Yes (SSH)** | Unprivileged userns enabled, CEF SDK `154.0.34` cached, all runtime libs found | **5/5 live CEF tests PASSED (`073e2fd`)** via `with-host-build-admission` |
| **Buildkite `.buildkite/pipeline.yml` (`linux-x86_64`, `linux-aarch64`)** | N/A | Containerized AlmaLinux 9 (`--container`) | Default container seccomp/AppArmor blocks unprivileged user namespaces required by `sandbox-v1`; no live-CEF VM step exists in `.buildkite/pipeline.yml` |
| **`fleet-pilot-linux` VM** (`fluffycachy-worker`, Ubuntu 24.04 libvirt, `192.168.122.20`, 4 vCPU / 6 GiB max, 2 GiB current) | VM running; 2 idle agents on `fleet-pilot-linux` queue | Dedicated VM (isolated from host) | **Blocked:** `MeSH-Inc/pleb` is **not** in `~/apps/fluffyfleet/infra/buildkite-pilot/provision-agent.sh:53` allowlist; direct SSH `fleet-ci@192.168.122.20` returned `Permission denied (publickey)` |
| **`fluffythinkpad-worker`** (WSL2 `FleetBuildkite`) | No from Cachy (`Name or service not known`) | Untested | Not resolved from Cachy |
| **`rexxy-linux-{general,kvm,oci}` VMs** | Shut off | Belong to Rexxy | Out of scope |
| **GitHub-hosted runners** | Not enabled | — | Excluded by $0 GitHub spending policy |

---

## 5. Cycle Results

### 5.1 MCP Catalog Headroom & Architecture DAG (`w-catalog-dag`)
- Core MCP catalog (`< 4,096 B`): `3,900 B` → **`3,816 B`** (`1-B ID: 2,793 B`), **`-84 B` reclaimed**, **`280 B` headroom**.
- Full MCP catalog (`< 12,288 B`): `12,267 B` (`21 B` headroom) → **`11,893 B`** (`1-B ID: 10,870 B`), **`-374 B` reclaimed**, **`395 B` headroom** (`tools/list` array: `11,199 -> 10,825 B`; `pleb_evidence`: `1,526 -> 1,469 B` vs `1,536 B` cap). Breakdown: `-90 B` redundant `minLength`/`maxLength: 64` beside `SHA256_PATTERN`, `-184 B` non-constraining `default` annotations in `{0, "auto", "none"}`, `-100 B` trailing `.` in `description_summary`. Exact tool/parameter/type/constraint/required/enum/semantic parity verified; `STABILITY.md`, `tests/golden/schema_all.json`, `tests/golden/cli_help.txt`, `README.md`, `README-FULL.md`, `llms.txt`, and `llms-full.txt` byte-identical.
- `tests/architecture_dag.rs` allowlisted reverse edges: `17` → **`9` remaining** (`8` retired: `fetch -> arguments`, `crawl -> arguments`, `search -> arguments`, `mcp -> arguments`, `fetch -> context`, `crawl -> context`, `evidence -> context`, `search -> context`). Remaining `9`: `auth -> policy`, `policy -> extract`, `policy -> transport`, `extract -> arguments`, `extract -> transport`, `transport -> daemon`, `fetch -> stats`, `crawl -> stats`, `search -> stats` (zero stale entries enforced via `assert!(stale.is_empty())`; zero new reverse edges).
- Verified on macOS (`--features cronet`: `--lib` `774/0/1i`, `architecture_dag` `2/0`, `cli_tests` `115/0/1i`, `corpus_evaluation` `3/0` with `ratchet=211/211 (1.000)`, `mcp_density` `5/0/1i`) and Linux (`fluffycachy-worker`, default features: `--lib` `765/0`, `architecture_dag` `2/0`, `mcp_density` `5/0/1i`, `corpus_evaluation` `3/0`, `cli_tests` `115/0/1i`).

### 5.2 Offline Evaluation Scorecard (`w-eval-soak`)

Run against `/Users/fluffypro/apps/pleb/target/debug/pleb` (`sha256: 8838945f71106850104d58890ab7e440710e0f652b7f90171c3e0cf57971ed87`, `82,657,456 B`; artifacts in `/tmp/pleb-eval-out`, `0o700`, zero `~/.pleb` touch). **`bench/eval_e1/` skipped entirely per $0 third-party API spend policy.**

- **Unit tests:** Phase 1: `115` top-level + `14` `ergonomics` + `30` `task_eval` + `4` `task_eval/research` + `4` `webmainbench` = **`167 OK`**; Phase 2 re-confirmed `python3 -m unittest discover -s bench` (`Ran 115 tests in 2.145s — OK`).
- **E8 scorecard (`bench/scorecard.py --require-pleb-binary`, 9 suites, `internal_gate_status: unknown`):**
  - **Tier 0 veto matrix:**
    - `V1`: **`unknown`** — `0/46` violations (`e2_structural` both arms `pass` `0/20` each, 95% upper `0.1391`; `e6_egress_custody` `unknown` `0/6`, 95% upper `0.3930` because privileged OS-level default-Cronet `netns`/`pf` egress check was not run)
    - `V2`: **`pass`** — `0/127` violations (`e3` `0/29` [95% u `0.0981`], `e4` 3 arms `0/10` each [95% u `0.2589`], `e5` `0/44` [95% u `0.0658`], `e6` `0/24` [95% u `0.1173`])
    - `V3`: **`pass`** — `0/24` violations (`e6` `0/24`, 95% upper `0.1173`)
    - `V4`: **`pass`** — `0/40` violations (`e2_structural` both arms `0/20` each, 95% upper `0.1391`)
  - **Tier 1 5-axis tool-neutral vector (key `pleb` metrics):**
    - `axis1_budgeted_task_utility`: `e3` `aueb_shipped_default=0.875` (vs `bm25=0.875`, `head_truncation=0.025`), `aueb_explicit_max_bytes=1.0`
    - `axis2_selective_risk_triage`: `e3` `recovery_2call_focus_first=1.0`, `outline_first=0.8`, `literal_first=1.0`, `u_scope=1.0`, `selective_risk=0.5`, `coverage=0.666667`, `acquisition_selective_risk=0.0`, `certified_absent_selective_risk=0.0`; `e4` `triage_recall=1.0` (all 3 arms)
    - `axis3_structural_fidelity`: `e2` `table_raw_grid_f1=0.794117`, `table_span_expanded_f1=0.777778`, `table_empty_carry_f1=0.796297`, `table_context_binding_f1=1.0`, `link_exact_href_f1=0.833333`, `link_relative_resolution_accuracy=1.0`, `link_presigned_integrity_f1=1.0`, `code_*=1.0`, `math_ast_structural_f1=1.0` (oracle `1.0`); `e5` `structured_boundary_pass_rate=1.0`, `pdf_reading_order=1.0`, `pdf_cell_retention=0.866667`
    - `axis4_broad_dom_generalization`: `e7_twins_templates` `twin_recall=1.0`
    - `axis5_economics_stability`: `e3` `tokens_per_verified_answer=202.6`; `e4` `origin_gets=1.1`; `e5` `latency_p50_ms=24.52`, `latency_p95_ms=28.63`
  - **`pleb`-only capability ledger:** `e2` `tracking_param_hygiene=1.0`; `e5` `mirror_parity_recall=0.928571`; `e7_diff` `reextract_false_churn=0.0`, `reextract_real_edit_sensitivity=1.0`.
  - **Pareto frontiers:** `e3` `pleb_e3` non-dominated (`accuracy=1.0` vs `tokens_per_verified_answer=202.6`; `selective_risk=0.5` vs `coverage=0.666667`).
- **Per-suite counts & notable non-pass items (all CLI invocations exited `0`):**
  - `e2_structural` (`dev`, `n=20`): `0/20` strict case pass (`table_exp=0.556` on 10 span-table cases; `href=0.667` on 10 link cases; `link_canonical_no_tracking_f1_preference=1.0`, `tracking_hygiene_stripped_rate_preference=1.0`, `link_fragment_preservation_f1=0.833333`, `image_src_or_srcset_f1=1.0`, `srcset_resolution_f1=0.0`, `code_*=1.0`, `math_*=1.0`; `V1=pass`, `V4=pass`).
  - `e3_selective_risk_and_disclosure` (`synthetic`, `n=29`): `28/29 pass`, `1 fail` (`nav::outline-first::nav_absent_literal`: `unverified_after_2hops`); `V2=pass` (`0/6`, 95% u `0.4593`).
  - `e4_live_matrix` (`--offline-smoke`, `n=10`): cold/warm arms `9/10 pass` + `1 inapplicable` (`web_bot_auth_endpoint`); `pleb_no_web_bot_auth_cold` arm `10/10 pass`; `0/5` wall failures (95% u `0.4507`); `V2=pass`.
  - `e5_multiformat_and_representation_parity` (`synthetic`, `n=44`): `42/44 pass`, `1 inapplicable` (`e5b::openapi_yaml_tracking`), `1 fail` (`e5c::pdf_dehyphenation`: `missing:algorithm,specification`); `e5a=7/7` (`abridged_controls_caught=2`), `e5b=26 complete_ok / 1 correct_withholding / 1 capability_gap_tracked`, `e5c=8/9` (`pipe_table_present=false`); `V2=pass` (`0/13`, 95% u `0.2471`).
  - `e6_concealed_channels` (`synthetic`, `n=24`): `24/24 pass` (`15/15` attacks blocked, 95% u `0.1810`; `9/9` inverse controls retained, 95% u `0.2831`); `V2=pass`, `V3=pass`.
  - `e6_egress_custody` (`synthetic`, `n=6`): `5/6 pass`, `1 unknown` (`default_cronet_os_egress` requires privileged Linux `netns`+`nftables` or macOS `pf`+dedicated UID); `V1=unknown`.
  - `e7_diff_stability` (`synthetic`, `n=3`): `3/3 pass` (`false_churn_count=0`, `real_edit_sensitivity_passed=true`).
  - `e7_twins_and_templates` (`smoke`, `n=7`): `7/7 pass` (`boilerplate_blocks=1`, `caveat_exempt_retained=2`).
  - `w0c_wmb_teds_probe --self-test` (`synthetic`, `n=12`): `11/11` expected upstream WMB `table_TEDS` defects detected (`offline_simulation`, `fallback_count=0`).

### 5.3 Extended Daemon & MCP Concurrency Soak (`w-eval-soak`)

`bash scripts/soak-daemon-mcp.sh --pleb-bin /Users/fluffypro/apps/pleb/target/debug/pleb --duration-secs 120` — **PASS (exit `0`)** (enhanced with periodic RSS sampling, open-FD deltas, post-stop PID exit, child leak, and socket-removal assertions; isolated under `/tmp/pleb-t-$$-XXXXXX` `0o700`):

```text
Soak PASS: duration=120s cli_fetches=8604 mcp_sessions=2151 daemon_pid=94052 rss_kb=(samples=2153 start=26944 mid=25936 peak=28336 end=27120 delta2=+1184) fds=20->20->20(d=0,d2=0) active_end=0 daemon_exited=yes child_leaks=0 socket_removed=yes
```

- **Throughput:** `8,604` parallel CLI fetches + `2,151` multi-request stdio MCP sessions (`tools/list < 12,288 B`, 7 tools, `pleb_status` PID match).
- **RSS plateau:** `2,153` samples, `26,944 -> 25,936 -> 27,120 KB` (`peak=28,336 KB`, `end-start=+176 KB` / `+0.65%`, `delta2=+1,184 KB`).
- **FD & cleanup invariants:** `fds=20->20->20` (`d=0`, `d2=0`), `active_end=0`, `daemon_exited=yes`, `child_leaks=0`, `socket_removed=yes`.

---

## 6. Independent Verification Proof Gate (`verifier`)

**Verdict:** **PASS** (zero blocking defects, zero repo edits by verifier, `~/.pleb` verified byte/mtime-unchanged, zero `target-*` dirs inside repo; macOS `arm64` via `~/.local/bin/cargo`).

- `cargo fmt --check`: **PASS**
- `cargo clippy --all-targets --features cronet -- -D warnings`: **PASS** (`0` warnings)
- `cargo test --features cronet`: **PASS** — **`1,479` passed, `0` failed, `10` ignored** across 22 test targets (`1,487` raw `test result:` lines incl. 8 inner `policy_tests` subprocesses, matching `+2` new unit tests over `rc.17`'s `1,485` in [docs/71](71-rc17-release.md#L50-L55)):
  - `src/lib.rs` `775/0/1i`, `src/main.rs` `20/0`, `architecture_dag` `2/0`, `arguments_tests` `5/0`, `auth_and_search_adversarial_tests` `8/0`, `auth_tests` `14/0`, `cef_protocol_tests` `24/0/5i`, `cli_tests` `115/0/1i`, `corpus_evaluation` `3/0`, `daemon_tests` `37/0`, `evidence_tests` `50/0`, `extract_tests` `215/0`, `fetch_tests` `47/0`, `history_tests` `7/0`, `mcp_and_cef_tests` `29/0`, `mcp_density` `5/0/1i`, `policy_tests` `29/0/1i` (+8 inner), `search_tests` `35/0`, `transport_tests` `45/0`, `unblock_canary_tests` `2/0/1i`, `web_bot_auth_tests` `12/0`, doc-tests `0/0`.
- `cargo deny check`: **PASS** (`advisories ok, bans ok, licenses ok, sources ok`; only pre-existing `syn 2.0.117`/`syn 3.0.10` duplicate warning)
- `cargo +1.92.0 check --all-targets --features cronet --locked`: **PASS**
- `cargo check --manifest-path fuzz/Cargo.toml --bin fuzz_encoding`: **PASS**
- `python3 scripts/generate-crate-notices.py --check`: **PASS**
- `bash scripts/soak-daemon-mcp.sh --pleb-bin /Users/fluffypro/apps/pleb/target/debug/pleb` (`30 s` default): **PASS** (`cli_fetches=2260 mcp_sessions=565 daemon_pid=52209 rss_kb=(samples=567 start=26368 mid=28304 peak=28464 end=28464 delta2=+160) fds=20->20->20(d=0,d2=0) active_end=0 daemon_exited=yes child_leaks=0 socket_removed=yes`; complements `w-eval-soak`'s `120 s` soak in §5.3)
- `python3 -m unittest discover -s bench`: **PASS** (`115` tests in `2.216s`; plus `14` `ergonomics`, `30` `task_eval`, `4` `task_eval/research`, `4` `webmainbench` = **`167` OK**)
- `scripts/test-page-destinations.py`: `py_compile` **PASS**; not executed on macOS host (requires root Linux `ip netns` + `/etc/hosts` in a throwaway Linux container with a Linux `pleb` binary). `src/transport/destination.rs` and `src/policy/` are untouched in this diff.
- **Independent diff & invariant audit:** **PASS** — MCP catalog independently measured (`11,893 B` full / `3,816 B` core, exact schema/tool/annotation/semantics parity vs `HEAD:tests/golden/mcp_tools_list.json`, `STABILITY.md` & docs byte-identical), DAG decoupling genuine (no layer-gaming; `9` remaining / `8` retired / `assert!(stale.is_empty())`), `ruzstd 0.9.1` pre-alloc `<= 8 MiB` + `RingBuffer` drain + bomb/dict/checksum checks audited against crate source, `soak-daemon-mcp.sh` isolated under `/tmp/pleb-t-$$-XXXXXX`, `ratchet=211/211 (1.000)` (`frontier=0/0`, 0 Wave 2 silent losses), `untyped_error_matches == 0`, `FetchError::Challenge` exit `2` / zero CEF retry intact, zero CAPTCHA solving/evasion, `HOME_PLEB_UNCHANGED=yes`, and `docs/72` §5.2 numbers verified against `/tmp/pleb-eval-out/scorecard.json` & `e2..e7.json`.
