# 60 — Structural Hardening & Concurrency Roadmap

**Date:** 2026-12-19  
**Baseline:** `main` @ `8b0124a` (post-`v1.0.0-rc.10`, ~152k Rust LOC under `src/` + ~4.6k C/Obj-C/JS LOC under `cef/`)  
**Audit provenance:** Independently audited against `8b0124a` by Astra 6.3 (`xhigh`) and Opus 5.5 (`xhigh`) and reconciled below.  
**Supersedes remaining open items from:** [44 — Engineering roadmap after rc.5](44-post-rc5-engineering-roadmap.md) (§6–§8, §10 fuzzing)  
**Compatibility envelope:** [STABILITY.md](../STABILITY.md) and [SECURITY.md](../SECURITY.md)

---

## 1. Purpose & Reconciled Baseline

Between `rc.5` and `8b0124a`, `pleb` closed several items from [docs/44](44-post-rc5-engineering-roadmap.md): MCP `notifications/cancelled` and `ping` preemption (`src/mcp/session.rs`), `FetchError` advice unification (`92660c5`), `AcquireRequest` grouping on `acquire_page`, partial module cleanup (`src/lib.rs:59`, `src/policy/mod.rs:32`, `src/context.rs:149-155`), focus/claim subtraction after blind ablations ([docs/56](56-real-page-focus-ablation.md), [docs/57](57-real-page-claim-conflict-test.md)), and initial semantic fuzz oracles in `fuzz_citation_and_cache.rs` (`CitationHandle` round-trip + `HttpCacheEvidence::merge_hop` monotonicity), `fuzz_html_extract.rs` (concealed-content non-leakage), and `fuzz_markdown_and_data.rs` (`assert_find_soundness`).

Six structural areas remain underengineered relative to their load-bearing importance to correctness, security, and latency:

1. **W1 — Core acquisition transitions, module boundaries & `page_cache` async lock offloading** (`src/fetch/acquire/mod.rs`, cross-layer cycles across `src/`, blocking `flock` on async threads in `src/policy/page_cache.rs`).
2. **W2 — Bounded concurrency for MCP sessions & CEF rendering** (`src/mcp/session.rs` serial tool dispatch + shared per-origin politeness; daemon-unified CEF slot pooling & direct-mode slot leases).
3. **W3 — CEF owner-death verification, native boundary hardening & live CI** (`cef/protocol.h`, `cef/renderer_core.h`, `cef/browser_environment.h`, `tests/cef_protocol_tests.rs`, `.buildkite/scripts/ci-verify.sh`).
4. **W4 — `http1` custody-path compression (`br`/`zstd`) & controlled HTTP/2 evaluation** (`src/transport/http1.rs`, `src/transport/encoding.rs`, `src/policy/page_cache.rs`).
5. **W5 — Tier-1 PDF worker sandbox hardening on both Linux and macOS** (`src/extract/pdf.rs`, `SECURITY.md`, packaging/notarization).
6. **W6 — AST error-typing gate, differential C/Rust SSRF testing, mandatory CI checks & remaining semantic fuzzing** (`tests/daemon_tests.rs`, `fuzz/fuzz_targets/`, `.buildkite/scripts/ci-verify.sh`).

### SemVer & Release Placement (`STABILITY.md`)

`Cargo.toml` is still `1.0.0-rc.10`. Below, **`1.0.x`** means **post-GA `1.0.x` patches** (do not inject large custody refactors into pre-GA `rc.11` unless a reproduced release blocker requires it):

- **Safe for post-GA `1.0.x` patches (pure internal hardening / bug fixes preserving public contracts):**
  - W6a (AST gate + behavioral error invariance + mandatory `cargo deny`/MSRV CI checks) and W6b (independent semantic fuzzing + differential SSRF fix + tracked regression corpus).
  - W5 Linux seccomp allowlist / x32 / `EINVAL` fail-closed fix + macOS Layer 1 containment (and Option A if verified single-binary).
  - W1a, W1b, W1c (internal module boundaries, acquisition transition extraction, `page_cache` `spawn_blocking`/shared-lock offloading).
  - W3 (owner-death measurement + native lifecycle fix + capability revision + live CI lane; private IPC changes are permitted in patches under `STABILITY.md`).
  - W4a (decoding **unsolicited** `br` responses under bounded decoder memory caps, after encoding fuzzing lands).
- **Target `1.1.0` minor (observable runtime, wire, config, or distribution changes):**
  - W4b (advertising `br` / `zstd` in `Accept-Encoding` + `page_cache` `Vary: Accept-Encoding` compatibility).
  - W2a (concurrent MCP `tools/call` dispatch + shared per-origin politeness limiter) and W2b (daemon-wide multi-slot CEF pool + configurable slot/cache budget).
  - W5 Option B if adopted (packaged App-Sandboxed `pleb-pdf-worker` helper binary across release archives and Homebrew).

---

## 2. Sequenced Execution Order

| Order | Workstream | Release Target | Dependencies | Primary Exit Signal |
| :---: | :--- | :---: | :--- | :--- |
| 1 | **W6a + CI Prereqs** `syn`-based error gate, behavioral invariance, mandatory `deny`/MSRV, `x86_64-apple-darwin` in `deny.toml` | `1.0.x` | None | `syn` visitor covers all production code past inline `#[cfg(test)]` items; error-message mutation preserves exit/kind/retry; CI fails closed if `cargo-deny` or MSRV toolchain missing |
| 2 | **W6b (Core)** Tracked regression seed corpus + differential C/Rust SSRF fix + corrected oracles + encoding fuzzer | `1.0.x` | W6a | C & Rust SSRF predicates agree differentially; tracked non-empty regression seeds replay in `cargo test`; encoding fuzzer + corrected PDF/HTTP/WS/sitemap/cache oracles pass |
| 3 | **W5a** Linux seccomp allowlist (x32 + `io_uring` + `EINVAL` fail-closed) + macOS Layer 1 + sandbox status reporting | `1.0.x` | None (parallel) | Linux allowlist blocks `io_uring`/x32/path mutations and fails closed on `EINVAL`; macOS Layer 1 tested with independent positive/negative probes; `pleb status`/`doctor` & `SECURITY.md` report actual posture |
| 4 | **W1a + W1c** Split `context.rs` foundation, extract leaf/observation modules (`H1`/`H2`), `syn` DAG gate, offload `page_cache` `flock` | `1.0.x` | W6a | Explicit module DAG enforced by `syn` test with documented shrinking exception table; `page_cache` lookups run in `spawn_blocking` under shared read locks |
| 5 | **W3b (Baseline) → W3a** Measure owner-`SIGKILL` & stand up live CEF CI lane (VM for Linux), then fix lifecycle/capability markers if warranted | `1.0.x` | None (parallel with W1) | Measured idle & mid-render orphan lifetime on macOS & Linux; live `sandbox-v1`/`egress-v1` CI runs without silent skips; if watchdog needed, `kqueue`/`pidfd` signals main-thread CEF close + capability bump |
| 6 | **W1b** Extract pure acquisition transition helpers + collapse `fetch/acquire/` arg bloat (`A1`/`A2`) | `1.0.x` | W1a | Behavior-preserving transition helpers characterized on real control flow (rewrites, 304 fallback, mirror discovery, post-extraction PDF admission); 0 `too_many_arguments` in `src/fetch/acquire/` |
| 7 | **W5b** macOS Layer 2 MAC sandbox decision (`kSBXProfilePureComputation` vs packaged `pleb-pdf-worker` helper) | `1.0.x` / `1.1.0` | W5a | Packaging/notarization feasibility verified end-to-end; independent MAC negative test (`EPERM`/`EACCES`, distinct from `EMFILE`) passes on Tier-1 macOS |
| 8 | **W4a → W4b** Unsolicited `br` decode (`1.0.x`), then negotiated `br`/`zstd` (`1.1.0`) with explicit window caps & `Vary` handling | `1.0.x` / `1.1.0` | W6b (encoding fuzzer), W6a (mandatory `deny`/MSRV) | Explicit decoder window caps (Zstd ≤ 8 MiB, Brotli ≤ 16 MiB, max 1 `br`/`zstd` layer) + peak-memory bomb test; RFC 9111 `Vary: Accept-Encoding` reconciled |
| 9 | **W2a** Runtime/daemon per-origin limiter + evidence crash-consistency tests + single-task `FuturesUnordered` MCP concurrency | `1.1.0` | W1c (recommended), evidence crash tests | Concurrent read-only MCP calls overlap while enforcing shared per-origin politeness & `Crawl-delay`; atomic cancel-vs-commit boundary; soak & cancellation tests migrated to ID correlation |
| 10 | **W2b** Daemon-wide `ProxySlot` CEF pooling + direct-mode slot leases + configurable disk-cache flag | `1.1.0` | W3 (capability bump + live CI) | Daemon-wide CEF admission caps aggregate processes & disk cache; direct-mode `try_acquire_private_lock` prevents SingletonLock collisions; benchmarked on CEF-eligible anonymous workloads |

---

## 3. Workstream Specifications

### W1 — Core Acquisition Transitions, Module Boundaries & `page_cache` Lock Offloading

#### Problem at `8b0124a`
- `acquire_page_inner` ([src/fetch/acquire/mod.rs](../src/fetch/acquire/mod.rs#L496-L1962)) spans ~1,466 lines interleaving cache lookup, site-cache learning, digest replay, raw-source/feed/mirror discovery, `robots.txt`, HTTP/1.1 fallback, 304 revalidation, meta-refresh, response classification, CEF/CDP escalation, and cache admission. `try_daemon_digest_lookup` takes 19 arguments (12 of which are fields of or derived from `AcquireRequest`), and `maybe_store_daemon_digest` takes 12.
- Production cross-layer cycles span most of `src/`:
  - `transport ↔ daemon` (`src/transport/mod.rs:996`, `src/transport/cef.rs:382` ↔ `src/daemon/client.rs:20-24`).
  - `transport ↔ auth` (`src/auth.rs:360` ↔ 22 `crate::auth` references in `src/transport/`).
  - `transport -> policy::page_cache` (`src/transport/mod.rs:21,158,180,183`) and `transport -> fetch` (`src/transport/cronet.rs:356`).
  - `policy -> transport` (`src/policy/robots.rs:5`, `classify.rs:2`, `page_cache.rs:11`) and `policy -> extract/search` (`page_cache.rs:86,115,535`, `classify.rs:1,772,987`).
  - `extract -> fetch/transport` (`src/extract/pdf.rs:14-15`, `src/extract/mod.rs:1197,1557`, `src/extract/openapi.rs:119,217`).
  - `daemon -> fetch` (`src/daemon/client.rs:922`, `src/daemon/server.rs:1038`) and `fetch -> evidence` (`src/fetch/representation.rs:10`).
  - Lower layers (`policy`, `auth`, `stats`, `search`) → `src/context.rs`, which conflates private-filesystem/lock primitives with `RuntimeContext`.
- **High-leverage async bottleneck:** Every `page_cache` lookup and store acquires one global exclusive blocking `flock` inline on Tokio async threads ([src/policy/page_cache.rs:740,929](../src/policy/page_cache.rs#L740)) held across SHA-256 verification, LRU directory scans, and `fsync`.

#### Concrete Plan
1. **W1a — Foundation split, observation/policy separation & `syn` DAG gate (`H1`/`H2`):**
   - Split `src/context.rs` into a pure foundation module (`src/fs_private.rs` or `src/state_fs.rs`: private dir/lock/atomic-write/tag helpers) vs `RuntimeContext`.
   - Extract leaf modules with zero upward imports: `src/calendar.rs` (UTC civil-date math shared by `search`, `page_cache`, `data`, `stats`), `src/http_evidence.rs` (bounded `HttpCacheEvidence` header capture + pure monotonic multi-hop reduction with explicit receipt clock), and low-level shared value types (`LinkPriority`, `ContentOutcome`, `ProjectionUnitStart`, pure URL/signed-param predicates).
   - Keep **three independent custody owners** over the shared observations — never collapse them into one `cacheable` boolean:
     1. `page_cache`: freshness, `Vary`, revision, generation, RFC 9111 + `Set-Cookie` + signed-URL disk admission.
     2. `evidence`: public-capture provenance, ordered first refusal, and ephemeral public-egress attestation (never fabricated across serde round trips).
     3. `fetch/acquire/cache.rs`: explicit digest-pinned RAM-only daemon replay (which deliberately permits eligible private/cookie-setting responses while refusing any-hop `no-store` per `src/fetch/acquire/cache.rs:730-775` and `tests/daemon_tests.rs:1923-1958`).
   - Preserve early per-hop redirect stop decisions (`src/transport/mod.rs:98-102,163-189,1454-1472`, `src/transport/cronet.rs:786-805`) and borrowed `ParsedHtml` reuse in `classify.rs`.
   - Enforce an explicit module dependency graph covering **all** top-level modules (`foundation`, `auth`, `policy`, `extract`, `transport`, `daemon`, `fetch`, `crawl`, `evidence`, `search`, `stats`, `context`, `mcp`, `cli`) using a `syn` 2 dev-dependency AST test with a measured, shrinking allowlist of explicitly justified exceptions (failing CI on any new reverse edge).
2. **W1b — Behavior-preserving acquisition transition extraction (`A1`/`A2`):**
   - Do **not** force a synthetic 5-stage linear pipeline that alters real control flow. Model the actual transitions explicitly:
     - Pre-acquisition raw-source and feed rewrites (`src/fetch/mod.rs:1823-1891,1983-2027`).
     - Fresh cache / digest-buffer replay vs conditional 304 revalidation (which can fall back to unconditional HTTP on revision/eviction race at `acquire/mod.rs:1138-1175`).
     - Primary HTTP (`Cronet` / `http1` fallback), meta-refresh following, binary/PDF short-circuit (preserving post-extraction PDF cache admission in the caller at `src/fetch/mod.rs`).
     - Post-HTTP Markdown mirror discovery (`acquire/mod.rs:1626-1668`), response classification, terminal challenge stop, and CEF/CDP escalation.
   - Pass `&AcquireRequest` + a compact derived `CacheLookupContext` to `try_daemon_digest_lookup` and `maybe_store_daemon_digest` instead of duplicating a parallel `AcquisitionPlanInput`, driving `too_many_arguments` to `0` inside `src/fetch/acquire/` without out-of-scope signature churn in unrelated modules.
3. **W1c — Offload `page_cache` `flock` off async Tokio threads:**
   - Move `page_cache` disk lookup and commit I/O into `tokio::task::spawn_blocking`.
   - Use `acquire_private_lock_shared` (`src/context.rs:309`) for read-only lookups (upgrading to exclusive lock only on corrupt-entry unlink or write commit) while preserving generation/revision race checks.
4. **Workspace-crate split (deferred evaluation):**
   - Evaluate extracting internal crates (`pleb-core` / `pleb-extract`) only after the `syn` DAG and private foundation modules are green, weighing enforceable compiler boundaries and reduced trusted interfaces against multi-crate `crates.io` publication overhead (independent of compile latency or SDK plans).

#### Verification Gates
- Paired characterization tests covering custody/replay/escalation precedence and multi-hop monotonic merges before moving code; preserve `FetchAttemptTrace` parity (`page-cache/` and `site-cache.json` are Disposable per `STABILITY.md`, so key parity serves as a refactor check rather than a permanent freeze).
- `syn` DAG test passes and fails on an injected reverse import.
- Async concurrency test verifies slow `page_cache` disk I/O does not stall concurrent Tokio tasks.

---

### W2 — Bounded Concurrency for MCP Sessions & CEF Rendering

#### Problem at `8b0124a`
- `src/mcp/session.rs` (`dispatch()`) runs strictly one `tools/call` at a time from a serial `VecDeque`. Parallel tool calls emitted in a single agent turn execute sequentially.
- Per-origin politeness (`Semaphore(2)` in `src/fetch/batch.rs:553,598-600`, 4-wide search-read at `batch.rs:722`, and `robots.txt` `Crawl-delay` spacing in `src/crawl.rs:409,649,686-690`) is currently scoped per invocation — so naive MCP concurrency would multiply per-origin request rates by `N`. (`MAX_CONCURRENT_CONNECTIONS = 64` in `src/daemon/server.rs:28` caps daemon socket accepts, not origin concurrency.)
- `CefRenderer` (`src/transport/cef.rs:256`) serializes renders behind one `AsyncMutex<Option<DaemonProcess>>`, while the daemon owns up to `MAX_PROXY_SLOTS = 4` independent `ProxySlot`s (`src/daemon/server.rs:27,343-366`), direct-mode `--no-daemon` processes share `cef-cache/` without cross-process slot leases, and `disk-cache-size=134217728` is hardcoded in `cef/renderer_core.h:1453` (argv allowlists in `cef/renderer.m:30-43` and `cef/renderer_linux.c:35-48` drop extra flags).

#### Concrete Plan
1. **W2a — Shared per-origin politeness, evidence crash-consistency & single-task `FuturesUnordered` MCP concurrency:**
   - **Prerequisites:**
     - **Shared per-origin limiter & `Crawl-delay` clock:** Own a per-origin concurrency semaphore and next-allowed-request timestamp in `RuntimeContext` (and daemon-wide in `daemon.sock`) shared by `batch`, `crawl`, search-read, and MCP so concurrent tool calls never exceed declared `Crawl-delay` or per-origin politeness ceilings.
     - **Evidence crash-consistency tests ([docs/44 §5](44-post-rc5-engineering-roadmap.md#L151)):** Add interruption characterization tests across sequence advance, blob sync, snapshot sync, manifest replacement, and post-manifest delete unlink (building on `src/evidence/tests.rs:905`), proving idempotent recovery before enabling concurrent MCP calls.
   - **Single-task `FuturesUnordered` dispatcher (preferred over independently spawned `JoinSet` tasks):**
     - Own up to `MAX_CONCURRENT_MCP_CALLS` (default chosen from measured fan-out, memory, and cancellation latency rather than an unmeasured constant) active tool futures directly inside the dispatcher task via `FuturesUnordered` + exact JSON-RPC `CanonicalRequestId` map (numeric `2` ≠ string `"2"`; reject duplicate in-flight IDs with `-32600`).
     - **Atomic cancel-vs-commit boundary:** Keep drop-to-cancel ownership in one authority, and define an explicit atomic transition (`Cancellable -> Committed`) for mutating MCP evidence actions (`Capture` and `Delete` — the only two mutating variants in `EvidenceActionKind`, `src/mcp/plan.rs:185-193`; `init`, `import`, and `verify` remain CLI-only). Once a mutation enters its `spawn_blocking` commit phase, cancellation can no longer suppress the reply; the dispatcher delivers the actual committed outcome.
     - **Collection mutation ordering without blocking network I/O:** Do *not* hold an async mutex across `Capture`'s network fetch (the store already serializes collection mutations across processes with blocking `flock` at `src/evidence/store/directory.rs:121-128`). Assign explicit admission ordering and document read-after-write visibility for same-collection `Capture`/`Delete` vs `Read`/`List`.
     - **Protocol control & ordering compatibility:** Keep `initialize` strictly serialized before tool calls; service `ping` immediately. Explicitly decide and document relaxed out-of-order completion for concurrent `tools/call` (optionally supporting an ordered-reply mode if needed for piped tooling), and migrate `scripts/soak-daemon-mcp.sh:146` (currently asserting `[1, 2, 3, 4]` with `pleb_status` behind `pleb_fetch`) and `tests/mcp_and_cef_tests/cancellation.rs` (`tools/list` completion barrier) to ID correlation. Preserve ordinary EOF draining of all accepted active + queued requests.
2. **W2b — Daemon-wide `ProxySlot` CEF pooling, direct-mode leases & measured mux comparison:**
   - **Unified daemon pool:** Instead of building a second pool inside `CefRenderer`, reuse the daemon's existing `ProxySlot` pool (`src/daemon/server.rs:236-390` — which already provides keys, in-flight leases, LRU eviction, and `init_lock`) keyed by `(proxy_key, slot_idx)` behind a **daemon-wide** CEF concurrency semaphore (e.g., global max 2–4 renderers across *all* proxy keys, not `2 × 4 = 8`), with idle reaping of slots `> 0` and accurate `cef_renderers_alive` reporting.
   - **Direct-mode cross-process slot leases:** For `--no-daemon` processes (e.g., multiple MCP harnesses), lease `cef-cache/<proxy_key>/slot-<k>` via `try_acquire_private_lock` (`src/context.rs:315`) so separate processes never collide on Chromium's SingletonLock.
   - **Configurable native disk-cache budget + capability marker:** Allowlist `--disk-cache-size=<bytes>` in `cef/renderer.m:30-43` and `cef/renderer_linux.c:35-48`, honor it in `cef/renderer_core.h:1453` (clamped to safe bounds), split aggregate disk budget across active slots to preserve the documented ceiling in `SECURITY.md` §3.1, and bump a CEF capability marker (`cef/protocol.h:12-14`) so probes recognize updated renderers.
   - **Fair Avenue A vs Avenue B evaluation on CEF-eligible workloads:** Public MCP batches, public crawls, and evidence captures explicitly forbid CEF (`src/fetch/acquire/mod.rs:584-587`). Benchmark **only CEF-eligible anonymous CLI and single-request MCP workloads** across cold, warm, mixed-proxy, and cancellation mixes — evaluating Avenue A (multi-slot pool) vs Avenue B (single-process multi-browser mux) on p95 latency, warm-cache hit rate, startup cost, crash blast radius, and RSS (avoiding an arbitrary `< 600 MiB` cutoff).

#### Verification Gates
- Loopback MCP tests: fast origin completes while slow origins remain held; cancelling held ID #1 leaves held ID #2 intact; `Capture`/`Delete` crossing commit cannot be silently dropped by cancel; duplicate active ID rejected; per-origin limiter holds concurrent calls to declared `Crawl-delay`; migrated soak & cancellation suites pass.
- Evidence interruption tests pass idempotently across publication and deletion stages.
- CEF multi-slot loopback tests (daemon & dual `--no-daemon` processes): 2-slot parallel anonymous SPA hydration overlaps without SingletonLock collision; slot 0 crash leaves slot 1 healthy; daemon-wide cap enforced across distinct proxy keys.

---

### W3 — CEF Owner-Death Verification, Native Boundary Hardening & Live CI

#### Problem at `8b0124a`
- `cef/protocol.h` (765 LOC), `cef/renderer_core.h` (2,275 LOC), and `cef/browser_environment.h` (136 LOC, where `pleb_escape_js_string` resides) form a ~3.2k LOC raw-C boundary exposed to untrusted browser/IPC data.
- Live CEF tests in [tests/cef_protocol_tests.rs](../tests/cef_protocol_tests.rs#L904) (`L904`, `L1870`) are `#[ignore]`. In CI, [ci-verify.sh](../.buildkite/scripts/ci-verify.sh#L38-L74) explicitly unsets `PLEB_CEF_RENDERER`, forwards an unconsumed `PLEB_RUN_LIVE_CEF`, and runs Linux tests inside Docker/Podman containers where default seccomp and Ubuntu 24.04 AppArmor block the unprivileged user namespaces required by `sandbox-v1` (`cef/renderer_core.h:1048-1095`).
- Owner-`SIGKILL` orphan behavior mid-render is unmeasured: `pleb_clamp_timeouts` (`cef/protocol.h:568-590`) already bounds active renders to 45–60 s, while `pleb_read_line(stdin, ...)` only observes EOF between renders.

#### Concrete Plan
1. **W3b first — Live CEF CI lane & owner-death baseline measurement:**
   - Stand up an explicit live-CEF qualification lane:
     - **macOS `arm64`:** native `macos-arm64` queue with cached CEF SDK tarball.
     - **Linux `x86_64`/`aarch64`:** dedicated **VM** queue (isolated from untrusted fork-PR queues — never weaken container seccomp on fork-PR runners) so unprivileged user/pid/net namespaces for `sandbox-v1` actually work.
   - Wire `PLEB_RUN_LIVE_CEF=1` and an explicit staged renderer override path (fixing the `unset PLEB_CEF_RENDERER` collision in `ci-verify.sh:38`) so missing staged binaries fail loudly rather than skipping.
   - Run an empirical owner-`SIGKILL` baseline (idle, startup/sandbox-probe, and mid-render) on macOS and Linux, measuring actual exit latency and surviving Chromium helper PIDs before adding watchdog complexity.
2. **W3a — OS-native parent-death watching (if baseline shows unacceptable orphans) & C boundary hardening:**
   - **Correct parent-death mechanism (avoiding macOS pipe-EOF race & off-thread CEF teardown):**
     - Do **not** rely on stdin/ownership-pipe `POLLHUP` alone — macOS lacks `pipe2`, so concurrent child spawns (`pdf.rs` or W2b slots) can inherit a pipe write FD during the `pipe()` → `FD_CLOEXEC` window and prevent EOF indefinitely.
     - Close inherited FDs `> 2` at renderer startup. Watch parent PID death using **macOS `kqueue` `NOTE_EXIT`** and **Linux `pidfd_open` + `poll`** (avoiding `PR_SET_PDEATHSIG`, which fires when the spawning *thread* exits).
     - Signal an atomic flag polled by the **CEF main thread** across *all* phases (startup, `pleb_verify_initial_sandbox`, `about:blank` reset loop at `renderer_core.h:1833-1836`, and `render_url_v6` tick loop) to execute proper main-thread browser close (`close_browser` + `on_before_close`) and `cef_shutdown()`, with a bounded hard-exit escalation if graceful teardown stalls.
     - Bump the CEF capability marker (`cef/protocol.h:12-14`) whenever lifecycle or `--disk-cache-size` semantics change so `src/transport/cef.rs:1108-1123` and `install-cef-*.sh` do not treat stale installed renderers as compliant.
   - **C sanitizer & pure-helper extraction:**
     - Extract the pure URL/IP/SSRF helpers out of `cef/renderer_core.h` into a standalone header with zero CEF SDK includes so they can be compiled, unit-tested, and differentially fuzzed against Rust without linking Chromium.
     - Run `-fsanitize=address,undefined` directly on the existing C harness (`tests/cef_protocol_tests.rs:479-494`, which already compiles with `-Wall -Wextra -Werror`) plus a C fuzz harness covering `cef/protocol.h`, `cef/browser_environment.h`, and the extracted SSRF helpers.
     - Evaluate replacing `pleb_parse_request_line` JSON parsing with simpler length-prefixed framing at the same time as the W2b capability bump, weighing maintenance/simplicity alongside any sanitizer findings (private IPC changes are permitted in `1.0.x`; the real cost is user renderer reinstalls).

#### Verification Gates
- Measured owner-`SIGKILL` tests (idle, startup, mid-render) prove zero surviving descendants within bounded timeout on macOS `arm64` and Linux (`x86_64`/`aarch64`).
- ASan + UBSan C test + fuzz runs report 0 errors/UB/leaks.
- Live Buildkite CEF lane executes `sandbox-v1`, `egress-v1` NetLog check, hydration, and `SIGKILL` tests green without using `~/.pleb/cef`.

---

### W4 — `http1` Custody-Path Compression (`br`/`zstd`) & Controlled HTTP/2 Evaluation

#### Problem at `8b0124a`
- `http1` (`src/transport/http1.rs` + `src/transport/encoding.rs`) is **not** only the `crates.io` / Intel Mac fallback: in *all* builds (including Tier-1 Cronet builds), `http1` executes **all** `public_only` requests, **all** public evidence captures (`src/fetch/representation.rs:207` → `new_anonymous_cookieless`), **all** proxied traffic (`src/context.rs:641-644`), authenticated robots, HTTP/1.1 fallback, and search API calls.
- Today `encoding.rs` only decodes `gzip` and `deflate`, so origins serving unsolicited `br`/`zstd` fail even on Tier-1 evidence captures.
- `BoundedVecWriter` (`src/transport/encoding.rs:22-52`) caps emitted output bytes, **not** decoder sliding-window allocations (RFC 7932 Brotli ≤ 16 MiB; RFC 9659 §3 HTTP Zstd ≤ 8 MiB, while `ruzstd` defaults to 128 MiB).
- `page_cache` accepts `Vary: Accept-Encoding` (`src/policy/page_cache.rs:478-493`) while its cache key omits encoding (`page_cache.rs:61-81`).

#### Concrete Plan
1. **Prerequisite:** Land the dedicated encoding fuzz target in **W6b** and make `cargo deny` + MSRV `1.92` mandatory in **W6a** (with `x86_64-apple-darwin` added to `deny.toml` `[graph]`) *before* enabling any new decoder on custody paths.
2. **W4a (`1.0.x` patch) — Bounded unsolicited Brotli (`br`) decoding:**
   - Add a pure-Rust, `deny.toml`-compliant Brotli decompressor (`brotli-decompressor`, MIT/BSD-3-Clause, zero C/`-sys` deps) integrated into `StreamingDecoder` (`src/transport/encoding.rs`).
   - Enforce **both** output and decoder memory bounds:
     - Bound Brotli window/scratch allocations (≤ 16 MiB per RFC 7932) and cap `br`/`zstd` to **at most 1** layer within `MAX_CONTENT_ENCODING_LAYERS = 4` (eliminating multi-layer window amplification).
   - Decode unsolicited `Content-Encoding: br` without changing `Accept-Encoding` headers yet (zero wire/cache-key change).
3. **W4b (`1.1.0` minor) — Negotiated `br` (and evaluated `zstd`) + `Vary` reconciliation:**
   - Evaluate pure-Rust `zstd` (`ruzstd`, MIT) **only** if its frame window limit can be strictly enforced at **≤ 8 MiB** before allocation (per RFC 9659 §3, overriding its 128 MiB default) and stripped binary delta + throughput are acceptable.
   - Coordinate `Accept-Encoding` across navigation, subresource, and search clients (`src/transport/mod.rs:1290-1315,1350-1363`, `src/context.rs:841-859`), reconcile `page_cache` `Vary: Accept-Encoding` variant compatibility or bump `RECORD_SCHEMA_VERSION` for clean invalidation under RFC 9111 §4.1, and update existing unsupported-encoding tests (`src/transport/encoding.rs:386-398`, `tests/transport_tests/http1_conformance.rs:193-235`).
4. **HTTP/2 fallback (controlled, unconfounded gate):**
   - Do not add `hyper`/`h2` blindly, and do **not** use a raw Cronet-vs-`http1` comparison (which confounds TLS JA3/JA4 with HTTP/2). Only scope an HTTP/2 client if a TLS-controlled probe (same `rustls` fingerprint, HTTP/1.1 vs ALPN `h2`) isolates genuine HTTP/1.1-only protocol rejections at a meaningful rate.

#### Verification Gates
- Decompression-bomb tests asserting **both** output byte ceiling and peak RSS/allocation ceiling (including oversized Zstd window headers rejected pre-allocation and stacked-layer caps).
- Encoding fuzzer passes with 0 panics/OOMs before custody-path activation.
- Mandatory `cargo deny check` (including `x86_64-apple-darwin`) and MSRV `1.92` pass; stripped binary-size delta recorded.

---

### W5 — Tier-1 PDF Worker Sandbox Hardening (Linux & macOS)

#### Problem at `8b0124a`
- **Linux `seccomp-BPF` has real bypasses (`src/extract/pdf.rs:551-698`):**
  - The denylist omits `io_uring_setup` / `io_uring_enter` (which can execute `OPENAT`/`SOCKET`/`CONNECT` outside per-syscall seccomp filtering).
  - The BPF filter checks `AUDIT_ARCH_X86_64` and `nr` equality, then falls through to `ALLOW` — without rejecting x32 syscalls (`nr & 0x4000_0000 != 0`) on x32-enabled kernels.
  - Path-based mutations (`truncate`, `fchmodat`, `fchownat`, `utimensat`, `mknodat`, `*setxattr`, `rmdir` on `x86_64`) and `kill` remain allowed.
  - `pdf.rs:689-695` treats `EINVAL` identically to `ENOSYS`, silently failing open if a filter bug produces `EINVAL`.
- **macOS `arm64` (Tier 1) has zero post-stdin OS containment:** `apply_worker_post_stdin_sandbox()` is a no-op on macOS, and `pleb status`/`doctor` do not report actual PDF sandbox enforcement on either OS.

#### Concrete Plan
1. **W5a (`1.0.x` patch) — Close Linux bypasses, add macOS Layer 1 containment & honest reporting:**
   - **Linux allowlist seccomp (+ optional Landlock):** Replace the denylist in `src/extract/pdf.rs` with a tight **allowlist** of syscalls required post-stdin by pure-safe `hayro-syntax` + Rust allocator + `stdout`/`stderr` writes + exit (closing `io_uring`, path mutations, sockets, `exec`, and future syscalls by construction). Explicitly kill/deny any `x86_64` syscall with the x32 bit (`0x4000_0000`) set. Treat `EINVAL` as a **hard error** (fail closed); handle `ENOSYS` explicitly and report degraded state rather than claiming active enforcement.
   - **macOS Layer 1 (Universal post-stdin POSIX containment — all builds):** Immediately after reading the PDF payload from `stdin` and pre-warming lazy CMap/allocator state:
     - `chdir("/")` and close `stdin` (`fd 0`) + all inherited FDs `> 2`.
     - Set `RLIMIT_CORE = 0`, `RLIMIT_FSIZE = 0`, `RLIMIT_NOFILE = 0` (empirically verify `hayro-syntax`/`hypher`/dyld/`stdout` on macOS 13–15+), and **`RLIMIT_NPROC = 0`** (XNU compares per-UID process count against the *calling process's own* `RLIMIT_NPROC`, so lowering it inside the worker blocks only the worker's own `fork`/`posix_spawn` without affecting the parent or user session).
     - Document honestly in `SECURITY.md` that Layer 1 alone leaves Mach IPC unrestricted and is resource containment, not a full MAC sandbox.
   - **Honest status reporting:** Report actual PDF worker isolation posture (`seccomp-allowlist`, `seatbelt`, `app-sandbox-helper`, `rlimit-only`, or `degraded-enosys`) in `pleb status`/`pleb doctor` and align `SECURITY.md` §3.3.
2. **W5b (`1.0.x` or `1.1.0`) — macOS Layer 2 Kernel MAC Sandbox:**
   - **Option A (Evaluate first — single binary for all install routes):** Post-stdin `sandbox_init` using Apple's built-in `kSBXProfilePureComputation` profile (no hand-written Seatbelt rules; works for Homebrew, notarized archives, *and* `cargo install` source builds). Empirically verify runtime enforcement on macOS 13–15+, `codesign --options runtime`, and a real `xcrun notarytool` dry-run (notarization checks signature, Hardened Runtime, timestamp, and malware rather than rejecting deprecated symbols; still define explicit fallback/status reporting if a future macOS removes the symbol).
   - **Option B (Evaluate packaging feasibility before committing):** Dedicated App-Sandboxed Mach-O helper (`pleb-pdf-worker`) signed with `com.apple.security.app-sandbox = true` and zero network/file entitlements. Requires coordinated updates across `Cargo.toml` (avoiding breaking default `cargo install pleb`), `scripts/package-release.sh`, `.buildkite/scripts/release-package.sh`, `scripts/notarize-macos.sh`, `scripts/test-release.sh`, and `scripts/render-homebrew-formula.py`, and must account for Apple App Sandbox permitting own-container access/execution.
3. **Independent per-mechanism positive & negative self-tests:**
   - Test each containment layer separately — never accept `EMFILE` (FD exhaustion) as proof of MAC denial or an incidental `Command` setup error as proof of `exec` blocking.
   - Verify a **positive control** (operation succeeds pre-lockdown) paired with exact post-lockdown failure codes: Linux `EPERM`/signal on `openat`, `socket`, `io_uring_setup`, x32-bit syscall, `truncate`, `execve`; macOS Layer 1 `EMFILE` on `open`/`socket` + `EAGAIN` on `fork`/`posix_spawn`, and Layer 2 MAC `EPERM`/`EACCES` on non-container paths and outbound sockets with `RLIMIT_NOFILE` still raised.

#### Verification Gates
- Independent positive/negative self-tests pass on macOS `arm64`, Linux `x86_64`, and Linux `aarch64`.
- All existing PDF extraction, `/Annots`, `/AcroForm`, encrypted-PDF refusal, CMap, timeout, and RSS watchdog tests pass under the locked-down worker.
- Real Apple `notarytool` check confirms clean acceptance on macOS `arm64`; `SECURITY.md` §3.3 matches verified behavior without overclaiming.

---

### W6 — AST Error-Typing Gate, Differential SSRF, Mandatory CI & Semantic Fuzzing

#### Problem at `8b0124a`
- `adversarial_zero_untyped_error_matches_in_transport_and_daemon` ([tests/daemon_tests.rs:600-648](../tests/daemon_tests.rs#L600-L648)) splits each file at the **first** `#[cfg(test)]`, blinding it to thousands of production lines after inline test helpers (`cef.rs:239-1328`, `http1.rs:601-2141`, `cronet.rs:244-1198`, `escalation.rs:209-765`, `fetch/acquire/mod.rs:3`, `mcp/mod.rs:6`).
- **Live C-vs-Rust SSRF drift:** `cef/renderer_core.h:482-536` and `src/policy/source.rs:581-598` already disagree on raw edge inputs (empty host is private in C / public in Rust; bare decimal/hex IPv4 is rejected only in C; Rust strips all leading `[` while C strips one).
- `/fuzz/corpus/` is `.gitignore`d (`0` tracked files), CI skips `cargo deny` and MSRV checks when tools are missing (`ci-verify.sh:112-130`), `deny.toml` omits `x86_64-apple-darwin`, and 4 of the 7 Rust fuzz targets remain crash-only (with mismatched helper boundaries on HTTP framing, sitemap admission, WS minimal-length validation, and PDF total-vs-inspected page counts).

#### Concrete Plan
1. **W6a — Mandatory CI gates + `syn`-based AST error gate + behavioral invariance:**
   - Make `cargo deny check` and `MSRV 1.92` **hard-fail** in `.buildkite/scripts/ci-verify.sh` when tools/toolchains are missing, and add `x86_64-apple-darwin` to `deny.toml` `[graph]`.
   - Add `syn` 2 (already present in the dependency graph via `serde_derive`/`thiserror-impl`/`clap_derive`) as a `dev-dependency` and replace the brittle string splitter in `tests/daemon_tests.rs` with a `syn` AST visitor skipping only `#[cfg(test)]`-annotated items across `src/transport`, `src/daemon`, `src/fetch/acquire`, and `src/mcp` (with positive & negative unit fixtures).
   - Add **behavioral error-string invariance tests** across direct and daemon paths: mutate diagnostic strings for every `TransportErrorKind` and assert unchanged CLI exit code, JSON `kind`, retryability, and MCP error mapping.
2. **W6b — Differential SSRF fix, corrected semantic fuzz oracles & tracked regression seeds:**
   - **Differential C-vs-Rust SSRF alignment & oracle:** Fix the observed edge-case divergence between `cef/renderer_core.h` and `src/policy/source.rs` (empty host, bare numeric/hex/octal IPv4, repeated brackets) and add a differential C-vs-Rust test + fuzz oracle over shared inputs.
   - **Dedicated `fuzz_encoding` target (prerequisite to W4):** Fuzz `StreamingDecoder` / `decode_single_layer` (`src/transport/encoding.rs:263-313`) across `gzip`, `deflate`, `br`, and `zstd` asserting output caps, decoder window caps, and bounded peak memory.
   - **Corrected oracles across existing targets:**
     - `fuzz_http1_head`: extend fuzz entry point to exercise framing selection (`src/transport/http1.rs:1699-1759`) — rejecting conflicting `Content-Length`, enforcing `Transfer-Encoding` precedence, and (as an explicit conformance fix at `http1.rs:1673-1674,230-238`) validating/rejecting bare CR/LF in response header values.
     - `fuzz_ws_frame`: land RFC 6455 §5.2 minimal-length conformance enforcement in `src/transport/cdp/ws.rs:533-559,840-858`, then assert control-frame rules and encode → decode round-trip equality.
     - `fuzz_feed_and_sitemap`: assert RFC 9309 `robots.txt` longest-match / `Allow`-over-`Disallow` / wildcard precedence and test sitemap **URL admission** (`src/crawl.rs:2263-2277`), not just raw XML candidate string extraction (`2395-2447`).
     - `fuzz_pdf_worker`: assert encrypted-PDF fail-closed (`PdfWorkerError::Encrypted`), output length ≤ `max_text_bytes`, **inspected** pages ≤ `max_pages` (not `page_count <= max_pages`, since `page_count` reports total document pages at `pdf.rs:952`), and zero concealed Unicode when enabled.
     - `fuzz_citation_and_cache`: add `PLEBPGC1` binary cache record decode + single-bit SHA-256 trailer tamper rejection, and `CitationHandle` UTF-8 byte-slice resolution against `PassageUnit` ranges.
   - **Tracked regression seed directory:** Add a curated, license-clean, size-bounded **tracked** regression seed set (e.g., `tests/fixtures/fuzz_regressions/`) replayed by `cargo test` with non-empty directory assertions so regressions stay guarded on every CI run without unignoring `/fuzz/corpus/`.

#### Verification Gates
- `syn` error-gate self-tests fail on synthetic violations placed after inline `#[cfg(test)]` items and pass on clean `main`.
- Differential C-vs-Rust SSRF test passes on empty, bracketed, IPv6, and octal/hex/decimal IPv4 edge cases.
- Tracked fuzz-regression test replays non-empty seed directories across all targets in `cargo test`; timed `cargo +nightly fuzz` runs report 0 crashes and 0 semantic oracle violations.

---

## 4. Non-Regression Invariants & Stop Conditions

Every workstream must preserve:
1. `ratchet == 1.000` across `tests/corpus_evaluation.rs` (including inline binary/structured cases) and `0` Wave 2 metamorphic losses.
2. `SECURITY.md` custody boundaries: `public_only` DNS-pinned egress, RFC 9111 + `Set-Cookie` + signed-URL disk cache exclusion (while keeping explicit digest-pinned RAM reuse strictly gated on no `no-store` across hops), authenticated session isolation, zero anti-bot evasion, zero telemetry/phone-home.
3. `STABILITY.md` compatibility: frozen exit codes, Draft 2020-12 schemas, MCP wire caps (`< 12,288 B` full / `< 4,096 B` core), archived `cite:` byte-identical replay, MSRV `1.92`, and mandatory `cargo deny check`.

**Stop / revert rules:**
- Revert any W1 refactor that changes an observable custody, retry, or replay decision without an explicit bug reproducer.
- Stop W2b Avenue A and evaluate Avenue B if measured cold/warm/mixed-proxy benchmarks show unacceptable RSS, startup latency, or cache-affinity loss compared to single-process multiplexing.
- Reject any W4 decoder or W5 sandbox mechanism that introduces new C code or `-sys` crates, violates `deny.toml` or decoder memory caps, breaks Apple notarization, or misreports degraded isolation in `pleb status`/`SECURITY.md`.
