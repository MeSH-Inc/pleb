# Migrating from `pleb 0.x` to `1.0.0`

`pleb 1.0.0` freezes the CLI, exit codes, JSON/JSONL schemas, MCP tool catalog, `cite:` URI grammar, and durable `<state_dir>` formats under binary-first Semantic Versioning (see [STABILITY.md](../STABILITY.md)). Most workflows work unchanged; review the intentional pre-1.0 tightening changes below before upgrading automation or scripts.

---

## 1. Split CLI Exit Codes (`6`, `7`, `8`)

Previously, invalid inputs, timeouts, digest mismatches, and unavailable renderers all collapsed into exit code `1`. In `1.0.0`, exit codes separate actionable failure classes:

| Exit Code | `1.0.0` Meaning | Previously (`0.x`) |
| :---: | :--- | :---: |
| `0` | Success | `0` |
| `1` | Generic / uncategorized runtime error | `1` |
| `2` | Bot challenge, WAF block, login/cookie wall, rate limit (`block_reason` included), or `robots.txt` disallowed | `2` |
| `3` | Upstream HTTP `4xx`/`5xx` error | `3` |
| `4` | Partial batch failure (some URLs succeeded and some failed) | `4` |
| `5` | Unsupported or encrypted content type | `5` |
| `6` | **Invalid input**: invalid CLI flag/argument, malformed URL, invalid `cite:` handle | `1` |
| `7` | **Retryable transport/timeout**: request timeout or transient transport failure | `1` |
| `8` | **Integrity / limit / unavailable**: `--expect-sha256` mismatch, response too large, evidence integrity or unsupported future schema error, CEF/CDP unavailable | `1` |

**Action:** Update shell scripts that checked `[[ $? -eq 1 ]]` to check `[[ $? -ne 0 ]]` or branch on the specific exit code (`6`/`7`/`8`) or the `--json` stderr `"kind"` field.

---

## 2. `"reqwest"` Renamed to `"http1"`

The default pure-Rust HTTP/1.1 fallback strategy is now consistently reported as `"http1"` instead of `"reqwest"` in `FetchOutput.strategy`, `pleb status`, and logs.

- Existing `<state_dir>/site-cache.json` files still load. Entries for pages that needed no browser, including `"strategy": "reqwest"`, are ignored and dropped at the next write.
- **Action:** Update any JSON filters matching `.strategy == "reqwest"` to match `.strategy == "http1"`.

---

## 3. Guaranteed 1-Record-Per-Input `--jsonl`

When multi-URL `pleb fetch --jsonl` exceeds the default `32 KiB` stdout budget (without `--scope full` or explicit `--max-bytes`), `pleb 1.0.0` emits a compact `{"index":N,"omitted":true,...}` JSONL object for every omitted input URL and prints a single summary warning on `stderr`, guaranteeing `N` output lines for `N` inputs.

- **Action:** Consumers parsing `--jsonl` should check `record.omitted === true` before reading `content` or `error` (or pass `--scope full` / explicit `--max-bytes`).

---

## 4. Additive-Open Output Schemas (`pleb schema`)

`pleb schema` Draft 2020-12 contracts now:
- Keep **input** schemas strict (`additionalProperties: false`).
- Keep **output** schemas additive-open so `1.x` minor releases can add optional fields without breaking validators, while explicitly disallowing `content` on `FetchMetadataOutput`.

---

## 5. Strict RFC 9309 `robots.txt` & Fail-Closed `pleb map`

When `--robots respect` is active (default for `crawl` and `map`, opt-in for `fetch`):
- `429`, `5xx`, timeouts, network errors, and oversized `robots.txt` responses now **fail closed** (disallow) without caching the failure for an hour.
- `4xx` responses other than `429` continue to allow per RFC 9309.
- `pleb map` with public-only policy now rejects local/private seed URLs immediately before sitemap discovery.

---

## 6. Refusal of Credentialed Proxies in CEF (`--render cef`)

Passing `--proxy http://user:pass@proxy.internal:8080` to `--render cef` now fails closed before spawning `pleb-renderer` so proxy credentials are never exposed in process arguments (`ps`). Use `--render cronet` / built-in `http1` (which handles proxy `Proxy-Authorization` headers in memory) or an unauthenticated local proxy forwarder for CEF.

---

## 7. Unsupported `Content-Encoding` on Built-In `http1`

The built-in `http1` fallback advertises `Accept-Encoding: gzip, deflate`. If a non-compliant server sends `Content-Encoding: br` or `zstd` anyway, `pleb 1.0.0` returns a typed `ProtocolMismatch` error instead of feeding raw compressed bytes to extractors. Use `--features cronet` for Brotli/Zstd support.

---

## 8. Hardened `pleb mcp --public-only`

For untrusted or multi-tenant MCP hosts, start `pleb mcp --public-only` (or set `PLEB_MCP_PUBLIC_ONLY=1`). This enforces DNS-pinned public-IP validation on single-URL `pleb_fetch`, rejects `--proxy`, and disables passive `no_navigate` CDP attach. Default `pleb mcp` retains local dev-server access while continuing to block public→private redirects.

---

## 9. Offline Evidence Verification & Durable State Compatibility

- Run `pleb evidence verify [collection]` offline to audit all manifest schemas, snapshot records, projections, and acquired blob SHA-256 digests (`exit 0` intact, `exit 8` tamper or unsupported future schema).
- Existing `v0.10.0` evidence collections, `site-cache.json`, `page-cache/`, and `credentials.enc`/`credentials.json` files continue working seamlessly without manual migration.
- Future schema versions fail closed with `unsupported_schema_version` (`exit 8`) on evidence or fall back to safe cache misses without overwriting newer files on caches.

---

## 10. Binary-Only SemVer (`[lib]` Target)

`pleb`'s Rust library modules (`src/lib.rs`) are `#[doc(hidden)]` internal plumbing and are **not** covered by `1.0` SemVer stability. External integrations should invoke the `pleb` CLI (`--json` / `--jsonl`), `pleb mcp`, or validate against `pleb schema`.

---

## 11. Removed Experimental Surfaces (`--tools` and `--format axtree`)

Experimental WebMCP manifest/declarative tool extraction (`--tools` / `tools` on MCP, `WebMcpToolDescriptor`) and the CDP accessibility-tree output format (`--format axtree`) were removed ahead of `1.0.0`.

- **Action:** Use `--format markdown` (with `--resources manifest`, `--outline`, `--section`, or `--reveal`) or bounded `--format html` instead of `--format axtree`, and remove `--tools` from automated CLI or MCP calls.
