# pleb

Read a web page from your machine and return the passage your agent needs. When a cloud fetch gets a `403` or an empty page, `pleb` can try locally and use an optional browser for JavaScript. It reports active challenges so you can stop. Save a local snapshot when you need a verifiable citation.

`pleb` is a zero-telemetry CLI and stdio MCP server by Memory Sync Hub LLC, forked from [wickproject/wick](https://github.com/wickproject/wick).

## Install and Harness Setup

Choose one installation route. You can read a page without registering hooks, adding search keys or installing a renderer.

| Route | What you get |
| --- | --- |
| `brew install MeSH-Inc/tap/pleb` or a [verified release archive](README-FULL.md#distribution-and-packaging) | Chromium 154 Cronet with Chrome TLS, HTTP/2 and QUIC on Apple Silicon and Linux x86_64 or aarch64 |
| `cargo install pleb --version '=1.0.0-rc.8' --locked` | Rust HTTP/1.1 with rustls and session cookies. No Chrome TLS. Intel Macs use a source build |
| [Build rc.8 from this checkout](README-FULL.md#installation-and-runtime-setup) | Download the pinned Cronet library for your platform, then run `cargo install --path . --features cronet --locked` |

Read a page, then try a literal check on a small offline example.

```bash
pleb fetch https://example.com --focus "Example Domain"
printf '%s\n' '<main><h1>Train times</h1><p>The last train leaves at 22:40.</p></main>' | pleb extract --find 'last train' --json
```

The second command should report `find_result.total_matches` of 1. To check for absence, change the query to `first train`. Only a true `find_result.certified_absent` confirms absence in the checked extraction scope. A missed excerpt or an incomplete page leaves the question open.

Run `pleb status --json` to inspect `cronet_enabled` and renderer availability. For a JavaScript shell, see [optional CEF and CDP setup](README-FULL.md#transport-and-rendering). For a bot challenge, stop.

### Optional agent setup

`pleb setup` registers MCP, installs the bundled skill and redirects Claude Code WebFetch by default. Use `pleb setup --hooks fallback` to intervene on errors, `pleb setup --hooks none` to skip the hook or `pleb setup --remove` to undo registration.

```bash
# DuckDuckGo works without a key. To enable another provider, run
pleb auth setup

# An installing agent can check `search_onboarding` in `pleb setup --json` and offer either choice
pleb auth setup --providers brave,tavily --dialog   # secure-input dialog; the agent never sees the key
pleb auth setup --decline                           # no keys; agents stop offering
```

See [Installation and Runtime Setup](README-FULL.md#installation-and-runtime-setup) for prerequisites and verification. `pleb` never phones home for version checks. Upgrade explicitly via Homebrew (`brew upgrade pleb`), Cargo (`cargo install pleb --locked` for stable releases, specify `--version` for a candidate), or `git pull && cargo install --path . --features cronet --locked` (see [Upgrading](README-FULL.md#upgrading)).

`pleb mcp` exposes seven tools (`pleb_fetch`, `pleb_search`, `pleb_crawl`, `pleb_map`, `pleb_extract`, `pleb_evidence`, and `pleb_status`) in a `tools/list` catalog under 12,288 bytes, or a compact three-tool surface (`pleb_fetch`, `pleb_search`, `pleb_status`) under 4,096 bytes with `pleb mcp --profile core`. All tools carry MCP annotations. `pleb_evidence` can modify or delete snapshots when granted write access.

For a question that needs a source passage, `pleb_search` accepts `read_bytes` on structured MCP clients. Send `{"query":"refund window v3.2","site":"example.org/manual","limit":2,"read_bytes":1600}` to search and read up to two public pages in one call. Check each passage against its URL, digest and edition. Omit `read_bytes` for links and snippets.

If your MCP client reads `structuredContent`, pass `"compact": true` on fetch, extract, crawl, map or search to skip repeated prose. For a 2,000-token budget with 500 saved for follow-up, pass `"max_tokens": 2000, "reserve_tokens": 500` instead. The resulting 1,500-token cap covers the entire JSON-RPC tool reply. See [compact MCP replies](README-FULL.md#compact-mcp-replies) for evidence fields and over-budget behavior.

Plain fetch output identifies automatic Markdown mirrors and negotiated Markdown on stderr. Use `--source literal` for live HTML and UI gates. CLI JSON errors include a recovery `hint`. An ordinary HTTP 429 can report `rate_limited`. Stop and respect the site's retry interval. Active verification pages report `bot_challenge` and receive no retry.

## Quick Start

```bash
# Fall back only when built-in WebFetch errors (--hooks fallback), or inspect readiness and usage
pleb setup --hooks fallback
pleb status
pleb stats

# Fetch as clean Markdown (auto-escalates 403/JS shells to CEF/CDP; extracts HTML, PDF, JSON/NDJSON/CSV, feeds, and transcripts)
pleb fetch https://example.com
pleb fetch --render cronet --reveal tabs --focus "rate limit retry" https://docs.example.com/api
pleb fetch --section "Page 2" https://example.com/spec.pdf

# Optional local OCR and form reader on Unix. Set the absolute path to a trusted installation.
PDF_ENGINE="$HOME/apps/thepdfproblem/pdf-engine" PDF_ENGINE_QUEUE="$HOME/apps/thepdfproblem/.state/ocr" pleb extract --json --find "Total" invoice.pdf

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

**Find a primary source.** Start with `pleb search -n 3 "question"`. Add `--site docs.example.org/api` when you know the publisher and path. SearXNG applies that filter before counting results from its returned page. Check the selected page’s final URL, edition and supporting passage before citing.

For a known site, try `pleb map https://docs.example.org --focus "submit_job v5.1" -n 3 --max-attempts 1`, then inspect the leading candidates. To read the seed and one linked page directly, use `pleb crawl https://docs.example.org --focus "submit_job v5.1" --depth 1 --max-pages 2 --max-attempts 2`. MCP accepts `focus` on both `pleb_map` and `pleb_crawl`.

**When editions compete**, start with `pleb map URL --focus 'Refund window v3.2' -n 2 --max-attempts 1 --json`. If `focus_tie` reports two candidates, fetch both with the same focus. A one-call alternative is `pleb crawl URL --focus 'Refund window v3.2' --depth 1 --max-pages 3 --max-attempts 3 --json`. Check each page’s heading, rule and exceptions together. If the same edition gives conflicting answers, preserve both sources and report the conflict.

OpenAPI 3.x and Swagger 2.0 JSON render as operation sections with parameters, request bodies, response schemas, and an index. Use `--section "GET /pets"` to read one operation.

Use `pleb schema [operation]` to print the Draft 2020-12 contracts for MCP inputs, CLI JSON and JSONL outputs, and errors offline.

`--focus` selects relevant sections even on short pages and reports misses. Exact identifiers and contiguous phrases take priority. For exact whole-document phrase presence/absence checks on the CLI, use `--find <QUERY>` (reports `certified_absent` only on complete extractions and auto-expands a single matching section). Use `--resources manifest --metadata-only` for a plain resource listing. Raw downloads reject `--max-bytes`. Use `--raw -o <path>` to save the response intact.

For a known term, start with `--focus 'connect_pool v2.4' --max-bytes 4000`. For unfamiliar documents, use `--outline --max-bytes 2000 --json`, then copy the selector inside `[#3]` into `--section '#3' --max-bytes 8192 --expect-sha256 DIGEST`. Take the digest from `acquired_sha256`. MCP uses `outline=true`, then `sections=["#3"]` and `expected_sha256` in a separate call. Remove focus before an outline, section or offset read.

If a section is truncated before the passage you need, try a distinctive literal from the question. For example, make a separate request with `--find 'connect_pool'` and the same `--expect-sha256 DIGEST` (MCP `find` and `expected_sha256`). On `digest_mismatch`, discard the old section selectors. Fetch a fresh outline, choose the section again and pin its new `acquired_sha256`.

A raw download can contain a login page. Before importing it as evidence, check the parsed response and compare the file's SHA-256 with the acquisition digest. A local import records the bytes you supplied, without independently authenticating their remote origin.

`content_outcome` describes acquisition. On focused reads `focus_outcome` describes retrieval. For unquoted questions, ranking favors related statements over sections that only repeat or rephrase the question. For some English count and duration questions, ranking can match “can be renewed” to a renewal limit or “borrow” to a loan period. The subject and units must fit. A question in the document can help identify an unnamed subject when only one plausible rule fits. Check the surrounding scope before citing it. The original text and citation offsets stay intact. `ranked` means relevant content was selected, `no_match` can return a prefix, and `missing_literal` warns that a requested identifier, version or double-quoted phrase was absent from the excerpt. Verify the passage before citing it.

For recognized English measurement and expiry questions, structured Markdown reads can also return `focus_support`. Its `spans` follow the order of the question's one or two clauses. Each is a half-open UTF-8 byte range in the returned body or `null` for a fact without a witness. The `status` is `supported` when all clauses have evidence, `partial` when only one of two does, and `unresolved` when neither does. For “How many books can I renew and who is exempt?”, a renewal count alone gives `partial`. A due date alone gives `unresolved`. Only relevant claims can trigger peer warnings on assessed pages. Check surrounding conditions and edition warnings even on supported pages. A missing field means unassessed. A missing witness never certifies absence, and two supported pages can still disagree.

Duration questions can depend on the action and location. “How long can I hold a workspace?” looks for a booking period. “When does my workspace hold expire?” and “How long can I hold a workspace before confirming?” ask about a pending hold. “How long can I take a tablet home?” can match a tablet loan period unless the rule restricts use to the premises. A loan period alone cannot establish permission to take the device home. Ambiguous wording such as “How long is a workspace held?” can leave the fact unresolved. These checks use the retrieved text and preserve the original search query.

For a query naming one version or date, `edition_conflict` warns when the page title or leading level-one Markdown heading names a different edition. An explicit version line immediately under that heading, such as `Edition v3.1`, also counts. Check the printed label and rule together. Publication metadata and references to another edition cannot establish which rules apply.

**Check for disagreements.** Run `pleb fetch URL1 URL2 --focus 'Report policy' --json` or a focused crawl. A `claim_conflict` points to one possible disagreement. When several qualify, shared focus terms in the statements and then their headings help select the pair. An explicit exception can qualify a statement inline, in the next paragraph or under an Exceptions heading. `peer_index` is the zero-based result position including failed batch requests or the crawl seed. `span` and `peer_span` are UTF-8 byte ranges `[start, end)` in the two returned bodies. Read both statements and their surrounding conditions before citing either source. Keep the final URLs and digests. Streaming `--jsonl` skips peer checks. A missing flag does not imply agreement.

**Compare sources under one budget.** Run `pleb fetch URL1 URL2 --focus 'method version error' --max-bytes 1600 --jsonl`. The cap applies to each URL. Count the whole response, including metadata, and reserve room for one follow-up. Keep the claim and its exception tied to the same source and method.

For a public Markdown excerpt with `missing_literal`, `focus_section` can identify a unique heading for an omitted literal. Copy the selector exactly, including leading zeros. Reopen that row with `pleb fetch URL --section '#5' --expect-sha256 DIGEST --max-bytes 1800 --json`, substituting its selector and `acquired_sha256`. Keep the same scope and verify the final URL, section match and passage before citing. MCP takes per-item `focus` and `max_bytes` in `requests`, then a separate single-URL call with `sections` and `expected_sha256`. The hint triggers no requests. A missing hint does not establish absence.

Plain single-URL `pleb fetch` defaults to 32 KiB (32,768 bytes) on stdout, including one URL on stdin and `--no-navigate`. Continue from `Next-Offset` with `--offset <N>`, set `--max-bytes <N>`, or use `--scope full`. This default excludes `--json`, `--jsonl`, `--raw`, `-o`, `--focus`, `--find`, `--section`, `--outline`, and `--metadata-only`. It does not apply to `pleb extract` or MCP.

Multi-URL plain batches default to 32 KiB total on stdout (including headers), and `--jsonl` batches default to a 32 KiB content budget (including JSON escaping) while still emitting one compact omitted record per remaining input after the budget is exhausted. Explicit `--scope full` disables this default. Explicit `--max-bytes` limits each URL separately. Fetch a truncated URL on its own to read more. Use `--max-entries <N>` with `pleb fetch` or `pleb extract` for RSS, Atom and JSON Feed digests (default 50). Byte limits keep whole entries.

Capture and import preview up to 50 units. List stored handles offline with `pleb evidence outline audit/ev_0123456789abcdef --offset 50 --limit 50`. Add `--json` for structured output.

See [Command Reference](README-FULL.md#command-reference) for global flags, `pleb mcp`, `pleb hook claude-webfetch`, `pleb auth`, and batch formats.

## Local Evidence Snapshots and Citations

For a file you are authorized to save, run `pleb fetch URL --raw -o data.csv --expect-content-type text/csv --json`. Check the receipt’s `final_url` and use its `acquired_sha256` as `DIGEST`. Read offline with `pleb extract data.csv --expect-sha256 DIGEST --find 'Pine'` or [import the same bytes for citation](README-FULL.md#cite-a-saved-file).

The CLI accepts `--expect-sha256` (alias `--expected-sha256`) on `fetch`, `extract`, `evidence capture` and `evidence import`. Plain `pleb evidence read --verify-blob` reports successful verification on stderr.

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

The full corpus evaluation covers `200` contracts (`193` on-disk fixtures and `7` inline scorecard cases). Detected login and cookie walls stop with exit code `2` and no browser retry. [Fallback recovery checks](bench/task_eval/README.md#fallback-recovery) cover partially loaded pages and static controls. Active CAPTCHA and bot challenges fail fast with exit code `2`, a typed `block_reason`, and zero evasion scripts. [Corpus evaluation](tests/corpus_evaluation.rs) · [Benchmark methodology](README-FULL.md#benchmarks) · [Comparison with alternatives](README-FULL.md#comparison-with-alternatives)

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
