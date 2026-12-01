# pleb

`pleb`, developed by Memory Sync Hub LLC, is a local, zero-telemetry web fetcher (CLI + stdio MCP server + Claude Code hooks) that unblocks `403 Forbidden` responses and empty JavaScript shells encountered by built-in cloud agent fetchers. Forked from [wickproject/wick](https://github.com/wickproject/wick), it fetches from your host IP over Chrome's network stack (Cronet TLS/HTTP2/QUIC), escalates blocks and unhydrated SPAs to offscreen Chromium (`CEF v6-meta`) or WebSocket CDP/Kitesurf, signs public requests via RFC 9421 Web Bot Auth, and extracts compact Markdown.

## Install and Harness Setup

```bash
# Homebrew — prebuilt Chromium 154 Cronet binary on macOS arm64 & Linux x86_64 (no Rust required)
brew install MeSH-Inc/tap/pleb
# Optional CEF renderer on Apple Silicon with Homebrew
bash "$(brew --prefix pleb)/share/pleb/scripts/install-cef-mac.sh"

# Or build from a repository checkout with Chromium 154 Cronet
./scripts/download-cronet-macos.sh   # or ./scripts/download-cronet-linux.sh
cargo install --path . --features cronet --locked

# Or install from crates.io (pure-Rust reqwest/rustls with session cookies; no Chrome TLS)
cargo install pleb

# Optional CEF v6-meta renderer from a source checkout for automatic 403/SPA escalation
bash scripts/install-cef-mac.sh --force   # or bash scripts/install-cef-linux.sh --force

# Register `pleb mcp`, bundled SKILL.md, and Claude Code WebFetch hook (PreToolUse redirect by default)
pleb setup
```

See [Installation and Runtime Setup](README-FULL.md#installation-and-runtime-setup) for prerequisites, `--hooks` options (`redirect`, `fallback`, `none`), and verification. `pleb` cuts releases frequently; because it is strictly zero-telemetry and never phones home for version checks, upgrade explicitly via Homebrew (`brew upgrade pleb`), `cargo install pleb --locked`, or `git pull && cargo install --path . --features cronet --locked` (see [Upgrading](README-FULL.md#upgrading)).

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

See [Command Reference](README-FULL.md#command-reference) for global flags, `pleb mcp`, `pleb hook claude-webfetch`, `pleb auth`, and batch formats.

## Benchmarks and Boundaries

The recorded corpus benchmark (`cargo run --release --example corpus_benchmark`) covered `49` contracts. Across its `43` extractable fixtures, pleb reduced payload size by `70.2%` (`48,578` → `14,480` bytes) at `53.6 us` mean release latency (`20.11 MiB/s`). The benchmark also correctly classified all `6` challenge, login, and JavaScript-shell fixtures. [Benchmark example](examples/corpus_benchmark.rs)

The full corpus evaluation covers `81` contracts (`74` on-disk fixtures and `7` inline scorecard cases). Active CAPTCHA and bot challenges fail fast with exit code `2`, a typed `block_reason`, and zero evasion scripts. [Corpus evaluation](tests/corpus_evaluation.rs) · [Benchmark methodology](README-FULL.md#benchmarks) · [Comparison with alternatives](README-FULL.md#comparison-with-alternatives)

## Documentation

- **Agent reference**: [skills/pleb/SKILL.md](skills/pleb/SKILL.md) (embedded in `pleb skill print`), [llms.txt](llms.txt), and [llms-full.txt](llms-full.txt)
- **Full human & integrator manual**: [README-FULL.md](README-FULL.md)
  - [Transport and Rendering](README-FULL.md#transport-and-rendering) — Cronet, CEF `v6-meta`, remote CDP/Kitesurf, Web Bot Auth, and `daemon.sock`
  - [Extraction and Source Negotiation](README-FULL.md#extraction-and-source-negotiation) — 5-stage cleanup, Markdown mirrors, RSS/Atom, transcripts, and YouTube
  - [Resource Indexing and Staging](README-FULL.md#resource-indexing-and-staging) — zero-fetch `resources` cues and selective artifact staging
  - [Search and Credentials](README-FULL.md#search-and-credentials) — multi-provider RRF search and `pleb auth` vault
  - [Exit Codes and Error Envelopes](README-FULL.md#exit-codes-and-error-envelopes) and [JSON Output Schemas](README-FULL.md#json-output-schemas)

## License

MIT — Copyright (c) 2026 Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)). See [LICENSE](LICENSE).
