# pleb — Full Documentation

`pleb`, maintained by Memory Sync Hub LLC, is a local, zero-telemetry web acquisition and search CLI (`pleb`) and stdio MCP server for AI agents, forked from [wickproject/wick](https://github.com/wickproject/wick). The [Rust library target is private and unstable](STABILITY.md). For a short overview and quick start, see [README.md](README.md).

## Contents

- [Overview and Design Boundaries](#overview-and-design-boundaries)
- [Benchmarks](#benchmarks)
- [Comparison with Alternatives](#comparison-with-alternatives)
- [Installation and Runtime Setup](#installation-and-runtime-setup)
- [Distribution and Packaging](#distribution-and-packaging)
- [Architecture](#architecture)
- [Transport and Rendering](#transport-and-rendering)
- [Caching and Warm Reuse](#caching-and-warm-reuse)
- [Extraction and Source Negotiation](#extraction-and-source-negotiation)
- [Resource Indexing and Staging](#resource-indexing-and-staging)
- [Search and Credentials](#search-and-credentials)
- [Crawl and Map](#crawl-and-map)
- [Local Evidence Snapshots and Citations](#local-evidence-snapshots-and-citations)
- [Command Reference](#command-reference)
- [Configuration and State Layout](#configuration-and-state-layout)
- [Exit Codes and Error Envelopes](#exit-codes-and-error-envelopes)
- [JSON Output Schemas](#json-output-schemas)
- [Testing and Design Documents](#testing-and-design-documents)
- [License](#license)

---

## Overview and Design Boundaries

`pleb` gives AI agents and CLI workflows transparent, local-first web search and browser-grade web fetch instead of opaque first-party provider black boxes. It manages your search API keys and credit budgets locally, caches pages and queries on disk and in daemon memory, acquires documents over browser-grade network and offscreen-rendering transports, and emits compact, structurally faithful Markdown, plain text, HTML, or raw bytes with deterministic metadata and exit codes.

Key capabilities beyond upstream `wickproject/wick`:

- **Zero telemetry and local-only configuration**: All upstream telemetry pings and remote `site-rules.json` sync calls are removed. Per-site routing rules are bundled statically and optionally overlaid from `<state_dir>/site-rules.json`.
- **Unified warm transport daemon (`daemon.sock`, protocol `7`)**: Shares persistent Cronet engines, warm CEF renderer slots, an in-memory SHA-256 digest cache, and pooled search HTTP connections across invocations, partitioned by proxy configuration, with automatic restart on binary rebuild (`PLEB_BUILD_ID`).
- **CEF `v6-meta` and external CDP/Kitesurf renderers**: Local CEF reports real HTTP status codes, final redirect URLs, bounded pre-capture `--reveal`/`--scroll` panels, passive XHR JSON datasets, and typed transport error kinds over a framed stdio protocol; `--cdp-url` / `PLEB_CDP_URL` connects over WebSocket (`ws://` loopback or `wss://` with optional Cloudflare Access service tokens) to Chrome DevTools Protocol / Kitesurf for DOM rendering, `--reveal`, `--scroll`, and XHR dataset indexing.
- **HTTP Message Signatures (`web-bot-auth`)**: Optional RFC 9421 Ed25519 request signing on outbound HTTPS requests (`pleb auth set web-bot-auth-jwk`, disabled per invocation with `--no-web-bot-auth`).
- **Structured source negotiation and first-class non-HTML parsing**: Rewrites GitHub, GitLab, Codeberg/Forgejo, and Gist pages to raw source, follows advertised Markdown mirrors, negotiates `text/markdown`, parses PDFs inside an OS-sandboxed child worker, projects OpenAPI and JSON/NDJSON/CSV/TSV, converts RSS/Atom/JSON feeds to Markdown digests, extracts YouTube metadata and captions, and cleans WebVTT/SRT transcripts.
- **Single-parse `O(N)` DOM extraction and zero-fetch resource indexing**: Prunes chrome, rescues code tables, math, and SVG labels, indexes high-salience linked assets without extra requests, and stages binary artifacts on demand with magic-byte verification.
- **Multi-provider search, budgets, caching, and local credentials (`pleb auth`, `pleb stats`)**: Balances queries across `brave`, `tavily`, `serper`, `exa`, `firecrawl`, `parallel`, `searxng`, `duckduckgo`, and `federated` modes with a 180-second local search cache, credit-aware budgets, cooldown tracking, burst pacing, intent routing, an offline usage ledger, and tool-owned credentials.

### Behavioral Boundaries

`pleb` does not solve CAPTCHAs, click challenge widgets, or inject anti-bot evasion scripts. When an origin returns an active bot challenge, `pleb` classifies it immediately into a challenge error (exit code `2`) without issuing duplicate CEF or CDP retries. When connecting to Cloudflare Workers / `workerd` Kitesurf endpoints, note that Cloudflare's Worker runtime enforces outbound network isolation — do not expose unauthenticated local CDP endpoints without Cloudflare Access (`cdp-access-*`) or loopback binding.

---

## Benchmarks

Reproducible offline benchmark across all `49` benchmarked fixtures from [tests/corpus_evaluation.rs](tests/corpus_evaluation.rs) (`43` extractable documents in `ExtractionScope::Clean` -> `OutputFormat::Markdown`, `50` warm release passes per fixture on Apple Silicon, plus `6` non-extractable gate fixtures):

```bash
cargo run --release --example corpus_benchmark
cargo run --release --example corpus_benchmark -- --json
```

| Category | Fixtures | Raw Bytes | Output Bytes | Byte Reduction | Est. Tokens (`Raw -> Clean`) | Mean Release Latency |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| HTML pages | 30 | 42,767 | 10,557 | 75.3% | 10,692 -> 2,640 | 72.8 us |
| Syndication feeds (RSS/Atom/JSON) | 4 | 3,031 | 1,424 | 53.0% | 758 -> 356 | 25.0 us |
| Transcripts (WebVTT/SRT) | 2 | 520 | 205 | 60.6% | 130 -> 52 | 1.5 us |
| Native Markdown | 5 | 2,108 | 2,142 | -1.6% | 527 -> 536 | 3.0 us |
| Plain/JSON passthrough | 2 | 152 | 152 | 0.0% | 38 -> 38 | 0.1 us |
| **All extractable** | **43** | **48,578** | **14,480** | **70.2%** | **12,145 -> 3,620** | **53.6 us** (`20.11 MiB/s`) |

Methodology notes:
- **Token estimation**: Uses the deterministic `ceil(bytes / 4)` heuristic (exact BPE counts vary by tokenizer; raw UTF-8 bytes are exact).
- **Native Markdown expansion (`-1.6%`)**: Relative paths inside Markdown fixtures (such as `./CONTRIBUTING.md`) are resolved against the base URL into full URLs so agents receive valid links.
- **Classification gates (`6/6` matched)**: `ratchet_challenge_403.html` (`challenge`), `frontier_http200_human_challenge.html` (`challenge`), `frontier_soft_404_login_wall.html` (`blocked`), `frontier_login_redirect_boilerplate.html` (`blocked`), `ratchet_js_shell.html` (`javascript_shell`), and `frontier_canary_sveltekit_spa.html` (`javascript_shell`) all classify accurately before extraction.
- **Hardware caveat**: Latency (`us`) and combined throughput (`20.11 MiB/s`, `2.304 ms` per full pass) depend on host CPU and reflect release builds (`target/release/examples/corpus_benchmark`).

### Live AI Agent MCP Benchmarks (`704` Controlled Trials)

Beyond offline extraction speed, `pleb mcp --profile core` (`4,055 B` wire schema) was evaluated across `704` controlled live trials (`c5`: `192` holdout trials; `c6`: `384` flagship `Opus 5.6` / `Astra 6.3` trials; `c6d`: `128` mid-tier `Sonnet 5.6` / `Sol 6.2` trials) against unmodified official hosted MCP servers from **Parallel**, **Exa**, and **Firecrawl** (plus a 3-tool Firecrawl schema counterfactual). Summary:

- **External API cash:** `pleb` cut external web API spend by **`75%–94%`** across all three hosted competitors and both harnesses (`p <= 0.0006`, and **`~96%`** vs. Firecrawl's actual server-billed credit burn of `14.9–16.8` credits/trial).
- **Mid-tier & subscription-adjusted cost:** On mid-tier `$2/$0.10/$10` models (`c6d`), `pleb` was **sole Pareto-optimal in `5/6` matchups**, cutting `10×` subscription cost by `26%–32%` vs. Parallel/Firecrawl on Claude Sonnet (`p <= 0.0145`) and `51%–60%` against all three competitors on GPT-6.2 Sol (`p <= 0.00043`).
- **Speed vs. grounding trade-off:** **Exa MCP** remained faster at median wall time (`21.2s–35.2s` vs. `23.7s–48.9s`) via pre-indexed retrieval, while `pleb` achieved stronger strict verbatim origin grounding (`0` `quote_missing` on Sol vs. `10` for Exa; `8` vs. `23` on Astra) at `87%–94%` lower API cash.

See [BENCHMARKS.md](BENCHMARKS.md) for the complete dual-currency (`1×` / `5×` / `10×` / `20×`) scorecards, Firecrawl schema-vs-engine breakdown, Shadow DOM case study, and methodological caveats.

---

## Comparison with Alternatives

| Dimension | `pleb` | Parallel MCP | Exa MCP | Firecrawl (Cloud / MCP) | Jina Reader (`r.jina.ai`) | Crawl4AI | `curl` + `html2text` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **License & telemetry** | MIT; zero telemetry, local-only | Proprietary hosted cloud API | Proprietary hosted cloud API | AGPL-3.0 OSS / Cloud API | Apache-2.0 OSS / Cloud API | Apache-2.0 OSS / Cloud API | Permissive; local CLI |
| **Runtime & dependencies** | Single Rust binary (+ optional local CEF bundle) | Hosted MCP (`0` local binaries) | Hosted MCP (`0` local binaries) | Hosted MCP or local `firecrawl-mcp` (`41` tools) / Docker Compose | Hosted `r.jina.ai` / `s.jina.ai` or Docker image | Python + async Playwright Chromium or Cloud | POSIX CLI tools |
| **MCP schema footprint** | **`4.0 KiB`** (`--profile core`, `3` tools); `< 12 KiB` (`full`, `7` tools) | `14.8 KiB` (`2` core tools) | `2.8 KiB` (`3` core tools) | `123.9–204.8 KiB` hosted / `174.7 KiB` local (`41` tools, no core flag) | N/A (HTTP reader prefix) | Custom MCP wrappers | None |
| **Network & JS stack** | Local Cronet (`Chromium 154`) or `http1` (`rustls`) + warm CEF `v6-meta` (open Shadow DOM) | Hosted cloud crawler & extractor | Hosted semantic web index + cloud crawl | Hosted unblocking/actions or Playwright/Fire-engine | Hosted headless browser fleet | Playwright Chromium browser pool | `libcurl` HTTP, no JS execution |
| **Challenge policy** | Fail fast (exit `2`), zero CAPTCHA bypass | Hosted cloud retrieval | Pre-indexed / hosted retrieval | Cloud tier provides managed unblocking | Tiered rate limits (no access bypass) | Community stealth / proxy hooks | Raw `403` HTML response |
| **Fetch/extract billing** | **`$0` local** (fetch, CEF render, PDF, evidence); BYO search only | Metered search + extract credits | Metered search + crawl credits | Metered credits (observed `14.9–16.8` actual server cr/trial) | `20 RPM` free / paid tokens (`10k` tokens/search) | Local compute or Cloud | `$0` local |
| **Structured source bypass & citations** | GitHub/GitLab/Gist raw, Markdown mirrors, RSS/Atom/JSON, VTT/SRT, YouTube, sandboxed PDF, offline `cite:` snapshots | Search + cloud Markdown extract | Pre-indexed passages + live crawl | HTML/PDF scraping & LLM `/extract` schemas | HTML, PDF, MS Office, VLM captioning | `PruningContentFilterLXML`, BM25/LLM filters | Generic HTML stripping only |
| **Search & credential store** | Built-in `pleb search` (7 providers + RRF) & `pleb auth` (`env` / Keychain / `0o600` file) | Parallel search only | Exa search only | Firecrawl `/v2/search` only | Separate `s.jina.ai` search | Search in Crawl4AI Cloud | None |

### When to Choose Another Tool

- Choose **Exa MCP** when lowest median wall-clock latency via pre-indexed semantic search is your top priority and higher per-call API cash or occasional stale/non-verbatim passages are acceptable.
- Choose **Parallel MCP** when you want a zero-install hosted search-and-extract endpoint and do not want to run a local binary or browser renderer.
- Choose **Firecrawl** when you need managed cloud anti-bot unblocking, interactive browser actions (`click`, `scroll`, form input), or cloud LLM-generated structured JSON schemas (`/extract`).
- Choose **Jina Reader** when zero-install HTTP prefixing (`https://r.jina.ai/<url>`) fits your workload or you need hosted MS Office parsing and VLM image captioning.
- Choose **Crawl4AI** when you are building async Python + Playwright pipelines with built-in BM25 or LLM content-filtering stages.
- Choose **`pleb`** when you want the lowest external API cash (`-75%` to `-96%` in live A/B trials) and subscription-adjusted total cost, strict verbatim origin grounding, zero telemetry, browser-grade Cronet TLS + local CEF Shadow DOM rendering, sandboxed PDF extraction, offline tamper-evident `cite:` snapshots, and unified BYO multi-provider search.

---

## Installation and Runtime Setup

### Prerequisites

- Rust toolchain `1.92` or newer for source builds (`Cargo.toml` sets `rust-version = "1.92"`).
- C/Objective-C compiler (`clang` on macOS, `gcc` on Linux) when building with Cronet or the optional CEF renderer.

### Building and Installing `pleb`

**Recommended (prebuilt Chromium 154 Cronet, no Rust toolchain required):**

- **Homebrew** (macOS Apple Silicon `arm64`, Linux `x86_64`, and Linux `aarch64` install prebuilt Cronet archives directly; unsupported platforms fall back to building pure-Rust `http1` from source):
  ```bash
  brew install MeSH-Inc/tap/pleb
  ```
- **Arch Linux and CachyOS** · [Install `pleb-bin` from GitHub](packaging/arch/README.md) with `makepkg -si` or `paru -Bi .` in `packaging/arch/pleb-bin`. Run `/usr/bin/pleb --version` to check the pacman installation.
- **GitHub Releases**: Download `pleb-v<VERSION>-aarch64-apple-darwin.tar.gz`, `pleb-v<VERSION>-x86_64-unknown-linux-gnu.tar.gz`, or `pleb-v<VERSION>-aarch64-unknown-linux-gnu.tar.gz` (plus `.sha256` / `SHA256SUMS` and SPDX 2.3 SBOM) from [GitHub Releases](https://github.com/MeSH-Inc/pleb/releases), verify the checksum (see [SECURITY.md](SECURITY.md)), and extract `bin/pleb` (keeping `bin/libcronet.so` beside `bin/pleb` on Linux so `$ORIGIN` resolves it without `LD_LIBRARY_PATH`).

To install 1.2.1 from `crates.io` with `http1` and `rustls`, run the following command.

```bash
cargo install pleb --version '=1.2.1' --locked
```

For the same transport from this checkout, run `cargo install --path . --locked`. Confirm `pleb --version` reports `1.2.1`.

From a repository checkout with Cronet on macOS Apple Silicon (recommended for Chrome TLS/HTTP2/QUIC):

```bash
./scripts/download-cronet-macos.sh
cargo install --path . --features cronet --locked
```

With Cronet on Linux (`x86_64` or `aarch64`):

```bash
./scripts/download-cronet-linux.sh
cargo install --path . --features cronet --locked
```

Linux `--features cronet` binaries link dynamically against `libcronet.so` with `-Wl,-rpath,$ORIGIN` and the checkout `lib/linux_<arch>` directory. If you relocate an installed binary and delete the source checkout, copy `lib/linux_<arch>/libcronet.so` next to the binary so `$ORIGIN` resolves it for both `pleb` and its env-scrubbed PDF worker subprocess (do not rely on `LD_LIBRARY_PATH`).

Without Cronet (`http1` with `rustls` TLS fallback):

```bash
cargo build --release
```

`cargo install --path . --features cronet --locked` builds the `pleb` crate and installs the `pleb` binary onto `PATH`. Because `daemon.sock` checks the compile-time `PLEB_BUILD_ID` on each connection, an older running daemon restarts automatically after reinstall.

### Optional CEF Renderer (`v6-meta`)

To render JavaScript-heavy pages and automatically escalate blocked (`403`/`503`) or unhydrated SPA responses in `--render auto` mode, build and install the offscreen CEF `v6-meta` renderer:

```bash
# macOS Apple Silicon (installs ~/.pleb/cef/pleb-renderer.app)
bash scripts/install-cef-mac.sh --force

# Linux x86_64 or aarch64 (installs ~/.pleb/cef/pleb-renderer and its managed runtime)
bash scripts/install-cef-linux.sh --force
```

Both installers accept `--prefix <dir>` to install into an isolated directory rather than `${PLEB_HOME:-$HOME/.pleb}/cef`. Before upgrading an existing CEF install while a daemon is running, stop the daemon first (`pleb daemon stop || true`).

### Agent Skill Installation

The repository ships a version-locked agent reference at [skills/pleb/SKILL.md](skills/pleb/SKILL.md), embedded directly into the `pleb` binary (`pleb skill print`). Install it into local agent harness directories (`~/.agents`, `~/.gemini`, `~/.claude`, `$CODEX_HOME/skills`, `~/.config/opencode`) from any installed binary, or symlink it from a source checkout. Codex uses `~/.codex/skills` when `CODEX_HOME` is unset or empty.

```bash
pleb skill install [--dir <PATH>] [--force]   # works anywhere (binary-only or source)
bash scripts/install-skill.sh                 # source-checkout symlink helper
```

### Upgrading

`pleb` cuts releases frequently (fixes, extraction improvements, and milestone capabilities). Because `pleb` is zero-telemetry, it never performs background update checks; upgrade through the same channel you installed from:

```bash
# Homebrew tap (MeSH-Inc/tap)
brew upgrade pleb

# Arch Linux and CachyOS (from packaging/arch/pleb-bin)
git pull --ff-only
cat PKGBUILD
makepkg -si

# crates.io stable release
cargo install pleb --version '=1.2.1' --locked

# Repository checkout with Chromium 154 Cronet
git pull --rebase
cargo install --path . --features cronet --locked

# Refresh installed agent SKILL.md copies after upgrading (auto-updates unmodified managed copies; add --force to overwrite local edits)
pleb skill install
```

**Upgrading to 1.0 with saved search allowances or reports** · Run `pleb session migrate --json` before metered use. A `fresh` or `current` result needs no conversion. An activated rc.18 or rc.19 directory can reuse its ledger and saved evidence. For `ready` or `resume`, stop every CLI and MCP writer sharing this directory and run `pleb daemon stop`. Back up the directory privately. Upgrade every writer, then run `pleb session migrate --writers-drained --json`. Confirm `current` on a second preview before restarting clients. Follow the [coordinated migration procedure](docs/32-migration-0x-to-1.0.md) to review old limits. `pleb auth budget` may contact providers to refresh balances. Confirm free status separately.

**Existing CEF installs** · For `1.1.0`, the CEF renderer capability updates from `lifecycle-v1` to `lifecycle-v2` (adding passive settle tightening, typed `tls_certificate` propagation, and main-frame HTTP custody reporting). Existing `1.0.0` (and earlier) CEF installs must stop the daemon (`pleb daemon stop || true`) and re-run `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force` from the release checkout or archive (`share/pleb/`). Check that `pleb status --json` reports `cef_renderer.status` as `ready`. `1.0.0` refuses a `lifecycle-v2` renderer in turn, so after a rollback run the installer of `1.0.0` with `--force`.

After binary replacement, any running `daemon.sock` process restarts automatically on the next `pleb` invocation via compile-time `PLEB_BUILD_ID` validation, and running `pleb mcp` servers can switch to a working replacement via `execve` between calls. A failed launch leaves the previous process running. `pleb skill install` and `pleb setup` track each managed `SKILL.md` checksum in `.pleb-skill.sha256`, so unmodified older bundled skills refresh automatically without `--force` while local customizations remain protected (`pleb status` and `pleb doctor` report `up_to_date`, `stale`, or `modified` skill copies). If a release updates the optional CEF renderer (`pleb status` reports a protocol mismatch or `legacy_unsandboxed`), stop the daemon and rebuild CEF (`pleb daemon stop || true && bash scripts/install-cef-mac.sh --force` or `install-cef-linux.sh --force`). Local CEF fails closed under Chromium's OS subprocess sandbox (`macos_seatbelt` on macOS, `linux_namespace_seccomp` on Linux, verified via native IPC before any URL is delivered; no `--no-sandbox` opt-out exists). Local state under `~/.pleb/` (`credentials.enc`, `credentials.json`, `search-credits.json`, `onboarding.json`, `evidence/`, `stats/`, `page-cache/`, `artifacts/`, `site-rules.json`) is preserved across upgrades.

### Verifying the Installation

```bash
pleb status
pleb status --json
```

Healthy local installations report `"version"`, `"cef_renderer": { "status": "ready", "expected_protocol": "v6-meta" }` (when CEF is installed), daemon status (`protocol_version: 7` while running, `null` when stopped), active state directory, and configured search providers. `"cronet_enabled"` is `true` for `--features cronet` builds and `false` for pure-Rust `http1` (`rustls`) builds.

---

## Distribution and Packaging

`Cargo.toml` sets pure-Rust `http1` (`rustls`) as the default feature set so `cargo install pleb` and offline package-manager sandboxes (such as Homebrew) build cleanly without external prebuilt binary downloads:

- **Cargo / `crates.io` (`pleb`)**: `Cargo.toml` excludes `research/` and `.gitignore` / `Cargo.toml` keep prebuilt `lib/*/libcronet.*` static/shared libraries out of published `.crate` tarballs while packaging all sources (`src/`, `cef/`, `data/`, `scripts/`, `skills/pleb/SKILL.md`, `packaging/`, and `README*`). Build with Cronet TLS from a repository checkout using `./scripts/download-cronet-macos.sh` or `./scripts/download-cronet-linux.sh` followed by `cargo install --path . --features cronet --locked`.
- **Prebuilt Cronet release archives**: Build a relocatable `pleb-v<VERSION>-<TARGET>.tar.gz` + `.sha256` archive on macOS with `bash scripts/package-release.sh --out-dir /tmp/pleb-dist` or on Linux with `bash scripts/package-release.sh --container --out-dir /tmp/pleb-dist` (sets `PLEB_RELEASE_RPATH=1` so Linux release binaries embed only `-Wl,-rpath,$ORIGIN` beside `bin/libcronet.so`, bundles `LICENSE`, `THIRD_PARTY_NOTICES.md`, `share/pleb/cef/`, `share/pleb/scripts/`, and `share/pleb/skills/pleb/SKILL.md`), and verify the extracted artifact outside the checkout with `bash scripts/test-release.sh /tmp/pleb-dist/pleb-v<VERSION>-<TARGET>.tar.gz` on macOS or `bash scripts/test-release.sh --max-glibc 2.34 /tmp/pleb-dist/pleb-v<VERSION>-<TARGET>.tar.gz` on Linux (built in AlmaLinux 9, `glibc <= 2.34`).
- **Homebrew tap formula**: [packaging/homebrew/pleb.rb](packaging/homebrew/pleb.rb) installs the verified prebuilt Chromium 154 Cronet archives directly on macOS `arm64`, Linux `x86_64`, and Linux `aarch64` (keeping `libcronet.so` beside `pleb` in `libexec` on Linux) alongside helper setup scripts (`pkgshare/scripts/`), CEF renderer sources (`pkgshare/cef/`), [skills/pleb/SKILL.md](skills/pleb/SKILL.md) (`pkgshare/skills/pleb`), and `THIRD_PARTY_NOTICES.md`, falling back to a pure-Rust source build only on platforms without a prebuilt archive or `--HEAD`.
- **Arch Linux** · The [`pleb-bin` PKGBUILD](packaging/arch/pleb-bin/PKGBUILD) checks the Linux archive for each architecture and installs the CLI and its private `libcronet.so` together in `/usr/lib/pleb`. See the [release and test instructions](packaging/arch/README.md#maintaining-the-package).
- **Verification**: Check crate packaging contents before publishing with `cargo package --list`.

---

## Architecture

### Request Pipeline

```text
CLI / Library Call
  │
  ├─► Policy & Routing (src/policy/)
  │     • Apply bundled + local site-rules.json (unless --source literal)
  │     • Optional robots.txt check (opt-in on fetch, default on crawl/map)
  │     • Structured source candidate check (GitHub/GitLab/Gist raw_source)
  │     • Select initial transport (Cronet vs. CEF via rules + site-cache.json)
  │
  ├─► Transport Layer (src/transport/ & src/daemon/)
  │     • Unix-socket daemon (daemon.sock, protocol 7) or --no-daemon in-process
  │     • Primary HTTP: Cronet (Chromium 154) or http1 fallback
  │     • Classify response -> auto-escalate blocks / JS shells to CEF v6-meta
  │     • Follow advertised Markdown mirrors / optional <path>.md negotiation
  │
  ├─► Extraction & Indexing (src/extract/)
  │     • Charset decode (UTF-8/UTF-16 BOM, WHATWG Windows-1252)
  │     • Dispatch native Markdown, supervised PDF, JSON/NDJSON/CSV/TSV, feeds, YouTube, VTT/SRT, or HTML
  │     • Single-parse O(N) DOM pruning, signal rescue, and salience indexing
  │     • URL hygiene, Markdown compaction, fence-safe --max-bytes truncation
  │
  └─► Selective Resource Staging & Output (src/artifacts.rs, src/fetch/)
        • Zero-fetch stderr resource cue & JSON resources array by default
        • Optional transcript inline / content-addressed artifact staging (0o600)
        • Emit Markdown, text, HTML, raw bytes, JSON, or streaming JSONL
```

### Repository Layout

| Path | Responsibility |
| :--- | :--- |
| `src/main.rs` | Subcommand dispatch, TTY/stdin secret reading, JSON/text output and error envelopes |
| `src/cli.rs`, `src/arguments/` | `clap` CLI definitions, typed CLI/MCP option schemas, and generated Markdown reference tables (`reference.rs`) |
| `src/lib.rs` | Private Rust library target shared by the CLI and tests |
| `src/mcp/` | Stdio JSON-RPC 2.0 MCP server (`pleb mcp`) with session concurrency (`session.rs`), hot binary rollover (`upgrade.rs`), and handlers for `pleb_fetch`, `pleb_search`, `pleb_crawl`, `pleb_map`, `pleb_extract`, `pleb_evidence`, and `pleb_status` |
| `src/setup.rs`, `src/doctor_command.rs` | Multi-harness MCP, skill, and Claude Code `WebFetch`/`WebSearch` hook setup (`pleb setup`, `pleb hook`) and unified diagnostics (`pleb doctor`) |
| `src/context.rs` | `RuntimeConfig`, `RuntimeContext`, private directory/lock helpers (`0o700`/`0o600`), atomic writes, and `session clear` |
| `src/fetch/` | Single-URL acquisition (`acquire/`), raw/direct-stage/extraction dispatch (`mod.rs`), concurrent batch orchestration (`batch.rs`), and resource enrichment (`resources.rs`) |
| `src/crawl.rs` | Bounded concurrent wave crawler (`pleb crawl`) and sitemap/`robots.txt` URL mapper (`pleb map`) |
| `src/evidence/` | Local evidence collections, immutable source blobs, `cite:` replay, offline BM25 search, and unified diff (`pleb evidence`) |
| `src/transport/` | `TransportClient`, Chrome 154 headers, RFC 9421 Web Bot Auth (`web_bot_auth.rs`), Cronet FFI (`cronet.rs`, `cronet_ffi.rs`), CEF manager (`cef.rs`), async WebSocket CDP / Kitesurf renderer (`cdp/`), typed `TransportError` |
| `src/daemon/` | Persistent Unix-socket transport daemon (`protocol.rs` v7, `server.rs`, `client.rs`, `processes.rs`) handling `Ping`, `Shutdown`, `HttpGet`, `CefRender`, `DigestLookup`, `DigestStore`, and `SearchHttp` |
| `src/policy/` | Response classifier (`classify.rs`), strategy planner (`mod.rs`), host/mirror/raw-source resolver (`source.rs`), `site-rules.json` loader (`rules.rs`), per-site browser-hint cache (`cache.rs`), strictly anonymous RFC 9111 HTTP pagination cache (`page_cache.rs`), and `robots.txt` cache (`robots.rs`) |
| `src/extract/` | Single-parse HTML pruning (`dom/`), Markdown conversion and compaction (`markdown.rs`), OS-sandboxed native PDF worker (`pdf.rs`, `pdf_engine.rs`), OpenAPI reader (`openapi.rs`), structured JSON/NDJSON/CSV/TSV projector (`data.rs`), native Markdown (`native_markdown.rs`), focus/find (`focus.rs`, `find.rs`), URL hygiene (`url.rs`), charset decoding (`charset.rs`), feeds (`feed.rs`), transcripts (`transcript.rs`), YouTube watch extraction (`youtube.rs`), UI gates (`ui_gates.rs`), and resource salience indexing (`resources.rs`) |
| `src/artifacts.rs` | Content-addressed `<state_dir>/artifacts/` store, magic-byte validation, disguised-HTML rejection, and `256 MiB` LRU eviction |
| `src/search/` | Multi-provider search dispatch, intent routing, Reciprocal Rank Fusion (`mod.rs`), provider adapters (`providers.rs`), credit budgets (`budget.rs`), 180s local result cache (`cache.rs`), onboarding state (`onboarding.rs`), and locked health/cooldown/pacing state (`state.rs`) |
| `src/stats/` | Local append-journal and monthly daily-rollup usage ledger (`storage.rs`, `model.rs`, `report.rs`) powering `pleb stats` |
| `src/auth.rs`, `src/auth/` | 3-tier credential resolution (`env` -> `PLEB_CREDENTIALS` bundle -> AES-256-GCM `credentials.enc` vault wrapped by macOS Keychain `vault-key` -> `credentials.json`), domain-pinned `storageState.json` handoff, secret zeroization, and status reporting |
| `cef/` | C/Objective-C/JS sources for the `v6-meta` offscreen CEF renderer and helper (`protocol.h`, `browser_environment.h`, `reveal_script.js` and `shadow_dom.js` (compiled into generated headers by Python 3, also used over CDP), `renderer_core.h`, `helper_core.h`, macOS `.m` and Linux `.c` entrypoints) |
| `data/site-rules.json` | Bundled structural host rewrite and mandatory CEF overrides |
| `examples/corpus_benchmark.rs` | Offline corpus byte/token reduction and warm release extraction benchmark |
| `llms.txt`, `llms-full.txt` | Machine-readable LLM discovery index and single-file technical reference |
| `packaging/homebrew/pleb.rb` | Homebrew tap formula template (prebuilt Cronet + `http1` source fallback + setup caveats) |
| `packaging/arch/pleb-bin/` | Arch Linux binary package recipe, metadata and packaging license |
| `scripts/` | Cronet downloaders, CEF build/install scripts, release packager/smoke harness (`package-release.sh`, `test-release.sh`), and agent skill symlink installer |
| `skills/pleb/SKILL.md` | Canonical version-locked skill embedded in `pleb skill print` |
| `docs/` | Milestone architecture specifications and release records (`01` through `69`) |
| `tests/` | Integration suites, CLI/parity checks, and corpus fixtures (`tests/corpus/`, `tests/corpus_evaluation.rs`) |

---

## Transport and Rendering

### Primary HTTP Transport (Cronet and `http1`)

When compiled with `--features cronet`, `pleb` links a prebuilt static/shared Chromium `154.0.8037.49` Cronet library (`darwin_arm64`, `linux_amd64`, or `linux_arm64`) to produce browser-identical TLS, HTTP/2, and QUIC fingerprints, paired with matching Chrome `154` `User-Agent`, greased `Sec-Ch-Ua`, `Accept-Encoding` (`gzip, deflate, br, zstd`), and navigation/subresource `Sec-Fetch-*` headers. Without `--features cronet` (and on DNS-pinned `public_only`, public evidence capture, proxied, and search paths across all builds), `pleb` uses its owned pure-Rust `http1` client (`rustls`, streaming `gzip`/`deflate`/`br` with RFC 7932 `<= 16 MiB` bounded Brotli decompression, and a bounded RFC 6265 session cookie jar for first-party redirect cookies) and includes a rebuild hint in `pleb status` and block diagnostics when non-Chrome TLS fingerprints encounter `403`s.

Both Cronet (`on_redirect_received`) and `http1` enforce redirect-time SSRF protection: `3xx` hops must remain on `http`/`https`, public origins cannot pivot to loopback, RFC 1918, link-local/IMDS, or `.local`/`.internal` targets, and local origins are restricted to same-host hops. Disallowed redirects cancel immediately with a typed `redirect_blocked` transport error.

Transport responses also capture bounded, control-byte-sanitized diagnostic headers (`Server`, `CF-Mitigated`, `CF-Ray`, `Retry-After`, `WWW-Authenticate`, `x-amzn-waf-action`, `x-datadome`, `x-sucuri-id`, `x-iinfo`) into `DiagnosticHeaders` so origin vs. edge WAF vs. active bot-challenge responses are cleanly distinguishable across both direct and `daemon.sock` IPC paths.

### Offscreen CEF Renderer (`v6-meta`)

When installed at `<state_dir>/cef/pleb-renderer.app` (macOS arm64) or `<state_dir>/cef/pleb-renderer` (Linux `x86_64` or `aarch64`), or pointed to by `PLEB_CEF_RENDERER`, `pleb` verifies the embedded `PLEB_RENDERER_PROTOCOL=v6-meta` and `lifecycle-v2` capability markers before spawning the renderer. The renderer runs offscreen with:

- Native headless execution without Xvfb on Linux when `DISPLAY` is unset or empty (`--ozone-platform=headless` and `--password-store=basic`; `--use-mock-keychain` on macOS) to avoid X11 and keyring deadlocks.
- Audio muted (`--mute-audio`) and autoplay suppressed.
- Subresource completion plus `MutationObserver` quiet-window readiness (and optional `--wait-for-selector <css>`), dumping immediately when a short challenge interstitial is detected.
- Minimal OSR viewport, screen, language, and optional `PLEB_TIMEZONE` (`Intl.DateTimeFormat`) defaults.
- Framed responses carrying real HTTP status codes, post-redirect final URLs, main-frame HTTP custody metadata (`no-store`, `Set-Cookie`, redirect chain), and typed error kinds (`timeout`, `tls_certificate`, `load_error`, `invalid_selector`, `protocol_mismatch`).

### Response Classification and Strategy Escalation

In `--render auto` mode (default):

1. `pleb` checks bundled and local `site-rules.json` (by default `x.com`/`twitter.com` route to CEF waiting for `article`, and custom overlays can configure `rewrite_host` rules), then consults `<state_dir>/site-cache.json`.
2. Unless a rule or cached strategy selects CEF first, `pleb` fetches via Cronet/`http1` and classifies the response:
   - Retryable network resets (`TransportErrorKind::Network` with `retryable=true`, such as HTTP/2 protocol errors or transient drops after Cronet's internal retry) perform a bounded 1x HTTP/1.1 (`http1`) fallback within remaining timeout (`escalated: true`) and escalate to CEF/CDP if available when both network paths drop or `http1` hits a TLS-fingerprinted `403`/`503`.
   - `406 Not Acceptable` when sending `Accept: text/markdown` -> automatically retries once with standard HTML `Accept` headers.
   - `429 Too Many Requests` with integer `Retry-After <= 5s` -> performs one bounded retry within remaining timeout; persistent `429`s classify as `Blocked` (`block_reason: "rate_limited"`, exit code `2`).
   - A `403` redirect to an authentication path returns `login_wall` without a browser retry. Other `403`/`503` responses classified as `edge_waf_block` or `origin_forbidden` can escalate to CEF/CDP.
   - `403`/`503` (including `CF-Mitigated: challenge` or `x-amzn-waf-action: challenge`/`captcha` headers) or `200` interstitial matching an active bot challenge -> `Challenge` (`block_reason: "cloudflare_challenge"` or `"bot_challenge"`, failing fast with exit code `2` and no duplicate CEF retry).
   - A JavaScript shell can escalate to CEF/CDP once. A visible, sparse main region, app root, tab panel, table, table body or grid marked `aria-busy="true"` can trigger this even when surrounding text is long. The check requires a JavaScript block and ignores hidden panels. JSON metadata does not count toward the script threshold. If the region remains pending or no renderer is available, expect `content_outcome: "incomplete_shell"` and a warning. A missing phrase on that page cannot establish absence.
   - Detected login and cookie walls return `Blocked` with `login_wall` or `cookie_wall` and exit code `2`. Both stop before automatic browser fallback.
   - `200` HTML with `< 300` prose bytes and a soft-404 title -> `HttpError` (`404`, exit code `3`).
   - Other `4xx`/`5xx` statuses -> `HttpError` (exit code `3`).
3. Automatic CEF escalations teach `site-cache.json` a hint for the same origin and first path segment. Explicit rendering, scrolling, selector waits, and reveal requests do not teach CEF hints. Markdown negotiation takes precedence over learned CEF hints.

Use `--render cef` to force local Chromium rendering, `--render cdp` to force remote/local WebSocket CDP rendering, or `--render cronet` to force network-only transport. Pass `--prefer-cdp` (`PLEB_PREFER_CDP`) to escalate to CDP ahead of local CEF in `--render auto`.

### Pluggable CDP / Kitesurf Renderer (`--render cdp`)

When `--cdp-url` (`PLEB_CDP_URL`) is configured (and `--proxy` is unset so WebSockets never bypass `--proxy`), `pleb` connects directly from the CLI process over its owned RFC 6455 WebSocket client (`rustls` `ring` provider + native root CAs):

- **Endpoint security**: Plaintext `ws://` is restricted to loopback hosts (`localhost`, `127.0.0.1`, `[::1]`) and verified via post-TCP-connect `peer_addr().ip().is_loopback()` before WebSocket upgrade. Remote `wss://` endpoints reject local/private target URLs, sanitize non-`101` HTTP errors to status code only, redact query parameters (`?token=...`) in logs/`status`, and attach host-scoped `CF-Access-Client-Id` / `CF-Access-Client-Secret` headers only when the `wss://` host matches `cdp-access-host`.
- **Kitesurf fast mode & isolation**: Automatically appends `?layout=off` on `/devtools/browser` (or sends `Kitesurf.setLayoutMode({ mode: "off" })` on `/devtools/page/<id>`) unless `--reveal` or `--scroll` needs layout. Intercepts sub-navigations via `Fetch.enable` (`Fetch.requestPaused`) and navigation events against SSRF and CDP self-SSRF, polls `Kitesurf.getPageState` (`125ms` ticks, max `1s`, or `250ms` fallback), and closes owned targets cleanly (`Target.closeTarget`, `500ms` grace) without invoking `Browser.close`.

### Web Bot Auth (RFC 9421 Ed25519)

Run `pleb auth init-web-bot-auth --agent https://<your-domain>` to generate an Ed25519 keypair into your local credential store and print the public directory JSON to host at `https://<your-domain>/.well-known/http-message-signatures-directory` (or import an existing keypair with `pleb auth set web-bot-auth-jwk` and `web-bot-auth-agent`). When both are configured, `pleb fetch` signs public `https://` acquisition requests with RFC 9421 `Signature`, `Signature-Input` (`@authority` and `signature-agent`, `tag="web-bot-auth"`, RFC 7638 `keyid`), and `Signature-Agent` headers. Plaintext `http://`, local/private targets, `pleb search`, `robots.txt`, `sitemap.xml`, and CDP handshakes stay unsigned, and cross-authority / downgrade redirects strip or re-sign headers hop-by-hop. Pass `--no-web-bot-auth` (`PLEB_NO_WEB_BOT_AUTH`) to disable signing.

### Unified Transport Daemon (`daemon.sock`)

On Unix systems, `pleb` automatically starts a background transport daemon bound to `<state_dir>/daemon.sock` (`0o600`, protocol version `7`, mutual `peer_cred` UID checks, `O_NOFOLLOW` symlink refusal on `daemon.lock` and `daemon.log`, 64-connection concurrency cap, and `4 MiB` log rotation). The daemon:

- Reuses Cronet engines, warm CEF renderer slots (`1..=4`, default `2`, with secondary slot idle reaping after `60s`), and a pooled `SearchHttp` HTTP/1.1 keep-alive client (`30s` connection reuse across search invocations).
- Partitions persistent storage (`data/` and `cef-cache/`) by proxy configuration (`direct` or `proxy-<hash>`).
- Serves `Ping`, `Shutdown`, `HttpGet`, `CefRender`, `DigestLookup`, `DigestStore`, and `SearchHttp` framed operations with up to `256 MiB` response framing, pre-dispatch protocol/build-ID checks, and immediate cancellation of in-flight CEF renders if the client disconnects.
- Restarts automatically if the client binary's compile-time `PLEB_BUILD_ID` differs from the running daemon.
- Exits automatically after `--daemon-idle-timeout` seconds of inactivity (default `300`).

Pass `--no-daemon` (or set `PLEB_NO_DAEMON=1`) to run transport in-process. Standalone Cronet engines disable their disk cache so concurrent CLI and MCP processes can share the state directory. The separate page cache still honors `--no-cache`. If a daemon already owns `<state_dir>`, `--no-daemon` refuses to share the same state directory until you stop the daemon (`pleb daemon stop`) or select an isolated `--state-dir`.

---

## Caching and Warm Reuse

`pleb` layers six local caches and pools so multi-step agent loops (`search` → `outline` → `section` / `find`) stay fast without repeating API charges or network round-trips, while never mixing authenticated or private data into shared caches:

| Layer | Location / Scope | Bounds & TTL | Privacy & Bypass |
| :--- | :--- | :--- | :--- |
| **Anonymous page cache** | `<state_dir>/page-cache/` (disk, shared across CLI, public MCP, `crawl`, `map`) | `64 MiB` / `256` entries LRU; `300s` default TTL (`3600s` cap), RFC 9111 `304` revalidation, decoded bodies with SHA-256 trailers | Strictly anonymous public responses only (rejects `Set-Cookie`, `private`/`no-store`, `--storage-state`, CEF/CDP); bypassed by `--no-cache`; wiped by `pleb session clear` |
| **Daemon digest buffer** | In-memory inside `daemon.sock` (`DigestLookup` / `DigestStore`) | `32` entries / `64 MiB` / `300s` TTL (`<= 16 MiB` per entry) | Serves `--expect-sha256` / `expected_sha256` follow-ups (such as `--outline` → `--section` or `--find`) directly from RAM; excludes `Set-Cookie` responses from the shared daemon buffer; cleared when daemon stops |
| **Session digest buffer (`SessionDigestBuffer`)** | In-memory inside `RuntimeContext` (`pleb mcp` / `--no-daemon`; zero disk persistence) | `8` entries / `32 MiB` retained body-bytes cap (`<= 20 MiB` per entry) / `300s` TTL | Serves digest-pinned follow-ups without network calls while preserving stale page-cache revalidation; invalidated by `pleb session clear`; excludes `no-store`, `no_cache`, authenticated contexts, `cdp`, `public_only`, `render=cronet`, and robots/URL safety failures; CEF `lifecycle-v2` reuse requires validated main-frame HTTP custody (`no-store`, `Set-Cookie`, redirect chain); `Set-Cookie` remains excluded from the shared daemon buffer |
| **Search result cache** | `<state_dir>/search-cache/` (disk, `0o600`) | `180s` TTL; `8 MiB` / `256` entries (`<= 512 KiB` per entry) | Keyed by normalized query, flags, endpoints, Exa mode, and active credential fingerprints; bypassed by `--no-cache` or `PLEB_NO_SEARCH_CACHE=1`; wiped by `pleb session clear` |
| **Browser-only site hints** | `<state_dir>/site-cache.json` (disk, `0o600`) | `7`-day TTL keyed by origin + first path segment | Written only when a page actually needed CEF/CDP escalation (normal static fetches never rewrite it); wiped by `pleb session clear` |
| **Warm pools & binary rollover** | `daemon.sock` + running `pleb mcp` | Cronet engines, `1..=4` CEF slots (`60s` secondary reap), `30s` `SearchHttp` keep-alive pool | `daemon.sock` restarts on `PLEB_BUILD_ID` change; running `pleb mcp` servers `execve`-swap to upgraded binaries between requests without dropping the host stdio connection |

---

## Extraction and Source Negotiation

Raw HTML spends most of its bytes on navigation menus, hidden popovers, cookie banners, tracking query parameters, code-gutter tables, and duplicate visual spans that waste context tokens. In its default mode (`--scope clean --source auto --resources none`), `pleb fetch` runs a deterministic, single-parse `O(N)` pipeline before emitting Markdown or plain text.

### Structured Source Negotiation (`--source`)

| Mode | Behavior |
| :--- | :--- |
| `--source auto` *(default)* | Preserves Chrome's primary `Accept` header while rewriting GitHub `/blob/`, GitLab `/-/blob/`, Codeberg/Forgejo `/src/`, and Gist URLs to lossless raw sources (`strategy: "raw_source"`, with automatic HTML fallback on `404` or binary responses), rewriting anonymous Reddit pages to `.rss` feeds (`strategy: "feed_rewrite"`, terminal on `403`/`429`/challenge with zero HTML retry), and following advertised RFC 8288 `Link`, HTML `<link rel="alternate" type="text/markdown">`, or Discourse `<meta name="generator">` `/raw/<id>` mirrors (`strategy: "markdown_mirror"`). |
| `--source negotiate` | Sends `Accept: text/markdown` on the primary HTTP GET (`strategy: "markdown_negotiated"`) and probes `<path>.md` on documentation paths when HTML lacks an alternate link. |
| `--source literal` | Fetches exactly the requested URL: disables host rewrites from `site-rules.json`, forge raw-source rewrites, Markdown mirror discovery, and `Accept: text/markdown` negotiation. `--raw` also skips raw-source rewrites, Markdown negotiation, and host rewrites. `--format html`, `--render cef`, and `--render cdp` skip raw-source rewrites and negotiation while retaining host rewrites. |

### Five-Stage Cleanup Pipeline

| Stage | Removed or Bypassed | Preserved or Rescued |
| :--- | :--- | :--- |
| **1. Source bypass (`--source`)** | Forge chrome on GitHub `/blob/`, GitLab `/-/blob/`, and Gist pages; HTML wrappers when an RFC 8288 `Link` or `<link rel="alternate" type="text/markdown">` mirror (or `--source negotiate` `Accept: text/markdown` / `<path>.md`) is available; leading YAML frontmatter (`<= 4 KiB`) and standalone `Skip to ...` fragment-link lines in `clean`/`article` modes | Raw source files wrapped in language-tagged code fences (`raw_source`, with HTML fallback on `404`/binary); native Markdown with YAML `title` promoted to `# Heading` (without duplicating a matching first H1) and relative links/reference definitions resolved outside code fences |
| **2. Single-pass DOM pruning** | `<script>`, `<style>`, `<noscript>`, `<template>`, `[hidden]`, `[aria-hidden="true"]`, `.sr-only`, inline `display: none` / `visibility: hidden` (except TeX-annotated math), `<= 1px` tracking pixels; `<nav>`, `<footer>`, short asides without substantive prose, landmarks, code, table headers or an H1, `<header>` without `<h1>`, ARIA `navigation` / `search` / `banner` / `contentinfo` / `complementary` / `menu` / `menubar` / `tooltip`; cookie consent banners (`onetrust`, `cookie-banner`, `cmp-container`), standalone `Skip to ...` links and non-landmark `<button>` skip controls, unchecked checkbox popups (`aria-haspopup="true"`), mdBook/MediaWiki chrome (`[edit]`, hidden categories, CS1 maintenance tags, print footers), heading permalink glyphs (`#`, `§`, `¶`, `🔗`), `<pre>` copy buttons and `.line-numbers-rows`; non-landmark `<a>`/`<button>` navigation clusters (`> 65%` interactive text, average item `<= 32` bytes) | `<main>`, `<article>`, `[role="main"]`, `<table>`, headings, prose, and code blocks generally protected from link-density pruning, with targeted removal of compact editorial widgets and layout-table action bars inside landmarks; `<h1>` document headers and real interactive controls inside landmarks; a `contentinfo` role inside the main landmark that shows at least `200` bytes and most of that landmark's text; a `<noscript>` fallback inside the main landmark when the landmark shows under `200` bytes of other text and the fallback shows at least `200` |
| **3. Technical signal rescue** | Line-number pipe artifacts (`\| 1 \|`) in syntax-highlighted code tables; duplicate `aria-hidden` KaTeX/MathJax spans; UI icon `<svg>` sprites (`icon`, `octicon`, `lucide`, `feather`, `fa-*`, `< 64px`, or inside controls); `data:` placeholder image URIs; legacy charset mojibake | Two-column gutter tables (`hljs-ln`, `blob-num`, `linenos`, `rouge-table`, `highlighttable`, or sequential `1..N` code rows) unwrapped to language-tagged fenced code while leaving `<thead>`/`<th>` data tables intact; KaTeX/MathJax TeX annotations as `$...$` / `$$...$$`; content `<svg>` `<title>`/`aria-label`/`<text>`/`<foreignObject>` labels as `[Diagram: ...]`; the label of the one icon a table cell shows when it shows nothing else (an `<svg>` title or `aria-label`, or the `aria-label` of a `role="img"` wrapper, also under `aria-hidden`); `data-src` / `<picture>` / descriptor-aware `srcset` URLs (preserving commas in image-transform paths); UTF-8/UTF-16 BOM and WHATWG Windows-1252 (`0x80..=0x9F`) decoding |
| **4. URL hygiene & Markdown compaction** | Tracking parameters (`utm_*`, `fbclid`, `gclid`, `dclid`, `msclkid`, `mc_cid`, `mc_eid`, `igshid`, `_hsenc`, `_hsmi`, `ref_src`); `javascript:` / `vbscript:` / `data:` link wrappers (unwrapped to plain text); horizontal pipe-table padding and separator dashes (`------` -> `---`), trailing whitespace, excess blank lines, duplicate `# Title` headings | Clean and presigned query strings (such as S3 `X-Amz-Signature`) left un-reencoded; relative links resolved against `<base href>` / final URL; unbalanced URL parentheses escaped; table alignment colons and fenced code blocks untouched; fence-safe `--max-bytes` truncation that closes open code fences (or rewinds before them) before `[... truncated]` |
| **5. Non-HTML & deferred assets** | Verbose RSS/Atom/JSON Feed XML/JSON boilerplate; YouTube player/sidebar chrome; WebVTT/SRT timing cues, `STYLE`/`NOTE`/`REGION` blocks, inline cue tags, and rolling-caption duplicates; decorative badges (`shields.io`), avatars, emojis, and `< 100x80` icons; accidental binary dumps in text mode (fail fast with exit `5`) | Compact Markdown digests for RSS 2.0, Atom 1.0, and JSON Feed 1.1; YouTube title, channel, duration, description, and prioritized caption tracks from `ytInitialPlayerResponse`; `**[Speaker]:**` transcript turns; zero-fetch indexing of diagrams, transcripts, PDFs (`citation_pdf_url` + `.pdf`), datasets (`.csv`, `.tsv`, `.parquet`, `.jsonl`), and schemas (`openapi.yaml`, `llms.txt`, `.proto`, `.sql`) surfaced via `stderr` and `--json` for selective staging |

### Worked Example: Raw HTML to Agent-Ready Markdown

Given a `2,551`-byte HTML page containing skip navigation, a cookie banner, `<nav>`, an ARIA menu popover, a heading permalink, KaTeX math with an `aria-hidden` duplicate, tracked and presigned links, a hidden telemetry block, a `1x1` tracking pixel, a line-numbered Rust code table, a `<pre>` copy button, an icon `<svg>`, a content `<svg>` diagram, a `<picture>` with a base64 placeholder and comma-bearing `srcset`, and a `<footer>`:

```html
<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <base href="https://docs.example.com/">
  <title>Replication Notes | Example Docs</title>
</head>
<body>
  <a class="skip-link" href="#main">Skip to main content</a>
  <div class="cookie-banner">We use cookies to personalize ads. <button>Accept</button></div>
  <nav><a href="/">Home</a> <a href="/pricing">Pricing</a> <a href="/login">Sign in</a></nav>
  <div role="menu"><span>Quick switch menu</span></div>
  <main id="main">
    <h1>Replication Notes</h1>
    <h2 id="checksums">Checksums <a class="headerlink" href="#checksums">¶</a></h2>
    <p>Each segment verifies integrity using
      <span class="katex">
        <span class="katex-mathml"><math><semantics><annotation encoding="application/x-tex">H(m) = \sum_{i=0}^{n-1} b_i</annotation></semantics></math></span>
        <span class="katex-html" aria-hidden="true">H(m)=Σbi</span>
      </span>
      before commit. See the <a href="/spec?utm_source=nav&amp;fbclid=xyz">wire spec</a> or
      <a href="https://s3.example.com/seg.bin?X-Amz-Signature=a%2Bb%3Dc">signed snapshot</a>.
    </p>
    <div style="display: none">Hidden telemetry banner</div>
    <img width="1" height="1" src="https://track.example.net/pixel.gif" alt="pixel">
    <div class="highlight highlight-source-rust">
      <table class="hljs-ln"><tbody>
        <tr><td class="hljs-ln-numbers" data-line-number="1">1</td><td><code>pub fn hash(data: &amp;[u8]) -&gt; u64 {</code></td></tr>
        <tr><td class="hljs-ln-numbers" data-line-number="2">2</td><td><code>    data.iter().fold(0u64, |acc, &amp;b| acc.wrapping_add(b as u64))</code></td></tr>
        <tr><td class="hljs-ln-numbers" data-line-number="3">3</td><td><code>}</code></td></tr>
      </tbody></table>
    </div>
    <pre><button type="button">Copy</button><code class="language-bash">pleb fetch --max-bytes 4096 https://docs.example.com/replication</code></pre>
    <button aria-label="Close"><svg class="octicon" width="16" height="16"><text>x</text></svg></button>
    <p><svg role="img" aria-label="Write Path" width="520" height="160">
      <text>Leader</text><text>Quorum</text><text>Commit Log</text>
    </svg></p>
    <figure>
      <picture>
        <source srcset="/cdn-cgi/image/width=400,quality=75/arch.webp 400w, /cdn-cgi/image/width=800,quality=80/arch.webp 800w">
        <img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" alt="Replication topology">
      </picture>
    </figure>
  </main>
  <footer>Example Corp · Privacy · Terms</footer>
</body>
</html>
```

`pleb fetch` reduces this to `590` bytes (`76.9%` smaller) on `stdout`, plus a zero-request resource cue on `stderr`:

````markdown
# Replication Notes

## Checksums

Each segment verifies integrity using $H(m) = \sum_{i=0}^{n-1} b_i$ before commit. See the [wire spec](https://docs.example.com/spec) or [signed snapshot](https://s3.example.com/seg.bin?X-Amz-Signature=a%2Bb%3Dc).

```rust
pub fn hash(data: &[u8]) -> u64 {
    data.iter().fold(0u64, |acc, &b| acc.wrapping_add(b as u64))
}
```

```bash
pleb fetch --max-bytes 4096 https://docs.example.com/replication
```

[Diagram: Write Path — Leader, Quorum, Commit Log]

![Replication topology](https://docs.example.com/cdn-cgi/image/width=800,quality=80/arch.webp)
````

```text
Resources: 1 diagram (r_a1b2c3d4) — pass --resources manifest or --stage-resources <ids>
```

### Non-HTML First-Class Formats

- **Native Markdown (`text/markdown`)**: Strips leading YAML frontmatter in `clean`/`article` modes (promoting `title` to `# Heading`), resolves relative links and reference definitions outside fenced code blocks, strips inline HTML/MDX tags when emitting `--format text`, compacts whitespace, and applies fence-safe `--max-bytes` truncation.
- **Native PDF (`application/pdf` or `%PDF-` magic)**: Parsed in an isolated, env-scrubbed supervised child worker (`Semaphore(2)`, `512 MiB` RSS watchdog, `SIGKILL` + reap on timeout) under OS kernel sandboxing (`seatbelt` on macOS, `seccomp-allowlist` on Linux, degrading cleanly to `rlimit-only` where unsupported; surfaced by `pleb doctor` and `pleb status`, see [SECURITY.md](SECURITY.md)) with a `20 MiB` online PDF cap. Reads up to 3,000 pages and `4 MiB` of text, and past page 200 stops early if the pages hold unusually heavy content; a warning says how many pages were read. Emits `## Page <n>` sections (compatible with `--section`, `--focus`, and `--offset`) with inner headings demoted beneath each page heading, and extracts static `/Annots` text and `/AcroForm` field values into `### Annotations` / `### Form Fields` subsections; scanned/image-only PDFs classify honestly as `content_outcome: "image_only_document"` with an advisory warning, pages with images, XFA, or opaque/appearance-only annotations withhold absence certification (`certified_absent: false`), and encrypted or corrupt PDFs fail fast with exit code `5` (`unsupported_content_type`).
- **Structured data (`application/json`, `application/x-ndjson`, `text/csv`, `text/tab-separated-values`)**: Projects JSON, NDJSON, CSV, and TSV payloads into bounded Markdown summaries/tables (escaping pipes and rendering wide schemas vertically) in `clean`/`article` modes, indented fenced blocks in `full` mode, and verbatim raw bytes via `--raw`. For JSON API payloads, clean/article distillation unwraps unambiguous single-array envelopes (leaving JSON:API `{data, included}` intact), hoists shared constant columns on wide non-focused arrays, flattens one level of nested scalar keys with variance/width ranking and omitted-column footers, annotates date-key Unix timestamps additively (`<raw> (YYYY-MM-DD HH:MM:SS UTC)`), and renders short embedded HTML fragments in per-record layout. With `--focus`, CSV, TSV, and NDJSON inputs over 200 rows use a summary and up to 200 matching rows even in `--scope full`. NDJSON searches decoded values first and falls back to keys when no value matches.
- **OpenAPI 3.x and Swagger 2.0 JSON** project into a compact operation index, individual method and path sections, and schema summaries in Markdown and text. Use `--focus` to find operations by name or `--section "GET /pets"` to read one operation.
- **Syndication feeds (RSS 2.0, Atom 1.0, JSON Feed 1.1)**: Use `--max-entries <N>` with `pleb fetch` or `pleb extract` for RSS, Atom and JSON Feed digests (default 50). Byte limits keep whole entries. Each entry includes up to 360 bytes per body in `clean`/`article` modes (pass `--scope full` or `--raw` for verbatim XML/JSON).
- YouTube watch pages provide metadata and caption tracks through `ytInitialPlayerResponse`. Chapters come from `ytInitialData` or timestamped description lines, with no extra request. Transcript IDs stay stable when signed URLs rotate, so `--stage-resources <id>` can use the current track URL. An anonymous timedtext response can return HTTP 200 with zero bytes. When that happens, `--render cef` cannot bypass YouTube’s session gate. Look for a linked transcript or companion docs.
- **Transcripts (WebVTT `.vtt` and SubRip `.srt`)**: Keeps compact [mm:ss] anchors at speaker changes and roughly once a minute. Removes metadata blocks, inline cue tags, and rolling-caption duplicates while preserving `**[Speaker]:**` turns.
- **Binary payloads**: In non-raw document modes (`markdown`, `text`, `html`), unsupported binary content types (including non-PDF archives/images/executables and corrupt/password-protected PDFs) fail fast with exit code `5` rather than dumping binary bytes to `stdout`. `pleb fetch`, `pleb search` reads and their MCP tools save the file in `<state_dir>/artifacts/` (`0600`, `256 MiB` in all) and name it in the error, so other tools can open it (`saved_file` in JSON: `path`, `content_type`, `byte_count`, `acquired_sha256`). Files from credentialed requests or URLs, and responses that set cookies or are `private` or `no-store`, are not saved.

### Extraction Modes and Context Controls

For a known term, start with `--focus 'connect_pool v2.4' --max-bytes 4000`. For unfamiliar documents, use `--outline --max-bytes 2000 --json`, then copy the selector inside `[#3]` into `--section '#3' --max-bytes 8192 --expect-sha256 DIGEST`. Take the digest from `acquired_sha256`. MCP uses `outline=true`, then `sections=["#3"]` and `expected_sha256` in a separate call. Remove focus before an outline, section or offset read.

If a section is truncated before the passage you need, try a distinctive literal from the question. For example, make a separate request with `--find 'connect_pool'` and the same `--expect-sha256 DIGEST` (MCP `find` and `expected_sha256`). On `digest_mismatch`, discard the old section selectors. Fetch a fresh outline, choose the section again and pin its new `acquired_sha256`. For literal checks use `--find` (MCP `find`). Trust absence only when `find_result.certified_absent` is true for the scope you need.

A raw download can contain a login page. Before importing it as evidence, check the parsed response and compare the file's SHA-256 with the acquisition digest. A local import records the bytes you supplied, without independently authenticating their remote origin.

`content_outcome` describes acquisition. On focused reads `focus_outcome` describes retrieval. For unquoted questions, ranking favors related statements over sections that only repeat or rephrase the question. `ranked` means relevant content was selected, `no_match` can return a prefix, and `missing_literal` warns that a requested identifier, version or double-quoted phrase was absent from the excerpt. Verify the printed edition, label and passage before citing it.

**Compare sources under one budget.** Run `pleb fetch URL1 URL2 --focus 'method version error' --max-bytes 1600 --jsonl`. The cap applies to each URL. Count the whole response, including metadata, and reserve room for one follow-up. Keep the claim and its exception tied to the same source and method.

When the publisher is known, use `--site` (MCP `site`). Otherwise keep at least two plausible sources. Check the publisher at the final URL and the printed edition separately. Matching passages can be copies. Even a complete acquisition can have a clipped answer. Check both page and section `truncated` flags. If the requested edition is clipped, reopen its returned section once with a larger budget and the same digest. Never supply an exception from an older edition. Keep conflicting peers separate and say what remains unresolved.

In a public Markdown excerpt, `focus_section` can identify a unique heading for an omitted literal (`missing_literal`) or the sole collapsed child of a title-only hit (`ranked`). A heading is a lead. Verify that the child actually contains the claim and its conditions. Copy the selector exactly, including leading zeros. Reopen that row with `pleb fetch URL --section '#5' --expect-sha256 DIGEST --max-bytes 1800 --json`, substituting its selector and `acquired_sha256`. Keep the same scope and verify the final URL, section match and passage before citing. MCP takes per-item `focus` and `max_bytes` in `requests`, then a separate single-URL call with `sections` and `expected_sha256`. The hint triggers no requests. A missing hint does not establish absence.

The literal check is a heuristic. It considers up to eight distinct anchors of up to 128 bytes, matches case-insensitively, and ignores collapsed section labels and Markdown link targets. Later output limits may shorten the excerpt. A miss alone cannot establish absence from the source. Authenticated warnings omit the query. Use a freshly inspected outline if the digest changes. For exact whole-document phrase lookup and absence certification on the CLI (`pleb fetch` and `pleb extract`), use `--find <QUERY>` (defaults to an `8 KiB` budget, auto-expands a single matching section, and sets `find_result.certified_absent` only when the full extracted document is complete).

Repeat `--find` (or pass a list to MCP `find`) for up to 16 phrases in one read:

```bash
pleb fetch URL --find price --find 'in stock' --find warranty
```

- Phrases without a match are named first. The matches follow in document order. Under a tight `--max-bytes`, each matched phrase gets one excerpt before any phrase gets a second, as far as the cap allows.
- `find_result.terms` lists every phrase with its own `total_matches` and `certified_absent`. The top-level `certified_absent` is true only when every phrase is absent, and `total_matches` is the sum. `terms` is omitted for one phrase without a `caution`.
- `caution: "pattern_syntax"` means the phrase has no literal match but may match when read another way, so its absence is not certified. That covers `grep` spellings such as `price|stock`, `^Cost`, `colou?r` or `[Uu]pdated` on a page with those words, and phrases copied with their Markdown marks, such as `**Note:**`. The reply names the plain text to search instead where it can. Patterns with no short plain form, such as `.*`, `[0-9]` or `[^)]*`, are never certified.
- Punctuation that belongs to the text keeps its certificate, as in `C++`, `US$`, `8.5`, `^1.2.3` or `rows[0]`.
- `caution: "outside_scope"` means the phrase is absent from the checked text, but the HTML holds it elsewhere, such as hidden text or product metadata. `certified_absent` still describes the checked scope. Try `--scope full` or `--raw`.

| Control | Behavior |
| :--- | :--- |
| `--scope clean` *(default)* | Prunes page chrome, hidden nodes, and non-landmark link clusters across `<body>` while preserving full page structure (docs, forums, indexes, feeds, and transcripts). In every non-HTML output format, `clean` and `article` also remove invisible Unicode tag characters (`U+E0000`–`U+E007F`) and bidirectional overrides/isolates from every content type, including Markdown, plain text, feeds, transcripts, and raw source files. |
| `--scope article` | Applies all `clean` pruning, then scopes output to the primary `<article>` (single or `>= 65%` dominant), `<main>` / `[role="main"]`, or highest non-link-text container. |
| `--scope full` | Keeps the full document body (including YAML frontmatter and verbatim feed/transcript payloads and invisible Unicode), stripping only executable `<script>`/`<style>`/`<noscript>`/`<template>` and `<pre>` UI noise. A `<noscript>` fallback that is the main landmark's only real text is kept in every scope. |
| `--max-bytes <N>` | Hard UTF-8 byte cap with line-boundary and balanced code-fence closing before `[... truncated]`. |
| `--no-images` / `--no-links` | Drops image tags or unwraps anchors to plain text when context budget is tight. |

### Reading a table with its headers

A table warning means that compact Markdown may hide a span or a header relationship. Identical rows can assign a number to different headings. Follow the warning with a table inventory and a row pinned to the same source. The warning stays outside the quoted bytes. Its absence does not certify a table. Avoid filling empty cells or guessing missing labels on partial or unsupported tables.

Use `--structure tables` on one fetched or local document to list supported tables, then `--structure 1:3` to read the third logical row in the first table. The public table, row, column and cell numbers start at one. Rows include source header rows. The coordinates in each quote are half-open, zero-based UTF-8 offsets in the complete Markdown projection, even when the reply contains only one row.

For example, save the following timetable as `timetable.html`. The source uses a two-row heading for the northbound service.

```html
<table>
<tr><th>Route</th><th>Time</th><th>Fare</th></tr>
<tr><th rowspan="2" scope="row">North</th><td>08:10</td><td>$12</td></tr>
<tr><td>09:40</td><td>$15</td></tr>
</table>
```

Run the inventory and pin the follow-up to the same file. These commands use `jq` to read the JSON.

```bash
set -e
inventory=$(pleb extract timetable.html --structure tables --json)
digest=$(printf '%s\n' "$inventory" | jq -er .structure.acquired_sha256)
pleb extract timetable.html --structure 1:3 --expect-sha256 "$digest"
```

The fare belongs to the 09:40 service. The first cell comes from the preceding row. Replacing that span with an empty cell would change the answer, even if the rendered Markdown looked identical.

```text
Table 1 · HTML · 3 rows × 3 columns · bytes 0..90
Row 3
Column 1 = North [inherited] (48..53)
Time / North = 09:40 (77..82)
Fare / North = $15 (85..88)
```

For durable references, import the captured file and reopen its document handle. No connection is needed for either step.

```bash
pleb evidence init routes
saved=$(pleb evidence import routes timetable.html --content-type text/html --expect-sha256 "$digest" --json)
citation=$(printf '%s\n' "$saved" | jq -er .citation)
pleb evidence read "$citation" --structure 1:3 --verify-blob --json
```

The fare's `citation` ends in `#doc@85..88` and replays exactly `$15`. Cite the label and time as well when a claim depends on them. Each field in `structure.row.cells` and each linked header in `structure.row.context` refers to the captured projection. An authored blank has a zero-length range and no byte citation. The original position of a spanning cell stays fixed and `inherited` identifies its use on a later row. `headers` links to cell indices, with `declared_headers: true` for an explicit source list. Supported HTML and ARIA grids retain roles. `inferred_pdf_layout` describes page geometry only.

**Reading limits.** Keep Markdown format and the same scope and extraction options. Use the selector on its own, without focus, find, sections, outline, metadata-only or a byte offset. A structured evidence read requires an unsliced `#doc` citation. Use `--json` for the acquisition, projection and relationship hashes. A pinned acquisition protects the source bytes. Only a saved snapshot fixes their original interpretation across extractor upgrades.

| `structure.status` | How to use the reply |
| --- | --- |
| `available` | Read the inventory or the complete row, including its header context. |
| `partial` | Check `reason` and any returned table summaries. An ambiguous row is withheld. A complete row can still come from an incomplete document. |
| `limited` | For `max_bytes`, retry the indicated selector with `required_bytes` and the same digest or citation. Internal relationship limits may still prevent delivery. |
| `out_of_range` or `none` | Check the inventory, scope and source. These results establish no literal absence. |
| `unarchived` | This older snapshot has no captured index. Read its saved Markdown. A new extraction is a separate interpretation. |

MCP uses `structure` with `"tables"` or `"1:3"`. Use `expected_sha256` on `pleb_fetch` or `pleb_extract`. For `pleb_evidence` use `{"action":"read","citation":"…#doc","structure":"1:3"}` in a collection open for MCP reading. Core exposes the fetch path. When a focused match cannot fit, replace `focus` with the returned selector and use its retry size. See the [relationship contract](docs/74-structured-document-reads.md) for the supported subset and bounds.

---

## Resource Indexing and Staging

During its single `O(N)` DOM pass, `pleb fetch` indexes linked non-prose resources (`diagram`, `image`, `transcript`, `document`, `dataset`, `schema`) and assigns deterministic URL-derived IDs (`r_<8hex>`, e.g., `r_a1b2c3d4`) with `section_heading`, `label`, `dimensions`, and `salience` metadata while making zero subresource network requests. Inline content `<svg>` diagrams also rescue readable `<text>` labels directly into Markdown (`[Diagram: ...]`), and CEF/CDP browser captures passively index same-origin `GET` `2xx` JSON `XHR`/`Fetch` responses into `ResourceKind::Dataset` under `"Network XHR"` (up to `12` per page).

### Resource Policies (`--resources`)

| Mode | Behavior |
| :--- | :--- |
| `none` *(default)* | Zero subresource network requests. Populates `resources` in `--json`/`--jsonl`/`--metadata-only` and prints a one-line `stderr` cue whenever high-salience resources are detected. |
| `manifest` | Appends a `## Linked Resources` Markdown table to the document output without downloading assets. |
| `transcripts` | Fetches up to `4` `.vtt`/`.srt` media transcripts with safe `Referer` headers and appends clean speaker prose. |
| `diagrams` | Stages up to `8` high-salience diagrams (`<= 16 MiB` each) into `<state_dir>/artifacts/` and rewrites Markdown image paths to local files. |
| `all` | Runs `transcripts` and stages high-salience diagrams, documents, datasets, and schemas. |

### Selective and Direct Staging

- For `--stage-resources <IDS>`, copy resource IDs from the current page’s manifest or cue and pass them as a comma-separated list (for example `r_01ab23cd,r_45ef6789`). Exact resource URLs are also accepted.
- `--stage`: Directly downloads and stages a single binary/document URL into `<state_dir>/artifacts/`, printing its local path (or JSON metadata with `--json`). Conflicts with `--output`, `--metadata-only`, `--jsonl`, `--raw`, and batch mode.
- `--referer <URL>`: Supplies a parent page URL to compute `strict-origin-when-cross-origin` `Referer` and `Sec-Fetch-Site` (`same-origin`, `same-site`, `cross-site`) headers on direct asset fetches.

### Artifact Store Contract

Staged files are written atomically to `<state_dir>/artifacts/<hash>-<name>.<ext>` (`0o600`, `256 MiB` LRU eviction budget). Before staging a binary asset, `pleb` checks magic bytes and rejects disguised HTML soft-404 responses.

---

## Search and Credentials

### Search Providers and Routing

`pleb search` supports eight concrete providers (`brave`, `tavily`, `serper`, `exa`, `firecrawl`, `parallel`, `searxng`, and zero-key `duckduckgo`) plus two orchestration modes (`auto` and `federated`):

- **`--provider auto` *(default)***: Routes queries to the highest-priority configured and healthy provider according to `--mode`, `--extra-snippets`, and query shape, falling back to `duckduckgo` if no API provider is configured or all configured providers fail:
  - `--mode semantic`: `exa -> parallel -> tavily -> firecrawl -> brave -> serper -> searxng -> duckduckgo`
  - `--mode exact` (or lexical needle detected in `--mode auto`: quoted phrases, `::` scope operators, `E0382`-style error codes, `ERR_*`, `0x*` hex tokens, path/namespace tokens, errno names such as `ECONNREFUSED`, `CVE-` ids, compiler codes such as `TS2345` or `LNK2019`, exception type names such as `TypeError` or `java.lang.NullPointerException`, or `file.ext:line`): `searxng -> serper -> brave -> firecrawl -> parallel -> tavily -> exa -> duckduckgo`; with `--extra-snippets`: `serper -> brave -> parallel -> tavily -> exa -> searxng -> firecrawl -> duckduckgo`
  - `--mode auto` with `--extra-snippets`: `brave -> parallel -> tavily -> exa -> serper -> firecrawl -> searxng -> duckduckgo`
  - `--mode auto` general query: `searxng -> brave -> serper -> parallel -> firecrawl -> tavily -> exa -> duckduckgo`
- **`--provider federated`**: Queries configured healthy providers concurrently and merges rankings using deterministic Reciprocal Rank Fusion (`RRF`, `k = 10`, ranked over each provider's distinct pages; for `--mode semantic` Exa counts `1.5x` and Parallel and Tavily `1.2x`, and for exact queries Serper counts `1.2x`). Once the first provider answers, the others have `1.5s` to join; a provider that misses the window is listed in `fallback_from`, along with budget-skipped, cooled-down, and failed ones.
- **Timeouts**: each provider request gets at most `10s`, and `--timeout` (default `30s`) bounds the whole `auto` fallback chain; providers left when it runs out are reported as not tried.
- **`--site` and `site:`**: results outside the site (host or subdomain, and the path prefix when one is given) are dropped after the provider answers, with a warning on `stderr`; a single inline `site:` operator in the query is enforced the same way.
- **Credit errors**: an HTTP `400` whose body says the account is out of credits or quota is treated like a `402`: the provider is benched for 24 hours instead of being tried first again on the next query.
- **Fusion identity**: the scheme, a leading `www.`, and a mobile `m.` label do not make two URLs different pages; hash routes (`#/guide`) do.

Provider health, monthly UTC request counts, error cooldowns, and Brave burst pacing (`1100ms` window, spilling to the next healthy provider in `auto` mode unless that provider's budget standing is `conserve`, in which case Brave waits its slot) are tracked in `<state_dir>/search-state.json` under an exclusive `search-state.lock`. Successful search responses are cached locally for `180s` in `<state_dir>/search-cache/` (`8 MiB` / `256` entries, keyed by normalized query, flags, endpoints, Exa mode, and active credential fingerprints; bypass with `--no-cache` or `PLEB_NO_SEARCH_CACHE=1`), and search HTTP connections reuse a `30s` keep-alive pool inside `daemon.sock` (`SearchHttp`).

`firecrawl` searches with `POST /v2/search` and never requests scraping (`pleb` fetches pages itself), so one search costs 2 Firecrawl credits per 10 results.

`parallel` searches with `POST /v1/search` (`x-api-key`) in `fast` mode by default (`PLEB_PARALLEL_MODE` accepts `turbo`, `fast`, `basic`, or `advanced`), mapping `--site`, `--exclude-site`, and `--after`/`--freshness` into `advanced_settings.source_policy`. One credit equals `$0.001`: `1` credit per `fast`/`turbo` search (`5` for `basic`/`advanced`) of up to 10 results, plus `1` credit per additional result beyond 10. Search responses include `estimated_credits` (`0` on cache hits) and an additive `surcharge_warning` when an uncached `limit > 10` call crosses a multi-credit tier; explicit `limit` values are never silently clamped, primary snippets are bounded at `1,400` characters, and image-extension result URLs (`.png`, `.jpg`, `.jpeg`, `.webp`, `.gif`, `.svg`) set `is_image: true` with an unreadable-as-prose `note`. Local read `focus` never leaves the machine or enters search cache keys.

### Credit Budgets (`--budget`, `pleb auth budget`)

For `auto` and `federated` searches, both `balanced` and `free-only` reserve the maximum local cost of each metered attempt before dispatch. A second CLI or MCP process using the same state directory cannot claim that credit. This protects local allowances. The provider determines the actual bill, and other state directories and clients can consume credits independently.

| Policy | How pleb chooses providers |
| --- | --- |
| `balanced` (default) | Try providers on pace, then providers with unknown headroom, then conserved or paid pools. Skip exhausted pools. Unknown billing may incur a charge. |
| `free-only` | Use unmetered SearXNG and DuckDuckGo, or an allowance with both a known available balance and confirmed free status. A built-in estimate, an old `paid=false` flag or a provider's balance alone does not qualify. |
| `ignore` or an explicitly pinned provider | Bypass budget routing. Attempts still count and may exceed a declared allowance. |

The saved policy applies to CLI and MCP unless the request overrides it. `fallback_from` reports skipped providers. A damaged or unsupported budget file stops metered dispatch. Fix or migrate the state before retrying.

Brave response headers and complete Tavily and Firecrawl usage reports can supply balances. `balance_known` indicates a verified quantity independently of the `free` billing flag. For [Tavily usage](https://docs.tavily.com/documentation/api-reference/endpoint/usage), pleb checks both the account plan and the key. An explicit null key limit leaves just the plan. An incomplete report can lower a ceiling but cannot restore spent credits. Pre-upgrade reports set ceilings until refreshed. See [the credit preview](docs/32-migration-0x-to-1.0.md#reading-the-credit-preview) for grants that require redeclaration.

pleb uses the tighter of a report and a declaration. Built-in Exa ($10/month) and Parallel ($5/month = `5,000` credits/month with a payment card on file) estimates and an unknown Serper signup pool guide balanced routing only. Declare a real pool (such as Parallel's initial `$20` = `20,000` one-time signup credits via `pleb auth budget parallel --once 20000 --free`) and mark it free only after checking your account. A new declaration resets that local grant. `--monthly` renews at the start of each UTC month. `--once` has no automatic reset. `--paid` prevents free-only use.

```bash
pleb auth budget                           # Refresh available usage reports
pleb auth budget --policy free-only
pleb auth budget serper --once 2500 --free
pleb auth budget exa --monthly 1000 --free
pleb auth budget tavily --paid
pleb auth budget serper --pending          # Local inspection, no provider lookup
```

Inspect `budget` in `pleb auth status --json`, `pleb status --json` or `pleb_status`. `remaining` is available headroom, `spent` records confirmed local debits, and `reserved` includes unresolved attempts. `standing` is `on_pace`, `unknown`, `conserve`, `exhausted` or `unmetered`. Check `free` and `paid` separately. Both can be false.

A cancelled request may have reached the provider. Its reservation survives restarts and `pleb session clear` until settlement, a verified applicable reset or an explicit correction. After checking the provider, run `pleb auth budget serper --resolve ID --charged` to debit the held amount, or use `--uncharged` to release it. Use the actual ID from `--pending`. Live or stale corrections are refused. Resolve active holds before replacing a grant or using `pleb auth budget serper --clear`. The owner-only `search-credits.json` is independent of the disposable health cache.

### Usage Ledger (`pleb stats`)

`pleb` maintains a local, zero-telemetry daily usage ledger under `<state_dir>/stats/` (`0o700` directory, `0o600` files) using a shared-lock append journal (`journal.jsonl`) that compacts lazily into monthly daily-rollup files (`YYYY-MM.json`). Aggregate rollups never store URLs, hostnames, search queries, or credentials, survive `pleb session clear`, and are never written during authenticated `--storage-state` / `--cookie-header` runs. Unauthenticated failures are also captured in a bounded, redacted ring buffer (`failures.jsonl`, max 200 entries; query/fragment/userinfo stripped by default, origin-only with `--failure-log host`, or disabled with `--failure-log off` / `PLEB_FAILURE_LOG=off`) that `pleb session clear` wipes (docs/54).

### Opt-In Acquisition History (`pleb history`)

`pleb history` is an **opt-in** (`off` by default), local, zero-telemetry acquisition receipt store under `<state_dir>/history/` (`0o700` dir, `0o600` segmented JSONL files, `docs/70-opt-in-research-history.md`). It records structured acquisition and routing provenance—not raw page bodies (those belong in `pleb evidence`)—and never touches `<state_dir>/history/` during authenticated (`--storage-state` / `--cookie-header`), passive CDP (`--no-navigate`), `pleb doctor --live`, or `--no-history` runs. Cookie-reused (`transport_used_cookies`) and navigated-CDP fetches degrade automatically to origin-only receipts.

```bash
pleb history config --mode metadata
pleb history config --mode rich --retention-days 90 --max-mb 64 --exclude-domain corp.example.com
pleb history
pleb history list --since 7d --op fetch --domain docs.rs --limit 25
pleb history search '"rate limit" retry' --since 30d --json
pleb history show h_00000000000_000000000000000000000000
pleb history timeline https://docs.rs/tokio/latest/tokio/
pleb history promote h_00000000000_000000000000000000000000 audit
pleb history export --since 7d --format md
pleb history delete --domain corp.example.com
pleb history prune --before 30d
pleb history clear
```

`pleb history` survives `pleb session clear` (pass `pleb session clear --include-history` to wipe segments alongside caches). `pleb schema history` prints the CLI-only Draft 2020-12 JSON schemas without modifying the frozen 7-tool MCP catalog.

```bash
pleb stats
pleb stats --since 7d --daily
pleb stats --month 2026-12 --json
pleb stats --section search --refresh
pleb stats --provider exa
pleb stats --failures --limit 25
pleb stats config
pleb stats config --failure-log off
pleb stats reset --failures
pleb stats reset --before 2026-11
pleb stats reset
```

`pleb stats` runs synchronously offline by default (`--refresh` polls Tavily/Firecrawl `/usage` first) and reports per-provider search requests, weighted credits, Exa `lite`/`auto` cost split, burn rate and projected days remaining against budgets, fetch cache hit rate, escalation rescue rate, raw-vs-delivered compression and estimated tokens saved, fine-grained typed blocks/errors (`cef_unavailable`, `cdp_unavailable`, `http_401`/`403`/`404`, `network`, `redirect_blocked`, etc.), bounded recent redacted failures (`--failures`), crawl/map/extract/evidence counts, and point-in-time `<state_dir>` storage footprint.

### Credential Storage (`pleb auth`)

Store search provider keys, Web Bot Auth credentials, or Cloudflare Access CDP service tokens locally without exporting secrets in shell profiles or passing them on the command line:

```bash
pleb auth setup
pleb auth import-env
pleb auth set brave
op read "op://Vault/Tavily/credential" | pleb auth set tavily --stdin
pleb auth set searxng --stdin --storage file <<< "http://127.0.0.1:8888"
cat agent.jwk | pleb auth set web-bot-auth-jwk --stdin
pleb auth set web-bot-auth-agent --stdin <<< "https://agent.example.com"
pleb auth set cdp-access-host --stdin <<< "kitesurf.example.com"
pleb auth status
pleb auth status --json
pleb auth remove tavily
```

- **Supported providers**: `brave`, `tavily`, `serper`, `exa`, `firecrawl`, `parallel`, `searxng`, `web-bot-auth-jwk`, `web-bot-auth-agent`, `cdp-access-client-id`, `cdp-access-client-secret`, `cdp-access-host`.
- **Guided setup & env sweep**: `pleb auth setup` walks through each search provider in an interactive terminal: where to get a key, what `auto` routing uses it for, a hidden prompt (Enter skips), storage under `--storage auto`, and one single-result verification query. It skips providers that are already configured and exits `1` if any new key fails verification (the key stays stored). `--providers brave,tavily` limits the walk to the named providers. If search keys are already exported in your environment, `pleb auth import-env` (`--storage auto|keychain|file`, `--force`, `--dry-run`) sweeps them into local storage without echoing secret values.
- **Agent-launched setup**: `pleb auth setup --dialog` (and `pleb auth set <provider> --dialog`) works without a terminal by asking for each key in a secure-input dialog: `osascript` on macOS, `/usr/bin/zenity` or `/usr/bin/kdialog` under a graphical Linux session, or the program named by `PLEB_ASKPASS`. Each dialog closes after 3 minutes, which counts as Skip. The key goes from the dialog to `pleb` to storage; stdout carries only `stored`, `skipped`, `verified`, and `verification_failed`. Skip leaves a provider out. Without `--dialog` the command exits `6` (`invalid_input`); over SSH, with no graphical session, or when the dialog program fails it exits `6` with kind `dialog_unavailable`, whose hint names the terminal alternative; a terminal, when present, always wins over the dialog.
- **First-run onboarding state**: `pleb setup --json`, `pleb status --json`, and `pleb_status` report `search_onboarding.state`: `unknown` (the credential store could not be read; `error` says why, `setup --json` only), `pending` (no search key and never asked; includes the `missing` providers with `role` and `obtain_url`, and a `next` instruction), `declined`, or `configured`. `pleb setup --json` also reports `hook.effect` and `hook.undo` (what the WebFetch hook changes and how to reverse it) and `restart_hint`: the `pleb_*` MCP tools appear only in a new harness session, while the CLI works at once. `pleb auth setup --decline` writes `<state_dir>/onboarding.json` so later agent sessions do not ask again; storing any search key moves the state to `configured`.
- **Resolution precedence**: Provider environment variable (`BRAVE_API_KEY`, `TAVILY_API_KEY`, `SERPER_API_KEY`, `EXA_API_KEY`, `FIRECRAWL_API_KEY`, `PARALLEL_API_KEY`, `SEARXNG_URL`, `PLEB_WEB_BOT_AUTH_JWK`, `PLEB_WEB_BOT_AUTH_AGENT`, `PLEB_CDP_ACCESS_CLIENT_ID`, `PLEB_CDP_ACCESS_CLIENT_SECRET`, `PLEB_CDP_ACCESS_HOST`) -> `PLEB_CREDENTIALS` bundle -> `<state_dir>/credentials.enc` (`0o600` AES-256-GCM vault wrapped by one `vault-key` item in macOS Keychain under service `pleb`; skipped with zero Keychain calls when absent or when `PLEB_NO_KEYCHAIN=1`) -> `<state_dir>/credentials.json` (`0o600`).
- **Input hygiene**: `pleb auth set` never accepts secrets as positional arguments. Interactive mode reads from `/dev/tty` with echo disabled; `--dialog` reads the dialog program's stdout with credential variables scrubbed from its environment; `--stdin` accepts printable ASCII up to `4096` bytes (multi-line JSON whitespace is allowed solely for `web-bot-auth-jwk` and canonicalized on store). Child `daemon.sock` and CEF processes explicitly scrub all credential env vars and `PLEB_CDP_URL`. In-memory secret buffers are zeroized on drop, and `pleb auth status` never prints secret values, private keys, or Access tokens.
- **Cooldown reset**: `pleb auth set` and `pleb auth remove` clear any stale cooldown entry for that provider. `pleb auth remove` warns on `stderr` if the provider's environment variable or `PLEB_CREDENTIALS` still supplies it.

### Credentials for Sandboxed and Cloud Agents

Agent sandboxes such as Codex Seatbelt cannot read the macOS Keychain or write `~/.pleb`, so the `pleb` CLI inside them has no stored keys (it fails with a `cannot open lock file ... this process cannot write pleb state` error rather than searching unauthenticated). Pick the path by where the agent runs:

- **Local harness sandbox (Claude Code, Codex)**: call the pleb MCP tools. The harness starts `pleb mcp` outside the sandbox, so it reads the Keychain vault and the keys never enter the sandbox. `pleb_status` reports `search_providers` and `agent_identity` so the agent can see what is configured.
- **Container, VM, or cloud sandbox**: export the keys as one value and store it as a secret named `PLEB_CREDENTIALS` in that environment, together with a writable `PLEB_HOME`:

```bash
pleb auth export                                   # search provider keys only
pleb auth export --include search,web-bot-auth     # also the Web Bot Auth signing identity
pleb auth export | gh secret set PLEB_CREDENTIALS  # pipe straight into a secret store
```

- **Format**: `pleb-credentials-v1:` followed by unpadded base64url of a JSON object mapping credential slots to values. Unknown slots, malformed encoding, or invalid values fail every credential lookup with `auth_error` instead of falling back to stored keys.
- **Selection**: `--include` takes `search` (default), `web-bot-auth`, and `cdp-access`. The Web Bot Auth private key lets its holder sign requests as your agent, and the Cloudflare Access service token opens your CDP endpoint, so include them only for environments you trust with that identity.
- **Exposure**: anything inside the sandbox can read `PLEB_CREDENTIALS`. Prefer revocable, provider-scoped keys, and rotate them with `pleb auth set` followed by a fresh export. Child `daemon.sock` and CEF processes never inherit the bundle.

---

## Crawl and Map

**Find a primary source.** Start with `pleb search -n 3 "question"`. Add `--site docs.example.org/api` when you know the publisher and path. SearXNG applies that filter before counting results from its returned page. Check the selected page’s final URL, edition and supporting passage before citing.

For a known site, try `pleb map https://docs.example.org --focus "submit_job v5.1" -n 3 --max-attempts 1`, then inspect the leading candidates. To read the seed and one linked page directly, use `pleb crawl https://docs.example.org --focus "submit_job v5.1" --depth 1 --max-pages 2 --max-attempts 2`. MCP accepts `focus` on both `pleb_map` and `pleb_crawl`.

**When editions compete**, start with `pleb map URL --focus 'Refund window v3.2' -n 2 --max-attempts 1 --json` and inspect the leading candidates, or use `pleb crawl URL --focus 'Refund window v3.2' --depth 1 --max-pages 3 --max-attempts 3 --json`. Check each page’s heading, rule and exceptions together. If equally authoritative sources disagree, preserve both sources and report the difference.

A focused map ranks destinations by distinct query terms in link labels and URL paths. It excludes the seed from the result slots. Sitemap URLs can use labels from the seed. Ranking is limited to links discovered and sitemaps already read under the traversal limits. Use `--no-sitemap` to follow the page’s links directly. Ordinary maps list results in lexical URL order. When sibling links exceed the available slots, they favor article links and descriptive labels. For otherwise identical labels, higher explicit version suffixes such as `v2.10` precede `v2.9` during selection. URLs break remaining ties. Use `--focus` to ask for a particular topic or edition. A focused crawl prioritizes matching links at each depth, then uses the same query to select passages on each fetched page. A rank alone establishes neither authority nor freshness.

When an HTML link’s `aria-label` or `title` expands its complete visible text, discovery can use the longer label. Versions such as `v3.2` and calendar dates each count as one term. A bare number such as `3.2` in the query also matches the label `v3.2`, and no other version. Ranking recognizes ISO days and months, English dates such as `1 April 2025`, `April 1, 2025` or `Apr 2025`, and years explicitly labelled `edition`. Printed text and exact searches keep their original spelling. Numeric slash dates, relative dates and publication timestamps do not establish an edition. `missing_literal` and `no_match` take precedence.

Both `pleb crawl` and `pleb map` respect `robots.txt` by default (pass `--robots ignore` to override; when `robots.txt` enforcement is active, `pleb` follows RFC 9309 strictly: `2xx` parses up to `512 KiB`, `4xx` except `429` allows, and `429`/`5xx`/network errors fail closed without poisoning the cache) and share unified origin/path/leaf discovery, canonical alias deduplication, anonymous `<state_dir>/page-cache/` reuse, explicit pre-dispatch attempt budgets, and deterministic `stop_reason` reporting:

- **`pleb crawl`**: Performs breadth-first crawling over same-origin links using bounded concurrency (`4` workers anonymous, serial when authenticated), polite per-origin spacing (`100ms` default, or `robots.txt` `Crawl-delay` when present), post-redirect origin tracking, canonical alias deduplication (`alias_urls`), and deterministic output ordering. Caps `--depth` at `5` (default `2`), `--max-pages` at `50` (default `10`), `--max-attempts` at `200`, per-page extracted content at `10,000` bytes, and plain output at `100,000` bytes. Supports `--focus <QUERY>` (per-page BM25 section projection), `--max-output-bytes <BYTES>` (aggregate output cap), `--no-cache`, and `--include-leaves` (opt-in fetching of discovered PDF/JSON/NDJSON/CSV/TSV/feed leaves; default records them in `document_leaves` without downloading). Seed URL errors propagate loudly (non-zero exit), while broken child links are recorded in `failed_pages`.
- **`pleb map`**: Adopts the seed's canonical post-redirect origin when anonymous (or stays strictly pinned when authenticated), discovers site URLs and document leaves from `robots.txt` `Sitemap:` directives, recursive `<sitemapindex>` trees (up to depth `3`, `64` sitemaps, `32 MiB` decompressed `.xml.gz` cap; counted separately in `sitemaps_fetched`), and, when no new sitemap pages match or `--no-sitemap` is set, bounded HTML page attempts (`--max-attempts`, default `20`, max `200`). Supports `--no-cache` and caps `--limit` at `5000` (default `100`).

```bash
pleb crawl https://docs.example.com --depth 2 --max-pages 10 --path-filter /guide --focus "rate limit" --max-attempts 20 --max-output-bytes 16000
pleb map https://example.com --limit 100 --max-attempts 20
```

---

## Local Evidence Snapshots and Citations

The CLI accepts `--expect-sha256` (alias `--expected-sha256`) on `fetch`, `extract`, `evidence capture` and `evidence import`. Plain `pleb evidence read --verify-blob` reports successful verification on stderr.

`pleb evidence` stores immutable source bytes, clean Markdown, and provenance in explicit local collections under `<state_dir>/evidence/`. Directories use `0o700` and files use `0o600`. Collections survive `pleb session clear`. Fetch, extract, crawl, and map do not pin evidence automatically. Collection limits reject new writes when full, preserving existing citations.

### Cite a saved file

For an authorized download, save one response and keep its JSON receipt. Check the redirect destination before citing it. The following example uses `jq` and a CSV. Set `URL` to your source.

```bash
set -e
receipt=$(pleb fetch "$URL" --raw -o data.csv --expect-content-type text/csv --json)
printf '%s\n' "$receipt"
digest=$(printf '%s\n' "$receipt" | jq -er .acquired_sha256)
final=$(printf '%s\n' "$receipt" | jq -er .final_url)
mime=$(printf '%s\n' "$receipt" | jq -er .content_type)
pleb extract data.csv --expect-sha256 "$digest" --content-type "$mime" --url "$final" --find 'Pine'
printf '\n'
```

To keep a durable citation, import explicitly and verify the returned handle. You can skip the extract step.

```bash
stored=$(pleb evidence import audit data.csv --expect-sha256 "$digest" --url "$final" --content-type "$mime" --json)
handle=$(printf '%s\n' "$stored" | jq -er .citation)
pleb evidence read "$handle" --verify-blob --json
```

A changed input fails with `digest_mismatch` (exit 8) before extraction or storage. The receipt identifies the downloaded edition. A trusted digest supplied on the original fetch also pins which edition can be saved. A local import stays `local_import` even with a URL. The URL supplies link context only. Public acquisition uses `evidence capture` and its own access checks. MCP can replay a citation in a collection with a read grant. Import there requires explicit `--allow-mcp-exposure`.

Review upgrade requirements with `pleb session migrate`. If the result is `ready` or `resume`, stop the daemon and all CLI and MCP writers using that state directory. Make a private backup. Upgrade them together before running `pleb session migrate --writers-drained` once. Repeating it verifies the active store. See [the migration guide](docs/32-migration-0x-to-1.0.md).

If intact files lack manifest entries, writes pause in that collection. Published, verified citations remain readable. Use `pleb evidence recover <collection>` locally to preview file IDs and the current digest. Export, restore or purge a single candidate against that digest. Any change requires a fresh preview. Restoring into a collection visible to MCP requires explicit consent.

### Evidence CLI

Each subcommand accepts `--json`. Square brackets mark optional arguments. Replace the sample snapshot IDs and file path with your own.

```text
pleb evidence init <collection> [--max-bytes <N>] [--max-snapshots <N>] [--mcp-access <none|read-only|read-write>]
pleb evidence capture <collection> <url> [--expect-sha256 <64-hex>] [--max-collection-bytes <N>]
pleb evidence import <collection> <path|-> [--url <base>] [--content-type <mime>] [--expect-sha256 <64-hex>] [--max-collection-bytes <N>] [--allow-mcp-exposure]
pleb evidence read <citation> [--offset <N> | --structure <tables|TABLE:ROW>] [--max-bytes <N>] [--verify-blob]
pleb evidence search <collection> <query> [--limit <N>] [--max-bytes <N>]
pleb evidence diff <left> <right> [--reextract] [--max-bytes <N>]
pleb evidence diff --collection <collection> --url <url> [--reextract] [--max-bytes <N>]
pleb evidence outline <collection>/<snapshot_id> [--offset <N>] [--limit <N>]
pleb evidence list [collection]
pleb evidence recover <collection>
pleb evidence recover <collection> --preview <digest> --restore <id> [--allow-mcp-exposure]
pleb evidence recover <collection> --preview <digest> --export <id> --to <path>
pleb evidence recover <collection> --preview <digest> --purge <id>
pleb evidence delete <collection> <snapshot_id>
pleb evidence delete <collection> --all
```

`-n` is short for `--limit` on search. List without a collection shows collections and their budgets, while list with a collection shows its snapshots. Delete removes one snapshot and reclaims its source blob when it is no longer referenced. Use `--all` to remove an entire collection.

```bash
pleb evidence init audit --mcp-access none
pleb evidence capture audit 'https://example.com/'
pleb evidence import audit './notes.md' --content-type text/markdown
pleb evidence read 'cite:audit/ev_0123456789abcdef#doc' --verify-blob --json
pleb evidence search audit 'example domain' -n 5 --json
pleb evidence diff 'cite:audit/ev_0123456789abcdef#doc' 'cite:audit/ev_fedcba9876543210#doc' --json
pleb evidence outline audit/ev_0123456789abcdef --limit 10 --json
pleb evidence list audit
pleb evidence delete audit ev_0123456789abcdef
```

### Capture and Import Custody

- **Capture** makes a fresh unsigned, anonymous public HTTP(S) acquisition. It bypasses the page cache, sends no cookies or credentials, and checks robots rules and public egress on acquisition hops. Headers such as `Set-Cookie`, `Cache-Control: private` or `no-store`, and `Vary` on fields other than `Accept` and `Accept-Encoding` veto capture. A privacy refusal is terminal, including on raw-source and mirror paths. Its redacted `invalid_input` diagnostic reports the first applicable category across contributing hops (`set_cookie`, `unsupported_vary`, `no_store`, `private`, `incomplete_headers`, `invalid_cache_control`, `authenticated_request`, or `transport_used_cookies`) and omits cookie data, raw headers, and redirect URLs. Use `--expect-sha256` to require a digest of the acquired bytes.
- **Import** works offline from a regular file or stdin (`-`). It validates and reads through one open file descriptor with bounded input (16 MiB for documents, 20 MiB for verified PDFs). An optional `--url` supplies a base for resolving links without making a request. Import into any MCP-exposed collection requires `--allow-mcp-exposure`.
- Reads, searches, diffs, lists, and deletes operate on local state. Explicit CLI capture or import can create a private collection. MCP capture requires an existing collection with a write grant.

### Citation Replay, Search, and Diff

MCP `pleb_evidence` accepts `action: "outline"` with `collection`, `snapshot_id`, optional unit `offset` and `limit` (1–50, default 8). Capture and import preview up to 50 units. List stored handles offline with `pleb evidence outline audit/ev_0123456789abcdef --offset 50 --limit 50`. Add `--json` for structured output. JSON receipts stay below 40 KiB and mark shortened display metadata with `[omitted]`. `unit_count` includes every archived unit. When the preview is shortened, `units_omitted` gives the remaining count. The stored snapshot and citations remain complete.

A handle has the form `'cite:<collection>/<snapshot_id>#<locator>[@start..end]'`. Single-quote handles in shell commands. Locators address the final UTF-8 Markdown bytes. Use `#doc` for the whole document, `#toc` for a PDF contents prefix, `#tail` for a separately indexed tail, `#sec:<n>` for a zero-based section, or `#page:<n>` for a one-based PDF page. A bare handle also addresses the whole document. Optional `@start..end` is a half-open byte range relative to the located passage. Both ends must fall on UTF-8 character boundaries. Read pagination via `--offset` and `--max-bytes` stays within that slice and reports `next_offset` when more text is available.

The read `IntegrityReport` reports `record_verified`, `projection_verified`, and `unit_verified` separately. `blob_verified` is `null` unless `--verify-blob` also hashes the original bytes against `acquired_sha256`. Missing or corrupted committed data fails with `integrity_mismatch`.

Offline BM25 search ranks only passages with normalized query-token overlap. Each hit includes a whole-passage `citation` and a sliced `snippet_citation` that replays the displayed `snippet` byte-for-byte through evidence read. An empty snippet carries an explicit `snippet_citation: null`, including after MCP wire trimming. Plain-text CLI search shows the sliced citation alongside its parent whole-passage citation when they differ. Use the parent to read the surrounding passage. A search with no overlap returns `match_outcome: "no_match"` and an empty hit list.

Diff emits unified `@@` hunks with three context lines. Changed units share the byte budget. If a hunk cannot be computed, `line_diff_skipped` reports `lines`, `edit_work` or `output_bytes` and `line_diff_total_bytes` is null. It compares exact cited slices or aligns whole-snapshot passages using two `<collection>/<snapshot_id>` references. The URL form compares the latest two snapshots for that URL in the collection. Results distinguish changed source bytes, projected text, and cited passage where applicable. The default `stored` mode compares saved projections. `--reextract` verifies both source blobs and runs the current extractor in memory, reporting `reextracted` without changing the stored snapshots. Each snapshot stores clean Markdown under `--reveal auto` and records that policy. A snapshot saved before `auto` recorded `none` and re-extracts under it, so comparing it with a newer snapshot of the same bytes reports `extractor_version_changed`.

### Evidence MCP Access and Schemas

Opt in at collection initialization. `--mcp-access` accepts `none` (default), `read-only`, or `read-write`, stored as `none`, `read_only`, or `read_write` in `mcp_access`. Both exposed modes permit `list`, `outline`, `read`, `search`, and `diff` through `pleb_evidence`. Capture and single-snapshot deletion require `read_write` on an explicitly initialized collection. Initialization, `import`, and `delete --all` are CLI-only. A named request for an absent or unexposed collection returns `evidence_access_denied`. Global list visits only exposed collections. Cross-collection diff checks access to both collections.

Initialize a collection before calling MCP capture.

```bash
pleb evidence init shared-audit --mcp-access read-write
```

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"pleb_evidence","arguments":{"action":"capture","collection":"shared-audit","url":"https://example.com/"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pleb_evidence","arguments":{"action":"read","citation":"cite:shared-audit/ev_0123456789abcdef#doc","verify_blob":true}}}
```

Use the citation from the capture receipt in the read call. Run `pleb schema evidence` offline for MCP inputs, CLI outputs, negotiated MCP metadata, and typed errors. With MCP `2025-11-25` or `2025-06-18`, a read returns its metadata as JSON in `content[0].text` and the cited passage in `content[1].text`. Other evidence actions put their data in `structuredContent`. Wire-trimmed literal diffs report `omitted_line_diff_bytes`.

## Command Reference

### Network Flags

`fetch`, `search`, `crawl`, `map`, `mcp`, `daemon run`, `status`, `doctor`, and `history promote` accept these flags after the subcommand name, as in `pleb fetch --no-daemon <url>`; other subcommands reject them. Environment variables apply wherever the flag does.

<!-- pleb:reference network -->
| Flag | Environment variable | Type | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `--proxy` | `PLEB_PROXY` | string | — | SOCKS5 or HTTP proxy URL, such as `socks5://localhost:1080`, or `env` to read `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`. |
| `--timeout` | — | integer `>= 1` | `30` | Network request timeout in seconds. |
| `--max-response-bytes` | — | integer `>= 1` | — | Maximum HTTP response body bytes to read; defaults to 16 MiB for documents and 128 MiB for raw output. |
| `--cef-timeout` | — | integer `>= 1` | `60` | CEF render timeout in seconds. |
| `--no-web-bot-auth` | `PLEB_NO_WEB_BOT_AUTH` | boolean | — | Disable RFC 9421 Web Bot Auth request signing. |
| `--cdp-url` | `PLEB_CDP_URL` | string | — | WebSocket CDP or Kitesurf endpoint URL: `ws://` on loopback, or `wss://`. |
| `--cdp-timeout` | `PLEB_CDP_TIMEOUT` | integer `>= 1` | `60` | CDP render timeout in seconds. |
| `--prefer-cdp` | `PLEB_PREFER_CDP` | boolean | — | Prefer CDP over local CEF during `--render auto` escalation. |
| `--no-daemon` | `PLEB_NO_DAEMON` | boolean | — | Run transport in-process instead of through the background daemon. |
| `--daemon-idle-timeout` | `PLEB_DAEMON_IDLE_SECONDS` | integer `>= 1` | `300` | Idle timeout in seconds of the auto-started background daemon. |
<!-- /pleb:reference -->

### Global Flags

These flags apply to every subcommand, before or after its name.

<!-- pleb:reference global -->
| Flag | Environment variable | Type | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `--state-dir` | `PLEB_HOME` | string | — | Directory for local cache and session state; defaults to `~/.pleb`. |
| `-v`, `--verbose` | — | boolean | — | Enable verbose diagnostic logging to stderr. |
| `-q`, `--quiet` | — | boolean | — | Suppress non-error status lines on stderr and `[pleb: ...]` lines on a piped stdout. |
| `--json` | — | boolean | — | Emit JSON output on stdout and JSON error envelopes on stderr. |
<!-- /pleb:reference -->

### `pleb fetch`

Fetch one or more `http`/`https` URLs, or pass `-` to read newline-separated URLs from `stdin` (blank lines and `#` comments are ignored).

```bash
pleb fetch https://example.com
pleb fetch --scope article --reveal tabs --no-images https://example.com/post
pleb fetch --render cef --wait-for-selector "article" https://x.com/user
pleb fetch --render cdp --cdp-url ws://127.0.0.1:9222/devtools/page/<id> --no-navigate
pleb fetch --format text https://news.ycombinator.com
pleb fetch --raw --output doc.pdf https://example.com/doc.pdf
pleb fetch --stage --referer https://example.com/guide https://example.com/arch.png
pleb fetch --json --metadata-only https://example.com
pleb fetch --jsonl --concurrency 4 https://example.com https://example.org
pleb search --urls-only "rust async runtime" | pleb fetch -
```

<!-- pleb:reference fetch -->
| CLI flag | MCP parameter | Type | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `<URLS>...` | — | list of string | — | HTTP(S) URLs, or `-` to read newline-separated URLs from stdin; with `--no-navigate`, an optional expected origin. |
| — | `requests` | list of objects, `1..=10` items | — | Per-URL public batch. |
| — | `url` | HTTP(S) URL | — | HTTP(S) URL. |
| — | `urls` | list of HTTP(S) URL, `1..=10` items | — | Public URL batch. |
| `--referer` | — | string | — | Parent page URL used to compute `Referer` and `Sec-Fetch-*` headers. |
| `--raw` | — | boolean | — | Write raw bytes. With `--output PATH --json`, check the download and print its receipt. |
| `--expect-content-type` | — | string | — | Require a matching media type on a raw file download (ignores response parameters). |
| `--stage` | — | boolean | — | Stage one fetched asset into `<state_dir>/artifacts/` and print its local path. |
| `--max-entries` | — | integer `1..=10000` | — | Maximum feed entries (default 50). Byte limits keep whole entries. |
| `-o`, `--output` | — | string | — | Write output to this file instead of stdout, only after success. |
| `--concurrency` | — | integer `1..=16` | `4` | Concurrent requests in batch mode. |
| `--jsonl` | — | boolean | — | Stream one JSON object per completed URL in batch mode. |
| `--storage-state` | — | string | — | Playwright `storageState.json` file with mode `0600`, or `-` to read it from stdin; requires `--cookie-domain`. |
| `--cookie-header` | — | string | — | Read a raw `Cookie:` header (`name=value; ...`) from stdin (`-` only); requires `--cookie-domain`. |
| `--cookie-domain` | — | string | — | Bare DNS hostname that pins cookie eligibility for `--storage-state` or `--cookie-header`. |
| `--output-dir` | — | string | — | Private (`0700`) directory that receives staged files of an authenticated `--stage`, `--stage-resources` or `--resources diagrams\|all`. |
| `--fields` | — | string | — | Project only specified comma-separated JSON field paths (dot paths, array indices, or `[*]`). |
| `--save-evidence` | — | string | — | Capture the live public response into an existing local evidence collection in the same request, enforcing public-capture custody (`robots.txt`, anonymous HTTP, no cookies/no-store). |
| `--structure` | `structure` | string | — | tables then TABLE:ROW (1-based). |
| `--format` | `format` | `markdown`, `html`, `text` | `markdown` | Format. |
| `--resources` | `resources` | `none`, `manifest`, `transcripts`, `diagrams`, `all` | `none` | Assets. |
| `--offset` | `offset` | integer | `0` | Resume at next_offset. |
| `--no-navigate` | `no_navigate` | boolean | — | Read the CDP tab in place. Never navigates or mutates the page. Requires `render` `cdp` and a `ws://<loopback>/devtools/page/<id>` endpoint; a given URL only asserts the expected origin. |
| `--scope` | `scope` | `clean`, `article`, `full` | `clean` | Scope. |
| `--reveal` | `reveal` | `auto`, `none`, `tabs`, `disclosures`, `all` | `auto` | Panels to reveal. Browser renders click matching controls before capture; every path then rescues matching panels already present in the DOM. `auto`: Disclosures in the DOM, only when they hold most of the page's text. Never clicks. `none`: Keep hidden and collapsed panels pruned. `tabs`: In-landmark `[role="tabpanel"]` tabs. `disclosures`: Collapsed disclosures with explicit targets or an unambiguous hidden sibling. `all`: Tabs and disclosures. |
| `--no-images` | `no_images` | boolean | — | Drop images. |
| `--no-links` | `no_links` | boolean | — | Unwrap links. |
| `--focus` | `focus` | string | — | Rank passages. Projects Markdown or text onto the sections relevant to the query, within `max_bytes` or an 8,000-byte budget. |
| `--find` | `find` | list of string, at most `16` | — | Whole doc. Trust misses only if certified_absent. Searches the complete extracted document for up to 16 exact case-insensitive phrases, returning matched excerpts and certifying absence per phrase on complete acquisitions. Phrases are literal: list `price` and `stock` separately instead of `price\|stock`. MCP also accepts one phrase as a string. |
| `--section` | `sections` | list of string, at most `16` | — | Heading or #index. Each selector includes its subsections; several selectors return their union and exclude `offset`. With `find`, the matches in the whole document follow the sections. |
| `--outline` | `outline` | boolean | — | Headings. Lists each heading with the size of its subtree instead of the body. |
| `--max-bytes` | `max_bytes` | integer `>= 1` | — | Byte cap. MCP single documents default to 24576 bytes (ceiling 262144), or 8000 with `focus`, and `outline`/`sections` allow up to 262144 bytes. MCP batch items default to 12000 bytes and share at most 120000 bytes. |
| `--resource-kind` | `resource_kinds` | list of `diagram`, `image`, `transcript`, `document`, `dataset`, `schema`, at most `6` | — | Resource kinds to keep. |
| `--metadata-only` | `metadata_only` | boolean | — | Omit body. |
| `--render` | `render` | `auto`, `cef`, `cdp`, `cronet` | `auto` | Transport. |
| `--source` | `source` | `auto`, `negotiate`, `literal` | `auto` | Source. `negotiate` requests structured sources; `literal` disables host rewrites, forge raw-source rewrites and negotiation. |
| `--robots` | `robots` | `respect`, `ignore` | `ignore` | robots.txt policy. |
| `--no-cache` | `no_cache` | boolean | — | Bypass cache. |
| `--expect-sha256` | `expected_sha256` | 64 hex digits | — | Pin acquired_sha256. A different digest of the acquired representation fails with `digest_mismatch`. |
| `--stage-resources` | `stage_resources` | list of string | — | Stage assets. Copy IDs from the page's resource manifest or cue; small text resources are inlined. |
| `--scroll` | `scroll` | integer `0..=20` | `0` | Scroll steps. |
| `--wait-for-selector` | `wait_for_selector` | string | — | CSS selector to await. |
| `--no-history` | — | boolean | — | Suppress local opt-in acquisition history recording for this invocation. |
<!-- /pleb:reference -->

- `--raw` writes response bytes without extraction or host rewrites. It rejects projection flags including `--max-bytes`, `--jsonl`, `--stage`, batch mode and output to a terminal. Use `--output PATH` for a file.
- `--raw --output PATH --json` checks the response before atomic replacement and prints a receipt on stdout with `url`, `final_url`, `status_code`, `content_type`, `byte_count` and `acquired_sha256`. The digest covers the exact saved bytes. Keep receipts private when URLs contain sensitive parameters. There is no automatic evidence import.
- Either `--expect-content-type TYPE/SUBTYPE` or `--expect-sha256 DIGEST` also enables checks for raw files without JSON. All three options require a file destination in raw mode. The type pin compares the declared media type case-insensitively, ignoring parameters. Set it when a specific type is required. Checked downloads require a nonempty HTTP 200 response and reject detected walls, shells, HTML disguised as another type and invalid PDF, PNG, JPEG, GIF or WebP signatures. These checks do not validate an entire file or establish source authenticity.
- `--reveal` reveals hidden in-landmark panels: `tabs` (`[role="tabpanel"]`), `disclosures` (`[aria-expanded="false"]`), or `all`, up to 32 panels. The default `auto` reveals disclosures, never tabs, only when their hidden text is at least `400` non-whitespace bytes and at least as large as the page's visible text. It rescues panels already in the DOM and never drives a browser. `none` keeps every hidden panel pruned. In Markdown, headings inside a revealed panel are moved down to sit below its `Tab:` or `Disclosure:` heading, capped at level 6, so the panel's text stays in that section. Disclosures use `aria-controls` when present. Without it, a button can reveal one adjacent hidden or inert panel with at least 32 bytes of text in the same wrapper. A panel is hidden when an attribute, an inline style, a hiding class or a rule in the page's `<style>` blocks closes it. A plain `<button>` with no ARIA state counts as a disclosure when such a panel directly follows it. Without scrolling or a selector wait, `--render auto` first tries static HTML and skips the browser when all requested gated panels are present and recoverable. Billing switches appear as read-only `switch` descriptors. Browser renders (`cef`, `cdp`) click controls inside `<main>`/`[role="main"]` before capture, skip navigation, form, authentication and destructive labels, and stop cleanly on navigation. `--render cronet`, `--no-navigate` and `pleb extract` rescue only panels already in the DOM.
- In `--source auto`, a self-referential Markdown alternate permits one `Accept: text/markdown` request if negotiation has not already been tried. A Markdown response uses `markdown_negotiated`. Mirrors inherit missing title, author and publication date from HTML. Clean extraction removes JSON-LD script blocks outside code fences.
- `--scroll` runs progressive downward viewport scrolls over CEF `v6-meta` or navigated CDP, with quiet-window waits and an early exit when the page stops growing.
- `--no-navigate` takes a passive snapshot of an already-loaded loopback `ws://127.0.0.1|localhost|[::1]/.../devtools/page/<id>` tab. An optional positional URL asserts the expected origin. The result has `strategy: "cdp_attach"` and `status_code: 0`; the tab is never navigated or mutated, and `Fetch.enable`, `Page.navigate` and `site-cache.json` writes never happen.
- `--no-cache` bypasses `<state_dir>/page-cache/`, the strictly anonymous RFC 9111 HTTP cache (`64 MiB` LRU with conditional `304` revalidation). CLI and public MCP requests share decompressed public responses by URL and Accept class. A response with `Vary: Authorization` is eligible only for verified anonymous requests with no Authorization header. The cache is never used for `--storage-state`, CEF/CDP renders, `Set-Cookie` responses, or `private`/`no-store` responses.
- Plain single-URL `pleb fetch` defaults to 32 KiB (32,768 bytes) on stdout, including one URL on stdin and `--no-navigate`. Continue from `Next-Offset` with `--offset <N>`, set `--max-bytes <N>`, or use `--scope full`. This default excludes `--json`, `--jsonl`, `--raw`, `-o`, `--focus`, `--find`, `--section`, `--outline`, and `--metadata-only`. It does not apply to `pleb extract` or MCP. A page saved with `>` or piped to another command, as in `| grep`, arrives whole unless you set `--max-bytes`. Output captured by a program or appended with `>>` keeps the default, as does a pipe in a sandbox that hides other processes.
- When `pleb fetch` or `pleb extract` prints Markdown or text into a pipe that does not also carry stderr, pleb adds its own lines on stdout, because `head` or `2>/dev/null` hides the usual ones. A cut page starts with `[pleb: truncated, showing bytes 0-7889 of 41231; continue with --offset 7889]`. The line counts toward `--max-bytes`, and caps under 896 bytes omit it. A failed read prints `[pleb: failed with exit code 3: ...]`, and a failed batch row prints `[pleb: 2/3 failed with exit code 3: ...]` in its place. `grep` still drops these lines, so search with `--find` instead.
- `-q` removes those lines for scripts that need the page text alone. They never appear on a terminal, in a redirected file, with `2>&1 |`, or with `--json`, `--jsonl`, `--raw`, `--stage`, `-o` or `--format html`. Command-line parsing errors do not get a line, nor do cuts under a matching `--focus`, `--find`, `--outline`, several `--section` selectors or `--metadata-only`. When `--focus` matches nothing, the line says so and gives the offset to continue from.
- Plain batch output includes status, strategy, byte count, cache status, truncation, UI gates, and any continuation offset. Multi-URL plain batches default to 32 KiB total on stdout (including headers) unless saved with `>` or piped to another command, and `--jsonl` batches default to a 32 KiB content budget (including JSON escaping). Explicit `--scope full` disables this default. Explicit `--max-bytes` limits each URL separately. Fetch a truncated URL on its own to read more. Ordered `--json` arrays keep their existing defaults. For streaming JSONL, pleb waits up to 15 ms after the first URL for EOF with up to 512 URLs and one lookahead. Open streams reserve compact records for pending URLs and the first 128 results, shrinking content as space runs low. Once the 32 KiB content budget is exhausted, pleb warns once on stderr and still emits one compact omitted record per remaining input so every accepted URL produces one JSONL row. Pass `--max-bytes` or `--scope full` to keep full bodies on long streams.
- `--focus` selects relevant sections even on short pages and reports misses. Exact identifiers and contiguous phrases take priority. Use `--resources manifest --metadata-only` for a plain resource listing. Raw downloads reject `--max-bytes`. Use `--raw -o <path>` to save the response intact.
- For long fenced source files, `--focus` selects matching lines with up to 15 lines of context on each side. For declarations, preceding context can expand to 48 lines to include contiguous documentation comments and attributes. A query with no matches falls back to a prefix. Continue with `--offset` and omit `--focus`.
- `--focus` uses `--max-bytes` or an `8,000`-byte budget. Multiple `--section` selectors return a deduplicated union in document order.
- `--outline` and `--find` can be combined in one call (`outline (+find) then sections`); `--section` (`sections`) with `--find` (`find`) returns the sections, then the matches in the whole document under `## Matches`; within `--max-bytes`, long sections leave the matches half of it. Non-retryable TLS certificate validation failures exit `1` (`kind: "transport"`, was `7` in `1.0.0`).
- `--storage-state` and stdin-only `--cookie-header -` run in an isolated `AuthenticatedRuntime` with no access to `~/.pleb`, the daemon, CEF, `site-cache.json` or Web Bot Auth, and support ephemeral HTTP or a disposable `--render cdp` browser context on `/devtools/browser` endpoints. `--cookie-domain` must not be a public suffix (offline Mozilla PSL; exact `localhost` with an explicit port is allowed for local tests; `__Host-`/`__Secure-` cookies are rejected on HTTP `localhost` pins). Authenticated `--stage`, `--stage-resources` and `--resources diagrams|all` write into `--output-dir`, never into `~/.pleb/artifacts/`.
- `--concurrency` is further capped at `2` concurrent fetches per host. Unless paired with `--resources manifest` for a plain resource listing, `--metadata-only` requires `--json` or `--jsonl`; `-o` writes only after success, atomically at `0o600` when `--storage-state` is active.

In batch mode (`2+` URLs or `-` on `stdin`), default Markdown output emits numbered `## [i/N]` sections, `--json` emits an input-ordered JSON array, and `--jsonl` streams completion-ordered JSON lines. Anonymous stdin JSONL flushes each completed item while the input pipe is still open, accepts URL lines up to 16 KiB, and exits successfully when the output pipe closes. Authenticated JSONL validates the complete target list and credential usability before issuing any fetches, then emits one result at a time in input order.

On non-JSON fetches, `pleb` prints `Sections (...): ...` on `stderr` for large Markdown pages (`>= 12,000 bytes` with `2+` headings, when unauthenticated) and `UI-Gated: ... | untrusted labels: ...` whenever unrendered tabs, disclosures, pagination buttons, modals, or `<canvas>` elements are detected in the baseline landmark.

#### Deterministic Escalation Matrix

| Signal from `pleb fetch` | Next Step |
| :--- | :--- |
| `exit 2` with `block_reason` in `["cloudflare_challenge", "bot_challenge", "edge_waf_block", "origin_forbidden"]` | Stop retrying in `pleb` (zero evasion scripts) and do not loop searches on the walled host. Pivot via `pleb search --exclude-site` to official APIs, raw repos, feeds, `llms.txt`, or corroborating sources (treat `search_snippet` fallbacks as `origin_verified: false`), or follow the least-privilege handoff ladder below for user-trusted URLs. |
| `exit 2` with `block_reason` in `["login_wall", "cookie_wall"]` or `exit 3` HTTP `401` | Use a public API/source if available; if the user holds authorized access, prefer Tier 2 (`--storage-state <file> --cookie-domain <host>` or saved file -> `pleb extract <file>`) before Tier 3/4 browser attach. Authenticated runs never pivot to external search. |
| `exit 2` with `block_reason: "rate_limited"` | Pause before retrying (`[block_reason: rate_limited; wait before retrying]`), or pivot to another domain (`--exclude-site`) or official authenticated APIs. |
| `exit 3` HTTP `402` or `warning` containing `isAccessibleForFree=false` | Never infer absence (`--find` withholds `certified_absent: true` on paywall-truncated teasers). Pivot to open primary sources (filings, official docs, arXiv/PMC/Unpaywall/OpenAlex preprints), or if subscribed supply the page via Tier 2–4 below. |
| `UI-Gated: ... in DOM (pass --render cronet --reveal tabs)` | Stay in `pleb`: re-run with the suggested `--reveal` value (`tabs`, `disclosures`, or `all`) plus `--focus` or `--section`. |
| `UI-Gated: ... unmounted` or `visual canvas` / `modal` | Re-run with `--reveal tabs\|disclosures\|all` / `--scroll <0..=20>` inside `pleb` for unmounted tabs/disclosures or lazy lists; use Playwright / interactive browser subagent for `visual canvas`, `modal`, or login flows. |
| `warning` containing `no body text was extracted` | The page has at least `200` bytes of text and none of it reached a `clean` or `article` extraction. Re-run with `--render cef` if scripts build the content, or with `--scope full` to read the pruned text. |
| `warning` containing `bytes of text that the page keeps hidden were left out` | The content area holds at least `400` non-whitespace bytes that the page closes with CSS, a hiding class or `hidden`, and that no `ui_gates` entry names. `--reveal` cannot reach it. Re-run with `--scope full` if the answer may be in an overlay, a wizard step or another state of the page. |
| Returning from Playwright with dense post-interaction DOM | Pipe `page.content()` to `pleb extract --url <url> --reveal tabs --focus "<query>"`, or snapshot the open tab via `pleb fetch --render cdp --cdp-url ws://127.0.0.1:<port>/devtools/page/<id> --no-navigate <ORIGIN> --focus "<query>"`. |

##### Least-Privilege First-Party Harness Handoff

| Tier | Scope & Custody | Recommended Workflow |
| :--- | :--- | :--- |
| **Tier 1 — Public pivots & standards** | Unattended-safe, zero auth blast radius | Official JSON/REST APIs, raw repos, RSS/Atom, `llms.txt`, OA preprints (arXiv/PMC/Unpaywall/OpenAlex), Wayback Machine *strictly for public/unavailable pages (never paywall or auth circumvention)*, and RFC 9421 `web-bot-auth` (`pleb auth init-web-bot-auth`) for allowlisted origins. |
| **Tier 2 — Isolated local auth / offline extract** | Zero `<state_dir>` leakage, disposable browser context | `pleb fetch --storage-state <file> --cookie-domain <host> [--render cdp --cdp-url ws://127.0.0.1:<port>/devtools/browser/<id>] <url>`, or user-saved HTML/PDF (or Playwright `page.content()` pipe) into `pleb extract <file>` or local-only `pleb evidence import` into a private collection (`pleb evidence init <col> --mcp-access none`; never pass `--allow-mcp-exposure` for private pages). |
| **Tier 3 — Passive read-only `cdp_attach`** | Loopback-only, 6-method read-only allowlist, explicit origin pin | `pleb fetch --render cdp --cdp-url ws://127.0.0.1:<port>/devtools/page/<id> --no-navigate <ORIGIN>` (set `PLEB_FAILURE_LOG=off` when inspecting sensitive tabs; non-`--public-only` Full MCP also supports `pleb_fetch(render="cdp", no_navigate=true)` when `PLEB_CDP_URL` is configured). |
| **Tier 4 — Active interactive harness browsers** | Highest ambient authority (JS/DOM/session access) | Claude Code (`claude --chrome`), Antigravity built-in `browser` subagent, Cursor built-in Browser pane, or Chrome 144+ `chrome-devtools-mcp --autoConnect` / Playwright `--extension` — **only** with explicit human-in-the-loop approval, a dedicated/isolated browser profile (never a daily-driver profile holding banking/SSO tabs), and **only** on user-trusted publishers (never untrusted URLs in `--public-only` runs). |

`pleb setup` default `--hooks redirect` intercepts only stateless `WebFetch`/`WebSearch` (Claude Code) and `search_web` (Antigravity), leaving interactive browser handoff tools untouched. Never copy private files into `<state_dir>/artifacts/`, paste raw session cookies/private HTML into chat, or route local-custody URLs through third-party proxy fetchers (`r.jina.ai`, `wsrv.nl`).

### `pleb extract`

Extract clean Markdown, plain text, or sanitized HTML offline from `stdin` (`-`, default) or a local file (`<INPUT>`)—supporting HTML, PDF, JSON/NDJSON, CSV/TSV, Markdown, feeds, and transcripts—without initializing `~/.pleb`, touching Keychain, or spawning `daemon.sock`.

```bash
node dump-page.mjs | pleb extract --url https://docs.example.com/api --reveal tabs --focus "rate limits"
pleb extract ./snapshot.html --url https://docs.example.com/api --json
pleb extract ./spec.pdf --url https://example.com/spec.pdf --section "Page 2"
```

<!-- pleb:reference extract -->
| CLI flag | MCP parameter | Type | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `<INPUT>` | — | string | — | Input file path, or `-` to read stdin. |
| — | `artifact_path` | string | — | Staged file. |
| — | `content` | string | — | Inline text, at most 1.5 MiB. |
| `--max-entries` | — | integer `1..=10000` | — | Maximum feed entries (default 50). Byte limits keep whole entries. |
| `-o`, `--output` | — | string | — | Write output to this file instead of stdout, only after success. |
| `--fields` | — | string | — | Project only specified comma-separated JSON field paths (dot paths, array indices, or `[*]`). |
| `--max-input-bytes` | — | integer `>= 1` | `16777216` | Maximum raw input bytes to read before rejecting the input. |
| `--expect-sha256` | `expected_sha256` | 64 hex digits | — | Pin acquired_sha256. Verify the complete local input before projecting any part of it. |
| `--structure` | `structure` | string | — | tables then TABLE:ROW (1-based). |
| `--format` | `format` | `markdown`, `html`, `text` | `markdown` | Delivered format. |
| `--resources` | `resources` | `none`, `manifest` | `none` | Resource listing. |
| `--offset` | `offset` | integer | `0` | Resume at next_offset. |
| `--url` | `url` | HTTP(S) URL | — | Base URL; never fetched. Resolves relative links and supplies the base href fallback and metadata; relative links stay unexpanded without it. |
| `--content-type` | `content_type` | string | — | Input MIME type. Inferred from the file or URL extension when omitted; defaults to `text/html`. |
| `--scope` | `scope` | `clean`, `article`, `full` | `clean` | Scope. |
| `--reveal` | `reveal` | `auto`, `none`, `tabs`, `disclosures`, `all` | `auto` | Panels to reveal. Browser renders click matching controls before capture; every path then rescues matching panels already present in the DOM. `auto`: Disclosures in the DOM, only when they hold most of the page's text. Never clicks. `none`: Keep hidden and collapsed panels pruned. `tabs`: In-landmark `[role="tabpanel"]` tabs. `disclosures`: Collapsed disclosures with explicit targets or an unambiguous hidden sibling. `all`: Tabs and disclosures. |
| `--no-images` | `no_images` | boolean | — | Drop images. |
| `--no-links` | `no_links` | boolean | — | Unwrap links. |
| `--focus` | `focus` | string | — | Rank passages. Projects Markdown or text onto the sections relevant to the query, within `max_bytes` or an 8,000-byte budget. |
| `--find` | `find` | list of string, at most `16` | — | Whole doc. Trust misses only if certified_absent. Searches the complete extracted document for up to 16 exact case-insensitive phrases, returning matched excerpts and certifying absence per phrase on complete acquisitions. Phrases are literal: list `price` and `stock` separately instead of `price\|stock`. MCP also accepts one phrase as a string. |
| `--section` | `sections` | list of string, at most `16` | — | Heading or #index. Each selector includes its subsections; several selectors return their union and exclude `offset`. With `find`, the matches in the whole document follow the sections. |
| `--outline` | `outline` | boolean | — | Headings. Lists each heading with the size of its subtree instead of the body. |
| `--max-bytes` | `max_bytes` | integer `>= 1` | — | Byte cap. MCP single documents default to 24576 bytes (ceiling 262144), or 8000 with `focus`, and `outline`/`sections` allow up to 262144 bytes. MCP batch items default to 12000 bytes and share at most 120000 bytes. |
| `--resource-kind` | `resource_kinds` | list of `diagram`, `image`, `transcript`, `document`, `dataset`, `schema`, at most `6` | — | Resource kinds to keep. |
| `--metadata-only` | `metadata_only` | boolean | — | Omit body. |
<!-- /pleb:reference -->

`--reveal` performs static rescue only. Network flags such as `--max-response-bytes` are unknown to `pleb extract`. Unless paired with `--resources manifest` for a plain resource listing, `--metadata-only` requires `--json`, and `-o` writes atomically only after success. Unsupported binary inputs and corrupt or encrypted PDFs exit `5` (`unsupported_content_type`); valid UTF-16 BOM or UTF-16 HTML and valid PDFs are accepted.

### `pleb search`

```bash
pleb search "rust async runtime" -n 8
pleb search --mode exact "E0382 borrow checker"
pleb search --mode semantic "local-first crdt sync architectures"
pleb search --provider federated --json "cronet tls fingerprint"
pleb search --provider duckduckgo --json "cronet tls fingerprint"
pleb search --site docs.rs --freshness month --urls-only "tokio"
pleb search --extra-snippets "cronet http2"
```

<!-- pleb:reference search -->
| CLI flag | MCP parameter | Type | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `<QUERY>` | `query` | string | — | Search query. |
| `--no-site-index` | — | boolean | — | Skip cached site docs-index augmentation on `--site` searches. |
| `-n`, `--limit` | `limit` | integer `1..=20` | `5` | Result count. |
| `--provider` | `provider` | `auto`, `brave`, `tavily`, `serper`, `exa`, `firecrawl`, `parallel`, `searxng`, `duckduckgo`, `federated` | `auto` | Search provider. |
| `--mode` | `mode` | `auto`, `exact`, `semantic` | `auto` | Routing intent. |
| `--freshness` | `freshness` | `day`, `week`, `month`, `year` | — | Recency filter. |
| `--site` | `site` | string | — | Domain filter. Restricts results to one or more comma-separated domains/paths (e.g. `docs.rs,rust-lang.org`). |
| `--exclude-site` | `exclude_site` | string | — | Exclude domains. Drops results from comma-separated domains/paths (e.g. `pinterest.com,quora.com`). |
| `--after` | `after` | string | — | Min date (YYYY-MM-DD). Passed natively to Tavily and Exa, as `after:YYYY-MM-DD` to web engines, and post-filtered on dated results without dropping undated hits. |
| `--urls-only` | `urls_only` | boolean | — | Bare URLs only. |
| `--extra-snippets` | `extra_snippets` | boolean | — | Extra snippets. Requested from providers that support them. |
| `--budget` | `budget` | `balanced`, `free-only`, `ignore` | — | Credit budget policy. Applies to `auto` and `federated` routing. Defaults to the policy saved with `pleb auth budget --policy`, else `balanced`. |
| `--no-cache` | `no_cache` | boolean | — | Skip the search cache. |
| `--read-bytes` | `read_bytes` | integer `1..=12000` | — | Bytes per hit (e.g. 2000). Public pages only. Up to ten hits. In MCP, requires structured protocol (2025-06-18+). |
| `--focus` | `focus` | string | — | Read focus topic. Reads the passages of the top hits about this topic, 2,000 bytes per hit without `read_bytes`. Overrides the operator-stripped default focus derived from `query`. |
| `--outline` | `outline` | boolean | — | Read hit outlines (2000 B). Fetches top public hits and returns their outlines for SHA-256-pinned section reads. |
| `--no-links` | `no_links` | boolean | — | Omit links when reading. |
| `--no-history` | — | boolean | — | Suppress local opt-in acquisition history recording for this invocation. |
<!-- /pleb:reference -->

`--freshness` applies the requested time filter to each provider tried under `--provider auto`, including the DuckDuckGo fallback. It leaves routing order unchanged. `--provider auto` balances configured providers and `federated` merges them with reciprocal rank fusion; `--mode` steers routing order under `auto`. `--site` strips the scheme and slashes from the domain. Extra snippets are suppressed unless `--extra-snippets` is set, even when a provider returns them. `--urls-only` prints one bare URL per line and an empty `stdout` on zero results.

Non-JSON searches emit a one-line `Provider: ... | Results: N/M | Time: ...ms` telemetry header on `stderr` (suppressed by `-q`) and collapse duplicate URL aliases and cross-posts into `Also at:` / `alternate_urls`.

### `pleb auth`

| Subcommand | Description |
| :--- | :--- |
| `pleb auth setup [--providers <a,b>] [--dialog] [--decline]` | Guides through unconfigured search providers (terminal hidden prompt or native `--dialog` / `PLEB_ASKPASS`), stores and verifies keys, or records `--decline` so agents stop prompting. |
| `pleb auth import-env [--storage <auto\|keychain\|file>] [--force] [--dry-run]` | Sweeps currently exported search provider environment variables (`*_API_KEY`, `SEARXNG_URL`) into local storage without echoing secrets. |
| `pleb auth set <provider> [--stdin] [--dialog] [--storage <auto\|keychain\|file>]` | Stores a credential (`brave`, `tavily`, `serper`, `exa`, `firecrawl`, `parallel`, `searxng`, `web-bot-auth-jwk`, `web-bot-auth-agent`, `cdp-access-client-id`, `cdp-access-client-secret`, `cdp-access-host`) via hidden TTY prompt, `--stdin`, or `--dialog` and clears stale search cooldowns. |
| `pleb auth remove <provider> [--storage <auto\|keychain\|file>]` | Deletes stored credentials, clears cooldowns, and warns if an env var still overrides the provider. |
| `pleb auth export [--include <search\|web-bot-auth\|cdp-access>]` | Prints selected stored credentials as one `PLEB_CREDENTIALS` (`pleb-credentials-v1:...`) bundle for containers, VMs, or cloud sandboxes. |
| `pleb auth init-web-bot-auth --agent <URL> [--storage <auto\|keychain\|file>] [--force]` | Generates an Ed25519 keypair + validates `agent`, stores `web-bot-auth-jwk` & `web-bot-auth-agent`, and prints public directory JSON (no private `"d"` key material emitted). |
| `pleb auth budget [--policy <balanced\|free-only\|ignore>] [<provider> [--monthly <credits> \| --once <credits>] [--paid \| --free] [--clear]]` | Without a provider, saves the default search budget policy (`--policy`), refreshes Tavily and Firecrawl usage, and lists every search budget; with one, declares a monthly or one-time allowance, marks credits paid or free, or clears the declaration. |
| `pleb auth status` | Reports search provider statuses, `agent_identity` (`keyid`), and `cdp_access` (`access_host`) configuration (supports `--json`). |

### `pleb crawl` and `pleb map`

`pleb crawl <URL>` crawls same-origin pages into Markdown, or JSON with `--json`. Per-page content is capped at `10,000` bytes and plain output at `100,000` bytes.

<!-- pleb:reference crawl -->
| CLI flag | MCP parameter | Type | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `<URL>` | `url` | HTTP(S) URL | — | Seed URL. |
| `-d`, `--depth` | `depth` | integer `0..=5` | `2` | Link depth. |
| `-n`, `--max-pages` | `max_pages` | integer `1..=50` | `10` | Page count. |
| `--scope` | `scope` | `clean`, `article`, `full` | `clean` | Extraction scope. |
| `--path-filter` | `path_filter` | string | — | Path prefix. |
| `--focus` | `focus` | string | — | Rank links and passages. |
| `--max-attempts` | `max_attempts` | integer `1..=200` | — | Page attempts. Counts the seed, failures and skips; defaults to the larger of twice `max_pages` and `max_pages` plus 4. |
| `--max-output-bytes` | `max_output_bytes` | integer `>= 1` | — | Total body bytes. |
| `--no-cache` | `no_cache` | boolean | — | Bypass cache. |
| `--include-leaves` | `include_leaves` | boolean | — | Fetch document leaves. Also fetches discovered PDF, JSON, NDJSON, CSV, TSV and feed documents; otherwise they are only inventoried. |
| `--robots` | `robots` | `respect`, `ignore` | `respect` | robots.txt policy. `respect` also honors the crawl delay. |
| `--storage-state` | — | string | — | Playwright `storageState.json` file with mode `0600`, or `-` to read it from stdin; requires `--cookie-domain`. |
| `--cookie-header` | — | string | — | Read a raw `Cookie:` header (`name=value; ...`) from stdin (`-` only); requires `--cookie-domain`. |
| `--cookie-domain` | — | string | — | Bare DNS hostname that pins cookie eligibility for `--storage-state` or `--cookie-header`. |
| `--no-history` | — | boolean | — | Suppress local opt-in acquisition history recording for this invocation. |
<!-- /pleb:reference -->

`pleb map <URL>` lists URLs discovered through sitemaps and links, or JSON with `--json`.

<!-- pleb:reference map -->
| CLI flag | MCP parameter | Type | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `<URL>` | `url` | HTTP(S) URL | — | Seed URL. |
| `-n`, `--limit` | `limit` | integer `1..=5000` | `100` | URL count. |
| `--no-sitemap` | `no_sitemap` | boolean | — | Skip sitemap.xml. |
| `--path-filter` | `path_filter` | string | — | Path prefix. |
| `--focus` | `focus` | string | — | Rank by label and path. |
| `--max-attempts` | `max_attempts` | integer `1..=200` | `20` | Page attempts. |
| `--no-cache` | `no_cache` | boolean | — | Bypass cache. |
| `--robots` | `robots` | `respect`, `ignore` | `respect` | robots.txt policy. |
| `--no-history` | — | boolean | — | Suppress local opt-in acquisition history recording for this invocation. |
<!-- /pleb:reference -->

### Daemon, Session, Status, MCP, Setup, and Skill Commands

```bash
pleb setup                  # Register `pleb mcp`, bundled skill, and harness hooks (--target all|claude|codex|antigravity|opencode|gemini|cursor|claude-desktop, --scope, --hooks redirect|fallback|none, --profile full|core, --public-only, --allow-read-tools, --print-mcp-json, --skip-skill, --force, --remove, --dry-run)
pleb hook claude-webfetch   # Claude Code WebFetch hook adapter (--mode redirect|fallback)
pleb hook claude-websearch  # Claude Code WebSearch hook adapter (--mode redirect|fallback)
pleb hook antigravity-websearch # Antigravity search_web hook adapter (--mode redirect|fallback)
pleb doctor                 # Unified diagnostics: binary/replaced processes, harness MCP configs & approval rules, hooks, skill drift, Cronet/CEF/CDP/daemon, PDF sandbox posture, search budgets (--live runs a 1-result search probe; --json supported)
pleb mcp                    # Run stdio JSON-RPC 2.0 MCP server (--profile full|core, --public-only; recoverable >4 MiB frames; in-place binary upgrade via execve)
pleb status                 # Binary, build ID, Cronet, CEF, CDP, daemon, page cache, PDF sandbox, state dir, search providers (--json supported)
pleb history                # Opt-in (`off` by default) local acquisition receipt log (`list`, `search`, `show`, `timeline`, `promote`, `export`, `delete`, `prune`, `clear`, `config`)
pleb stats                  # Local zero-PII usage ledger (see Usage Ledger above; also `pleb stats config` and `pleb stats reset`)
pleb daemon status          # Transport daemon status (--json supported)
pleb daemon stop            # Stop the running transport daemon (--json supported)
pleb daemon run             # Run daemon in foreground (auto-started on demand; accepts --daemon-idle-timeout)
pleb session clear          # Stop daemon and clear caches/artifacts/failure log while preserving credentials, budgets, usage rollups, opt-in history (`--include-history` also wipes history segments), rules, and evidence
pleb skill print            # Emit bundled skills/pleb/SKILL.md (--json supported)
pleb skill install          # Write bundled SKILL.md into local agent skill directories (or --dir <PATH>, --force)
```

`pleb setup` detects and configures MCP across seven harnesses: Claude Code (`claude`), Codex (`codex`), Antigravity (`antigravity`), OpenCode (`opencode`), Gemini CLI (`gemini`), Cursor (`cursor`), and Claude Desktop (`claude-desktop`), or prints a portable `mcpServers` snippet via `--print-mcp-json`. For Claude Code it installs paired `WebFetch` (`pleb hook claude-webfetch`) and `WebSearch` (`pleb hook claude-websearch`) hooks; for Antigravity it configures `agy mcp add` (or `~/.gemini/config/mcp_config.json`) and a `search_web` hook (`pleb hook antigravity-websearch` emitting strict camelCase protojson in `~/.gemini/config/hooks.json`), using `redirect` by default, `fallback` to intervene only on failure, or `none`. For Codex it also adds `startup_readiness = "catalog"` and `startup_timeout_sec = 45` under `[mcp_servers.pleb]` in `config.toml`, so a turn does not start before the `pleb_*` tools are listed. `codex mcp add` rewrites the whole entry, so re-apply your own changes to it after running setup again. Opt-in `--allow-read-tools` adds narrow per-tool allow rules for read-only `pleb_*` tools (`mcp__pleb__pleb_*` in Claude Code, `mcp(pleb/pleb_*)` in Antigravity CLI, never `pleb_evidence` or server wildcards; Codex already auto-allows `readOnlyHint: true` tools under its default policy). `pleb doctor` inspects every layer read-only offline—including running `pleb` processes still on a replaced binary, registered harness MCP binary drift, Codex `config.toml` startup and approval settings, partial or stale hook configurations, stale or modified `SKILL.md` copies, and the active PDF worker sandbox posture—and accepts `--live` for an end-to-end 1-result search probe.

For single-document MCP `pleb_fetch` and `pleb_extract`, unprojected calls default to `24576` content bytes (24 KiB) with `Next-Offset` and `Sections:` cues, while explicit `max_bytes`, `outline`, and `sections` allow up to `262144` content bytes (256 KiB). When `focus` is set and `max_bytes` is omitted, the default is `8000` bytes. Use `offset` with the returned `Next-Offset` to continue.

Plain fetch output identifies automatic Markdown mirrors and negotiated Markdown on stderr. Use `--source literal` for live HTML and UI gates. CLI JSON errors include a recovery `hint`. An ordinary HTTP 429 can report `rate_limited`. Stop and respect the site's retry interval. Active verification pages report `bot_challenge` and receive no retry.

The complete `tools/list` JSON-RPC response line stays under 12,288 bytes, including the terminating newline and a request ID of up to 1,024 serialized bytes. The full catalog includes `pleb_fetch`, `pleb_search`, `pleb_crawl`, `pleb_map`, `pleb_extract`, `pleb_evidence`, and `pleb_status`; pass `pleb mcp --profile core` (or `PLEB_MCP_PROFILE=core`) for a compact three-tool surface (`pleb_fetch` including `render`, `pleb_search`, `pleb_status`) under 4,096 bytes. In Core, use `render: "cef"` for JS shells or missing content and `render: "cdp"` only when a CDP URL is configured; `pleb mcp --public-only` (and public batches) disallow `render: "cef"` and `render: "cdp"` and omit `render: "cef"` wall advice. Combine `outline` with `find` before requesting `sections` (`outline (+find) then sections`). All six read-only tools (`pleb_fetch`, `pleb_search`, `pleb_crawl`, `pleb_map`, `pleb_extract`, `pleb_status`) advertise `readOnlyHint: true, idempotentHint: true, destructiveHint: false` across both profiles (internal disposable caches under `<state_dir>` never mutate user workspace or durable state); only `pleb_evidence` advertises `readOnlyHint: false, destructiveHint: true` because it can create or delete durable snapshots when granted write access.

After `pleb` is upgraded on disk, a running `pleb mcp` switches to the new binary before the next message it receives. While earlier calls are still running, new messages wait up to 20 seconds for them to finish. The process ID and connection stay the same, no message is lost, and the server sends `notifications/tools/list_changed` so the host can reload the tool schemas. If the new binary does not start with the same arguments, the old one keeps running. Servers from `1.0.0-rc.13` and earlier need one restart. `pleb doctor` lists running processes that still use a replaced binary (macOS and Linux).

Use a distinct ID for each outstanding request and match replies by ID. A `ping` can overtake a waiting tool. To cancel tool request 2, send this notification on the same connection and keep reading stdout.

```json
{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}
```

Numeric `2` and string `"2"` differ. A cancelled call has no reply if cancellation wins. An already ready result or a dispatched evidence deletion can still return. Cancellation cannot undo provider charges, committed writes or work that has already begun on a blocking thread. Initialization is unaffected.

Up to 4 tool calls run concurrently per MCP session while sharing runtime per-origin politeness (`cap = 2` and `robots.txt` `Crawl-delay` spacing) and rejecting duplicate active IDs (`-32600`). `initialize` stays strictly serialized, `ping` responds immediately, mutating `pleb_evidence` calls enforce atomic commit boundaries (`delete` waits for earlier same-collection reads), and up to 32 additional requests totaling at most 8 MiB of input (4 MiB per line) queue behind active calls. Overflow returns JSON-RPC error `-32000` on the rejected ID without starting it. Closing stdin drains accepted work. A client that stops reading replies can stall the session once the output buffer fills.

MCP sessions that negotiate version `2025-11-25` or `2025-06-18` receive each fact once. A result that carries page text holds its metadata as JSON in `content[0].text` and the page text in the blocks after it. It has no `structuredContent`, because Claude Code and Codex show the model only that field when it is present and drop the page text. Every other result, and every tool error, puts its data in `structuredContent`. Errors include a recovery `hint` (omitting `exit_code`) alongside a one-line `content[0].text` summary. Status text summarizes the structured report in one line. Older clients (`2024-11-05` / `2025-03-26`) receive text-only prose with headers. Pass `pleb mcp --public-only` (or `PLEB_MCP_PUBLIC_ONLY=1`) to enforce public-host validation on single-URL `pleb_fetch` calls and reject passive `no_navigate` CDP attach as well as explicit `--proxy`. Batch fetch, crawl, map, search, and status have a 256 KiB JSON-RPC line budget. Single-document fetch and extract cap metadata at 64 KiB. Use `pleb schema [operation]` for the standalone `mcp_structured` schemas, which validate the metadata in either place.

### Read search results in one call

```json
{"name":"pleb_search","arguments":{"query":"refund window v3.2","site":"example.org/manual","limit":2,"read_bytes":1600}}
```

On structured MCP clients (`2025-06-18` or newer), `read_bytes` requests 1–12,000 focused Markdown bytes per public result. Set `limit` to the number of candidates you are willing to read (1–10, default 5). `focus` or `outline` without `read_bytes` reads 2,000 bytes per result. Omit all three for ordinary discovery. None can be combined with `urls_only`.

The provider search and the page requests are separate costs. The reader uses the existing public batch policy and concurrency, excludes browser actions, authenticated sessions and explicit proxies, and checks a single site constraint through redirects. It keeps distinct candidate URLs even when snippets match. Rank does not resolve publisher identity. Allow enough slots for competing editions and peers.

The first text block is the metadata. Each later block starts with `[n/total] url` and a blank line, and belongs to entry `n` of `items`. A failed item has no text block. Check the provider, `omitted_results`, `collapsed_duplicates`, each final URL and digest, focus outcomes, and warnings. An empty list, a truncated passage or an unavailable edition cannot establish absence. Keep identical copies and differing accounts attributable to their respective sources.

### Structured MCP replies

When an MCP client negotiates `2025-06-18` or `2025-11-25`, `pleb_fetch`, `pleb_extract`, `pleb_crawl`, `pleb_map`, and `pleb_search` emit a single non-redundant structured shape automatically:

- Each document body appears once, in its own text block after the metadata block. A single document has one such block, without a label. In a batch fetch, search read or crawl, a block starts with `[n/total] url` and a blank line, and belongs to entry `n` of `items` or `pages`. The label is not counted in `max_bytes`, and it shortens a URL over 200 characters. An entry without text (a failed item, or `metadata_only`) keeps its place in the metadata and has no block. Check the entry before using its text. Link-only search and map return `content: []` with data in `structuredContent`. Tool errors (`isError: true`) return a one-line `"{kind}: {error} {hint}"` summary in `content[0].text` plus structured fields in `structuredContent`.
- Keep the URL, `acquired_sha256`, `strategy`, focus and find outcomes, warnings, truncation flags, and any `next_offset` together. Use `final_url` if present, otherwise `url`. A crawl reports `seed_final_origin` when the origin changed. Timings, redundant `content_bytes`, empty discovery lists, and `false` `cached`/`escalated` flags are omitted on structured documents. Only `find_result.certified_absent: true` proves absence.
- Batch fetch, crawl, map, and search-read gracefully fit within the 256 KiB JSON-RPC wire limit (truncating bodies with `next_offset` / `truncated: true`, or omitting tail entries with `wire_omitted_*` counts), returning `wire_limit` only when mandatory metadata alone cannot fit. Single-document fetch and extract cap bodies at 256 KiB and structured metadata at 64 KiB.

MCP `pleb_fetch` and `pleb_extract` accept `sections` (an array of 1–16 nonblank Markdown heading selectors) and `resource_kinds` (an array of 1–6 values from `diagram`, `image`, `transcript`, `document`, `dataset`, and `schema`). Multiple selectors return their union in document order and cannot be combined with a nonzero `offset`, `focus`, or `outline`.

Public `pleb_fetch` batches accept either homogeneous `urls` or heterogeneous `requests`, each with 1–10 items. A `requests` item requires `url` and permits only `sections`, `outline`, `focus`, `find`, `max_bytes`, `metadata_only`, `expected_sha256`, and `resource_kinds`. Put those overrides inside each item and omit top-level `url`, `urls`, `no_navigate`, and `offset` when using `requests`. Each item's `max_bytes` defaults to `12000` content bytes and is capped at `120000` bytes divided by the item count. Both batch forms validate every item before fetching and use network-only acquisition with `resources: "none"` or `"manifest"`. Forced CEF/CDP rendering, selector waits, scroll, explicit proxies, and asset staging are unavailable in public batches; `reveal` rescues only panels already in the DOM. Pass `expected_sha256` as 64 hex digits on a single fetch or inside a `requests` item. A mismatch returns `digest_mismatch` with exit code `8`.

This `tools/call` request fetches two public pages, each with its own selection:

```json
{"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "pleb_fetch", "arguments": {
  "requests": [
    {"url": "https://docs.example.com/install", "sections": ["Requirements"]},
    {"url": "https://docs.example.com/api", "outline": true}
  ],
  "resources": "manifest"
}}}
```

---

## Configuration and State Layout

### Environment Variables

Boolean variables accept `1`, `true`, `yes`, or `on` to enable and `0`, `false`, `no`, or `off` to disable. Flag-backed variables (`PLEB_NO_DAEMON`, `PLEB_NO_WEB_BOT_AUTH`, `PLEB_PREFER_CDP`, `PLEB_MCP_PUBLIC_ONLY`) reject any other value.

| Variable | Effect |
| :--- | :--- |
| `PLEB_HOME` | Default path for `--state-dir` (fallback: `~/.pleb`). |
| `CODEX_HOME` | Base directory for the Codex skill at `$CODEX_HOME/skills/pleb`. Defaults to `~/.codex` when unset or empty. |
| `PLEB_PROXY` | Default value for `--proxy` (SOCKS5/HTTP proxy URL, or `env` to opt in to `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`). |
| `PLEB_NO_DAEMON` | Default for `--no-daemon` (bypass `daemon.sock`). |
| `PLEB_NO_SEARCH_CACHE` | Disables the 180-second local `<state_dir>/search-cache/` result cache (equivalent to `--no-cache` on `pleb search`). |
| `PLEB_DAEMON_IDLE_SECONDS` | Default for `--daemon-idle-timeout` (seconds, default `300`). |
| `PLEB_TIMEZONE` | Optional IANA timezone override injected into CEF `Intl.DateTimeFormat`. |
| `BRAVE_API_KEY`, `TAVILY_API_KEY`, `SERPER_API_KEY`, `EXA_API_KEY`, `FIRECRAWL_API_KEY`, `PARALLEL_API_KEY`, `SEARXNG_URL` | Search provider credentials; take precedence over macOS Keychain and `<state_dir>/credentials.json`. |
| `PLEB_CREDENTIALS` | Credential bundle from `pleb auth export` (`pleb-credentials-v1:...`); checked after the individual provider variables and before the Keychain vault and `credentials.json`. |
| `PLEB_WEB_BOT_AUTH_JWK`, `PLEB_WEB_BOT_AUTH_AGENT` | Ed25519 private JWK and `https://` signature-agent URL for RFC 9421 Web Bot Auth signing. |
| `PLEB_CDP_ACCESS_CLIENT_ID`, `PLEB_CDP_ACCESS_CLIENT_SECRET`, `PLEB_CDP_ACCESS_HOST` | Host-scoped Cloudflare Access service-token credentials attached only when `wss://` CDP host matches `PLEB_CDP_ACCESS_HOST`. |
| `PLEB_NO_WEB_BOT_AUTH` | Disables RFC 9421 Web Bot Auth signing (`--no-web-bot-auth`). |
| `PLEB_CDP_URL`, `PLEB_CDP_TIMEOUT`, `PLEB_PREFER_CDP` | Default WebSocket CDP endpoint, render timeout (seconds), and `--render auto` CDP priority. |
| `PLEB_ASKPASS` | Program run by `pleb auth setup --dialog` and `pleb auth set --dialog` instead of the platform dialog; receives the prompt as its only argument and prints the secret on stdout (empty output skips). |
| `PLEB_EXA_SEARCH_TYPE` | Exa search type: `lite` (default; $4 per 1,000 requests, index only) or `auto` ($7). See docs/39. |
| `PLEB_PARALLEL_MODE` | Parallel Search mode: `fast` (default; $1 per 1,000 requests, ~700ms), `turbo` ($1), `basic` ($5), or `advanced` ($5). Extra results beyond 10 add $1 per 1,000 results. |
| `PLEB_FAILURE_LOG` | Overrides persisted `stats/config.json` failure-log mode: `on` (origin+path without query/fragment, default), `host` (origin only), or `off` (disabled). |
| `PLEB_HISTORY` | Overrides persisted `history/config.json` recording mode: `off` (default), `metadata`, or `rich` (fails closed to `off` on unrecognized values). |
| `PLEB_HISTORY_TAG` | Optional grouping slug (`^[a-z0-9][a-z0-9._-]{0,47}$`) attached to opted-in history receipts. |
| `PLEB_NO_KEYCHAIN=1` | Disables macOS Keychain reads/writes (forces `credentials.json` under `--storage auto`; required for hermetic tests). |
| `PLEB_CEF_RENDERER` | Explicit path to a `v6-meta` `pleb-renderer` binary (overrides `<state_dir>/cef` discovery). |
| `PLEB_CEF_MAX_SLOTS` | Global daemon-wide CEF renderer concurrency cap (`1..=4`, default `2`), splitting the `128 MiB` aggregate disk cache across active slots. |
| `PLEB_NO_HOME_CEF=1` | Disables fallback discovery of `~/.pleb/cef` (used in hermetic tests). |
| `PLEB_DAEMON_EXECUTABLE` | Explicit path to the `pleb` executable spawned when auto-starting the background daemon. |
| `PLEB_CLAUDE_SETTINGS` | Optional override for Claude Code's `settings.json` path edited by `pleb setup --hooks` and `--allow-read-tools`. |
| `PLEB_CLAUDE_CONFIG`, `PLEB_CODEX_CONFIG` | Optional overrides for Claude Code (`~/.claude.json`) and Codex (`$CODEX_HOME/config.toml`) paths inspected read-only by `pleb doctor`. `pleb setup` writes its Codex startup settings to the Codex path. |
| `PLEB_ANTIGRAVITY_MCP_CONFIG`, `PLEB_ANTIGRAVITY_HOOKS`, `PLEB_ANTIGRAVITY_SETTINGS` | Optional config-file overrides for Antigravity MCP (`~/.gemini/config/mcp_config.json`), hooks (`~/.gemini/config/hooks.json`), and CLI permissions (`~/.gemini/antigravity-cli/settings.json`) during `pleb setup` and `pleb doctor`. |
| `PLEB_OPENCODE_CONFIG`, `PLEB_GEMINI_SETTINGS`, `PLEB_CURSOR_MCP_CONFIG`, `PLEB_CLAUDE_DESKTOP_CONFIG` | Optional config-file overrides for OpenCode, Gemini CLI, Cursor, and Claude Desktop during `pleb setup` and `pleb doctor`. |
| `PLEB_MCP_PUBLIC_ONLY` | Enables `pleb mcp --public-only` (restricts single-URL `pleb_fetch` to public hosts and disables passive `no_navigate` CDP attach). |
| `PLEB_MCP_PROFILE` | Default for `pleb mcp --profile` (`full` = 7 tools under `12,288 B`; `core` = 3-tool `pleb_fetch`/`pleb_search`/`pleb_status` surface under `4,096 B`). |
| `RUST_LOG` | Overrides default diagnostic log filter on `stderr`. |

### State Directory Layout (`<state_dir>`, mode `0o700`)

| Path | Mode | Cleared by `pleb session clear` | Purpose |
| :--- | :--- | :--- | :--- |
| `data/` | `0o700` | Yes | Proxy-partitioned Cronet HTTP cache and cookies |
| `cef-cache/` | `0o700` | Yes | Proxy-partitioned CEF browser profile/cache |
| `artifacts/` | `0o700` / `0o600` | Yes | Content-addressed staged binaries (`256 MiB` LRU cap) |
| `page-cache/`, `page-cache.lock`, `page-cache.gen` | `0o700` / `0o600` | Yes | Strictly anonymous RFC 9111 HTTP pagination cache (`64 MiB` LRU cap, single-record `.plebcache` with SHA-256 integrity) |
| `search-cache/` | `0o700` / `0o600` | Yes | Short-TTL (180s) local search result cache (`8 MiB` / 256 entry cap; keyed by query, options, and credential fingerprints; bypassed by `--no-cache` / `PLEB_NO_SEARCH_CACHE=1`) |
| `evidence/` | `0o700` / `0o600` | **Preserved** | Local evidence collections, source blobs, and citation projections |
| `daemon.sock`, `daemon.lock`, `daemon.log` | private | Daemon stopped | Unified Unix-socket transport daemon IPC (protocol `7`), lock, and logs |
| `site-cache.json` | `0o600` | Yes | Pages that needed a browser, by origin and first path segment |
| `search-state.json` | `0o600` | Yes | Search provider cooldowns, burst timestamps, and monthly request counts |
| `search-credits.json` | `0o600` | **Preserved** | Policy, grant identity, billing designation, reported balances, confirmed spend and unresolved reservations |
| `search-v2.active`, `search-pre-v2.backup.json` | `0o600` | **Preserved** | Format activation receipt and, on converted installations, a private copy of pre-upgrade budget and health data |
| `onboarding.json` | `0o600` | **Preserved** | Search-key onboarding decline state written by `pleb auth setup --decline` |
| `stats/YYYY-MM.json`, `stats/journal.jsonl`, `stats/config.json` | `0o700` / `0o600` | **Preserved** | Zero-PII daily usage ledger rollups and persistent stats configuration (`pleb stats reset` clears rollups) |
| `stats/failures.jsonl` | `0o600` | Yes | Bounded (200-entry) redacted recent-failure diagnostic log (`pleb stats --failures`; opt-out via `pleb stats config --failure-log off` or `PLEB_FAILURE_LOG=off`) |
| `history/` (`config.json`, `key.bin`, `meta.json`, `segments/`) | `0o700` / `0o600` | **Preserved** *(wipe via `--include-history`)* | Opt-in (`off` by default) segmented JSONL acquisition receipt store (`pleb history`; `pleb history clear` wipes segments) |
| `credentials.enc`, `credentials.json` | `0o600` | **Preserved** | Encrypted Keychain-backed vault (`credentials.enc`) and file-backed credentials (`credentials.json`); `vault-key` Keychain item is also preserved |
| `site-rules.json` | user-managed | **Preserved** | Optional local host-routing overlay merged over bundled `data/site-rules.json` |
| `cef/` | `0o700` | **Preserved** | Default install location for `pleb-renderer.app` / `pleb-renderer` |

---

## Exit Codes and Error Envelopes

| Exit Code | Meaning |
| :--- | :--- |
| `0` | Success |
| `1` | Generic operational, I/O, storage, heterogeneous all-failed batch error, or non-retryable TLS certificate failure (`kind: "transport"`, was `7` in `1.0.0`) |
| `2` | Blocked by origin (`403`/`429`/`503`, login/cookie wall), active anti-bot challenge, or `robots.txt` disallow (see `block_reason`) |
| `3` | Origin HTTP `4xx`/`5xx` error (including low-prose soft-`404` HTML pages) |
| `4` | Partial batch failure (some URLs succeeded and some failed) |
| `5` | Unsupported content (the file may be saved, see `saved_file`) or a failed download type, signature or completeness check |
| `6` | Usage, invalid or conflicting CLI flags/input, invalid URL, or invalid citation |
| `7` | Timeout or retryable network/transport failure |
| `8` | Integrity or digest mismatch (`--expect-sha256` / evidence blob), response/input size or budget limit exceeded, or unavailable/mismatched CEF or CDP renderer |
| `130` | Interactive TTY credential prompt interrupted (`SIGINT`/`SIGTERM`) |

When `--json` or `--jsonl` is passed, CLI errors are emitted on `stderr` as a single JSON object:

```json
{"error":"HTTP 404 error fetching https://example.com/missing","kind":"http_error","exit_code":3}
```

When an error is a block or challenge, `"block_reason"` is included on `stderr` (and on `BatchItemFailure`): `cloudflare_challenge`, `bot_challenge`, `edge_waf_block`, `origin_forbidden`, `login_wall`, `cookie_wall`, or `rate_limited`.

Evidence-specific error kinds are `budget_exceeded`, `integrity_mismatch`, `unsupported_schema_version`, `invalid_citation`, `not_found`, `incomplete_document`, `evidence_access_denied`, and `evidence_error`. Run `pleb evidence verify [collection]` offline to audit manifest schemas, snapshot records, projections, and blob SHA-256 digests (exit `0` when intact, `8` on integrity or schema failure).

---

## JSON Output Schemas

`pleb schema [operation]` prints the contract catalog without initializing runtime state. Use `all` (the default), `fetch`, `extract`, `search`, `crawl`, `map`, `evidence`, or `status`. Each MCP input, output, and error entry is a standalone Draft 2020-12 JSON Schema: input schemas reject unknown keys (`additionalProperties: false`), while output schemas stay additive-open for minor-version fields (with `FetchMetadataOutput` explicitly disallowing `content`). For MCP `2025-11-25` or `2025-06-18`, validate the JSON in `content[0].text` when a successful result carries page text, and `structuredContent` otherwise. For tool errors in older sessions, decode the JSON in `content[0].text` first.

For example, run `pleb schema fetch` for the single-fetch, metadata, batch, and staged-asset contracts. In document results, sizes and continuation offsets are in bytes, and `timing_ms` is in milliseconds.

### `FetchOutput` and `FetchMetadataOutput` (`pleb fetch --json`)

`final_url` identifies the page after rewrites and redirects. `representation_url` appears when the acquired source differs, such as for a Markdown mirror; structured MCP replies also emit optional `representation_note` advising citation of the canonical publisher URL (removed along with other document headers after discoveries are trimmed under the 64 KiB metadata cap). Passive `cdp_attach` uses status code `0`. The `acquired_sha256` digest covers the acquired bytes before decoding and projection. Optional `author` and `published_date` surface HTML `<meta>` and JSON-LD provenance when present. Check `content_outcome` and optional `warning` for partial, paywall-gated, or image-only results.

`--metadata-only` omits `content` and retains `content_bytes`. Pass a returned `next_offset` to `--offset` to continue a byte slice. Multiple section selectors can report per-selector matches in `sections`. Empty `resources`, `tools`, and `ui_gates` arrays are omitted.

### `BatchItemResult` (`pleb fetch --jsonl` and multi-URL `pleb fetch --json`)

Batch fetch returns an array with `--json` or one object per line with `--jsonl`. Use `ok` to distinguish fetch results from failures, which carry `kind` and `exit_code` and may include `block_reason`. Check `omitted: true` first. Compact JSONL omissions carry a zero-based input `index` and, for errors, `kind`. The fields `ok`, `truncated` and `url` appear when space permits.

### `ExtractOutput` (`pleb extract --json`)

Offline extraction follows the same projection and omission rules. It includes origin metadata when `--url` is supplied and hashes the raw input before charset decoding. An absent title is represented by `null`.

### `UiGateDescriptor` (entries in `ui_gates`)

A gate ID such as `g_01ab23cd` identifies a detected control. Each descriptor reports the gate kind, DOM presence, and gated item count. Labels and headings are optional, and `untrusted_content` is always true.

### `StagedAssetOutput` (`pleb fetch --stage --json`)

A staged result includes the absolute `staged_path`, the file size in bytes, the `acquired_sha256` digest of the staged bytes, the resolved MIME type when available, and fetch-and-stage timing. Staged files are named `<sha256>-<stem>.<ext>`, so the digest also identifies the file on disk.

### `ResourceDescriptor` (entries in `resources`)

Use a resource identifier such as `r_01ab23cd` with `--stage-resources`. Dimensions, when available, are `[width, height]` in pixels. Staging fields appear after staging.

### `SearchResponse` and `SearchResult` (`pleb search --json`)

Search returns ranked results and provider information. Posts on Facebook, Instagram, Pinterest, Reddit, Threads, TikTok and X rank behind other results that match the query, unless a site filter is set or the query names the platform. pleb asks each provider for at least 10 results, which costs the same as fewer, so other sources can replace those posts within your limit. Optional fields record provider fallback, alternate URLs, and extra snippets. Zero-valued timing, pacing, and duplicate counts are omitted.

### `StatusJson`, `DaemonStatusJson`, and `SearchProviderStatus`

`pleb status --json` reports the local transport, renderer, daemon, `page_cache`, and credential status. The daemon and auth status commands expose their respective status details. Provider cooldowns are in seconds.

### `CrawlResult`, `MapResult`, and Control Commands

Crawl returns pages and map returns discovered URLs. Both can report document leaves, traversal limits, and `failed_pages` when failures occur. See `pleb schema crawl` and `pleb schema map` for their exact shapes. Control commands such as `pleb setup --json` report the outcome of the requested action.

---

## Testing and Design Documents

### Optimized local builds

Use the optional `preview` profile when you need an optimized CLI during development.
It inherits the release settings and uses ThinLTO and eight codegen units for pleb
to speed up rebuilds at the cost of a larger executable.

```bash
cargo build --profile preview --features cronet --locked
./target/preview/pleb --version
```

Omit `--features cronet` for the default HTTP/1.1 transport. When testing the
daemon, use a separate `--state-dir` because the build ID does not distinguish
profiles. Keep the regular release profile for installation and packaging.

### Verification Commands

During development, select the test target as well as the test name. This keeps Cargo from linking unrelated integration binaries after a source change.

```bash
cargo test --features cronet --lib extract::focus
cargo test --features cronet --test arguments_tests acquisition_schema
cargo test --features cronet --test cli_tests documentation::
cargo test --features cronet --test transport_tests page_cache::
```

For grouped suites, pass the module name as the filter, including the trailing `::`.

| Integration target | Module filters |
| --- | --- |
| `transport_tests` | `auth_storage_state::`, `cdp::`, `egress_and_robots::`, `http1_conformance::`, `page_cache::` |
| `extract_tests` | `parser_fuzz_regression::`, `pdf_and_data::` |
| `mcp_and_cef_tests` | `cancellation::` |
| `cli_tests` | `cli::`, `documentation::`, `extract_cli::`, `mcp_and_setup::`, `schema::`, `stats::` |

With cargo-nextest installed, use the [verify profile](.config/nextest.toml) for a parallel pass across unit and integration tests. It runs the table scaling check alone and starts slow cases early. The explicit thread count overrides `NEXTEST_TEST_THREADS` for this run. Omit it to respect a local limit.

```bash
cargo nextest run --features cronet --profile verify --test-threads 6
```

Keep the standard Cargo checks before landing changes. The Cronet suite also runs the corpus and documentation checks. Use the standalone corpus command for the default transport build.

```bash
cargo fmt --check
cargo clippy --all-targets --features cronet -- -D warnings
cargo test --features cronet
cargo test --test corpus_evaluation
cargo test --features cronet --test unblock_canary_tests -- --ignored --nocapture  # opt-in live 403 canary
cargo test --test cef_protocol_tests -- --ignored  # opt-in live v6-meta CEF smoke test
```

### Corpus Evaluation and Hermetic Test Isolation

- **Extraction corpus**: `tests/corpus/` holds sanitized HTML, Markdown, feed, and transcript fixtures tagged as `"ratchet"` (must pass at `1.000`) or `"frontier"` (tracked open targets), verified together with binary magic-byte guards by `tests/corpus_evaluation.rs`.
- **Hermetic test boundaries**: Tests never touch `~/.pleb` or macOS Keychain. Each test allocates a short temporary state directory under `/tmp/pleb-t-<pid>-<seq>` (`0o700`, staying under the Unix `sun_path` socket length ceiling) and sets `PLEB_NO_HOME_CEF=1` and `PLEB_NO_KEYCHAIN=1`.

### Historical Design Specifications and Contribution Rules

The milestone specifications in `docs/` record point-in-time design history (earlier milestones include pre-rename names and older Keychain/protocol layouts). Always rely on this document, [llms-full.txt](llms-full.txt), [skills/pleb/SKILL.md](skills/pleb/SKILL.md), and `src/` for current runtime and CLI behavior:

- [AGENTS.md](AGENTS.md) — Repository engineering rules, host binary sync, iteration protocol, and non-regression gates.
- [docs/01-transport-daemon-and-batch-fetch.md](docs/01-transport-daemon-and-batch-fetch.md) — Historical Milestone 1–2 design specification.
- [docs/02-swarm-hillclimb-protocol.md](docs/02-swarm-hillclimb-protocol.md) — Corpus evaluation and swarm convergence protocol.
- [docs/03-structured-source-negotiation.md](docs/03-structured-source-negotiation.md) — Historical Milestone 3 design specification.
- [docs/04-resource-indexing-and-staging.md](docs/04-resource-indexing-and-staging.md) — Historical Milestone 4 design specification.
- [docs/05-multi-provider-search-and-auth.md](docs/05-multi-provider-search-and-auth.md) — Historical Milestone 5 design specification.
- [docs/06-agent-identity-webmcp-and-cdp-renderer.md](docs/06-agent-identity-webmcp-and-cdp-renderer.md) — Historical Milestone 6 design specification.
- [docs/07-ui-gated-disclosure-and-escalation.md](docs/07-ui-gated-disclosure-and-escalation.md) — Historical Milestone 7 design specification (UI-gated disclosure rescue, `ui_gates`, `pleb extract`, passive `--no-navigate`).
- [docs/08-declarative-reveal-scroll-and-dataset-indexing.md](docs/08-declarative-reveal-scroll-and-dataset-indexing.md) — Milestone 8 design specification (declarative `--reveal`, bounded `--scroll`, passive XHR `Dataset` indexing, CEF `v6-meta`).
- [docs/09-domain-pinned-storage-state-handoff.md](docs/09-domain-pinned-storage-state-handoff.md) — Milestone 9 design specification (domain-pinned `storageState.json` handoff, `AuthenticatedRuntime`, disposable CDP `BrowserContext` isolation).
- [docs/10-document-completeness-cache-and-mcp-ergonomics.md](docs/10-document-completeness-cache-and-mcp-ergonomics.md) — Milestone 10 design specification (supervised native PDF + structured data extraction, strictly anonymous RFC 9111 HTTP pagination cache, MCP batch `pleb_fetch` + confined offline `pleb_extract`, and Linux CEF parity).
- [docs/11-bounded-multipage-exploration.md](docs/11-bounded-multipage-exploration.md) — Milestone 11 design specification (bounded URL discovery and multi-page evidence extraction).
- [docs/12-prebuilt-distribution.md](docs/12-prebuilt-distribution.md) — Milestone 12 design specification (prebuilt Cronet archives and Homebrew distribution).
- [docs/13-openapi-operation-reader.md](docs/13-openapi-operation-reader.md) — Milestone 13 design specification (offline, bounded OpenAPI operation reading).
- [docs/14-machine-contracts-and-multi-projection.md](docs/14-machine-contracts-and-multi-projection.md) — Milestone 14 design specification for machine contracts, multi-section projection, batch requests, and negotiated MCP results.
- [docs/15-local-evidence-snapshots-and-citations.md](docs/15-local-evidence-snapshots-and-citations.md) — Milestone 15 design specification for local evidence snapshots and citations.
- [docs/16-typed-option-contract.md](docs/16-typed-option-contract.md) — Milestone 16 specification for typed CLI and MCP options.
- [docs/17-exact-evidence-passages-and-typed-refusals.md](docs/17-exact-evidence-passages-and-typed-refusals.md) — Milestone 17 specification for exact passage replay and typed public-capture refusals.

---

## License

MIT — Copyright (c) 2026 Memory Sync Hub LLC (forked from [wickproject/wick](https://github.com/wickproject/wick)). See [LICENSE](LICENSE).
