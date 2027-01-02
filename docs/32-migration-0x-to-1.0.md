# Migrating from `pleb 0.x` to `1.0.0`

Run `pleb session migrate --json` with the 1.0 binary before metered search. A fresh directory or an activated rc.18 or rc.19 directory needs no conversion. For a `ready` or `resume` result, follow the coordinated upgrade below. The published rc.17 and the later pre-upgrade checkout can have the same version string. The preview checks the stored state. See the [1.0 contracts](../STABILITY.md) for the compatibility guarantees.

## One coordinated upgrade for a shared state directory

**Before another metered search**, identify every CLI, MCP server and daemon using this state directory. Old executables cannot enforce reservations. A successful install alone does not establish which version a long-running host is executing. A broken replacement can leave the old MCP process serving calls.

1. With the new binary, run `pleb session migrate --json` for a read-only preview. Use the same `PLEB_HOME` or `--state-dir` on every invocation. Look for `ready` or `resume`. A result of `fresh` or `current` requires no conversion.
2. Stop launching work. Let existing calls finish. Stop all MCP clients and run `pleb daemon stop`. Keep an owner-only backup of the stopped state directory. Upgrade the executables for every writer. Avoid mixing old and new tools even briefly.
3. Run `pleb session migrate --writers-drained --json`. This flag confirms that you have stopped the old clients. The command checks daemon, provider and state locks, but an idle older process does not hold these locks. It verifies an owner-only copy of the exact previous budget and health bytes in `search-pre-v2.backup.json`. It publishes and rereads `search-credits.json` before retiring the matching old `search-budgets.json` and removing imported balances from `search-state.json`. Health counters and pacing data remain in place. A small `search-v2.active` receipt records the format transition. It holds no balances.
4. Check for `activated` or `current`. Repeat the preview and confirm `current`. Restart upgraded MCP hosts and check that `pleb_extract` advertises `expected_sha256` in the full profile. The upgrade does not change saved evidence, citation ranges, history, usage records or the credential vault.
5. Use `pleb auth budget` to refresh and inspect grants. This may contact configured providers. An old `paid=false` meant that billing was unknown. After verifying a free balance, confirm it with a command such as `pleb auth budget exa --free`. This preserves spend. Only declare a replacement allowance when a new grant is intended.

### Optional CEF renderer

Version 1.0 uses the same `egress-v2` renderer policy as rc.18 and rc.19. An older renderer may report `v6-meta` and still lack this policy. To upgrade it, stop the daemon and rerun `bash scripts/install-cef-mac.sh` or `bash scripts/install-cef-linux.sh` from this release. In a release archive use the scripts under `share/pleb/`. Homebrew prints the installed path in `brew info MeSH-Inc/tap/pleb`. Keep any custom `--prefix` and check the renderer path and `ready` status with `pleb status --json`. These steps are independent of credit migration.

### Reading the credit preview

The preview, activation and later checks expose two lists of provider names. No account identifiers are printed.

- `needs_redeclaration` means an older writer could have replaced an explicit Exa grant with its monthly estimate. An affected entry remains unavailable for automatic spending across month boundaries. Check the provider account. For example, if nine one-time credits are still free, run `pleb auth budget exa --once 9 --free`. The two old writers can also leave a harmless built-in marker on an intact one-time declaration. pleb retains the amount, original period and spend in that case.
- `limits_only` means a stored observation sets an upper bound. A legacy parser could have substituted zero for missing usage or rounded an expiry. The backup keeps the original report. The new ledger carries its limit without relying on a reset date. A complete observation for the same credential replaces the limit. Until then, a separately declared, confirmed free allowance can fund a search only within that limit.

On a budget status, `balance_known` identifies an explicit amount or complete report. `free` records the billing designation separately. A positive estimate or upper bound with `balance_known=false` cannot fund a free-only search.

### Interruption and rollback

If a write was interrupted, keep writers stopped, inspect the preview and repeat step 3. A retry seals an already published ledger in place. A missing ledger after activation, a changed recovery copy or competing pre-upgrade input stops conversion. Preserve those files. If an older program recreated `search-budgets.json` or wrote balances back to `search-state.json`, stop it, move its file aside privately and reconcile any additional provider spending against the current ledger before resuming. Preserve malformed health data for inspection too. The activation receipt cannot detect a whole-directory rollback or replacement by an older copy of the same active ledger. Never replace the current ledger with the pre-upgrade backup. If the ledger itself was lost, recover the newest post-upgrade copy and reconcile any later provider activity before searching. Run an older executable only against an isolated copy with metered requests disabled.

Use `pleb auth budget exa --pending` to inspect unresolved transmissions. After verifying their outcome with the provider, resolve each exact ID with `--resolve ID --charged` or `--resolve ID --uncharged`. Session clear and process restart preserve holds. A one-time pool does not renew. Use `pleb evidence verify` to check saved bytes offline. If a collection contains intact unlisted files, `pleb evidence recover COLLECTION` previews local recovery. Other collections and verified committed citations remain usable.

## Upgrading from `1.2.1` to `1.2.2`

- **No CEF renderer rebuild required.** The renderer is unchanged since `1.2.1`.
- **No durable state migration required.** Credits, caches, credentials, site rules and saved evidence carry forward unchanged. Cached pages with the wrong anchor are corrected as they are read.
- **If you go back to `1.2.1`,** its `pleb stats` can leave out recent Exa searches. They are kept, and `1.2.2` counts them again.

## Upgrading from `1.2.0` to `1.2.1`

- **No CEF renderer rebuild required.** Renderers from `1.1.0` and `1.2.0` keep working. Without a rebuild, `--wait-for-selector` on a PDF still uses up its whole wait in CEF. To end it at once, run `pleb daemon stop || true`, then `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force`.
- **No durable state migration required.** Credits, caches, credentials, site rules and saved evidence carry forward unchanged.
- **New staged files have longer names:** `<sha256>-<stem>.<ext>`. Files that are already in `<state_dir>/artifacts/` keep their names until they are evicted. Scripts should take the path from the output.

## Upgrading from `1.1.0` to `1.2.0`

- **No CEF renderer rebuild required:** `1.2.0` keeps the `lifecycle-v2` (`v6-meta`) renderer capability introduced in `1.1.0`. Existing `1.1.0` CEF installs continue working without rebuilding.
- **No durable state migration required:** `search-credits.json`, `site-cache.json` (`v2`), `page-cache/` (`v7`), `credentials.enc`, and `site-rules.json` (`version <= 1`) carry forward unchanged, and saved evidence from extractor epochs `2`–`10` replays byte for byte.
- **Disposable caches:** `search-cache` advances from `v5` to `v6`, extractor epoch advances from `10` to `11` (`pleb-extract-e11`), and site-native docs indexes are stored under disposable `docs-index-cache/` (cleared by `pleb session clear`).

## Upgrading from `1.0.0` to `1.1.0`

- **Parallel search ledger is not backward-readable by `1.0.0`:** Saving a Parallel search provider budget writes a Parallel entry to `search-credits.json` that `1.0.0` rejects with `unknown or unmetered budget provider` on `pleb auth budget`, `pleb auth status`, and automatic or free-only search (explicit `--provider searxng` continues to work). `1.0.0` also rejects a `PLEB_CREDENTIALS` bundle containing Parallel. Upgrade every CLI, MCP server, and daemon sharing a state directory together, and keep an owner-only backup of `search-credits.json` before any rollback.
- **CEF renderer rebuild (`lifecycle-v2`):** `1.1.0` updates the CEF renderer capability from `lifecycle-v1` to `lifecycle-v2` (passive settle tightening, typed `tls_certificate` propagation, and main-frame HTTP custody reporting). Stop the daemon (`pleb daemon stop || true`) and re-run `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force` on existing `1.0.0` CEF installs. After a rollback, do the same with the installer of `1.0.0`, which refuses a `lifecycle-v2` renderer (exit `8`).
- **TLS certificate exit code:** Non-retryable TLS certificate validation failures exit with code `1` (`kind: "transport"`, was `7` in `1.0.0`).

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

With the default 32 KiB budget, multi-URL `pleb fetch --jsonl` emits one line per accepted URL and warns once on `stderr` if rows must be omitted. A minimal omission such as `{"index":7,"omitted":true}` identifies the eighth input. Failures also include `kind`. The fields `ok`, `truncated` and `url` appear only when space permits.

- **Action:** Consumers parsing `--jsonl` should check `record.omitted === true` before reading `content` or `error` (or pass `--scope full` / explicit `--max-bytes`).

---

## 4. Additive-Open Output Schemas (`pleb schema`)

Version 1.0 reports `contract_version: 2`, as do rc.18 and rc.19. Read it before validating a cached response. Version 1 may omit crawl `scope`, status `pdf_sandbox` and search budget `spent`, `reserved` and `free`. A missing value is unknown. Refresh the schema and renegotiate MCP after upgrading. No schema download or account is required.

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

## 7. Content decoding on built-in `http1`

The built-in client advertises `gzip`, `deflate` and `br`. It can also decode an unsolicited `zstd` response. Decoding is bounded and accepts at most one Brotli or Zstandard layer in a chain. Unsupported encodings and invalid chains fail before extraction.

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
