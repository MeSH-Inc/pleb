# pleb

Local, zero-telemetry web fetch, search, and verifiable evidence for AI agents — as a single CLI and stdio MCP server.

First-party agent `WebFetch` and `WebSearch` tools are opaque cloud black boxes: they hit `403`s or summarize away exact text, hide search providers and quotas, and silently return empty shells or block pages. `pleb` runs locally on your machine with browser-grade TLS, fail-closed sandboxing, deterministic Markdown extraction, honest typed failures, and transparent BYO search APIs.

| | Built-in `WebFetch` / `WebSearch` | `pleb` |
| :--- | :--- | :--- |
| **Fetch & extraction** | Cloud proxy; `403`s & lossy summaries | Local Chromium 154 Cronet / `http1` + optional CEF/CDP, raw GitHub/GitLab/Gist & Markdown mirrors, PDF/OpenAPI/JSON/CSV/feeds/transcripts, ~70% smaller Markdown with code & table fidelity |
| **Precision & honesty** | Raw dumps, hidden cuts, or silent `200` block pages | Digest-pinned `--outline` → `--section`, certified-absence `--find`, `--focus`, one-call `--read-bytes`, pipe-safe stdout, typed `block_reason` (exit `2`, no evasion), and `cite:` `pleb evidence` |
| **Local security & custody** | Cloud egress & opaque data handling | OS-sandboxed PDF worker (`seatbelt`/`seccomp`) & CEF, DNS-pinned SSRF protection (`--public-only`), concealed-content stripping, Keychain/`--dialog` vault (agents never see keys), isolated `--storage-state`, zero telemetry |
| **Search & budgets** | Fixed, opaque provider & hidden quotas | BYO keys (Brave, Tavily, Serper, Exa, Firecrawl, Parallel, SearXNG) or keyless DuckDuckGo, auto intent routing, `--provider federated` RRF, credit budgets (`pleb auth budget`), and offline zero-PII `pleb stats` |
| **Caching & MCP speed** | Opaque server cache or repeat calls | Shared anonymous RFC 9111 page cache, session (`SessionDigestBuffer`) & in-daemon digest buffers (follow-up slices don't re-fetch), 180s search cache, warm `daemon.sock`, compact `< 4 KiB` core / `< 12 KiB` full MCP with zero-restart upgrades |

MIT licensed, zero telemetry, maintained by Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)).

## Install

```bash
# Recommended: Homebrew (prebuilt Chromium 154 Cronet on Apple Silicon & Linux arm64/x86_64)
brew install MeSH-Inc/tap/pleb

# Pure-Rust HTTP/1.1 + rustls from crates.io (no Chrome TLS; macOS/Linux, use WSL2 on Windows)
cargo install pleb --version '=1.0.0' --locked
```

For verified release archives, source builds with Cronet, or the optional sandboxed CEF browser renderer for JavaScript-heavy sites, see [Installation and Runtime Setup](README-FULL.md#installation-and-runtime-setup), [Distribution and Packaging](README-FULL.md#distribution-and-packaging), and [Optional CEF Renderer](README-FULL.md#optional-cef-renderer-v6-meta). `pleb` never phones home for updates; see [Upgrading](README-FULL.md#upgrading).

**Upgrading to 1.0** · Before another metered search, preview saved state with `pleb session migrate --json`. If the preview reports `ready` or `resume`, stop all writers, back up the state directory privately and follow the [coordinated upgrade](docs/32-migration-0x-to-1.0.md). Activated rc.18 and rc.19 installations can reuse their credit ledger, saved evidence and `egress-v2` renderer. Rebuild [older renderers](README-FULL.md#optional-cef-renderer-v6-meta) once with the daemon stopped. For `1.1.0`, the CEF renderer capability advances to `lifecycle-v2` (passive settle tightening, typed `tls_certificate` propagation, and main-frame HTTP custody reporting), so existing `1.0.0` CEF installs must stop the daemon (`pleb daemon stop || true`) and re-run `scripts/install-cef-mac.sh --force` or `scripts/install-cef-linux.sh --force`.

## Agent Setup

`pleb` works directly from the CLI with zero setup. To connect it to Claude Code, Codex, Antigravity, OpenCode, Gemini CLI, Cursor, or Claude Desktop:

```bash
pleb setup          # register MCP server, skill, and web-tool redirect hooks (Claude Code & Antigravity)
pleb auth setup     # optional: add search API keys (or run pleb auth import-env)
pleb doctor         # verify transport, sandbox, MCP configs/approvals, skills, and search (--live probes search)
```

Keys stay in macOS Keychain / `0o600` local storage — skip `pleb auth setup` for keyless DuckDuckGo, pass `--dialog` to enter keys via a native password prompt so agents never see them, or use `pleb auth export` for containers and cloud sandboxes. `pleb setup` redirects Claude Code `WebFetch`/`WebSearch` and Antigravity `search_web` by default; pass `--hooks fallback` to intercept only on errors, `--hooks none` to skip hooks, `--allow-read-tools` to opt into narrow per-tool allow rules for read-only `pleb_*` tools (never `pleb_evidence`), `--profile core` for a compact 3-tool MCP surface (`pleb_fetch`, `pleb_search`, `pleb_status`), `--public-only` to pin MCP egress to public IPs, or `pleb setup --remove` to undo registration.

## Quick Start

```bash
# Fetch clean Markdown, slice long docs pinned to a digest, or certify phrase absence
pleb fetch https://docs.example.com/api --focus "rate limit retry"
pleb fetch https://docs.example.com/api --outline --json
pleb fetch https://docs.example.com/api --section "#3" --expect-sha256 DIGEST --max-bytes 8000
pleb fetch https://example.com/spec.pdf --find "last train" --find "refund" --json

# Read a row with its original headings and any inherited cells
pleb extract timetable.html --structure tables --json
pleb extract timetable.html --structure 1:3 --expect-sha256 DIGEST --json

# Search across configured providers (or DuckDuckGo) and read top public pages in one call
pleb search "tokio spawn" --site docs.rs,rust-lang.org -n 3 --read-bytes 1600
pleb search --mode exact "E0382 borrow checker"
pleb search --provider federated "cronet tls fingerprint"

# Crawl, map (respects robots.txt by default), or capture verifiable offline evidence
pleb crawl https://docs.example.com --focus "submit_job" --depth 1 --max-pages 5
pleb map https://docs.example.com --focus "webhooks" -n 10
pleb evidence capture audit https://docs.example.com/spec

# Inspect runtime health, search budgets, and offline usage
pleb status && pleb auth budget && pleb stats
```

Also built in: offline extraction from files or stdin (`pleb extract`), tamper-evident citation replay and diffs (`pleb evidence read`, `pleb evidence diff`, `pleb evidence verify`), opt-in local acquisition history (`pleb history`, `off` by default), batch JSONL streaming (`pleb fetch - --jsonl`), and offline Draft 2020-12 JSON schemas (`pleb schema [operation]`). Piped output to `grep` or redirected files arrives whole rather than silently truncating at the 32 KiB context guard, and failure or cut notices remain visible through pipes. See [Command Reference](README-FULL.md#command-reference).

Check the publisher at the final URL, the printed edition and any truncation. When a Markdown mirror is served, cite the canonical publisher URL (`representation_note` in structured MCP). On unfamiliar pages, combine `--outline` and `--find` in one read before opening `--section` (`outline (+find) then sections`, never `sections + find`). A title-only match may return `focus_section`. Reopen that selector once with `--section` and `--expect-sha256` using the same source. Verify the claim and its exceptions together.

`--profile core` includes `render` (`cef` if JS/missing; `cdp` needs a configured URL); `--public-only` and public batches disallow `cef`/`cdp` rendering. Non-retryable TLS certificate failures exit `1` (`kind: "transport"`, was `7` in `1.0.0`).

Compact Markdown can hide table spans or header links. When a value depends on a heading, use `--structure tables` and read the whole row with the same digest. `--structure 1:3` selects the first table's third row. Saved evidence preserves those relationships for offline citation. See the [timetable example](README-FULL.md#reading-a-table-with-its-headers).

## Benchmarks and Boundaries

On the offline corpus benchmark (`cargo run --release --example corpus_benchmark`), `pleb` cuts compact adversarial fixture payloads by `70.2%` (`48,578` → `14,480` bytes across `43` fixtures) at `53.6 us` mean release latency (`20.11 MiB/s`) and classifies `6/6` challenge, login, and JS-shell gates. The full suite verifies `238` extraction and classification contracts (`231` on-disk fixtures and `7` inline cases).

Across `704` controlled live AI agent A/B trials (`Claude Code` + `Codex`, flagship `Opus 5.6` / `Astra 6.3` and mid-tier `Sonnet 5.6` / `Sol 6.2`) comparing `pleb mcp --profile core` (`4.0 KiB`) against official hosted **Parallel**, **Exa**, and **Firecrawl** MCP servers, `pleb` cut external API cash by `75%–94%` (`p <= 0.0006`, `~96%` vs. actual Firecrawl server-billed credits), was sole Pareto-optimal in `5/6` mid-tier matchups (cutting `10×` subscription cost `51%–60%` vs. all three on `gpt-6.2-sol`), and beat even a 3-tool Firecrawl schema counterfactual across every cost band — while **Exa** remained faster at median wall time via pre-indexed retrieval at higher API cash and higher verbatim quote misses. See [BENCHMARKS.md](BENCHMARKS.md) for full tables, methodology, and caveats.

Login walls, cookie walls, and active CAPTCHA or bot challenges stop immediately with exit code `2`, a typed `block_reason`, and zero evasion scripts — never silent `200` block pages or duplicate renderer retries. See [SECURITY.md](SECURITY.md) for the full egress and sandbox threat model, plus [tests/corpus_evaluation.rs](tests/corpus_evaluation.rs), [Benchmarks](README-FULL.md#benchmarks), and [Comparison with Alternatives](README-FULL.md#comparison-with-alternatives).

## Documentation

- **Full manual**: [README-FULL.md](README-FULL.md) — [Extraction and Source Negotiation](README-FULL.md#extraction-and-source-negotiation), [Transport and Rendering](README-FULL.md#transport-and-rendering), [Local Evidence Snapshots and Citations](README-FULL.md#local-evidence-snapshots-and-citations), [Search and Credentials](README-FULL.md#search-and-credentials), [Caching and Warm Reuse](README-FULL.md#caching-and-warm-reuse), [Command Reference](README-FULL.md#command-reference), and [Configuration and State Layout](README-FULL.md#configuration-and-state-layout)
- **Benchmarks & comparisons**: [BENCHMARKS.md](BENCHMARKS.md) — consolidated offline + `704`-trial live MCP A/B evaluation vs. Parallel, Exa, and Firecrawl
- **Agent references**: [skills/pleb/SKILL.md](skills/pleb/SKILL.md) (embedded in `pleb skill print`), [llms.txt](llms.txt), [llms-full.txt](llms-full.txt)
- **Policies and releases**: [SECURITY.md](SECURITY.md), [STABILITY.md](STABILITY.md), [CHANGELOG.md](CHANGELOG.md), [0.x to 1.0 Migration Guide](docs/32-migration-0x-to-1.0.md)

## License

MIT — Copyright (c) 2026 Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)). See [LICENSE](LICENSE).
