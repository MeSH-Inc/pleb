# pleb

Local, zero-telemetry web fetch, search, and verifiable evidence for AI agents — as a single CLI and stdio MCP server.

First-party agent `WebFetch` and `WebSearch` tools are opaque cloud black boxes: they hit `403`s or summarize away exact text, hide search providers and quotas, and silently return empty shells or block pages. `pleb` runs locally on your machine with browser-grade TLS, fail-closed sandboxing, deterministic Markdown extraction, honest typed failures, and transparent BYO search APIs.

MIT licensed, zero telemetry, maintained by Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)).

## Install & Agent Setup

Want your coding agent to set everything up for you? Paste this into Claude Code, Codex, Antigravity, Cursor, OpenCode, or Gemini CLI:

> Install `pleb` from https://github.com/MeSH-Inc/pleb, register its MCP server and skill for this harness, and walk me through setting up search keys safely (without pasting any API keys into chat).

### 1. Install `pleb`

```bash
# Recommended: Homebrew (prebuilt Chromium 154 Cronet on Apple Silicon & Linux arm64/x86_64)
brew install MeSH-Inc/tap/pleb

# Pure-Rust HTTP/1.1 + rustls from crates.io (no Chrome TLS; macOS/Linux, use WSL2 on Windows)
cargo install pleb --version '=1.1.0' --locked
```

**Arch Linux and CachyOS** · [Install `pleb-bin` from GitHub](packaging/arch/README.md) with `makepkg -si` or `paru -Bi .`. The package includes Cronet and needs no Rust toolchain.

For verified release archives, source builds with Cronet, or the optional sandboxed CEF browser renderer (`scripts/install-cef-mac.sh` / `scripts/install-cef-linux.sh`) for JavaScript-heavy and Shadow DOM sites, see [Installation and Runtime Setup](README-FULL.md#installation-and-runtime-setup).

### 2. Connect your agent harness

`pleb` works directly from the CLI with zero setup. To register the MCP server, bundled skill, and web-tool hooks across Claude Code, Codex, Antigravity, OpenCode, Gemini CLI, Cursor, and Claude Desktop:

```bash
pleb setup --profile core --json   # compact 3-tool MCP (< 4 KiB: pleb_fetch, pleb_search, pleb_status) + skill + hooks
pleb setup --json                  # or register all 7 MCP tools (< 12 KiB)
```

Tell the user what `pleb setup` changed: it redirects Claude Code `WebFetch`/`WebSearch` and Antigravity `search_web` by default (`--hooks fallback` intercepts only on errors, `--hooks none` skips hooks, `--allow-read-tools` opts into narrow per-tool allow rules for read-only `pleb_*` tools, `--public-only` pins MCP egress to public IPs, and `pleb setup --remove` undoes registration). Restart the agent session to load newly registered MCP tools.

### 3. Agent walkthrough: setting up search keys (zero secrets in chat)

`pleb` works out of the box with keyless DuckDuckGo, and routes automatically across any BYO search keys you add (`parallel`, `brave`, `serper`, `exa`, `tavily`, `firecrawl`, or self-hosted `searxng`). **Never paste API keys into chat or pass them in command arguments.** When onboarding a user, follow this flow:

1. **Check current state first:**
   ```bash
   pleb status --json
   ```
   Check `search_onboarding.state` (`pending`, `configured`, or `declined`) and the per-provider signup URLs / roles. If `configured` or `declined`, skip onboarding unless the user asks.
2. **Offer the user three clear choices once:**
   - **Skip keys for now (free / keyless):** Use built-in DuckDuckGo, and run `pleb auth setup --decline` so agents stop prompting.
   - **Import keys already exported in their shell environment:**
     ```bash
     pleb auth import-env
     ```
     Reads set provider env vars (`PARALLEL_API_KEY`, `BRAVE_API_KEY`, `SERPER_API_KEY`, `EXA_API_KEY`, `TAVILY_API_KEY`, `FIRECRAWL_API_KEY`, `SEARXNG_URL`) straight into macOS Keychain / `0o600` local vault without echoing values.
   - **Add a key interactively via native password dialog (agent never sees the secret):**
     Help the user pick 1–2 providers (for example, **Parallel** for fast low-cost search at `$0.001`/query, **Brave** or **Serper** for exact symbol/error lookups, or **Exa**/**Tavily** for semantic search), announce the password prompt first, and run one provider at a time:
     ```bash
     pleb auth setup --providers parallel --dialog --json
     ```
     If `--dialog` reports `dialog_unavailable` (headless/SSH), ask the user to run `pleb auth setup --providers parallel` directly in their own terminal. Optionally record free or monthly allowances with `pleb auth budget` (e.g. `pleb auth budget parallel --once 20000 --free`). Use `pleb auth export` when provisioning containers or cloud sandboxes.
3. **Verify everything end to end:**
   ```bash
   pleb doctor --live
   ```
   Verifies transport, sandbox, MCP registration, skills, credentials, and runs a 1-result live search probe.

**Upgrading from 0.x / 1.0** · `pleb` never phones home for updates ([Upgrading](README-FULL.md#upgrading)). Before another metered search when upgrading from `0.x`, preview saved state with `pleb session migrate --json` ([migration guide](docs/32-migration-0x-to-1.0.md)). For `1.1.0`, the CEF renderer capability advances to `lifecycle-v2`, so existing `1.0.0` CEF installs must stop the daemon (`pleb daemon stop || true`) and re-run `scripts/install-cef-mac.sh --force` or `scripts/install-cef-linux.sh --force`.

## Why `pleb`

| | Built-in `WebFetch` / `WebSearch` | `pleb` |
| :--- | :--- | :--- |
| **Fetch & extraction** | Cloud proxy; `403`s & lossy summaries | Local Chromium 154 Cronet / `http1` + optional CEF/CDP, raw GitHub/GitLab/Gist & Markdown mirrors, PDF/OpenAPI/JSON/CSV/feeds/transcripts, ~70% smaller Markdown with code & table fidelity |
| **Precision & honesty** | Raw dumps, hidden cuts, or silent `200` block pages | Digest-pinned `--outline` → `--section`, certified-absence `--find`, `--focus`, one-call `--read-bytes`, pipe-safe stdout, typed `block_reason` (exit `2`, no evasion), and `cite:` `pleb evidence` |
| **Local security & custody** | Cloud egress & opaque data handling | OS-sandboxed PDF worker (`seatbelt`/`seccomp`) & CEF, DNS-pinned SSRF protection (`--public-only`), concealed-content stripping, Keychain/`--dialog` vault (agents never see keys), isolated `--storage-state`, zero telemetry |
| **Search & budgets** | Fixed, opaque provider & hidden quotas | BYO keys (Brave, Tavily, Serper, Exa, Firecrawl, Parallel, SearXNG) or keyless DuckDuckGo, auto intent routing, `--provider federated` RRF, credit budgets (`pleb auth budget`), and offline zero-PII `pleb stats` |
| **Caching & MCP speed** | Opaque server cache or repeat calls | Shared anonymous RFC 9111 page cache, session (`SessionDigestBuffer`) & in-daemon digest buffers (follow-up slices don't re-fetch), 180s search cache, warm `daemon.sock`, compact `< 4 KiB` core / `< 12 KiB` full MCP with zero-restart upgrades |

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

On the offline corpus benchmark (`cargo run --release --example corpus_benchmark`), `pleb` cuts compact adversarial fixture payloads by `70.2%` (`48,578` → `14,480` bytes across `43` fixtures) at `53.6 us` mean release latency (`20.11 MiB/s`) and classifies `6/6` challenge, login, and JS-shell gates. The full suite verifies `241` extraction and classification contracts (`234` on-disk fixtures and `7` inline cases).

Across `704` controlled live AI agent A/B trials (`Claude Code` + `Codex`, flagship `Opus 5.6` / `Astra 6.3` and mid-tier `Sonnet 5.6` / `Sol 6.2`) comparing `pleb mcp --profile core` (`4.0 KiB`) against official hosted **Parallel**, **Exa**, and **Firecrawl** MCP servers, `pleb` cut external API cash by `75%–94%` (`p <= 0.0006`, `~96%` vs. actual Firecrawl server-billed credits), was sole Pareto-optimal in `5/6` mid-tier matchups (cutting `10×` subscription cost `51%–60%` vs. all three on `gpt-6.2-sol`), and beat even a 3-tool Firecrawl schema counterfactual across every cost band — while **Exa** remained faster at median wall time via pre-indexed retrieval at higher API cash and higher verbatim quote misses. See [BENCHMARKS.md](BENCHMARKS.md) for full tables, methodology, and caveats.

Login walls, cookie walls, and active CAPTCHA or bot challenges stop immediately with exit code `2`, a typed `block_reason`, and zero evasion scripts — never silent `200` block pages or duplicate renderer retries. See [SECURITY.md](SECURITY.md) for the full egress and sandbox threat model, plus [tests/corpus_evaluation.rs](tests/corpus_evaluation.rs), [Benchmarks](README-FULL.md#benchmarks), and [Comparison with Alternatives](README-FULL.md#comparison-with-alternatives).

## Documentation

- **Full manual**: [README-FULL.md](README-FULL.md) — [Extraction and Source Negotiation](README-FULL.md#extraction-and-source-negotiation), [Transport and Rendering](README-FULL.md#transport-and-rendering), [Local Evidence Snapshots and Citations](README-FULL.md#local-evidence-snapshots-and-citations), [Search and Credentials](README-FULL.md#search-and-credentials), [Caching and Warm Reuse](README-FULL.md#caching-and-warm-reuse), [Command Reference](README-FULL.md#command-reference), and [Configuration and State Layout](README-FULL.md#configuration-and-state-layout)
- **Benchmarks & comparisons**: [BENCHMARKS.md](BENCHMARKS.md) — consolidated offline + `704`-trial live MCP A/B evaluation vs. Parallel, Exa, and Firecrawl
- **Agent references**: [skills/pleb/SKILL.md](skills/pleb/SKILL.md) (embedded in `pleb skill print`), [llms.txt](llms.txt), [llms-full.txt](llms-full.txt)
- **Policies and releases**: [SECURITY.md](SECURITY.md), [STABILITY.md](STABILITY.md), [CHANGELOG.md](CHANGELOG.md), [0.x to 1.0 Migration Guide](docs/32-migration-0x-to-1.0.md)

## License

MIT — Copyright (c) 2026 Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)). See [LICENSE](LICENSE).
