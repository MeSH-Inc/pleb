# Milestone 9 Specification: Domain-Pinned `storageState.json` Authenticated Handoff

## 1. Context and Scope

Milestones 7 and 8 closed the static disclosure (`--expand`), passive tab capture (`--no-navigate`), offline extraction (`pleb extract`), declarative pre-capture reveal/scroll (`--reveal`, `--scroll`), and passive XHR dataset indexing (`Network XHR`) gaps. One remaining escalation workflow occurs when an interactive browser session (Playwright or a user-assisted browser) clears a `login_wall` or `cookie_wall` and exports Playwright's standard `storageState.json` (`{ "cookies": [...], "origins": [...] }`), after which an agent needs to fetch many authenticated pages or same-origin JSON APIs at `pleb`'s speed (`Cronet` Chrome TLS + compact Markdown extraction + `--focus` / `--section` / `--stage-resources`) without driving a full browser for every URL.

Milestone 9 adds **domain-pinned, ephemeral `storageState.json` handoff** to `pleb fetch` and `pleb crawl` (`--storage-state <path|->` paired with mandatory `--cookie-domain <host>`), with strict fail-closed isolation so session credentials never leak across origins, never persist into `~/.pleb`, and never contaminate shared daemon or CEF profiles.

### Architectural Decisions and Security Boundaries

- **Mandatory `--cookie-domain <host>` pinning**: Passing `--storage-state` without `--cookie-domain` fails loud (`exit 1`). Rationale: browser-exported `storageState.json` files frequently include SSO, identity-provider, and third-party cookies; explicit host pinning bounds cookie eligibility strictly to the declared domain and its subdomains (never parent domains, never public suffixes, never unrelated hosts).
- **Ephemeral in-process execution (zero daemon IPC, zero disk cookie persistence)**: Authenticated fetches bypass `daemon.sock` and use an isolated, memory-only HTTP transport (`disable_redirects: true`, no persistent disk cookie jar, no `site-cache.json` reads or writes). Rationale: prevents caller session cookies from contaminating the long-lived daemon's shared `~/.pleb/data/` Cronet cookie database and avoids bumping `daemon::PROTOCOL_VERSION` (`5`) or transmitting session tokens over IPC.
- **CEF `cef-cache/` exclusion**: `--storage-state` rejects explicit `--render cef` (`exit 1`) and never auto-escalates to local CEF in `--render auto`. Rationale: CEF maintains a shared persistent browser profile per proxy slot; injecting per-invocation session cookies into a shared profile leaks sessions into subsequent unauthenticated runs.
- **Owned-target CDP support only**: `--render cdp` accepts `--storage-state` only on `/devtools/browser` endpoints where `pleb` creates and closes an isolated target (`Target.createTarget` -> `Network.setCookies` -> `Page.navigate` -> `Target.closeTarget`). Combining `--storage-state` with `--no-navigate` or `/devtools/page/<id>` fails loud (`exit 1`) so user tabs are never mutated.
- **CLI-only surface (omitted from MCP `pleb_fetch`)**: MCP `pleb_fetch` intentionally does not expose a `storage_state` filesystem path parameter. Rationale: exposing arbitrary file paths over MCP would create a local file-existence and permission oracle reachable from untrusted page prompt injections.
- **Automatic Web Bot Auth suppression**: When `--storage-state` is active, RFC 9421 Web Bot Auth signing is automatically disabled for that invocation. Rationale: avoids cryptographically correlating a shared bot `keyid` with a user's authenticated session cookies.
- **Zero CAPTCHA or login automation**: `pleb` never fills credentials, submits login forms, or solves challenges. Expired or rejected sessions still classify into `FetchError::Blocked` (`login_wall`, exit `2`) or `FetchError::Challenge` (exit `2`).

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

### 2.2 Bounds and Validation Constants

| Constant | Value | Purpose |
| :--- | :--- | :--- |
| `MAX_STORAGE_STATE_BYTES` | `2 * 1024 * 1024` (`2 MiB`) | Hard file / `stdin` input ceiling prior to JSON parse |
| `MAX_PINNED_COOKIES` | `128` | Maximum eligible cookies retained after domain filtering |
| `MAX_COOKIE_HEADER_BYTES` | `16 * 1024` (`16 KiB`) | Maximum serialized `Cookie` header length per HTTP hop |
| `MAX_ORIGIN_STORAGE_ENTRIES` | `64` | Maximum `localStorage` key/value pairs seeded on CDP owned targets |
| `MAX_ORIGIN_STORAGE_BYTES` | `128 * 1024` (`128 KiB`) | Total serialized byte cap for CDP `localStorage` seeding |

### 2.3 File and `stdin` Security Checks

- **Path mode (`--storage-state <PATH>`)**:
  1. Inspect via `symlink_metadata`: reject symlinks and non-regular files (`exit 1`).
  2. On Unix, reject permissions looser than `0o600` (`mode & 0o077 != 0`, matching `credentials.json` hygiene in `src/auth.rs`).
  3. Enforce `metadata.len() <= MAX_STORAGE_STATE_BYTES` and read with a bounded `take(MAX_STORAGE_STATE_BYTES + 1)` reader.
- **Pipe mode (`--storage-state -`)**:
  1. Reads bounded UTF-8 JSON from `stdin` so Playwright can hand off session state without touching disk.
  2. Fails loud (`exit 1`) if combined with batch `stdin` URL mode (`pleb fetch -`).
- **Memory zeroization**:
  - Raw input buffer is wrapped in a zeroizing drop guard (`zeroize_bytes`).
  - Cookie `value` strings and `localStorage` values are stored as `SecretString` (redacted `Debug`, volatile zeroize on drop).

---

## 3. Domain Pinning and RFC 6265 Cookie Matching

### 3.1 `--cookie-domain <HOST>` Validation

- Reject empty strings, schemes (`://`), paths (`/`), query/fragment delimiters (`?`, `#`), ports (`:`), whitespace, leading dots (`.example.com`), wildcards (`*`), and IP-literal or malformed hostnames (except explicit `localhost` for local testing).
- Normalize to lowercase ASCII punycode via `Url::parse(&format!("https://{raw}"))` + `canonical_url_host`.
- Reject single-label non-loopback hosts (e.g. `com`, `org`) to prevent overly broad TLD pinning.

### 3.2 Eligibility Rules (Cookie Load & Per-Hop Send)

Given pinned domain `P` (e.g. `docs.example.com`) and request URL `U` (host `H`, path `U.path()`, scheme `S`):

1. **Pinning boundary on `U`**: `H` must equal `P` or end with `.{P}`. Any request hop outside `P` receives **zero** cookies from the `PinnedCookieJar`.
2. **Transport scheme guard**:
   - Plaintext `http://` targets reject `--storage-state` up front unless `H` is loopback (`127.0.0.1`, `localhost`, `[::1]`).
   - Any redirect hop downgrading `https://` -> `http://` drops the `Cookie` header immediately.
3. **Cookie domain matching**:
   - Host-only cookie (no leading `.` in `domain` or `domain == P`): eligible only when `cookie.domain == H` and `cookie.domain` is within `P`.
   - Domain cookie (leading `.` in `domain`, normalized to `D`): `D` must be within `P` (`D == P` or `D.ends_with(&format!(".{P}"))`) **and** `H` must match `D` (`H == D` or `H.ends_with(&format!(".{D}"))`). Cookies whose `domain` is a broader parent of `P` (e.g. `.example.com` when `--cookie-domain docs.example.com`) are accepted only if `--cookie-domain` was set to `example.com`; Rationale: prevents silent cross-subdomain expansion beyond what the caller pinned.
4. **Expiry, `Secure`, and `Path` rules**:
   - Drop cookies where `expires > 0.0` and `expires <= now_unix_secs` (Playwright uses `-1` for session cookies, which remain valid for the invocation).
   - Drop `secure == true` cookies whenever `S != "https"`.
   - Apply RFC 6265 §5.1.4 path-match (`U.path() == cookie.path` or prefix match ending on `/`).
   - Reject cookie names/values containing CR/LF, NUL, or invalid RFC 6265 token/octet characters (fail closed rather than injecting malformed headers).
5. **Deterministic ordering and cap**:
   - Sort matching cookies by descending `path.len()`, then name, and format `name=value; ...` up to `MAX_COOKIE_HEADER_BYTES` (rejecting overflow with a clear warning rather than silently truncating mid-cookie).

---

## 4. Transport Integration

### 4.1 Ephemeral HTTP Hop-by-Hop Execution (`src/transport/mod.rs`, `src/transport/web_bot_auth.rs`)

Generalize `execute_signed_get` into a unified hop-by-hop request executor (`execute_guarded_get`) shared by Web Bot Auth and `PinnedCookieJar`:

- Uses an ephemeral in-process HTTP client (`no_redirect_client` in `reqwest`, or an in-memory-only Cronet `Engine` with `HTTP_CACHE_MODE_DISABLED` and no `storage_path`, never reusing `~/.pleb/data/`).
- On each redirect hop (`301|302|303|307|308`, max `10` hops):
  1. Validates `is_safe_redirect_url(&origin_url, &next_url)` and `is_safe_redirect_url(&current_url, &next_url)`.
  2. Recomputes `Cookie` header strictly for `next_url` from `PinnedCookieJar` (dropping cookies automatically when crossing out of `--cookie-domain` or downgrading `https` -> `http`).
  3. Ignores `Set-Cookie` persistence across process invocations (optional in-memory hop update scoped strictly to `--cookie-domain` if a same-domain `302` rotates an anti-CSRF/session cookie within the same redirect chain).
- Never attaches `Cookie` to `robots.txt`, `sitemap.xml`, `pleb search`, or cross-origin subresources (`--stage-resources`, `--resources diagrams|transcripts|all`, Markdown mirrors outside `--cookie-domain`).
- If `PinnedCookieJar` has `0` cookies matching `--cookie-domain` after filtering:
  - Emit a clear advisory `warning` (`"no non-expired cookies in storage-state matched --cookie-domain <host>"`, noting if `origins` had matching `localStorage` entries that require `--render cdp`).

### 4.2 Owned-Target CDP Integration (`src/transport/cdp.rs`)

When `--render cdp` (with `/devtools/browser` endpoint) is combined with `--storage-state` and `--cookie-domain`:

1. After `Target.createTarget` + `Target.attachToTarget` + `Network.enable`, inject only cookies matching `--cookie-domain` (and non-expired) via `Network.setCookies` (`{ "cookies": [...] }`). Fail loud (`ProtocolMismatch`) if `Network.setCookies` returns `-32601`.
2. If `origins` contains entries whose origin host matches `--cookie-domain` (same scheme/host), register a bounded `Page.addScriptToEvaluateOnNewDocument` guard checking `location.origin === expectedOrigin` before writing up to `MAX_ORIGIN_STORAGE_ENTRIES` (`MAX_ORIGIN_STORAGE_BYTES`) keys into `window.localStorage`.
3. Proceed with existing `Fetch.enable` SSRF checks, `Page.navigate`, `--wait-for-selector`, `--reveal`, `--scroll`, and `Target.closeTarget` teardown.
4. Keep `PassiveAttachSession` (`--no-navigate`) completely isolated: `--no-navigate` rejects `--storage-state` upfront.

---

## 5. CLI Contract and Validation (`src/main.rs`)

Add two flags to `pleb fetch` (and `pleb crawl`):

- `--storage-state <PATH|->`: Path to a `0o600` Playwright `storageState.json` file, or `-` to read JSON from `stdin`.
- `--cookie-domain <HOST>`: Mandatory bare hostname pinning cookie eligibility when `--storage-state` is provided.

### Upfront CLI Rejections (`exit 1`, `kind: "invalid_input"`)

1. `--storage-state` without `--cookie-domain`, or `--cookie-domain` without `--storage-state`.
2. Invalid `--cookie-domain` (scheme, path, port, leading dot, wildcard, single-label non-loopback host).
3. `--storage-state` combined with `--render cef`, `--no-navigate`, or a `/devtools/page/<id>` `--cdp-url`.
4. `--storage-state -` combined with batch `stdin` URLs (`pleb fetch -`).
5. Target URL (in single-URL mode) over non-loopback `http://`.
6. Symlinked, oversized (`> 2 MiB`), or group/world-readable (`mode & 0o077 != 0`) `--storage-state` file.

---

## 6. Verification and Wave Implementation Plan

Implement in dependency order following `AGENTS.md` Tier 3 Wave protocol:

1. **Wave Header (`src/auth/storage_state.rs`, `src/fetch.rs`, `src/transport/mod.rs`)**:
   - Define `PinnedCookieJar`, `PinnedCookie`, `PinnedOriginStorage`, `StorageStateSource`, file/permission/size validation, RFC 6265 domain/path/secure/expiry matcher, and unit tests (symlink rejection, `0o644` rejection, zeroization, cookie header formatting, cross-origin/parent-domain exclusion, `http://` downgrade drop).
2. **Ephemeral HTTP Hop-by-Hop Transport (`src/transport/mod.rs`, `src/transport/cronet.rs`, `src/transport/web_bot_auth.rs`, `src/fetch.rs`)**:
   - Generalize hop-by-hop redirect executor for `PinnedCookieJar`, enforce zero `daemon.sock` IPC, zero `site-cache.json` mutation, automatic Web Bot Auth suppression, and same-domain-only resource/mirror scoping.
   - Integration tests verifying authenticated fetch succeeds on loopback origin, cross-origin redirect strips `Cookie`, `https` -> `http` downgrade strips `Cookie`, and `~/.pleb/data/` remains uncreated/untouched.
3. **Owned-Target CDP Seeding (`src/transport/cdp.rs`)**:
   - Inject pinned cookies via `Network.setCookies` and exact-origin `localStorage` via `Page.addScriptToEvaluateOnNewDocument` on `/devtools/browser` targets; reject `/devtools/page/<id>` and `--no-navigate`.
   - Mock CDP WebSocket tests covering `Network.setCookies`, `-32601` fail-loud, `localStorage` origin guard, and target teardown.
4. **CLI Wiring, Docs Parity & Subtraction Pass (`src/main.rs`, `README*.md`, `llms*.txt`, `skills/pleb/SKILL.md`, `tests/cli_tests.rs`)**:
   - Wire `--storage-state` and `--cookie-domain` into `pleb fetch` and `pleb crawl`, add CLI rejection matrix tests, update docs/skill escalation table, and close behind a net-negative Subtraction Pass + full verification gate (`ratchet == 1.000`, `untyped_error_matches == 0`).
