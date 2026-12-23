# pleb

Local, zero-telemetry web search and fetch for AI agents — as a single CLI and stdio MCP server.

First-party agent `WebSearch` and `WebFetch` tools are black boxes: you don't control which search API or proxy runs, you can't bring your own keys or credit budgets, and cloud fetchers routinely hit `403`s or summarize away exact text. `pleb` runs locally on your machine, manages your search APIs and budgets in the open, caches pages and queries on disk, and returns only the clean passages your agent needs.

MIT licensed, zero telemetry, maintained by Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)).

## Why pleb

- **Manage search APIs in the open** — Bring your own keys for Brave, Tavily, Serper, Exa, Firecrawl, or self-hosted SearXNG (or start keyless on DuckDuckGo). `pleb` routes exact vs. semantic queries automatically, fuses engines on demand (`--provider federated`), tracks credit budgets (`pleb auth budget`) and offline usage (`pleb stats`), and keeps secrets in your Keychain / `0o600` vault (`pleb auth setup --dialog` or `pleb auth import-env`).
- **Less opaque web fetch** — Fetches directly from your machine over Chromium 154 Cronet (Chrome TLS/HTTP2/QUIC) or pure-Rust `http1`, exposing the exact final URL, strategy, SHA-256 digest, and typed errors. Automatically reads raw GitHub/GitLab/Gist source, Markdown mirrors, PDFs, OpenAPI, JSON/CSV, feeds, and transcripts, escalates `403`/JS shells to optional sandboxed CEF/CDP, and stops fast on CAPTCHAs or login walls (exit `2`, no evasion).
- **Caching and warm reuse** — Shares an anonymous RFC 9111 page cache (`64 MiB` LRU, `304` revalidation) across CLI and public MCP calls so follow-up slices never re-fetch, caches search queries for 180s to avoid duplicate API spend, and keeps Cronet and CEF warm in `daemon.sock`. Upgraded binaries roll over automatically in both the daemon and running `pleb mcp` servers.
- **Built for agent ergonomics** — Trims HTML by ~70% into clean Markdown, searches and reads top public pages in one call (`--read-bytes`), and narrows long docs with `--focus`, `--outline` + `--section`, and exact multi-phrase `--find`. Pipes and redirects behave predictably, and `pleb evidence` captures verifiable offline citations on demand.

## Install

```bash
# Recommended: Homebrew (prebuilt Chromium 154 Cronet on Apple Silicon & Linux arm64/x86_64)
brew install MeSH-Inc/tap/pleb

# Pure-Rust HTTP/1.1 + rustls from crates.io (no Chrome TLS)
cargo install pleb --version '=1.0.0-rc.16' --locked
```

For verified release archives, source builds with Cronet, or the optional sandboxed CEF browser renderer for JavaScript-heavy sites, see [Installation and Runtime Setup](README-FULL.md#installation-and-runtime-setup), [Distribution and Packaging](README-FULL.md#distribution-and-packaging), and [Optional CEF Renderer](README-FULL.md#optional-cef-renderer-v6-meta). `pleb` never phones home for updates; see [Upgrading](README-FULL.md#upgrading).

## Agent Setup

`pleb` works directly from the CLI with zero setup. To connect it to Claude Code, Codex, OpenCode, Gemini CLI, Cursor, or Claude Desktop:

```bash
pleb setup          # register MCP server, bundled skill, and Claude Code WebFetch/WebSearch hooks
pleb auth setup     # optional: add search API keys (or run pleb auth import-env)
pleb doctor         # verify transport, MCP registration, and search readiness
```

Pass `pleb setup --hooks fallback` to intercept Claude Code only when built-in fetch/search fails, `--hooks none` to skip hooks, `--profile core` for a compact 3-tool MCP surface (`pleb_fetch`, `pleb_search`, `pleb_status`), or `pleb setup --remove` to undo registration. Skip `pleb auth setup` to stay keyless on DuckDuckGo, or add `--dialog` to enter keys via a native password prompt so an agent never sees them.

## Quick Start

```bash
# Search across configured providers (or DuckDuckGo) and read top public pages in one call
pleb search "tokio spawn" --site docs.rs,rust-lang.org -n 3 --read-bytes 1600
pleb search --mode exact "E0382 borrow checker"
pleb search --provider federated "cronet tls fingerprint"

# Fetch clean Markdown, narrow long docs, or check exact phrases
pleb fetch https://docs.example.com/api --focus "rate limit retry"
pleb fetch https://docs.example.com/api --outline --json
pleb fetch https://docs.example.com/api --section "#3" --max-bytes 8000
pleb fetch https://example.com/spec.pdf --find "last train" --find "refund"

# Crawl or map a site (respects robots.txt by default)
pleb crawl https://docs.example.com --focus "submit_job" --depth 1 --max-pages 5
pleb map https://docs.example.com --focus "webhooks" -n 10

# Inspect usage, budgets, cache hit rate, and runtime status offline
pleb stats
pleb auth budget
pleb status
```

Also built in: offline extraction from files or stdin (`pleb extract`), verifiable local snapshots (`pleb evidence`), batch JSONL streaming (`pleb fetch - --jsonl`), and offline Draft 2020-12 JSON schemas (`pleb schema [operation]`). See [Command Reference](README-FULL.md#command-reference).

## Benchmarks and Boundaries

On the offline corpus benchmark (`cargo run --release --example corpus_benchmark`), `pleb` cuts extractable payload size by `70.2%` (`48,578` → `14,480` bytes across `43` fixtures) at `53.6 us` mean release latency (`20.11 MiB/s`) and classifies `6/6` challenge, login, and JS-shell gates. The full suite checks `211` contracts (`204` on-disk fixtures and `7` inline cases).

Login walls, cookie walls, and active CAPTCHA or bot challenges stop immediately with exit code `2`, a typed `block_reason`, and zero evasion scripts. See [tests/corpus_evaluation.rs](tests/corpus_evaluation.rs), [Benchmarks](README-FULL.md#benchmarks), and [Comparison with Alternatives](README-FULL.md#comparison-with-alternatives).

## Documentation

- **Full manual**: [README-FULL.md](README-FULL.md) — [Search and Credentials](README-FULL.md#search-and-credentials), [Transport and Rendering](README-FULL.md#transport-and-rendering), [Extraction and Source Negotiation](README-FULL.md#extraction-and-source-negotiation), [Local Evidence Snapshots and Citations](README-FULL.md#local-evidence-snapshots-and-citations), [Command Reference](README-FULL.md#command-reference), and [Configuration and State Layout](README-FULL.md#configuration-and-state-layout)
- **Agent references**: [skills/pleb/SKILL.md](skills/pleb/SKILL.md) (embedded in `pleb skill print`), [llms.txt](llms.txt), [llms-full.txt](llms-full.txt)
- **Policies and releases**: [STABILITY.md](STABILITY.md), [SECURITY.md](SECURITY.md), [CHANGELOG.md](CHANGELOG.md), [0.x to 1.0 Migration Guide](docs/32-migration-0x-to-1.0.md)

## License

MIT — Copyright (c) 2026 Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)). See [LICENSE](LICENSE).
