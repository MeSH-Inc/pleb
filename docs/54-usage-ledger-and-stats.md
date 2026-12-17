# 54 — Local Usage Ledger and `pleb stats`

Status: implemented (shipped in `v1.0.0-rc.8`, 2026-12-16).

## 1. Problem

`pleb` currently records only a single mutable `month_requests` counter in `search-state.json`
and a single `spent` counter in `search-budgets.json`. Both reset in place on UTC month rollover,
erasing prior-month history and leaving no rolling 7d/30d/90d view. Furthermore, `month_requests`
counts raw reservations (unweighted by multi-credit options such as Tavily `--extra-snippets` or
Serper `limit > 10`), does not separate Exa `lite` (\$4/1k) from `auto` (\$7/1k), and captures
nothing about fetch volume, cache hit rate, browser escalation rescues, byte/token compression,
blocks/failures, crawl/map/extract/evidence activity, or local disk footprint.

## 2. Invariants and Custody Boundaries (`STABILITY.md`)

1. **Zero telemetry & zero phone-home:** Strictly local private storage under `<state_dir>/stats/`
   (`0700` dir, `0600` files). `pleb stats` is 100% offline by default; live usage-endpoint polling
   happens only when the user passes `--refresh`.
2. **Separated custody for aggregate counters vs. recent failure diagnostics:** Monthly rollups
   (`YYYY-MM.json`) and `journal.jsonl` never store URLs, hostnames, search queries, credentials,
   headers, or free-form error strings — only closed enum tags, provider/strategy names, and
   integer counters. Recent failure diagnostics live separately in a bounded, redacted ring buffer
   (`failures.jsonl`, max 200 entries, `0600`) that strips queries/fragments/userinfo (or full paths
   in `host` mode), never logs search queries, local file paths, headers, or bodies, can be opted
   out via `pleb stats config --failure-log off` or `PLEB_FAILURE_LOG=off`, and is wiped by both
   `pleb session clear` and `pleb stats reset`.
3. **Strict authenticated isolation:** When `RuntimeContext::is_authenticated()` is true
   (`--storage-state` or `--cookie-header`), `pleb` never reads, creates, or writes
   `<state_dir>/stats/` (neither aggregate counters nor `failures.jsonl`).
4. **Best-effort hot-path recording:** Ledger and failure-log write failures are silently ignored
   (debug-logged) and never fail or slow down `fetch`, `search`, `extract`, `crawl`, `map`, or
   `evidence`.
5. **Clear vs. durable boundaries:** Like `search-budgets.json`, aggregate usage rollups
   (`YYYY-MM.json`) and `stats/config.json` survive `pleb session clear`, whereas `failures.jsonl`
   (which holds visited origins/paths) is wiped by `pleb session clear`. Clearing or pruning
   aggregate history requires explicit `pleb stats reset` (with optional `--before YYYY-MM` or
   `--failures`).
6. **CLI-only surface:** `pleb stats` (+ global `--json`) is exposed solely via the CLI, leaving
   the frozen `pleb mcp` tool catalog byte cap untouched.

## 3. Storage and Compaction Architecture

No external database crate is added (`serde`, `serde_json`, and `std` only).

Under `<state_dir>/stats/`:

- `stats.lock` (`0600`): Advisory file lock coordinating concurrent appends (`LOCK_SH`) and
  compaction/reset (`LOCK_EX`).
- `journal.jsonl` (`0600`): Append-only JSONL delta stream. Each event serializes to a compact
  single-line JSON object (`< 300 B`, well below POSIX `PIPE_BUF` = `4,096 B`) appended under
  `LOCK_SH` with `O_APPEND | O_NOFOLLOW`. Concurrent writers (parallel batch fetches, agent
  swarms) never block one another and never perform read-modify-write rewrites on the hot path.
- `YYYY-MM.json` (`0600`): Monthly rollup files (`schema_version: 1`, `month: "YYYY-MM"`,
  `days: BTreeMap<"YYYY-MM-DD", DailyBucket>`). Each month file stays ~20–60 KiB regardless of
  request volume.
- `failures.jsonl` (`0600`): Bounded recent-failure ring buffer (max `200` entries, trimmed
  atomically when oversized). Each line stores timestamp, surface, operation (`fetch`/`search`/
  `extract`/`crawl`/`map`), typed `kind`, optional HTTP `status`, `strategy`, `escalated`,
  `timing_ms`, redacted `target` (`origin+path` in `on` mode, `origin` only in `host` mode,
  `provider:<name>` for search, omitted for local-file extracts), and short single-line sanitized
  `detail` (URLs/credentials/query strings scrubbed, capped at 180 chars).
- `config.json` (`0600`, created only when explicitly configured): Persisted `failure_log` mode
  (`on` | `host` | `off`), overridden by `PLEB_FAILURE_LOG`.

### Compaction and Read Path

- After appending, if `journal.jsonl` reaches `>= 64 KiB`, the writer attempts a non-blocking
  `try_lock()` (`LOCK_EX | LOCK_NB`) on `stats.lock`. If acquired, it folds `journal.jsonl` into
  the affected `YYYY-MM.json` files (via `write_private_file_atomic`) and truncates the journal;
  if busy, it returns immediately without stalling the caller.
- When `pleb stats` runs, it executes **synchronously** (no Tokio runtime startup unless
  `--refresh` is set), compacts any non-empty `journal.jsonl` if writable (falling back to
  read-only in-memory folding when the directory is read-only or empty), and reads only the
  monthly rollup files overlapping the requested date range (`<= 2` files for `7d`/`30d`/`month`).
- Malformed or truncated journal lines (e.g. from sudden power loss) are skipped gracefully.

## 4. Tracked Metrics (`DailyBucket`)

- **Search (`search`):**
  - Query totals: `total`, `succeeded`, `failed`, `auto`, `federated`, `explicit`, `cli`, `mcp`,
    `collapsed_duplicates`, `fallback_queries`, `timing_ms`, `paced_ms`.
  - Per-provider (`providers[name]`): `requests`, `succeeded`, `failed`, `rate_limited` (`429`),
    `quota_exhausted` (`402`/`432`/`433`), `abandoned` (federated grace drop), `credits`
    (weighted by `budget::estimated_cost`), `exa_lite_requests` / `exa_auto_requests` (for Exa),
    `fallback_from`, `paced_ms`, `timing_ms`, and 4-bucket latency histogram
    (`<250ms`, `250ms–1s`, `1–3s`, `>3s`).
  - Joined at query time with `search-state.json` + `search-budgets.json` to compute remaining
    credits, daily burn rate, projected days to exhaustion, and estimated Exa USD burn.
- **Fetch (`fetch`):**
  - Totals: `total`, `succeeded`, `failed`, `cli`, `mcp`, `raw`, `staged`.
  - Efficiency: `cache_hits`, `cache_hit_bytes`, `escalated`, `escalated_succeeded`,
    `raw_bytes` (pre-extraction), `output_bytes` (delivered), surgical-read counts
    (`focus`, `sections`, `find`, `outline`, `offset`).
  - Breakdowns: `strategies[name]` (`count`, `timing_ms`), `outcomes` (`complete`,
    `incomplete_shell`, `image_only_document`), `errors[kind]` (typed `BlockReason` /
    `FetchError` kinds), and `latency_by_tier` (`cache`, `network`, `browser`).
  - Derived at query time: success rate, cache hit rate, escalation rescue rate, compression ratio,
    estimated tokens saved (`(raw_bytes - output_bytes) / 4`), and mean latency per tier.
- **Extract (`extract`):** `total`, `succeeded`, `failed`, `cli`, `mcp`, `pdf`, `raw_bytes`,
  `output_bytes`, `timing_ms`.
- **Crawl (`crawl`):** `runs`, `succeeded`, `failed`, `cli`, `mcp`, `pages_crawled`,
  `pages_failed`, `urls_discovered`, `sitemaps_fetched`, `output_bytes`, `timing_ms`.
- **Map (`map`):** `runs`, `succeeded`, `failed`, `cli`, `mcp`, `urls_found`, `from_sitemap`,
  `pages_attempted`, `timing_ms`.
- **Evidence (`evidence`):** `cli`, `mcp`, `failed`, and per-action counts (`inits`, `captures`,
  `imports`, `outlines`, `reads`, `searches`, `diffs`, `lists`, `verifies`, `deletes`).
- **Storage footprint (`storage`, live point-in-time on read):** current byte sizes for
  `page-cache/`, `evidence/`, `artifacts/`, `cef-cache/`, `data/`, `stats/`, and total.

## 5. CLI Contract

```bash
pleb stats                              # last 30 days summary (offline, instant)
pleb stats --since 7d --daily           # 7-day summary with day-by-day breakdown
pleb stats --month 2026-12 --json       # exact UTC month as JSON
pleb stats --section search --refresh   # refresh Tavily/Firecrawl usage + show search section
pleb stats --provider exa               # filter search breakdown to one provider
pleb stats --failures --limit 20        # inspect newest 20 redacted failures
pleb stats config                       # show effective failure-log setting & source
pleb stats config --failure-log off     # opt out of recent failure logging (or `host` / `on`)
pleb stats reset --failures             # clear only failures.jsonl (keep aggregate counters)
pleb stats reset --before 2026-11       # prune monthly rollups & failures strictly before 2026-11
pleb stats reset                        # delete all usage ledger history & failure log
```

## 6. Verification

- Unit tests: journal append & compaction, concurrent multi-thread appends + compaction, malformed
  line tolerance, window parsing (`today`, `Nd`, `month`, `all`, `YYYY-MM`, `YYYY-MM-DD`),
  daily rollup merging, burn-rate/token-savings math, reset & prune.
- Integration tests: end-to-end CLI & MCP recording across `search` (weighted credits, Exa
  `lite`/`auto`, fallbacks, errors), `fetch` (cache hit, raw/output bytes, surgical flags, block
  classification), `extract`, `crawl`, `map`, `evidence`; authenticated `--storage-state`
  isolation (zero files written to `stats/`); `pleb session clear` durability; `pleb stats reset`
  and `--before` pruning; read-only/missing state-dir resilience.
- Standing gates: `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`,
  `cargo test --features cronet`, CLI help golden & documentation parity tests.
