# Milestone 19: Native CEF Subprocess Sandboxing

## 1. Objective and Scope

Milestone 19 enables fail-closed Chromium subprocess sandboxing for `pleb`'s native CEF renderer (`154.0.34+g14c5a08+chromium-154.0.8037.98`, C API `15400`) on macOS and Linux, proves live OS isolation before Rust delivers any untrusted URL, and preserves daemon v6 wire compatibility:

1. **Wave 1 — Shared Native/Rust Fail-Closed Contract (Parent Header Commit on `main`):**
   - Preserve CEF `v6-meta` request/response framing while adding a static sandbox capability marker (`PLEB_RENDERER_SANDBOX=sandbox-v1`) and additive `ReadyBanner` fields (`sandbox_capability`, `renderer_sandbox`, `error_kind`).
   - Replace browser-only `g_browser != NULL` warm-up readiness with a native CEF IPC probe/report handshake (`pleb.sandbox_probe` / `pleb.sandbox_report`, completely outside page JS and `console.log`) paired with `on_render_process_terminated` invalidation.
   - Add typed startup refusal errors (`CefSandboxError`, `CefStartupError`) with additive daemon v6 `cef_startup_failure` propagation, zero silent retries on startup/sandbox refusal, and immediate rejection of legacy unsandboxed renderer binaries.
2. **Wave 2 — Disjoint Platform Startup & Packaging (`2` Parallel Sol Slots):**
   - **Slot 1 (macOS arm64):** Dynamic CEF loading (`libcef_dll_dylib.cc` + `cef_scoped_library_loader_mac.mm` + `cef_scoped_sandbox_context_mac.mm` via `libcef_sandbox.dylib`), `pleb-renderer Helper*.app` bundle layout with distinct helper copies (no hardlinks, no helper-local framework symlinks), unified `-mmacosx-version-min=13.0`, role-specific entitlements, inside-out ad-hoc signing, and strict deep bundle verification.
   - **Slot 2 (Linux x86_64/arm64):** Remove `--no-sandbox`, `--in-process-gpu`, and `settings.no_sandbox = 1` across display and headless branches, preserve unprivileged `pleb-helper` without shadowing administrator `CHROME_DEVEL_SANDBOX`, and verify user/pid namespace + seccomp-BPF filter delta + private file denial.
3. **Wave 3 — Discovery, Status Schema, Release Packaging, and Docs (`1` Sol Slot):**
   - Canonical macOS bundle execution, consistent explicit renderer override across direct and daemon execution, `RendererStatus` schema update distinguishing disk-installed capability from live-verified runtime isolation, release packaging of role entitlement plists, staged installer smoke in `scripts/test-release.sh`, and documentation parity.

### Non-Goals and Preserved Boundaries

- **Zero `--no-sandbox` opt-out:** `pleb` exposes no CLI flag or environment variable to disable local CEF sandboxing. Restricted hosts without user namespaces or an administrator-provisioned SUID helper continue to use network-only acquisition (`--render cronet`) or an explicitly configured CDP endpoint (`--render cdp`).
- **Daemon v6 wire compatibility:** `DaemonResponseHeader::error_kind` remains a closed Serde enum with no new variants so older v6 clients decode new failure frames cleanly; granular CEF startup failure categories ride in an additive optional `cef_startup_failure` field alongside `error_kind: Some(TransportErrorKind::LoadError)`.
- **MCP wire budget & standing gates:** Zero new MCP tools or parameters, `tools/list < 9,216` bytes, `ratchet == 1.000`, `untyped_error_matches == 0` in `src/transport/` and `src/daemon/`, and zero CAPTCHA/challenge evasion.
- **Intel macOS (`macosx64`):** Remains explicitly rejected until its matching SDK artifact SHA-1 and native Seatbelt smoke are verified independently.

---

## 2. Wave 1 — Shared Contract (`cef/` C Headers & Rust Transport/Daemon/Acquire)

**Owned files (Parent Header Commit on `main`):**
- `cef/protocol.h`, `cef/helper_core.h`, `cef/renderer_core.h`
- `src/transport/mod.rs`, `src/transport/cef.rs`
- `src/daemon/protocol.rs`, `src/daemon/client.rs`, `src/daemon/server.rs`
- `src/fetch/acquire.rs`
- Existing mock-renderer fixtures in `tests/{cef_protocol,daemon,fetch,web_bot_auth}_tests.rs`

### 2.1 Static Capability Marker & Bounded `ReadyBanner` (`cef/protocol.h`, `src/transport/cef.rs`)

- Keep `PLEB_RENDERER_PROTOCOL_VERSION "v6-meta"` and add:
  ```c
  #define PLEB_RENDERER_SANDBOX_CAPABILITY "sandbox-v1"
  __attribute__((used)) static const char PLEB_RENDERER_SANDBOX_MARKER[] =
      "PLEB_RENDERER_SANDBOX=" PLEB_RENDERER_SANDBOX_CAPABILITY;
  ```
- Extend `pleb_write_ready_detailed` (retaining a clean helper signature) to emit:
  ```json
  {"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","renderer_sandbox":{"verified":true,"platform":"macos_seatbelt","detail":"..."},"error":null,"error_kind":null}
  ```
  and on failure:
  ```json
  {"ready":false,"protocol":"v6-meta","sandbox_capability":"sandbox-v1","renderer_sandbox":{"verified":false,"platform":"macos_seatbelt","detail":"..."},"error":"...","error_kind":"sandbox_init_failed"}
  ```
- In `src/transport/cef.rs`:
  - Bound `read_ready_banner` to `MAX_READY_LINE_BYTES = 64 * 1024` bytes before JSON deserialization; an oversized or malformed banner fails with `CefProtocolError` (`TransportErrorKind::ProtocolMismatch`).
  - `probe_renderer_binary` requires BOTH `PLEB_RENDERER_PROTOCOL=v6-meta` AND `PLEB_RENDERER_SANDBOX=sandbox-v1`; a legacy `v6-meta` binary missing `PLEB_RENDERER_SANDBOX=sandbox-v1` classifies as `RendererProbe::ProtocolMismatch` with a rebuild hint pointing to `install-cef-{mac,linux}.sh --force`.
  - `read_ready_banner` accepts `ready: true` **only** when:
    1. `protocol == "v6-meta"`
    2. `sandbox_capability.as_deref() == Some("sandbox-v1")`
    3. `renderer_sandbox` is `Some(ev)` with `ev.verified == true` and `ev.platform == expected_platform_sandbox()` (`"macos_seatbelt"` on macOS, `"linux_namespace_seccomp"` on Linux).
    - Missing/legacy `sandbox_capability` -> `CefProtocolError`.
    - Contradictory (`ready: true` with `verified: false`, wrong platform, or unknown `error_kind`) -> `CefProtocolError`.
    - `ready: false` with `error_kind == Some("sandbox_init_failed")` -> `CefSandboxError`.
    - `ready: false` with `error_kind == Some("protocol_mismatch")` -> `CefProtocolError`.
    - `ready: false` with `error_kind == Some("timeout")` -> `CefTimeoutError`.
    - `ready: false` with `error_kind == Some("renderer_startup_failed")` or other failure -> `CefStartupError`.
    - Unexplained early EOF before banner -> `CefStartupError` retaining child exit status/signal and bounded stderr tail (never guessing Seatbelt/AppArmor from raw EOF).

### 2.2 Native IPC Sandbox Probe & Renderer Termination Handling (`cef/helper_core.h`, `cef/renderer_core.h`)

- **Helper (`cef/helper_core.h`):**
  - Export `static int g_helper_sandbox_initialized = 0;` (set to `1` by `cef/helper.m` when `cef_scoped_sandbox_initialize` succeeds; on Linux determined dynamically from kernel procfs inside the renderer).
  - Register `g_helper_render_process_handler.on_process_message_received`.
  - On receiving `"pleb.sandbox_probe"` (`source_process == PID_BROWSER`) with string arguments `(nonce, probe_path)`:
    1. Attempt `open(probe_path, O_RDONLY)`: record `file_probe_blocked = (fd < 0 && (errno == EACCES || errno == EPERM)) ? 1 : 0` and `file_probe_errno` (if `fd >= 0`, `close(fd)` immediately and record `0`).
    2. Collect platform evidence:
       - **macOS (`__APPLE__`):** require `g_helper_sandbox_initialized == 1` and `file_probe_blocked == 1`; optionally query `sandbox_check(getpid(), "file-read-data", SANDBOX_FILTER_PATH | SANDBOX_CHECK_NO_REPORT, probe_path)` via `dlsym(RTLD_DEFAULT, "sandbox_check")` to corroborate Seatbelt denial (`== 1`). Report `platform = "macos_seatbelt"`.
       - **Linux (`__linux__`):** parse `/proc/self/status` (`NoNewPrivs`, `Seccomp`, `Seccomp_filters`) and readlink `/proc/self/ns/{user,pid,net}`; emit structured `detail` (`nnp=<N>;seccomp=<S>;filters=<F>;userns=<U>;pidns=<P>;netns=<N>`) and `platform = "linux_namespace_seccomp"`.
    3. Reply on the same `frame` via `frame->send_process_message(frame, PID_BROWSER, reply)` named `"pleb.sandbox_report"` carrying `(nonce, local_ok, platform, file_probe_blocked, file_probe_errno, (int)getpid(), detail)`.
- **Browser (`cef/renderer_core.h`):**
  - Register `g_client.on_process_message_received` and `g_request_handler.on_render_process_terminated`.
  - Provide `pleb_verify_initial_sandbox(const char* cache_dir, int timeout_ms, PlebSandboxStatus* out)` invoked after `cef_browser_host_create_browser_sync("about:blank")` by both `cef/renderer.m` and `cef/renderer_linux.c`:
    1. Create a fresh `0600` file (`O_CREAT | O_EXCL | O_RDWR`) at `<cache_dir>/pleb-sandbox-probe-<pid>-<rand>`, write a short marker, verify browser `open(probe_path, O_RDONLY)` succeeds and closes.
    2. Wait for `g_browser != NULL` and `g_committed_main_frame == 1` (aborting immediately on `g_load_error != 0` or `g_render_process_terminated != 0`).
    3. Send `"pleb.sandbox_probe"` with fresh random `nonce` and `probe_path` to `PID_RENDERER`.
    4. Pump `cef_do_message_loop_work()` until `"pleb.sandbox_report"` with matching `nonce` arrives from `PID_RENDERER`, or `g_render_process_terminated != 0`, or timeout expires.
    5. Always `unlink(probe_path)` on every exit path.
    6. Validate the report:
       - On macOS: require `local_ok == 1` and `file_probe_blocked == 1` and `platform == "macos_seatbelt"`.
       - On Linux: parse browser's own `/proc/self/status` (`Seccomp`, `Seccomp_filters`) and `/proc/self/ns/{user,pid,net}`; require `file_probe_blocked == 1`, renderer `nnp == 1`, renderer `seccomp == 2`, `(renderer_filters > browser_filters || browser_seccomp == 0)`, and at least one namespace (`userns` or `pidns` or `netns`) differing from the browser (or documented SUID sandbox chroot/pidns isolation).
    7. Record `g_sandbox_verified = 1` on success. If `on_render_process_terminated` fires at any later point, immediately clear `g_sandbox_verified = 0` and abort any in-flight render with `load_error` / termination detail so a warm browser never retains stale verification.

### 2.3 Typed Errors, Daemon v6 Compatibility, and No-Retry Acquire (`src/transport/`, `src/daemon/`, `src/fetch/acquire.rs`)

- Define in `src/transport/cef.rs`:
  - `pub enum CefStartupFailureKind { SandboxInitializationFailed, RendererStartupFailed }` (`#[serde(rename_all = "snake_case")]`)
  - `pub struct CefSandboxError(pub String);`
  - `pub struct CefStartupError(pub String);`
- Add optional additive field on `DaemonResponseHeader` (`src/daemon/protocol.rs`):
  - `#[serde(default, skip_serializing_if = "Option::is_none")] pub cef_startup_failure: Option<CefStartupFailureKind>`
  - When daemon server catches `CefSandboxError` or `CefStartupError`, emit `error_kind: Some(TransportErrorKind::LoadError)` + `cef_startup_failure: Some(...)`.
  - When daemon client decodes `cef_startup_failure: Some(SandboxInitializationFailed)` -> reconstruct `CefSandboxError`; `Some(RendererStartupFailed)` -> reconstruct `CefStartupError`.
- In `src/fetch/acquire.rs`:
  - `is_non_retryable_cef_error` returns `true` for `CefSandboxError` and `CefStartupError` (zero duplicate CEF launches!).
  - `map_cef_error` maps `CefSandboxError` to `FetchError::CefUnavailable(err.to_string())` (exit code `1`).

---

## 3. Wave 2 — Disjoint Platform Startup & Packaging (`2` Parallel Sol Slots)

### 3.1 Wave 2 / Slot 1 — macOS Dynamic Loading, Bundle Layout, & Signing

**Owned files:** `cef/renderer.m`, `cef/helper.m`, `cef/setup-helpers.sh`, `cef/entitlements-renderer.plist`, `cef/entitlements-gpu.plist`, `scripts/install-cef-mac.sh`.

- **`cef/helper.m`:**
  1. Call `void* sandbox_ctx = cef_scoped_sandbox_initialize(argc, argv);` BEFORE any CEF call. If `!sandbox_ctx`, log to stderr and return `1`. Set `g_helper_sandbox_initialized = 1`.
  2. Call `void* lib_loader = cef_scoped_library_loader_create(1);` If `!lib_loader`, destroy `sandbox_ctx` and return `1`.
  3. Run `int rc = pleb_run_helper_process(argc, argv);`.
  4. Free `lib_loader`, destroy `sandbox_ctx`, return `rc`.
- **`cef/renderer.m`:**
  - Support `--protocol-version` before loading CEF.
  - Call `void* lib_loader = cef_scoped_library_loader_create(0);` before any CEF call; fail with `pleb_write_ready_detailed(..., "renderer_startup_failed")` if it fails.
  - Remove `--no-sandbox` and set `settings.no_sandbox = 0`.
  - Accept only pleb-owned browser flags (`--cache-dir`, `--proxy-server`), ignoring/rejecting arbitrary passthrough switches that could re-enable `--no-sandbox`.
  - Remove the broken `pleb Helper.app` `browser_subprocess_path` override so CEF resolves its default `pleb-renderer Helper*.app` role bundles automatically from `main_bundle_path`.
  - Run `pleb_verify_initial_sandbox(cache_path, 10000, &sandbox_status)` after `about:blank` creation; emit `ready: true` only if `sandbox_status.verified == 1`, otherwise emit `ready: false` with `sandbox_status.error_kind` and exit `1`.
- **`cef/setup-helpers.sh` & `scripts/install-cef-mac.sh`:**
  - Compile `libcef_dll_dylib.cc` + `cef_scoped_library_loader_mac.mm` (+ `cef_scoped_sandbox_context_mac.mm` for helper) with `clang++ -std=c++17 -mmacosx-version-min=13.0 -DCEF_API_VERSION=15400` and link with `-framework Cocoa -lc++` **without** `-framework "Chromium Embedded Framework"` (verify via `otool -L` that neither `pleb-renderer` nor any helper links `Chromium Embedded Framework` eagerly!).
  - Name the 5 helper bundles `pleb-renderer Helper.app`, `pleb-renderer Helper (GPU).app`, `pleb-renderer Helper (Renderer).app`, `pleb-renderer Helper (Plugin).app`, `pleb-renderer Helper (Alerts).app` with distinct copied executables (no hardlinks) and NO helper-local framework symlinks.
  - Set `LSMinimumSystemVersion` to `13.0` in all plists.
  - Add minimal role entitlements (`cef/entitlements-renderer.plist` and `cef/entitlements-gpu.plist` with `com.apple.security.cs.allow-jit`), sign inside-out (`Chromium Embedded Framework.framework`, each `pleb-renderer Helper*.app`, then `pleb-renderer.app`) with `codesign --force --sign -` (applying role entitlements to Renderer/GPU helpers), and verify with `codesign --verify --deep --strict`.
  - Fast-path skip check requires BOTH `PLEB_RENDERER_PROTOCOL=v6-meta` AND `PLEB_RENDERER_SANDBOX=sandbox-v1`.

### 3.2 Wave 2 / Slot 2 — Linux Sandboxed Startup & Packaging

**Owned files:** `cef/renderer_linux.c`, `cef/helper_linux.c`, `scripts/install-cef-linux.sh`.

- **`cef/renderer_linux.c`:**
  - Remove `--no-sandbox` and `--in-process-gpu` from both display and headless branches; set `settings.no_sandbox = 0`.
  - Accept only pleb-owned browser flags (`--cache-dir`, `--proxy-server`), preventing external `--no-sandbox` injection.
  - Keep `pleb-helper` sibling resolution via `/proc/self/exe`.
  - Run `pleb_verify_initial_sandbox(cache_path, 10000, &sandbox_status)` after `about:blank` creation; emit `ready: true` only when verified, else fail closed with typed `error_kind`.
- **`cef/helper_linux.c`:**
  - Pass original `argc, argv` straight through `pleb_run_helper_process(argc, argv)`.
- **`scripts/install-cef-linux.sh`:**
  - Do NOT copy user-owned `chrome-sandbox` into the runtime (preserving administrator `CHROME_DEVEL_SANDBOX` fallback when userns is unavailable).
  - Fast-path skip check requires BOTH `PLEB_RENDERER_PROTOCOL=v6-meta` AND `PLEB_RENDERER_SANDBOX=sandbox-v1`.

---

## 4. Wave 3 — Discovery, Status Schema, Release Smoke, & Docs (`1` Sol Slot)

**Owned files:** `src/transport/cef.rs`, `src/context.rs`, `src/main.rs`, `src/schema.rs`, `src/daemon/protocol.rs`, `src/daemon/client.rs`, `src/daemon/server.rs`, `scripts/package-release.sh`, `scripts/test-release.sh`, `README.md`, `README-FULL.md`, `llms-full.txt`, `skills/pleb/SKILL.md`, `tests/cli_tests/`.

- Execute the canonical bundled path on macOS when spawning `pleb-renderer` (resolving symlinks to the bundle executable while keeping Linux `/proc/self/exe` symlink contract intact).
- Propagate explicit `RuntimeConfig::cef_renderer_executable` consistently across daemon `CefRender` or bypass daemon pool when an explicit custom renderer executable is configured so direct and daemon runs never silently select different binaries.
- Extend `RendererStatus` (`src/transport/cef.rs`, `src/schema.rs`) with:
  - `sandbox_capability: Option<String>` (`Some("sandbox-v1")` when marker present)
  - `sandbox_status: &'static str` (`"unverified"` when installed with `sandbox-v1` marker but not live-probed, `"legacy_unsandboxed"` when `v6-meta` binary lacks `sandbox-v1`, `"not_installed"` otherwise).
- Update `scripts/package-release.sh` to include `cef/entitlements-*.plist` and `scripts/test-release.sh` to exercise staged CEF installation + sandboxed smoke when SDK cache is available.
- Update CLI/installer documentation and verify `tests/cli_tests/{cli,mcp_and_setup,schema,documentation}.rs`.

---

## 5. Wave 4 — Verification, Split-Lens Astra Review, & Host Sync (Parent on `main`)

1. Run live macOS arm64 verification on this host:
   - `bash scripts/install-cef-mac.sh --force --prefix /tmp/pleb-m19-stage`
   - Verify `otool -L` shows zero eager `Chromium Embedded Framework` linkage on `pleb-renderer` and all 5 helpers, `codesign --verify --deep --strict` passes, and deployment target is `13.0`.
   - Launch the staged renderer through Rust (`PLEB_CEF_RENDERER=...`), verify `ReadyBanner` reports `verified: true, platform: "macos_seatbelt"`, render a static + JS-hydrated page over loopback, and verify a disposable copy missing `libcef_sandbox.dylib` fails closed before navigation with zero retries.
2. Run full offline protocol/policy matrix (`tests/cef_protocol_tests.rs`, `tests/wave4_mcp_cef_tests.rs`, `tests/daemon_tests.rs`, `tests/cli_tests/`), `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, and `cargo test --features cronet`.
3. Run 2 split-lens Astra diff reviews (Lens A: C/Objective-C sandbox/IPC/installers; Lens B: Rust handshake/daemon v6/retry/schema), apply deduplicated fixups, push `main`, sync host `cargo install --path . --features cronet --locked`, and run `pleb daemon stop || true && bash scripts/install-cef-mac.sh --force`.
