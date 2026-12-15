# pleb

`pleb`, developed by Memory Sync Hub LLC, is a local, zero-telemetry web fetcher (CLI + stdio MCP server + Claude Code hooks) that unblocks `403 Forbidden` responses and empty JavaScript shells encountered by built-in cloud agent fetchers. Forked from [wickproject/wick](https://github.com/wickproject/wick), it fetches from your host IP over Chrome's network stack (Cronet TLS/HTTP2/QUIC), escalates blocks and unhydrated SPAs to offscreen Chromium (`CEF v6-meta`) or WebSocket CDP/Kitesurf, signs public requests via RFC 9421 Web Bot Auth, and extracts compact Markdown.

## Install and Harness Setup

```bash
# Homebrew — prebuilt Chromium 154 Cronet binary on macOS arm64, Linux x86_64 & Linux aarch64 (no Rust required)
brew install MeSH-Inc/tap/pleb
# Optional CEF renderer on Apple Silicon with Homebrew
bash "$(brew --prefix pleb)/share/pleb/scripts/install-cef-mac.sh"

# Or build from a repository checkout with Chromium 154 Cronet
./scripts/download-cronet-macos.sh   # or ./scripts/download-cronet-linux.sh
cargo install --path . --features cronet --locked

# Or install from crates.io (pure-Rust http1/rustls with session cookies; no Chrome TLS)
cargo install pleb

# Optional CEF v6-meta renderer from a source checkout for automatic 403/SPA escalation
bash scripts/install-cef-mac.sh --force   # or bash scripts/install-cef-linux.sh --force

# Register `pleb mcp`, bundled SKILL.md, and Claude Code WebFetch hook (PreToolUse redirect by default)
pleb setup

# Optional: store and verify search provider keys (DuckDuckGo works without any key)
pleb auth setup

# Or let the installing agent ask: it reads `search_onboarding` from `pleb setup --json`, then runs one of
pleb auth setup --providers brave,tavily --dialog   # secure-input dialog; the agent never sees the key
pleb auth setup --decline                           # no keys; agents stop offering
```

See [Installation and Runtime Setup](README-FULL.md#installation-and-runtime-setup) for prerequisites, `--hooks` options (`redirect`, `fallback`, `none`), and verification. `pleb` cuts releases frequently; because it is strictly zero-telemetry and never phones home for version checks, upgrade explicitly via Homebrew (`brew upgrade pleb`), `cargo install pleb --locked`, or `git pull && cargo install --path . --features cronet --locked` (see [Upgrading](README-FULL.md#upgrading)).

`pleb mcp` exposes seven tools (`pleb_fetch`, `pleb_search`, `pleb_crawl`, `pleb_map`, `pleb_extract`, `pleb_evidence`, and `pleb_status`) in a `tools/list` catalog under 12,288 bytes, or a compact three-tool surface (`pleb_fetch`, `pleb_search`, `pleb_status`) under 4,096 bytes with `pleb mcp --profile core`. All tools carry MCP annotations. `pleb_evidence` can modify or delete snapshots when granted write access.

Plain fetch output identifies automatic Markdown mirrors and negotiated Markdown on stderr. Use `--source literal` for live HTML and UI gates. CLI JSON errors include a recovery `hint`. An ordinary HTTP 429 can report `rate_limited`. Stop and respect the site's retry interval. Active verification pages report `bot_challenge` and receive no retry.

## Quick Start

```bash
# Fall back only when built-in WebFetch errors (--hooks fallback), or inspect readiness
pleb setup --hooks fallback
pleb status

# Fetch as clean Markdown (auto-escalates 403/JS shells to CEF/CDP; extracts HTML, PDF, JSON/NDJSON/CSV, feeds, and transcripts)
pleb fetch https://example.com
pleb fetch --render cronet --reveal tabs --focus "rate limit retry" https://docs.example.com/api
pleb fetch --section "Page 2" https://example.com/spec.pdf

# Extract offline HTML/PDF/JSON/CSV from Playwright or stdin, passively snapshot an open loopback CDP tab, or hand off domain-pinned storageState.json
node dump-page.mjs | pleb extract --url https://docs.example.com/api --reveal tabs --focus "rate limits"
pleb fetch --render cdp --cdp-url ws://127.0.0.1:9222/devtools/page/<id> --no-navigate
pleb fetch --storage-state ./auth.json --cookie-domain app.example.com https://app.example.com/dashboard

# Search across providers (or DuckDuckGo) and pipe URLs into concurrent batch fetch
pleb search --urls-only -n 5 "rust async runtime" | pleb fetch - --jsonl --concurrency 4

# Generate an Ed25519 Web Bot Auth keypair and print public directory JSON
pleb auth init-web-bot-auth --agent https://bot.example.com

# Crawl or map a site (respects robots.txt by default)
pleb crawl https://docs.example.com --depth 2 --max-pages 10
```

OpenAPI 3.x and Swagger 2.0 JSON render as operation sections with parameters, request bodies, response schemas, and an index. Use `--section "GET /pets"` to read one operation.

Use `pleb schema [operation]` to print the Draft 2020-12 contracts for MCP inputs, CLI JSON and JSONL outputs, and errors offline.

`--focus` selects relevant sections even on short pages and reports misses. Exact identifiers and contiguous phrases take priority. For exact whole-document phrase presence/absence checks on the CLI, use `--find <QUERY>` (reports `certified_absent` only on complete extractions and auto-expands a single matching section). Use `--resources manifest --metadata-only` for a plain resource listing. Raw downloads reject `--max-bytes`. Use `--raw -o <path>` to save the response intact.

For a known term, start with `--focus 'connect_pool v2.4' --max-bytes 4000`. For unfamiliar documents, use `--outline --max-bytes 2000 --json`, then copy the selector inside `[#3]` into `--section '#3' --max-bytes 8192 --expect-sha256 DIGEST`. Take the digest from `acquired_sha256`. MCP uses `outline=true`, then `sections=["#3"]` and `expected_sha256` in a separate call. Remove focus before an outline, section or offset read.

`content_outcome` describes acquisition. On focused reads `focus_outcome` describes retrieval. `ranked` means relevant content was selected, `no_match` can return a prefix, and `missing_literal` warns that a requested identifier, version or double-quoted phrase was absent from the excerpt. Verify the passage before citing it.

Plain single-URL `pleb fetch` defaults to 32 KiB (32,768 bytes) on stdout, including one URL on stdin and `--no-navigate`. Continue from `Next-Offset` with `--offset <N>`, set `--max-bytes <N>`, or use `--scope full`. This default excludes `--json`, `--jsonl`, `--raw`, `-o`, `--focus`, `--find`, `--section`, `--outline`, and `--metadata-only`. It does not apply to `pleb extract` or MCP.

Multi-URL plain batches default to 32 KiB total on stdout (including headers), and `--jsonl` batches default to a 32 KiB content budget (including JSON escaping) while still emitting one compact omitted record per remaining input after the budget is exhausted. Explicit `--scope full` disables this default. Explicit `--max-bytes` limits each URL separately. Fetch a truncated URL on its own to read more. Use `--max-entries <N>` with `pleb fetch` or `pleb extract` for RSS, Atom and JSON Feed digests (default 50). Byte limits keep whole entries.

Capture and import preview up to 50 units. List stored handles offline with `pleb evidence outline audit/ev_0123456789abcdef --offset 50 --limit 50`. Add `--json` for structured output.

See [Command Reference](README-FULL.md#command-reference) for global flags, `pleb mcp`, `pleb hook claude-webfetch`, `pleb auth`, and batch formats.

## Local Evidence Snapshots and Citations

Both `pleb fetch` and `pleb evidence capture` accept `--expected-sha256` as an alias for `--expect-sha256`. Plain `pleb evidence read --verify-blob` reports successful verification on stderr.

`pleb evidence` stores explicitly captured or imported snapshots in local collections under `<state_dir>/evidence/` (`0o700` directories, `0o600` files). Ordinary fetch, extract, crawl, and map calls leave evidence untouched. Collections survive `pleb session clear`.

```bash
pleb evidence init audit
pleb evidence capture audit 'https://example.com/'
pleb evidence import audit './notes.md'
pleb evidence read 'cite:audit/ev_0123456789abcdef#doc' --verify-blob
pleb evidence search audit 'example domain'
pleb evidence diff 'cite:audit/ev_0123456789abcdef#doc' 'cite:audit/ev_fedcba9876543210#doc'
pleb evidence outline audit/ev_0123456789abcdef --limit 10 --json
pleb evidence list audit
pleb evidence verify audit
pleb evidence delete audit ev_0123456789abcdef
```

Replace the sample snapshot IDs with IDs from capture, import, or list. Run `pleb schema evidence` for CLI and MCP contracts. Opt in to `pleb_evidence` access when initializing a collection. `--mcp-access` accepts `none` (default), `read-only`, or `read-write`. MCP capture requires an existing `read-write` collection. [Local Evidence Snapshots and Citations](README-FULL.md#local-evidence-snapshots-and-citations)

## Benchmarks and Boundaries

The recorded corpus benchmark (`cargo run --release --example corpus_benchmark`) covered `49` contracts. Across its `43` extractable fixtures, pleb reduced payload size by `70.2%` (`48,578` → `14,480` bytes) at `53.6 us` mean release latency (`20.11 MiB/s`). The benchmark also correctly classified all `6` challenge, login, and JavaScript-shell fixtures. [Benchmark example](examples/corpus_benchmark.rs)

The full corpus evaluation covers `159` contracts (`152` on-disk fixtures and `7` inline scorecard cases). Sparse HTTP 200 cookie walls return `block_reason: "cookie_wall"` and exit code `2` without a browser retry. Active CAPTCHA and bot challenges fail fast with exit code `2`, a typed `block_reason`, and zero evasion scripts. [Corpus evaluation](tests/corpus_evaluation.rs) · [Benchmark methodology](README-FULL.md#benchmarks) · [Comparison with alternatives](README-FULL.md#comparison-with-alternatives)

## Documentation

- **Agent reference**: [skills/pleb/SKILL.md](skills/pleb/SKILL.md) (embedded in `pleb skill print`), [llms.txt](llms.txt), and [llms-full.txt](llms-full.txt)
- **Stability, security, and upgrades**: [STABILITY.md](STABILITY.md), [SECURITY.md](SECURITY.md), [CHANGELOG.md](CHANGELOG.md), and [0.x to 1.0 Migration Guide](docs/32-migration-0x-to-1.0.md)
- **Full human & integrator manual**: [README-FULL.md](README-FULL.md)
  - [Transport and Rendering](README-FULL.md#transport-and-rendering) — Cronet, CEF `v6-meta`, remote CDP/Kitesurf, Web Bot Auth, and `daemon.sock`
  - [Extraction and Source Negotiation](README-FULL.md#extraction-and-source-negotiation) — 5-stage cleanup, Markdown mirrors, RSS/Atom, transcripts, and YouTube
  - [Resource Indexing and Staging](README-FULL.md#resource-indexing-and-staging) — zero-fetch `resources` cues and selective artifact staging
  - [Search and Credentials](README-FULL.md#search-and-credentials) — multi-provider RRF search and `pleb auth` vault
  - [Exit Codes and Error Envelopes](README-FULL.md#exit-codes-and-error-envelopes) and [JSON Output Schemas](README-FULL.md#json-output-schemas)

## License

MIT — Copyright (c) 2026 Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)). See [LICENSE](LICENSE).
