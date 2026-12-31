# Security Policy & Threat Model

`pleb` is a local, zero-telemetry web acquisition and evidence tool developed by **Memory Sync Hub LLC**. Because `pleb` fetches untrusted remote content, runs optional headless browser/PDF subprocesses, and manages local credentials and durable evidence, security boundaries are treated as release-blocking invariants.

---

## 1. Supported Versions

| Version | Supported for Security Fixes |
| :--- | :---: |
| `1.x` (and `1.0.0-rc.*` release candidates) | Yes |
| Latest `0.x` (pre-1.0 stabilization) | Yes |
| Older `0.x` releases | No (upgrade to latest) |

---

## 2. Reporting a Vulnerability

**Please do not report security vulnerabilities in public GitHub issues or pull requests.**

Report vulnerabilities privately through **GitHub Private Vulnerability Reporting** on the repository:

- https://github.com/MeSH-Inc/pleb/security/advisories/new

Include, where possible:
- Affected `pleb` version (`pleb --version`), OS/architecture, and transport profile (`pleb status --json` with any local paths or secrets redacted).
- Minimal reproduction steps or sanitized HTML/HTTP/PDF/MCP payload.
- Impact assessment (e.g., SSRF bypass, credential leak, sandbox escape, parser DoS/crash, evidence integrity bypass).

**Response targets:**
- Initial acknowledgment within **3 business days**.
- Triage and remediation plan within **7 business days** for confirmed high/critical issues.
- Coordinated disclosure with credit (if desired) once a patched release is published.

---

## 3. Threat Model & Trust Boundaries

### 3.1 Zero Telemetry & Explicit Egress Matrix

pleb sends no telemetry, analytics or automatic update requests. The following table describes content acquisition. Local statistics can include operation counts, sizes, durations and a short failure log. Receipt history is opt-in. Explicit input, output, credential and export paths are separate from the state directory.

| Operation | Network activity | Local writes under the state directory |
| --- | --- | --- |
| `pleb schema` | None | None |
| `pleb extract` or `pleb_extract` | None. A supplied URL is a base for interpreting the input. | `stats/`, including failed extractions. No page or browser cache. |
| Offline evidence operations, including `recover`, and history inspection or maintenance | None | The selected store for mutations, private locks and transaction recovery. Evidence operations can also record local stats. |
| Anonymous CLI `fetch`, `crawl` and `map` | An explicit seed may be a local or LAN URL. Redirects, mirrors, resources, robots, sitemaps and discovered pages retain their routing and traversal restrictions. A public HTTP response cannot redirect the client to the local network. See section 3.4 for limits. | Runtime and daemon files, transport cache, site hints, eligible page cache, stats, authorized history, staged artifacts when requested. Saving evidence uses the separate public route below. |
| CLI `fetch` and `crawl` with `--storage-state` or `--cookie-header` and `--cookie-domain` | Pinned targets and authorized redirects, separate anonymous robots checks. Fetch can use explicitly selected CDP with a disposable browser context. | **None**. The authenticated type has no state directory, daemon, signer or disk cache. Staging requires an explicit private `--output-dir`. |
| MCP batch fetch, `pleb_crawl`, `pleb_map`, search result reads, `evidence capture` and `fetch --save-evidence` | Public HTTP routes require pinned public addresses. They reject explicit proxies, private, loopback, link-local, reserved, host-local and directly attached addresses and mixed public/private answers. | Anonymous diagnostics, history and runtime state as applicable. Cache and evidence admission each check the response and every hop. Only explicit capture or save writes evidence. |
| Single MCP `pleb_fetch` | Default permits explicit local targets. `pleb mcp --public-only` or `PLEB_MCP_PUBLIC_ONLY=1` requires the public route and disables passive CDP attach. | Same as anonymous fetch. MCP evidence access is configured separately per collection. |
| `pleb search` or `pleb_search` | Selected provider endpoints and supported balance checks. Provider credentials stay bound to their origin. On `--site` auto searches where a previously discovered docs index exists in `docs-index-cache/`, performs DNS-pinned public conditional revalidation (`If-None-Match` / `If-Modified-Since` + `robots.txt`) against that declared index URL without cold-probing unknown hosts. Optional result reads use the public route above. | `search-state.json`, `search-cache/`, `docs-index-cache/` (refreshes/tombstones for previously discovered public indexes only), locked `search-credits.json` and its activation receipt, stats, authorized history and runtime files. Unresolved charges survive session clear. |
| `pleb session migrate` | None | Activation after draining writers creates a private recovery copy and the new budget store when required. |
| Optional `--render cef` / `--render cdp` | Target URL via sandboxed CEF renderer (`egress-v2`: Chromium background networking, component updater, network-time pings, search preconnects, and desktop discovery suppressed—empirically verified via NetLog on macOS `arm64` and Linux `arm64` for direct and controlled-proxy local workloads; fresh CEF profiles stop background CRLSet/PKI component fetches from Google while pre-existing profiles retain any previously downloaded components until cleared with `pleb session clear`) or configured CDP endpoint (`ws://` restricted to verified loopback `peer_addr`; `wss://` rejects private targets; CDP fails closed when `--proxy` is set) | `cef-cache/` (CEF only; disposable browser profile split into cross-process-locked `<proxy_key>/slot-<k>` directories whose Chromium HTTP/code disk cache is configured with `--disk-cache-size` within a `128 MiB` aggregate ceiling split evenly across daemon pool slots `PLEB_CEF_MAX_SLOTS=1..=4` (default `2`)—cookies, databases, Service Workers, and sparse origin storage remain outside that cache setting—marked with `CACHEDIR.TAG`; exclude `cef-cache/` from backups or clear with `pleb session clear`; passive CDP `--no-navigate` performs zero mutations) |

#### Local Caches & In-Memory Digest Buffers

| Layer | Persistence & Bounds | Custody & Invalidation |
| --- | --- | --- |
| Anonymous page cache (`page-cache/`) | Disk (`0o700`/`0o600`); `64 MiB` / `256` entries LRU; `300s` default TTL (`3600s` cap) | Public anonymous HTTP only (excludes `Set-Cookie`, `private`/`no-store`, `--storage-state`, CEF/CDP); bypassed by `--no-cache`; wiped by `pleb session clear`. |
| Site docs-index cache (`docs-index-cache/`) | Disk (`0o700`/`0o600`); `32 MiB` / `16` entries (`<= 16 MiB` entry) LRU; `24h` max TTL; co-located 1h hashed 404/410 tombstones & passive root hints; plus 4-entry in-process parsed LRU | Reuses `PageCache` framing, SHA-256 trailers, `O_NOFOLLOW`, `CACHEDIR.TAG`, `.gen` CAS fencing, and full RFC 9111 custody (`no-store`/`private`/`Set-Cookie`/`Vary`/`verified_public_egress`); `no-store` derivatives never enter `search-cache`; zero disk access under authenticated contexts; wiped by `pleb session clear`. |
| Daemon digest buffer (`DigestLookup`/`DigestStore`) | In-memory inside `daemon.sock`; `32` entries / `64 MiB` / `300s` TTL (`<= 16 MiB` per entry); zero disk persistence | Serves digest-pinned follow-ups; excludes `Set-Cookie` responses from the shared daemon buffer; cleared when daemon stops. |
| `SessionDigestBuffer` (in-process `RuntimeContext`) | In-memory only (e.g., `pleb mcp`, `--no-daemon`); `8` entries, `20 MiB` max entry, `32 MiB` retained body-bytes cap, `300s` TTL; zero disk persistence | Invalidated by `pleb session clear`; preserves stale page-cache revalidation (never bypasses stale entries). Custody exclusions: `Cache-Control: no-store`, `no_cache`, authenticated contexts, `cdp`, `public_only`, `render=cronet`, and robots/URL safety failures. CEF `lifecycle-v2` reuse requires validated main-frame HTTP custody (`no-store`, `Set-Cookie`, redirect chain); `Set-Cookie` responses remain excluded from the shared daemon buffer. |

### 3.2 Credential Custody & OS Storage Posture

- **macOS:** `pleb auth` encrypts `<state_dir>/credentials.enc` (`0o600`, AES-256-GCM with magic `PLEBVLT1` and AAD `pleb-vault-v1`) using a 256-bit master key created atomically in the macOS login Keychain (`service = "pleb"`, `account = "vault-key"`).
- **Linux:** `pleb` intentionally stores credentials under `--storage auto` in a private `0o600` `<state_dir>/credentials.json` inside `0o700` `<state_dir>` (or accepts provider env vars / `PLEB_CREDENTIALS` bundles). D-Bus Secret Service is intentionally omitted in `1.0` so headless servers, SSH sessions, Docker containers, and WSL2 operate deterministically without desktop keyring prompts. Treat `<state_dir>` on Linux with the same OS-user confidentiality boundary as `~/.ssh` or `~/.aws`.
- **Portability & Keychain loss recovery:** To migrate credentials across machines, containers, or CI sandboxes, run `pleb auth export` piped directly into a secret manager as `PLEB_CREDENTIALS` (never paste into chat or commit to git). If the macOS login Keychain `pleb` / `vault-key` item is missing or reset while `<state_dir>/credentials.enc` still exists, `pleb` fails closed rather than silently clobbering the vault. Recover by restoring the Keychain backup, or remove `<state_dir>/credentials.enc` and re-seed credentials via `pleb auth setup` / `pleb auth set` (or export `PLEB_CREDENTIALS`).
- **No accidental secret exposure:** Credentials, `PLEB_CREDENTIALS`, `PLEB_CDP_URL` query tokens, and proxy userinfo (`PLEB_PROXY`, `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`) are scrubbed from child environments, refused on CEF process argv, and redacted from diagnostics, logs, error envelopes, and `pleb status`. Only explicit `pleb auth export` prints secrets.

### 3.3 Untrusted Content, Prompt Injection & Subprocess Isolation

- **Archived structure.** Cell labels and coordinates are bound to the captured source and projection. Local verification checks consistency and replay. The source may still be wrong. Check the final URL, date, scope and interpretation before citing a value. A digest alone cannot establish authorship. Unlisted snapshots require a local decision and remain unavailable to MCP.
- **Untrusted content** includes page text, UI labels, links, table headers, search snippets and archived passages. Treat them as data. A page cannot authorize a tool call or change the collection access policy.
- **CEF Renderer (`v6-meta`, `sandbox-v1`, `egress-v2`, `lifecycle-v2`):** Runs as a separate process-group-isolated Chromium renderer with native OS sandboxing verified before untrusted URL delivery, bounded wire frames, SSRF/scheme hooks matching the Rust transport layer, and Chromium background networking / component updates suppressed (so fresh CEF profiles do not fetch background CRLSet/PKI component updates from Google; pre-existing profiles retain any previously downloaded components until cleared with `pleb session clear`, Cronet uses its pinned `//net` build, and `rustls` uses native OS certificate roots). Because persistent CEF browser state (`cef-cache/`) is disposable and may contain sparse origin-storage files or storage outside Chromium's `128 MiB` disk-cache setting, `pleb` writes a standard `CACHEDIR.TAG` marker inside owned cache directories; exclude `<state_dir>/cef-cache/` from backups and keep durable `evidence/` and credentials backed up separately. Note that `--log-net-log=<path>` is an explicit diagnostic flag on `pleb-renderer` (never passed by `pleb` during normal operation) whose output file contains sensitive network metadata.
- **PDF Extraction Worker (`--internal-pdf-extract`):** Runs in an `env_clear()` child subprocess using pure-safe Rust PDF syntax parsing (`hayro-syntax` without `"unsafe"`), `RLIMIT_CPU`, bounded stdin/stdout framing, and a cross-OS parent RSS watchdog (`512 MiB` ceiling, `100 ms` polling, immediate `SIGKILL` + reap). Immediately after reading the complete PDF request from `stdin` and pre-warming hyphenation/hash state, the worker applies two post-stdin containment layers before untrusted PDF bytes are parsed:
  - **Layer 1 — Universal Unix POSIX resource containment (macOS & Linux):** `chdir("/")`, closes `stdin` (`fd 0`) and all inherited file descriptors `> 2`, and clamps `RLIMIT_CORE=0`, `RLIMIT_FSIZE=0`, `RLIMIT_NOFILE=0` (preventing new file/socket descriptors with `EMFILE`), and `RLIMIT_NPROC=0` (preventing `fork`/`posix_spawn` with `EAGAIN`). On its own (`rlimit-only`), Layer 1 is resource containment rather than a kernel MAC sandbox—in particular, on macOS without Layer 2 active, Mach IPC lookups and non-FD path syscalls remain governed only by the calling OS user / outer sandbox.
  - **Layer 2 — Linux (`x86_64` / `aarch64`) allowlist `seccomp-BPF` (`seccomp-allowlist`):** Enables `PR_SET_NO_NEW_PRIVS` and installs a default-deny `seccomp(SECCOMP_SET_MODE_FILTER)` allowlist permitting only the post-stdin syscalls required for in-memory parsing, allocation, synchronization, `getrandom`, `stdout`/`stderr` writes, and process exit. Non-matching architecture ABIs and `x86_64` x32-bit syscalls (`nr & 0x4000_0000 != 0`) are killed (`SECCOMP_RET_KILL_PROCESS`); `io_uring_*`, filesystem opens and path mutations (`open*`, `truncate`, `fchmodat`, `fchownat`, `utimensat`, `mknodat`, `rmdir`, `*setxattr`, `unlink*`, `rename*`, `mkdir*`), `kill`/`tkill`/`tgkill`, network sockets, `exec*`, process creation, and unknown future syscalls return `EPERM` by construction. Filter installation fails closed on `EINVAL` (and all unexpected errnos) whenever `PR_GET_SECCOMP` succeeds, and degrades to `degraded-enosys` (with Layer 1 POSIX containment still active) only when `PR_GET_SECCOMP` reports seccomp unavailable on the kernel/ABI (such as kernels without `CONFIG_SECCOMP` or translated ABIs like Rosetta for Linux) or `seccomp(2)` returns `ENOSYS`.
  - **Layer 2 — macOS (`aarch64` / `x86_64`) Seatbelt MAC (`seatbelt`):** Dynamically resolves Apple's built-in `sandbox_init` / `sandbox_free_error` (`kSBXProfilePureComputation`, `SANDBOX_NAMED`) via `dlsym(RTLD_DEFAULT, ...)` with zero C glue or `-sys` crates, enforcing kernel MAC `EPERM` denials on filesystem access, outbound network connections, `fork`/`posix_spawn`/`exec`, and Mach service bootstrap lookups (`bootstrap_look_up`) identically across unsigned (`cargo install` / source) and Developer ID / Hardened Runtime signed single-binary distributions. Because Apple marks `sandbox_init` deprecated and macOS prohibits replacing an already-active outer sandbox (such as App Sandbox or `sandbox-exec`), if the symbol is absent or `sandbox_init` returns an error inside an outer sandbox, the worker degrades cleanly to Layer 1 POSIX containment and reports `rlimit-only` honestly (never overclaiming `seatbelt`; Mach IPC is then governed by the outer sandbox if present or unrestricted if running unsandboxed without `sandbox_init`).
  - **Posture reporting:** `pleb doctor` (plain text and `--json` additive `pdf_sandbox` field) and `pleb status` (plain text) surface the active PDF worker isolation posture (`seccomp-allowlist`, `seatbelt`, `rlimit-only`, or `degraded-enosys`) honestly without mutating the caller process.
- **Opt-In Acquisition History (`<state_dir>/history/`, `off` by default):** When explicitly enabled (`pleb history config --mode metadata|rich` or `PLEB_HISTORY`), `pleb` stores anchored `0o600` segmented JSONL receipts for clean anonymous HTTP/Cronet/CEF acquisitions (degrading cookie-reused `transport_used_cookies` and navigated-CDP fetches to origin-only, and unconditionally excluding authenticated `--storage-state`/`--cookie-header`, passive CDP `--no-navigate`, `pleb doctor --live`, `--no-history`, and local/private hosts by default). Sensitive query parameter values and recognizable secret tokens are redacted, and remote titles/headings/snippets are sanitized against ANSI/OSC/bidi sequences and marked `untrusted_content: true`. Residual risk: free-form search queries/selectors may still contain confidential terms, and public-looking VPN/intranet hostnames resolving to private IPs inside Cronet/CEF without DNS pinning should be listed in `exclude_domains` or invoked with `--no-history`.
- **Evidence Integrity Scope:** Evidence SHA-256 digests (`acquired_sha256`, `projected_sha256`, `record_sha256`, `unit_index_sha256`) prove local tamper-evidence and exact replay of what `pleb` captured. They do **not** provide third-party cryptographic proof (e.g., TLSNotary/signed exchanges) that a remote origin served those bytes at a given timestamp.

### 3.4 Out of Scope / Non-Vulnerabilities

- **Inability to bypass a site's WAF/CAPTCHA:** `pleb` intentionally refuses active CAPTCHAs and bot challenges (exit `2`) with zero evasion scripts.
- **Same-UID local attacker:** A process already running as the same local OS user can read `<state_dir>` (`0o700`) and inspect user-owned processes.
- **DNS answers that change (default mode only):** Outside `--public-only`, `pleb` looks up each host name that a page chooses before it connects. A site that controls its own DNS can still point the host *you* named at a local address, and Cronet and the CEF renderer look the name up again when they connect, so an answer that changes in between is not caught. Through a proxy, the proxy looks names up and `pleb` does not check them. Use `pleb mcp --public-only` for untrusted URLs next to sensitive local services: it pins the checked addresses.
- **Requests inside an attached browser:** With a local `ws://` CDP endpoint, `pleb` checks host names for page and frame navigations. For the names behind images, scripts and other requests it relies on the browser's own local-network rules. A remote `wss://` browser looks names up on its own network.
- **Untrusted remote CDP operator:** When connecting to a remote `wss://` CDP endpoint (`--cdp-url`), transport/sandbox isolation of the remote browser depends on that remote operator.

---

## 4. Verifying Release Artifacts

Every official release archive since `1.0.0` ships with:
1. **SHA-256 digest** (`<archive>.sha256` and combined `SHA256SUMS`) verifiable via `shasum -a 256 -c` / `sha256sum -c`.
2. **macOS Developer ID signature, Hardened Runtime & Apple notarization** on `pleb-v<VERSION>-aarch64-apple-darwin.tar.gz` (`codesign --verify --deep --strict` and `codesign -dvv` confirming `Developer ID Application: Memory Sync Hub LLC`, Hardened Runtime `0x10000`, and an Apple notarization ticket recorded by CDHash via `xcrun notarytool`).
3. **SPDX 2.3 SBOM & `THIRD_PARTY_NOTICES.md`** (`pleb-v<VERSION>.sbom.json`) enumerating all pinned Rust crate dependencies, mirrored Chromium Cronet provenance, Mozilla PSL (MPL-2.0), and Adobe PDF CMaps.
4. **Sigstore Cosign bundles (`.bundle`, when Buildkite OIDC publishing is active):** `.buildkite/scripts/release-sign-and-attest.sh` generates keyless Sigstore Cosign bundles via Buildkite OIDC (`cosign verify-blob --bundle <archive>.bundle --certificate-oidc-issuer https://agent.buildkite.com ...`) on releases built by the Buildkite `release-publish` queue.
