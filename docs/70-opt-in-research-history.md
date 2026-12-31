# 70 — Opt-In Acquisition & Research Receipt History (`pleb history`)

Status: approved design specification for `1.1.0` (strictly additive post-`1.0.0` GA under `STABILITY.md`).

## 1. Problem & Product Scope

`pleb` sits underneath multiple ephemeral agent harnesses (Claude Code hooks/MCP, Codex, Gemini CLI, Cursor, subagent swarms, and shell scripts), yet currently leaves a cliff between two persistence layers:

- **Ephemeral opaque caches:** `search-cache/` (180 s TTL, no plaintext query persisted), `page-cache/` (300 s default / 3,600 s cap), and the daemon digest buffer — non-browsable and cleared on `pleb session clear`.
- **Heavyweight immutable archives:** `pleb evidence` — explicit per-URL capture of raw bytes, canonical projections, and passage indexes under strict `robots.txt` + public-only custody, with no coverage of `pleb search` queries or ambient fetches.
- **Blind aggregate ledger:** `pleb stats` — intentionally stores zero URLs, hostnames, or queries (plus a bounded redacted failure ring buffer in `failures.jsonl`).

`pleb history` fills the middle tier as an **opt-in, local, zero-telemetry acquisition receipt store** recording honest acquisition and routing provenance (never claiming "agent reliance", since batch outputs can be omitted and MCP calls can be canceled before delivery):

1. **Paid search visibility & offline recall:** queries, filters, routing/fallback chains, per-attempt **estimated credits** (including Exa `lite`/`auto`, Firecrawl, federated `sub_limit`, and abandoned federated charges), and returned results.
2. **Acquisition provenance & change observation:** requested/final/representation URLs, `verified_public_egress`, `acquisition_source` (`network` | `page_cache` | `revalidated` | `daemon_buffer`, which means reused from memory, by the daemon or within the session), strategy, completeness (`complete` | `incomplete_shell` | `image_only_document`), `focus_outcome`, delivery status (`returned` | `omitted` | `failed` | `canceled`), raw digest (`acquired_sha256`), and pre-slice text digest (`projected_text_sha256`).
3. **Receipt-to-evidence bridge:** links to `SavedEvidenceReceipt` when `--save-evidence` ran, pointer receipts for direct `pleb evidence capture`, and explicit digest-checked `pleb history promote <id> <collection>`.
4. **Harness attribution:** `CallerSurface` (`cli` | `mcp`), MCP `clientInfo.name`, and optional `PLEB_HISTORY_TAG`.

### Explicit Non-Goals

- **No raw HTML/PDF body archival:** Full source bytes and tamper-evident passage replay belong exclusively in `pleb evidence`.
- **Zero changes to the frozen `1.x` MCP `tools/list` catalog:** Existing 7-tool full (`< 12,288 B`) and 3-tool core (`< 4,096 B`) schemas and annotations remain byte-for-byte identical.
- **No external database crate in `1.1`:** Uses `std`, `serde_json`, `ring`, and `anchored_file` behind an internal `HistoryStore` trait, with a 64/512 MiB benchmark gate before considering `1.2` indexing.
- **Never enabled silently:** Ships `off` by default.

## 2. Hard Custody, Privacy & Security Invariants

1. **Default Off & Fail-Closed Configuration:**
   - Precedence: `--no-history` → `PLEB_HISTORY` env → `<state_dir>/history/config.json` → `off`.
   - Any invalid env value, unreadable/corrupt `config.json`, or unsupported `schema_version` resolves to `off` with a warning (never failing open or dropping `exclude_domains`).
   - When `off`, `pleb` performs at most a bounded read-only probe for `config.json` and never creates or mutates `<state_dir>/history/`.
   - Recording runs through a typed, disabled-by-default `HistoryRecorder` constructed only after authorization.
2. **Unconditional Exclusions (Zero Read & Zero Write):**
   - Authenticated sessions (`--storage-state`, `--cookie-header`) bypass history initialization completely.
   - Passive CDP attach (`--no-navigate` / `cdp_attach`) is excluded unconditionally.
   - Internal diagnostic probes (`pleb doctor --live`, provider health checks), offline `pleb extract`, and non-`http(s)` schemes never record.
   - Local/private hosts (`policy::is_local_or_private_host` and resolved-private IPs when observed) are excluded unless `include_local = true` in `config.json` (which never relaxes scheme, auth, or passive-CDP exclusions).
   - `exclude_domains` uses one canonical domain matcher (exact + `*.suffix`, IDNA/trailing-dot/port normalized) across every structured URL field (request, final, representation, redirect hops, crawl aliases, search `alternate_urls`, inline `site:` constraints).
3. **Pragmatic Anonymous Custody Classification:**
   - **Full receipt:** Clean anonymous non-local HTTP/Cronet/CEF fetches (`!is_authenticated() && !transport_used_cookies && !is_cdp`), ignoring server-sent `Set-Cookie`/`Cache-Control: private` when zero cookies were sent; always records `verified_public_egress` truthfully.
   - **Degraded receipt (origin + status + timing + strategy only):** Any fetch where `transport_used_cookies == true` (Cronet/CEF cookie reuse) or navigated CDP (`--cdp-url`).
   - Public-looking intranet/VPN hostnames resolving to private IPs inside Cronet/CEF without DNS pinning should be placed in `exclude_domains` or invoked with `--no-history` (documented in `SECURITY.md`).
4. **URL Value-Redaction, Keyed Hashing & Untrusted-Text Sanitation:**
   - Userinfo and fragments are stripped unconditionally.
   - Benign query parameters (`?id=`, `?v=`, `?page=`) are preserved in both `metadata` and `rich`; sensitive parameter values are redacted to `[REDACTED]` via `has_signed_url_params`, standalone `sig`/`signature`, nested redirect-URL scanning, and credential-key matching, tracked per URL field (`request_query_redacted`, `final_query_redacted`, `representation_query_redacted`).
   - A locally keyed `HMAC-SHA256` (`url_hmac`, key in `<state_dir>/history/key.bin`, `0o600`, created lazily on opt-in) over the canonicalized unredacted URL keeps `timeline` exact without exposing secrets.
   - Recognizable secret tokens (`sk-...`, `ghp_...`, `gho_...`, `xox[baprs]-...`, `AKIA...`, `Bearer ...`, JWT triples) are scrubbed from user-authored text (`query`, `focus`, `find[]`, `sections[]`).
   - All remote text is sanitized with `extract::sanitize_collapsed_text` (stripping ANSI, OSC, C1, and Unicode bidi controls) on both write and render; `export --format md` emits inert Markdown and JSON outputs mark remote-derived records with `untrusted_content: true`.
5. **Non-Blocking Hot Path & MCP Dispatcher Safety:**
   - Blocking `flock` and segment rewrites never execute on the cooperative single-task MCP dispatcher (`src/mcp/session.rs`).
   - Appends use bounded non-blocking acquisition / off-dispatcher execution; on contention or I/O failure, records are dropped without stalling callers and increment a privacy-safe `dropped_records` health counter.
6. **Hardened Filesystem, Generation Counter & Forward Compatibility:**
   - All I/O is anchored under verified private directory descriptors via `src/anchored_file.rs` (`0o700` dir, `0o600` single-link regular files, `O_NOFOLLOW`, `fsync` on acknowledged erasure/config writes).
   - A monotonic generation counter in `meta.json` captured before acquisition and re-checked at commit prevents in-flight requests from writing stale receipts after a concurrent `history clear`.
   - Before appending, writers verify/repair a trailing `\n` so an interrupted prior write cannot corrupt the next JSON line.
   - `<state_dir>/history/` is classified **Durable / Forward-Migratable** in `STABILITY.md`. Valid JSON lines with `v > supported` are preserved byte-for-byte across non-reset rewrites.
7. **Safe Promotion & Lifecycle:**
   - `pleb history promote <ID> <COLLECTION>` rejects redacted (`final_query_redacted == true`), degraded (origin-only), or unfetched-search-only records unless explicitly supplied a replayable target; runs a fresh strict `public_only` `evidence capture` and compares the resulting `acquired_sha256` against the recorded digest.
   - `pleb session clear` preserves `history/` by default (non-quiet human notice + additive JSON `history_preserved` field) and supports `pleb session clear --include-history`.
   - `pleb history clear` removes segments and bumps generation while preserving `config.json` and `key.bin`; `pleb history clear --all` resets configuration and key material too.

## 3. Architecture & Storage Layout

- **Layer 0 (`src/surface.rs`):** `CallerSurface` + boolean flag env parser (`parse_flag_value` / `env_flag_enabled`), re-exported from `src/context.rs`.
- **Layer 4 (`src/history/`):** Pure data model, redaction, segmented JSONL `HistoryStore`, query engine, and formatters importing only Layers `0`, `2` (`policy`), and `3` (`extract`). Zero new reverse edges in `tests/architecture_dag.rs`.
- **On-disk layout (`<state_dir>/history/`):** `config.json`, `key.bin`, `history.lock` (stable inode), `meta.json` (generation, `dropped_records`, segment inventory), `segments/seg_<min_ts_ms>_<seq>.jsonl` (rotating at ~3 MiB).
- **IDs:** `h_<11char_fixed_unix_ms_base36>_<24hex_csprng>` (`ring::rand::SystemRandom`, 96 random bits); separate `parent_id` and `group_id` / `batch_index`.
- **Caps & Retention:** `8 KiB` (`metadata`) / `24 KiB` (`rich`) serialized line caps enforced by deterministic UTF-8 shedding with `omitted_*` counts; rolling UTC `retention_days` (default `90`, ceiling `3,650`) filtered on read even when `off`; `max_total_bytes` (default `64 MiB`, ceiling `512 MiB`) evicted to a `0.85x` low-water mark.

## 4. CLI Contract (10 Commands + `--no-history`)

- `pleb history [list]` (`--since`, `--op`, `--domain`, `--surface`, `--client`, `--tag`, `--failed`, `--limit`, `--json`, `--jsonl`)
- `pleb history search <QUERY>` (offline multi-term AND + quoted phrases)
- `pleb history show <ID>` (full receipt + linked parent/child/batch records)
- `pleb history timeline <URL>` (`cache_replay` | `unchanged` | `source_bytes_only` | `projected_text_changed` | `representation_changed` | `not_comparable`)
- `pleb history promote <ID> <COLLECTION>` (strict `public_only` capture + digest comparison)
- `pleb history export` (`--format md|jsonl`)
- `pleb history delete <ID...> | --domain <HOST>`
- `pleb history prune [--before <WINDOW|YYYY-MM>]`
- `pleb history clear [--all]`
- `pleb history config` (`--mode`, `--record-queries`, `--record-excerpts`, `--include-local`, `--retention-days`, `--max-mb`, `--exclude-domain`, `--clear-excluded-domains`)
- CLI-only `--no-history` via `HistoryCommandLine` (`hide_short_help = true`) on `fetch`, `search`, `crawl`, `map`; CLI-only `pleb schema history`.
- `1.1` records direct `pleb evidence capture` pointer receipts; opt-in `seen_before` live hints and any scoped MCP recall are deferred to `1.2+` after 64/512 MiB benchmarks.
