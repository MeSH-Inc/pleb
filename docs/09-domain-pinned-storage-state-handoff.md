# Milestone 9 Specification: Domain-Pinned `storageState.json` Authenticated Handoff

## 1. Context and Scope

Milestones 7 and 8 closed static ARIA disclosure rescue (`--expand`), passive tab capture (`--no-navigate`), offline extraction (`pleb extract`), declarative pre-capture reveal/scroll (`--reveal`, `--scroll`), and passive XHR dataset indexing (`Network XHR`). When an interactive browser session (Playwright or a user-assisted browser) clears a `login_wall` or `cookie_wall` and exports Playwright's standard `storageState.json` (`{ "cookies": [...], "origins": [...] }`), agents often need to fetch many authenticated pages or same-origin JSON APIs at `pleb`'s speed (`Cronet` Chrome TLS + compact Markdown extraction + `--focus` / `--section`) without driving a full browser per URL.

Milestone 9 adds **domain-pinned, ephemeral `storageState.json` handoff** to `pleb fetch` and `pleb crawl` (`--storage-state <path|->` paired with mandatory `--cookie-domain <host>`), executing inside an isolated `AuthenticatedRuntime` so session credentials never cross origins, never touch `~/.pleb`, and never contaminate shared daemon, CEF, or browser contexts.

### Architectural Decisions and Security Boundaries

- **Mandatory `--cookie-domain <host>` pinning**: Passing `--storage-state` without `--cookie-domain` (or vice versa) fails loud (`exit 1`). Rationale: browser-exported `storageState.json` files frequently include SSO, IdP, and third-party cookies; an explicit pin bounds cookie eligibility to a validated non-public-suffix DNS subtree while each explicitly requested document further binds automatic follow-ups to its exact `(scheme, canonical_host, effective_port)` origin.
- **Dedicated `AuthenticatedRuntime` selected before `RuntimeContext::new`**: Authenticated invocations never call `ensure_private_dir(&state_dir)`, never fail when a background daemon owns `~/.pleb`, never talk to `daemon.sock`, never construct `CefRenderer`, never read/lock/write `site-cache.json`, and never load Web Bot Auth credentials. Rationale: avoids contaminating `~/.pleb/data/` or `site-cache.json`, eliminates daemon protocol churn (`PROTOCOL_VERSION` stays `5`), and ensures an ambient running daemon cannot block authenticated runs.
- **Invocation-owned cookieless HTTP clients**: Primary and HTTP/1.1 fallback clients are constructed per invocation with automatic cookie jars (`cookie_store(false)`) and automatic redirects (`redirect::Policy::none()`) disabled. The guarded hop-by-hop executor is the sole authority for attaching `Cookie` headers.
- **CEF exclusion**: `--storage-state` rejects explicit `--render cef` (`exit 1`), and authenticated `--render auto` stays HTTP-only across site rules, selector/layout requests, and network-error escalation (never escalating to `cef-cache/`). Browser-only features (`--reveal`, `--scroll`, `--wait-for-selector`, `--format axtree`) require explicit `--render cdp`. Rationale: CEF shares a persistent browser profile per proxy slot.
- **Disposable CDP `BrowserContext` isolation**: Credentialed `--render cdp` requires an explicitly trusted `/devtools/browser` endpoint that supports `Target.createBrowserContext({ disposeOnDetach: true })`, `Target.disposeBrowserContext`, acknowledged `Fetch.enable`, and child-target containment. Closing only a target in the default browser context is forbidden. `--storage-state` rejects `--no-navigate` and `/devtools/page/<id>` (`exit 1`). Note: a remote CDP operator or any client holding browser-wide debugging authority can still inspect the context; credentialed CDP is only supported against operator-trusted endpoints.
- **CLI-only surface (omitted from MCP `pleb_fetch`)**: MCP `pleb_fetch` intentionally omits `storage_state`. Rationale: accepting filesystem paths over MCP creates a local file-existence and permission oracle reachable from untrusted page prompt injections.
- **Automatic Web Bot Auth suppression**: Credential lookup and RFC 9421 signing are skipped before touching Keychain or credential files. Rationale: avoids cryptographically correlating a bot `keyid` with a user's authenticated session.
- **Zero durable `~/.pleb/artifacts/` writes**: Authenticated fetches never write response bodies into `~/.pleb/artifacts/`. `--stage`, `--stage-resources`, and file-writing `--resources` (`diagrams`, `all`) require an explicit private output directory (`--output-dir <DIR>` created/verified `0o700`), and `-o <PATH>` writes atomically with `0o600` permissions.
- **Zero CAPTCHA or login automation**: `pleb` never submits credentials or solves challenges. Expired/rejected sessions classify into `FetchError::Blocked` (`login_wall`, exit `2`) or `FetchError::Challenge` (exit `2`).

---

## 2. Input Contract and File Hygiene (`src/auth/storage_state.rs`)

### 2.1 Accepted Playwright `storageState.json` Schema

```json
{
  "cookies": [
    {
      "name": "session_id",
      "value": "...",
      "domain": ".app.example.com",
      "path": "/",
      "expires": 1893456000,
      "httpOnly": true,
      "secure": true,
      "sameSite": "Lax"
    }
  ],
  "origins": [
    {
      "origin": "https://app.example.com",
      "localStorage": [{ "name": "theme", "value": "dark" }]
    }
  ]
}
```

- Unknown security-sensitive cookie fields such as Playwright's `partitionKey` (CHIPS partitioned cookies) are **rejected** rather than silently downgraded into unpartitioned cookies.

### 2.2 Bounds and Validation Constants

| Constant | Value | Purpose |
| :--- | :--- | :--- |
| `MAX_STORAGE_STATE_BYTES` | `2 * 1024 * 1024` (`2 MiB`) | Hard file / `stdin` input ceiling prior to JSON parse |
| `MAX_PINNED_COOKIES` | `128` | Maximum eligible cookies retained after domain filtering |
| `MAX_COOKIE_HEADER_BYTES` | `16 * 1024` (`16 KiB`) | Maximum serialized `Cookie` header length per HTTP hop (including `; ` separators) |
| `MAX_ORIGIN_STORAGE_ENTRIES` | `64` | Maximum `localStorage` key/value pairs seeded on CDP disposable contexts |
| `MAX_ORIGIN_STORAGE_BYTES` | `128 * 1024` (`128 KiB`) | Total serialized byte cap for CDP `localStorage` seeding |
| `MAX_AUTH_BATCH_URLS` | `1000` | Hard URL count ceiling for authenticated batch `stdin` input (`1 MiB` raw byte cap) |

### 2.3 TOCTOU-Safe File, `stdin`, and Memory Handling

- **Unix path mode (`--storage-state <PATH>`)**:
  1. Open **once** with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (`O_NOFOLLOW` rejects symlinks on the final path component; `O_NONBLOCK` prevents a FIFO from blocking before type validation).
  2. Call `fstat` (`file.metadata()`) on the opened file descriptor: require `meta.is_file()` (regular file), `meta.uid() == libc::geteuid()`, and `meta.mode() & 0o077 == 0` (`0o600` or stricter).
  3. Read from that same descriptor via `file.take(MAX_STORAGE_STATE_BYTES as u64 + 1)` into a `ZeroizingBytes` guard, failing loud if bytes read exceed `MAX_STORAGE_STATE_BYTES` even if the file grew concurrently.
- **Windows path mode**: Until handle-based reparse-point, file-type, owner, and DACL verification is implemented on Windows, reject path mode on Windows and accept bounded `--storage-state -` (`stdin`) only.
- **Pipe mode (`--storage-state -`)**:
  1. Reads at most `MAX_STORAGE_STATE_BYTES + 1` bytes from `stdin` into `ZeroizingBytes` so Playwright can hand off session state without touching disk.
  2. Fails loud (`exit 1`) if combined with batch `stdin` URL mode (`pleb fetch -`); file-backed `--storage-state <PATH>` with `pleb fetch -` and `--storage-state -` with positional URLs are both allowed.
- **Bounded zeroization scope**:
  - Raw `ZeroizingBytes` input buffers (on both success and error paths) and `SecretString` cookie/`localStorage` values are redacted in `Debug` and zeroized on drop.
  - Reqwest `Cookie` `HeaderValue`s are marked `set_sensitive(true)`.
  - Zeroization is explicitly scoped to buffers owned by `pleb`; downstream allocator copies inside `reqwest`, Cronet C++ internals, or serialized CDP JSON strings cannot be guaranteed zeroized by Rust alone, so intermediate copies are minimized.

---

## 3. Domain Pinning, Public Suffix Validation, and RFC 6265 Semantics

### 3.1 `--cookie-domain <HOST>` Parsing and Public Suffix Guard

- Parse `--cookie-domain` directly as a bare DNS hostname (never via a fabricated URL that could accept userinfo/escapes):
  - Reject empty values, whitespace, URL delimiters (`://`, `/`, `?`, `#`, `@`, `:`), percent-escapes, wildcards (`*`), leading or trailing dots, empty labels, labels > `63` octets, total length > `253` octets, and any canonical IPv4/IPv6 literal (including alternate numeric IPv4 spellings such as octal/decimal/hex).
  - Canonicalize IDNA to lowercase ASCII punycode.
  - Validate against a maintained offline Public Suffix List (ICANN + PRIVATE sections, wildcard and `!` exception rules, via an embedded offline PSL dataset or crate): reject any host that is itself a public suffix (e.g., `com`, `co.uk`, `github.io`, `workers.dev`, `amazonaws.com`) so a pin is always at least one registrable label below a public suffix.
- **Localhost test exception**: Allow exact `localhost` (not `.localhost` descendants or IP literals) paired with an explicit request port on `http://localhost:<port>` for hermetic local testing. All non-`localhost` targets must use `https://`.
- **Pin vs. Origin distinction**: `--cookie-domain` is the upper bound for imported cookie scope and explicitly requested URLs; each explicitly requested document binds its automatic follow-ups (redirects, mirrors, meta-refresh, resources, crawl children) to its own exact `(scheme, canonical_host, effective_port)` origin.

### 3.2 Import Validation and Per-Hop RFC 6265 / `SameSite` Eligibility

1. **Host-only vs. domain scope**:
   - Record `host_only` **before** stripping Playwright's leading `.`: a cookie without a leading `.` in `storageState.json` is `host_only = true` (matches exact canonical host equality only); a cookie with a leading `.` is `host_only = false` (domain cookie).
   - Apply the same strict DNS canonicalization and public-suffix rejection to every cookie's `domain`.
   - For host-only cookies: require `cookie.domain == pin || cookie.domain.ends_with(&format!(".{pin}"))`, and send only when `request_host == cookie.domain`.
   - For domain cookies: independently require `cookie.domain` is within `pin` (`cookie.domain == pin || cookie.domain.ends_with(&format!(".{pin}"))`) **and** `request_host` domain-matches `cookie.domain` on a label boundary. Broader parent cookies (e.g., `.example.com` when `--cookie-domain docs.example.com`) are silently excluded without rewriting or suggesting a broader pin.
2. **Name, value, prefixes, and duplicates**:
   - Require non-empty RFC 6265 / RFC 7230 HTTP token `name` and valid RFC 6265 cookie-value octets (rejecting CR, LF, NUL, `;`, whitespace, and controls; quoted values accepted only if outer `"` wraps valid cookie-octets).
   - Reject invalid cookie prefixes: `__Secure-*` requires `secure == true`; `__Host-*` requires `secure == true`, `host_only == true`, and `path == "/"`.
   - Reject cookies carrying `partitionKey` (unsupported CHIPS state).
   - Preserve same-name cookies with distinct `(domain, path)` scopes; fail loud on conflicting duplicate `(name, domain, path)` entries in the import file.
3. **Expiry and path matching**:
   - Accept **only** exact `-1` (or omitted/null) as the Playwright session-cookie sentinel; require finite positive Unix timestamps otherwise (reject `0`, `NaN`, `Infinity`, or other negative numbers). Recheck expiry against wall-clock time on every send.
   - Require `path` to start with `/`. Match against the raw percent-encoded request path (without decoding) per RFC 6265 §5.1.4: exact match, OR `cookie.path.ends_with('/') && req_path.starts_with(cookie.path)`, OR `req_path.starts_with(cookie.path) && req_path.as_bytes().get(cookie.path.len()) == Some(&b'/')`.
4. **`Secure` and `SameSite` enforcement**:
   - Validate `sameSite` in `["Strict", "Lax", "None"]` (default `Lax` if omitted); require `secure == true` whenever `sameSite == "None"`.
   - Drop `secure == true` cookies on any non-`https` request (`http://localhost:<port>`).
   - Carry request purpose (`TopLevelNavigation` vs. `Subresource`), initiating site, and redirect chain into `PinnedCookieJar::cookie_header_for(...)` so `SameSite=Strict` is excluded on cross-site navigations/subresources and `SameSite=Lax` follows RFC 6265bis safe top-level GET rules.
5. **Deterministic ordering and 16 KiB cap**:
   - Sort matching cookies by descending `path.len()`, then stable import index (preserving export order as a deterministic substitute for unavailable creation timestamps).
   - Serialize `name=value` joined by `; ` and count separators against `MAX_COOKIE_HEADER_BYTES` (`16 KiB`); fail loud before transmitting on overflow rather than truncating mid-cookie.

---

## 4. Isolated Transport Execution (`AuthenticatedRuntime`)

### 4.1 Ephemeral HTTP Execution, Rotation, and Secondary Requests

Generalize `execute_signed_get` into a unified hop-by-hop guarded executor (`execute_guarded_get`) owned by `AuthenticatedRuntime`:

- **Dedicated cookieless single-hop clients**:
  - `reqwest` (both default and HTTP/1.1 fallback): fresh per-invocation client with `.cookie_store(false)` and `.redirect(Policy::none())`.
  - `Cronet` (`--features cronet`): first remediate the native executor/shutdown lifecycle hazard in `src/transport/cronet.rs` (use a non-inline executor satisfying `cronet.idl`, keep engine/executor ownership alive until terminal callbacks complete, shut down off the network thread, and align `Read` error buffer ownership with `url_request.cc`), then add an ephemeral constructor `Engine::new_ephemeral(...)` that skips directory creation and `storage_path_set`, selects `HTTP_CACHE_MODE_DISABLED = 0`, and leaves file NetLog disabled. Verify on shipped macOS and Linux binaries that two independent ephemeral engines share zero cookies and touch zero files.
- **Secret-safe header delivery**:
  - Never place `Cookie` values in `RequestHeaderOptions` (which derives `Debug` and `Serialize` for `daemon.sock`). Pass an unserializable `EphemeralAuthHeader(SecretString)` directly into the in-process transport call.
- **Deterministic single-behavior `Set-Cookie` rotation**:
  - Capture repeated `Set-Cookie` response headers individually (never comma-folded) on both intermediate redirects and final responses for `AuthenticatedRuntime`.
  - Apply RFC 6265 parsing (`Domain` attribute presence sets `host_only = false`, default-path per §5.1.4, `Max-Age` precedence over `Expires`, expiry/deletion, `__Host-`/`__Secure-` prefix rules, secure-overwrite rules) validated strictly against the setting URL and `--cookie-domain` into the invocation's private in-memory `PinnedCookieJar` before the next request.
  - Because mutable session rotation cannot safely race across concurrent requests, authenticated `pleb crawl` and multi-URL `pleb fetch` serialize requests (`concurrency = 1`) through the shared invocation jar.
- **Strict origin & secondary request containment**:
  - On every redirect hop (`301|302|303|307|308`, max `10` hops) and HTML `<meta http-equiv="refresh">`: validate `is_safe_redirect_url`, reject any `https -> http` downgrade across the entire chain (even for non-`Secure` cookies), omit authenticated `Referer` on origin changes, and recompute `Cookie` strictly for the hop URL (automatically omitting cookies if a hop leaves `--cookie-domain`).
  - Skip off-origin raw-source rewrites (e.g. GitHub blob -> `raw.githubusercontent.com`) and off-origin Markdown mirrors before any network I/O; keep same-origin `--source negotiate` subject to the same per-hop redirect guard; propagate policy errors distinctly from optional mirror 404s.
  - `robots.txt` lookups (including redirects and `Crawl-delay`) run on a separate anonymous, cookieless client whose responses never enter `PinnedCookieJar`.
  - `pleb crawl` stays bound to the validated initial seed origin (never adopting a redirected foreign origin), uses guarded HTTP-only fetches, and verifies every child's final origin before collecting content or enqueueing links. `pleb map` and `pleb search` remain outside `AuthenticatedRuntime`.

### 4.2 Disposable-Context CDP Execution (`src/transport/cdp.rs`)

When `--render cdp` is combined with `--storage-state` and `--cookie-domain`:

1. **Positive browser-endpoint validation**: Validate effective `--cdp-url` / `PLEB_CDP_URL` is a `/devtools/browser` endpoint (reject `/devtools/page/<id>` and unrecognized paths).
2. **Disposable `BrowserContext` lifecycle**:
   - Call `Target.createBrowserContext({ "disposeOnDetach": true })`; require a non-empty `browserContextId` (treat `-32601` or empty ID as terminal `ProtocolMismatch`).
   - Call `Target.createTarget({ "url": "about:blank", "browserContextId": ctx_id })` and verify via `Target.getTargetInfo` that the target's `browserContextId` equals `ctx_id` before sending any secrets.
   - Always invoke `Target.disposeBrowserContext({ "browserContextId": ctx_id })` in teardown on success, partial setup failure, timeout, or cancellation (before closing WebSocket).
3. **Acknowledged network & child-target containment**:
   - Require `Fetch.enable` acknowledgment before `Page.navigate` (failure is terminal, never best-effort).
   - Enforce the authenticated origin and no-downgrade policy on `Fetch.requestPaused`; fail requests violating the policy or carrying malformed events.
   - Enable `Target.setAutoAttach({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true })` (terminal if unsupported) and abort/close unauthorized child targets (popups, out-of-process frames, service workers) before execution so child targets cannot read or leak context cookies.
4. **Cookie & one-shot `localStorage` seeding**:
   - Seed pinned, non-expired cookies via `Network.setCookies` preserving `httpOnly`, `secure`, `sameSite`, and `path`; omit `expires` for session cookies; seed `host_only` cookies using a scoped `url` (`https://<host><path>`) with no `domain` field. Fail loud on `-32601` or RPC error.
   - If `origins` contains entries whose exact `(scheme, host, effective_port)` matches the target URL, seed them via `Page.addScriptToEvaluateOnNewDocument` using structured JSON data, guarded by `window === window.top && location.origin === expectedOrigin && !window.__plebLsSeeded`, removing the script via `Page.removeScriptToEvaluateOnNewDocument` after load and verifying writes succeeded.
5. **Passive XHR indexing disabled by default**: When `--storage-state` is active, skip `filter_and_index_xhr_datasets` by default so authenticated API endpoints with opaque tokens are never silently promoted into high-salience `ResourceKind::Dataset` entries.
6. **Per-operation CDP isolation**: Each CDP render runs in its own fresh disposable context; cookies rotated inside CDP do not persist after `Target.disposeBrowserContext`.

### 4.3 Sanitized Authenticated Diagnostics

Under `AuthenticatedRuntime`, enforce a strict diagnostic allowlist across `-v`, `RUST_LOG`, `stderr`, `--json`/`--jsonl` error envelopes, advisory warnings, and `crawl` `failed_pages`:

- **Allowed fields**: operation name, normalized origin (`scheme://host[:port]`), HTTP status code, typed error kind / `block_reason`, and numeric backend error code.
- **Excluded at creation time**: raw URL paths, query strings, fragments, response/diagnostic headers, raw CDP RPC error strings, and cookie/storage input values.
- User-requested document `content` remains distinct from diagnostics.

---

## 5. CLI Contract and Unified Preflight (`src/main.rs`)

Add to `pleb fetch` and `pleb crawl` (with `--output-dir <DIR>` on `pleb fetch` for explicit private authenticated staging):

- `--storage-state <PATH|->`: Path to a `0o600` Playwright `storageState.json` file, or `-` to read from `stdin`.
- `--cookie-domain <HOST>`: Mandatory bare DNS hostname pinning cookie eligibility when `--storage-state` is provided.
- `--output-dir <DIR>`: Required private (`0o700`) destination directory whenever authenticated `--stage`, `--stage-resources`, or file-writing `--resources` (`diagrams`, `all`) is requested.

### Unified Preflight Validation (Runs Before Runtime Creation, Network I/O, or Output)

Reject upfront with `exit 1` (`kind: "invalid_input"`) if any of the following hold:

1. `--storage-state` without `--cookie-domain`, or `--cookie-domain` without `--storage-state`.
2. Invalid `--cookie-domain` (non-DNS syntax, IP literal, public suffix, trailing dot, wildcard, port).
3. `--storage-state` combined with `--render cef`, `--no-navigate`, `/devtools/page/<id>`, or `--render cdp --format raw`.
4. `--storage-state -` combined with batch `stdin` URLs (`pleb fetch -`).
5. Authenticated `--stage`, `--stage-resources`, or `--resources diagrams|all` without `--output-dir <DIR>` (while allowing `--resources none|manifest` and in-memory `--resources transcripts`, plus `-o <PATH>` for single-URL / `--format raw` written atomically at `0o600`).
6. Any initial URL (across positional args, bounded `stdin` batch up to `1000` URLs / `1 MiB`, or `pleb crawl` seed) has userinfo (`user:pass@`), non-`https` scheme (other than exact `http://localhost:<port>`), or host outside `--cookie-domain`.
7. File open / `fstat` / size / JSON / cookie-grammar / duplicate-identity validation fails.
8. **Empty usable state**: HTTP mode has `0` non-expired cookies matching `--cookie-domain` (fail preflight loud so a cookieless public response never masquerades as authenticated); CDP mode allows `0` cookies only when `origins` provides non-empty valid `localStorage` entries for the exact target origin.

---

## 6. Wave Implementation and Observable Isolation Verification Plan

Implement in dependency order following `AGENTS.md` Tier 3 Wave protocol:

1. **Wave 1 — `PinnedCookieJar`, PSL, TOCTOU Reader & Preflight (`src/auth/storage_state.rs`, `src/auth.rs`)**:
   - Implement `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` + `fstat` bounded reader, offline Public Suffix List validation, strict DNS host canonicalization, full RFC 6265 + `SameSite` + prefix + `partitionKey` validation, `Set-Cookie` rotation parser, and `MAX_COOKIE_HEADER_BYTES` enforcement.
   - Unit tests covering symlinks, FIFOs, `0o644` permissions, UID mismatch, oversized files, public suffixes (`co.uk`, `github.io`), IP literals, trailing dots, parent-domain exclusion, `host_only` vs. domain scope, `SameSite=Strict/Lax/None`, `__Host-`/`__Secure-`, `partitionKey` rejection, `-1` vs. `0` expiry, encoded path matching, and 16 KiB overflow.
2. **Wave 2 — Cronet Native Lifetime Hardening & `AuthenticatedRuntime` Ephemeral HTTP (`src/transport/cronet.rs`, `src/transport/mod.rs`, `src/transport/web_bot_auth.rs`, `src/context.rs`, `src/fetch.rs`, `src/crawl.rs`)**:
   - Fix Cronet executor/shutdown lifetime contract and add `Engine::new_ephemeral` (`HTTP_CACHE_MODE_DISABLED = 0`, no `storage_path`); add `cookie_store(false)` single-hop reqwest primary & HTTP/1.1 fallback; route authenticated fetches & crawls through `AuthenticatedRuntime` with serialized `Set-Cookie` rotation, anonymous cookieless `robots.txt` client, zero `site-cache.json` reads/locks/writes, and allowlisted diagnostics.
   - Observable isolation tests: prepopulated `site-cache.json` + running ordinary `daemon.sock` (verify zero reads/locks/writes and no daemon conflict); two independent ephemeral engines; intentionally cookieless redirect hop after `Set-Cookie` on Cronet, reqwest, and forced HTTP/1.1 fallback; `https -> http` downgrade rejection; off-origin mirror/raw-source skip; sentinel cookie values verified absent from `-v`, `stderr`, JSON/JSONL, and crawl failures; Cronet cancellation/failed-read/repeated-shutdown stress tests.
3. **Wave 3 — Disposable-Context CDP Seeding (`src/transport/cdp.rs`)**:
   - Implement `Target.createBrowserContext({ disposeOnDetach: true })`, target-context verification, `Target.disposeBrowserContext` teardown on all exit paths, mandatory `Fetch.enable`, child-target auto-attach blocking, `Network.setCookies` (preserving `host_only`, `httpOnly`, `secure`, `sameSite`, `path`, session expiry), one-shot top-level `localStorage` seeding + script removal, and default XHR indexing suppression.
   - Mock & live CDP isolation tests: two live contexts holding different values for the same cookie and `localStorage` key, mid-setup disconnect cleanup, `-32601` terminal failures for `createBrowserContext`/`setCookies`/`Fetch.enable`, sibling-host exclusion for `host_only` cookies, and child-target blocking.
4. **Wave 4 — CLI Wiring, Private Staging, Docs Parity & Subtraction Pass (`src/main.rs`, `README*.md`, `llms*.txt`, `skills/pleb/SKILL.md`, `tests/cli_tests.rs`)**:
   - Wire `--storage-state`, `--cookie-domain`, and `--output-dir` into `pleb fetch` and `pleb crawl` behind unified preflight, enforce zero `~/.pleb/artifacts/` writes under auth, update docs/skill parity, and close behind a net-negative Subtraction Pass + full verification gate (`ratchet == 1.000`, `untyped_error_matches == 0`).
