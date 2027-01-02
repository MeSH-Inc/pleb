# Changelog

All notable changes to `pleb` are documented in this file.

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Release dates use `YYYY-MM-DD` from each annotated git tag (`v*`). Pre-`1.0` releases (`0.1.0`–`0.10.0`) changed CLI, schema, and storage contracts without compatibility guarantees. Starting with `1.0.0`, `pleb` adheres to binary-first [Semantic Versioning](https://semver.org/spec/v2.0.0.html) as defined in [STABILITY.md](STABILITY.md).

## [Unreleased]

### Fixed

- **Locks end as soon as their work is done.** If pleb started another program at the same moment, a finished lock could stay held for an instant. Changing search credits, starting the daemon, rendering in CEF or `pleb session clear` could then report that something was still in use.

## [1.2.2] - 2027-01-02

**Upgrading from `1.2.1` to `1.2.2`:**

- **No CEF renderer rebuild required.** The renderer is unchanged since `1.2.1`.
- **No durable state migration required.** Credits, caches, credentials, site rules and saved evidence carry forward unchanged. Cached pages with the wrong anchor are corrected as they are read.
- **If you go back to `1.2.1`,** its `pleb stats` can leave out recent Exa searches. They are kept, and `1.2.2` counts them again.

### Added

- **Passive Exa `costDollars` tracking in `pleb stats`.** Exa search responses now capture the provider-reported `costDollars.total` (bounded micro-USD) into the local usage ledger (`reported_cost_micro_usd`, `reported_cost_requests`), expose exact `reported_usd` on `pleb stats --json`, use exact reported spend in `estimated_usd`, and label fully-reported Exa windows as `reported` in human output.

### Changed

- **Adaptive usage-endpoint refresh cadence with rollover caps.** Tavily and Firecrawl usage probes now scale by headroom: `1h` when healthy (`> 20%` left and on pace), `15m` when low (`<= 20%` left or over pace), and `6h` when exhausted (`0` left), capped at `cycle_end_epoch_secs` (or `00:00 UTC` on the 1st of the next month for undated exhausted providers) so rollovers are picked up on the first search after reset without retry storms if the usage endpoint is unavailable.
- **Persistent Cronet uses `HTTP_CACHE_MODE_DISK_NO_HTTP`.** Keeps QUIC/HSTS/server-info persistence on disk without duplicating `page-cache/` into Cronet's HTTP body disk cache, and marks transient `ERR_CACHE_WRITE_FAILURE` (`-401`) retryable.
- **Session-private CEF digest buffer admits `Set-Cookie` renders**, matching plain HTTP's session-private reuse rule for `expected_sha256` follow-ups while keeping `Set-Cookie` excluded from cross-request in-flight coalescing, shared daemon buffers, disk `page-cache/`, and public evidence.
- **MCP `tools/list` omits `"cdp"` from `pleb_fetch`'s `render` enum when no CDP URL is configured** (and shortens the Core `render` description to `"cef if JS"`), preventing futile `render: "cdp"` attempts.
- **Repeated host timeouts in MCP sessions advise pivoting.** On the 2nd+ timeout for the same host in one MCP session, `pleb_fetch` replaces the generic retry hint with advice to pivot to another source.
- **Clearer search 4xx and pending-credit diagnostics.** `HTTP 400`/`404`/`422` search rejections now surface a bounded, sanitized provider error message when present, and pending-credit errors when replacing/clearing a budget now name the exact `pleb auth budget <provider> --pending` and `--resolve` commands.
- **Searching JSON with numbers such as `1.0e4` takes less memory and time.** `find` and numeric `focus` rewrote such a document and parsed it twice. On a 4 MB array, peak memory fell from 187 to 95 MiB and the command took about 31 ms less.
- **Search hits on one page parse it once.** On a page of 1,024 paragraphs, reading four found anchors takes about 5 ms less, and 16 ms less when two of the four are missing. Peak memory rises by about 0.6 MiB.
- **Saving a PDF as evidence with `--max-bytes` starts one PDF worker instead of two**, which saves about 6 to 8 ms.

### Fixed

- **Search reads of several sections of one page report the right address.** When results pointed at different anchors of the same page, every read after the first gave the first result's anchor in `final_url`. Reads from a Markdown mirror also lost the page's title, author and date. Each read now matches a separate fetch of its URL.
- **Reused pages report the requested anchor.** A page read again from the page cache, from memory or through the daemon, or shared by reads at the same time, gave the anchor of the earlier request in `final_url`. Pages that were already stored are corrected too. With `--robots respect`, pages first read with an anchor are now reused for `expected_sha256` instead of fetched again.
- **Redirects keep the requested anchor.** When a page moved and the new address had no anchor of its own, builds without Cronet and signed requests reported `final_url` without the anchor that was asked for.

## [1.2.1] - 2026-12-31

**Upgrading from `1.2.0` to `1.2.1`:**

- **No CEF renderer rebuild required.** Renderers from `1.1.0` and `1.2.0` keep working. Without a rebuild, `--wait-for-selector` on a PDF still uses up its whole wait in CEF. To end it at once, run `pleb daemon stop || true`, then `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force`.
- **No durable state migration required.** Credits, caches, credentials, site rules and saved evidence carry forward unchanged.
- **New staged files have longer names:** `<sha256>-<stem>.<ext>`. Files that are already in `<state_dir>/artifacts/` keep their names until they are evicted. Scripts should take the path from the output.

### Added

- **Files pleb cannot read are saved.** `pleb fetch`, the reads of `pleb search` and their MCP tools save an unsupported file, such as an Office document or an image, or an unreadable PDF in `<state_dir>/artifacts/`. The read still fails with `unsupported_content_type` and exit `5`, and the error names the file in `saved_file` (`path`, `content_type`, `byte_count`, `acquired_sha256`). Not saved: files from credentialed requests or URLs, from responses that set cookies or are `private` or `no-store`, and from crawls.
- **Staged files report their digest.** `pleb fetch --stage --json` has `acquired_sha256`, and so do staged entries in `resources`.

### Changed

- **Staged files are named `<sha256>-<stem>.<ext>`**, with the whole SHA-256 digest. Office, OpenDocument, EPUB and ZIP files keep their extension instead of `.bin`.
- **Errors in MCP sessions advise what the model can do there.** They named command line options and commands such as `pleb map` and `--stage`.

- **`find` takes up to 16 phrases in one read** (was 8).
- **`sections` can be combined with `find`.** The reply holds the sections, then the matches in the whole document under `## Matches`. `find_result` counts matches and certifies absence for the whole document, as always. Within `max_bytes`, long sections leave the matches half of it.
- **`pleb search --focus` works on its own** and reads 2,000 bytes per hit. It used to need `--read-bytes`. Like it, `--focus` allows at most 10 hits.

### Fixed

- **PDFs opened in a browser are read as PDFs.** With `render: cef` or `cdp`, a PDF came back as the browser's empty viewer page, marked complete, and `find` could certify phrases as absent that the document contains. pleb now reads the PDF itself over the network. If the server refuses that request, the read fails instead. This includes PDFs that a page opens by script, and the reply names the address of the PDF.
- **Waiting for a selector ends when the browser shows a PDF.** `--wait-for-selector` or a site rule used up the whole wait. For CEF this needs a rebuilt renderer.
- **Attaching to a tab that shows a PDF** fails with `unsupported_content_type` and exit `5`, and says to fetch the address of the PDF. It was a `transport` error with exit `1`.
- **Reading a PDF no longer makes pleb forget that a site needs a browser.**
- **Rendered pages with very long redirect addresses** no longer fail because of the size of their cache record.
- **Rendered pages are reused with the daemon too.** Follow-up reads with `expected_sha256` in one MCP session rendered the page again and often failed with a digest mismatch, because the daemon dropped the renderer's record of `no-store` and cookies.
- **PDFs that open without a password are read**, although they are encrypted to restrict editing. PDFs that need a password still exit with `5`.

## [1.2.0] - 2026-12-31

**Upgrading from `1.1.0` to `1.2.0`:**

- **No CEF renderer rebuild required from `1.1.0`.** The CEF capability remains `lifecycle-v2` (`v6-meta`). Users upgrading directly from `1.0.0` (or earlier) still need to stop the daemon and run `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force`.
- **No durable state migration required.** `search-credits.json`, `site-cache.json` (`v2`), `page-cache/` (`v7`), `credentials.enc`, and `site-rules.json` (`version <= 1`) carry forward unchanged, and saved evidence from extractor epochs `2` to `10` replays byte for byte.
- **Disposable caches:** `search-cache` advances from `v5` to `v6`, extractor epoch advances from `10` to `11` (`pleb-extract-e11`), and discovered docs indexes are stored under disposable `docs-index-cache/` (cleared by `pleb session clear`).

### Added

- **Fragment window-starts and multi-anchor search-read grouping.** Fetching URLs with HTML `#anchor` targets, Markdown heading slugs, PDF `#page=N` (via exact `page_starts`), or raw forge `#L10` / `#L10-L20` line ranges starts bounded reads at the target section, page, or line while preserving document-absolute `next_offset` pagination and reporting optional `fragment_matched`. Landmark wrappers (`#top`, `#main`, `#content`), piped stdout, and `evidence capture`/`import` retain full-document delivery, and token-shaped fragments are never echoed in warnings. `pleb search --read-bytes` groups multiple anchored results from the same URL into one HTTP request while keeping `no_cache` and `SourceMode::Literal` intact.
- **Universal deep-object JSON distillation, CLI `--fields`, and escalation-only SPA API / Stack Overflow feed shortcuts.** Large JSON objects emit a branch-capped summary (`write_json_object`) with `--section <key>` drill-down; CLI `fetch` and `extract` accept `--fields` dot-path projection with bounded node traversal and `omitted_fields` reporting that survives tight `--max-bytes` limits. Empty SPA shells on `crates.io` (`max_stable_version`), `osv.dev` (correlated multi-package/multi-range tables), and `npmjs.com` (scoped `@scope/pkg`) escalate to official structured JSON APIs before CEF with honest `representation_note` and `ALTERNATE_SUBSET` provenance without replacing working SSR HTML. Stack Overflow question URLs rewrite to `/feeds/question/<id>` to avoid Cloudflare challenges while skipping `#<answer_id>` fragments.
- **Site-native docs-index discovery, passive `fetch` flywheel, and cached-only `search --site` RRF fusion.** `pleb map` discovers Sphinx `searchindex.js`, MkDocs `search/search_index.json`, curated `/llms.txt`, and Rustdoc `all.html` (reporting optional `from_docs_index` and `docs_index_format`). Ordinary public `pleb fetch` passively records generator hints at zero extra network cost. Cached or conditionally revalidatable indexes in `docs-index-cache/` (reusing `PageCache` `O_NOFOLLOW`, `0o700`/`0o600`, `.gen` CAS fencing, `CustodyAdmission`, and `304` revalidation) fuse into automatic `pleb search --site` via `fuse_rrf` (reporting optional `site_source`, performing zero cold probes on unknown hosts, respecting CLI `--no-site-index`, and refusing `no-store` derivatives in `search-cache` `v6`). `McpProfile::Core` stays at `4,055 B` (`0 B` added).
- **Arch Linux and CachyOS `pleb-bin` packaging recipe** under `packaging/arch/pleb-bin/` with offline verification via `scripts/test-arch-package.sh`.

### Changed

- **Faster build-ID hashing** in `build.rs` via an optimized tokenizer.
- **New disposable cache versions and extractor epoch:** `search-cache` `v6`, `docs-index-cache/`, and extractor epoch `11` (`pleb-extract-e11`). Saved evidence from epochs `2` to `10` replays byte for byte.

### Fixed

- **Custody and `site-rules.json` hardening:** `evidence capture` ignores local `site-rules.json` `rewrite_host`; `SiteRules` rejects symlinks, files over `256 KiB`, and shared public suffixes (`github.io`) while merging per-field; `is_mirror_representation()` and `feed_rewrite` `ALTERNATE_SUBSET` prevent false `certified_absent: true` claims on partial feeds.
- **Curated `/llms.txt` ranking in `pleb map --focus`:** `DocsIndexFormat::LlmsTxt` entries are scored on the same `LinkFocus` term-match scale as sitemap and HTML links so sparse product hubs (such as `/<product>/llms.txt` indexes) do not crowd out exact multi-term `sitemap.xml` matches under tight `--limit` budgets.

## [1.1.0] - 2026-12-31

**Upgrading from `1.0.0` to `1.1.0`:**

- **Rebuild the CEF renderer.** The new renderer capability is `lifecycle-v2`, and `1.0.0` renderers do not have it. Stop the daemon (`pleb daemon stop || true`) and run `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force`. `1.0.0` refuses the new renderer in turn, so after a rollback run the installer of `1.0.0` with `--force`.
- **TLS certificate errors exit with `1`, not `7`.** `STABILITY.md` keeps `7` for timeouts and transport errors that are worth a retry.
- **With a Parallel key or budget, upgrade everything that shares a state directory together.** `1.0.0` rejects a `search-credits.json` with a Parallel entry (`unknown or unmetered budget provider`) in `auth budget`, `auth status` and automatic or free-only search; `--provider searxng` still works. It also rejects a `PLEB_CREDENTIALS` bundle with a Parallel key. Before a rollback, keep a private backup of `search-credits.json`.

### Added

- **Parallel.ai as a search provider**, with a credit budget. Search metadata now has `estimated_credits` (`0` for cached results) and, when a `limit` above `10` costs more than one credit tier, a `surcharge_warning`. The limit itself is not changed.
- **Follow-up reads without another request, also without a daemon.** `pleb mcp` and `--no-daemon` sessions keep up to 8 recent pages (32 MiB in all, 20 MiB each) in memory for 300 seconds. Reads with `expected_sha256`, such as `sections`, `find`, `offset` or `outline`, are answered from there, under the requested or the final URL. This includes large PDFs and anonymous CEF pages. Identical anonymous reads at the same time share one request. Not reused: pages with `Cache-Control: no-store`, incomplete pages, CDP pages, reads with `no_cache` or credentials, and CEF pages that set cookies or are read with `public_only`. Other pages that set cookies are neither shared between simultaneous reads nor kept by the daemon. Robots and URL rules are checked as always. Nothing is written to disk, and `pleb session clear` empties the buffer.
- **More in the core MCP profile.** `pleb_fetch` takes `render` (`auto`, `cronet`, `cef`, `cdp`) and `urls`, up to 10 public pages in one call without JavaScript. Its descriptions explain `outline` with `find`, reuse with `expected_sha256` and which URL to cite. The catalog stays below 4,096 bytes.
- **Text in open shadow roots.** CEF and CDP pages now include shadow roots that scripts attached, as `<template shadowrootmode="open">` (up to 512 of them, 12 inside each other, within the page size limit), and CEF waits until they have content. `<slot>` elements get the content that belongs in them. A component's IDs and styles stay within it: what its styles hide counts as hidden, and the styles of the page do not reach into it. In a browser, pleb asks for the outcome of the styles. Without one, it reads simple selectors, and what others may show again is shown.
- **Paywalls and other walls are named.** Pages that declare paid access and show only a teaser (up to 24,000 bytes) are marked as cut off by a paywall, and so are their Markdown mirrors. Articles that only quote or discuss paywalls are not. Blocked pages come with a hint on what to try next, and the session remembers which hosts blocked it. Failed pages in a crawl have a `block_reason`, and search snippets used in place of a page have `origin_verified: false`.
- **`outline` together with `find`** in one CLI or MCP read. Combinations that contradict each other, such as `sections` with `find`, are still rejected.
- **A note when the text comes from another address than the page**, such as a Markdown mirror: `Representation: <url> (cite canonical URL)` in the CLI and in MCP text, `representation_note` in structured MCP replies.
- **A warning about repeated searches.** From the fifth uncached search for the same host or the same words in an MCP session, the reply suggests what to do instead. The `site` parameter and `site:` in the query count as the same.

### Changed

- **TLS certificate errors are final.** Cronet, HTTP/1.1 and CEF report them as `tls_certificate`, with a hint if an intermediate certificate is missing. There is no retry, no fallback to another transport and no hidden download of certificates.
- **CEF pages are done sooner.** Without reveal, scrolling or a selector, CEF waits at most 8 seconds after loading (was 12) and 4.5 seconds for scripts (was 8). Old and third-party requests, changes that cannot be seen and endless small changes no longer hold a page up. Empty or `aria-busy` main content still does.
- **Pages without their content are recognized more often**: headers and footers around empty custom elements, `aria-busy` skeletons and templates that were not filled in. `auto` then goes on to a browser, and so does `--find` when it finds nothing on such a page.
- **Search results say more.** The main snippet has up to 1,400 characters (was 500), is cleaned more strictly, and results that are images are marked. MCP sessions with a search provider, or that declined one, are no longer told to check the status first.
- **Tables and PDF text.** Lists and line breaks inside cells of Markdown tables come out as text. In PDFs, wrapped row labels are put back together, raised letters in formulas are kept (`2ⁿ`), and footnote numbers stay with their word.
- **`daemon_buffer` in the history now means reused from memory**, by the daemon or within the session. Records and JSON keep the name, so `1.0.0` can read them. The text output of `pleb history` says `Memory`.
- **New cache versions**: `search-cache` `v5`, `page-cache` `v7` and extractor epoch `10` (`pleb-extract-e10`). Saved evidence from epochs `2` to `9` replays byte for byte as before.

### Fixed

- **Hidden text on very deep pages.** Near the limit of 512 levels, pleb knew only some of the ways to hide text. Text hidden by the page's stylesheet or by classes such as `screen-reader-text` came out, and inside many elements with `style` or `role`, any hidden text did. The same rules now hold at every depth.
- **`aria-hidden` written as `TRUE` or with spaces** now hides cells and rows of ARIA tables in the `full` scope too.
- **No page gets deeper than 512 levels.** The depth of an element was noted when it was added, but the parser moves elements later, so `<b>` around nine `<div>`, 5,000 times, got 15,002 levels deep. What is too deep is now moved up once the page is read. Text keeps its order, except around hidden elements, menus, buttons and the like, whose text stays in them.
- **Text that only wide screens show is no longer lost.** Names such as `md:block` are written `.md\:block` in a stylesheet, and pleb did not read such rules, so `hidden md:block` stayed hidden. Where the stylesheet is not in the page, pleb goes by the class names. It now also knows `min-[900px]:flex`, `@md:block`, a site's own names such as `desktop:block`, and `d-none lg:d-flex`, and the class for the widest screen decides: `hidden md:block xl:hidden` is hidden. On 159 real sites, 128 elements were taken for hidden that Chromium shows, now 26.
- **Stylesheets are read to the end**, up to 2 MB (was 128 KB) and 16,384 rules (was 512). What shows an element again on wide screens is usually at the end. More panels that a page closes are now left out for the same reason.
- **Closed answers inside a named region are found.** If a button names a box that is visible itself, but all of its text is in a closed box, the gate now says that the answer is in the page, and `--reveal` shows it.
- **Pages with many open elements are read in linear time.** 1 MB of `<div>,` took a minute, and `<ul><li><p>a` over and over was not done after 25 seconds. Both now take about a second.
- **Pages with many skip links are read in linear time.** 4,000 `Skip to …` links in one box took two seconds, and twice as many took four times that.
- **Hang on a comma inside nested `@media` brackets**, such as `@media ((min-width: 1px), print)`. Such a condition now counts as unknown, and its rules are not applied.
- **Crash on an encoding declaration without a value**, such as `<meta http-equiv="Content-Type" content="text/html; charset">`. `pleb extract` exited with `101`. `html5ever` is now `0.40.1`.
- **Selectors with a path (`"Parent > Child"`)**, as `--find` and `--focus` print them, now work in `--sections`. Headings that contain ` > ` themselves still come first.
- **Code keeps its indentation in `--format text`**, as it already did in Markdown.
- **Swapped letters and lost spaces in some PDFs.** Word spacing was also applied to two-byte character codes, which turned `G-SIB’s` into `-SGIB’s`.

## [1.0.0] - 2026-12-28

This is the first stable release of pleb. The [1.x compatibility policy](STABILITY.md) covers the CLI, JSON and JSONL responses, MCP, durable state and `cite:` citations. The Rust library remains internal.

- Agents can reopen a section or a structured table row using its document digest and replay citations against the saved evidence.
- Known provider allowances are reserved before automatic search. Free-only routing requires both a known balance and confirmed free status for metered providers.
- The runtime and protocol definitions match rc.19. Existing rc.18 and rc.19 ledgers and `egress-v2` renderers carry forward.

Before metered search, run `pleb session migrate --json`. For `ready` or `resume`, stop all writers, back up the state directory privately and follow the [coordinated upgrade guide](docs/32-migration-0x-to-1.0.md). A `fresh` or `current` result needs no conversion.

## [1.0.0-rc.19] - 2026-12-28

### Changed

- Plain Markdown can hide a spanning cell or a header assignment. Fetch, extract and saved evidence reads now warn separately from the quoted bytes. Use `--structure tables`, then read a row with the same digest or saved document citation.
- A public `ranked` focus result that shows only the title can now suggest its sole collapsed child through `focus_section`. Reopen that selector once with the original digest. Check the claim and exclusions before answering.
- Search guidance now calls out publisher, printed edition and truncation. The offline contracts exercise copied passages, competing editions and clipped exceptions in both result orders. These checks keep the existing ranking and request limits.

The rc.18 credit ledger, saved evidence format and `egress-v2` renderer carry forward. Users coming from earlier versions should follow the [migration guide](docs/32-migration-0x-to-1.0.md).

## [1.0.0-rc.18] - 2026-12-28

The [pre-GA contract](STABILITY.md) is frozen at `84c7280` following the [qualification record](https://github.com/MeSH-Inc/pleb/blob/main/docs/77-architecture-qualification.md). Before metered search, run `pleb session migrate --json`. For `ready` or `resume`, stop all writers including MCP servers and the daemon, make a private backup and upgrade every writer sharing the directory. Follow [the migration guide](docs/32-migration-0x-to-1.0.md) before confirming the migration. A fresh or current directory needs no conversion.

If you use CEF, stop the daemon and rerun `bash scripts/install-cef-mac.sh` or `bash scripts/install-cef-linux.sh` from this release. The renderer now requires `egress-v2` for the updated destination policy. Older builds are rejected before they receive a URL.

### Added

- Inspect supported table rows with `--structure tables` and `--structure 1:3` in fetch, extract and evidence read, or `structure` in MCP. New snapshots preserve header relationships, spans and exact projection ranges. Earlier snapshots retain byte-identical replay.
- Review unresolved spending using `pleb auth budget PROVIDER --pending`. Use `pleb session migrate --json` to preview an upgrade and `pleb evidence recover COLLECTION` to inspect unlisted snapshots locally.
- Read native MathML and bounded YAML OpenAPI descriptions, search for PDF words split across lines and inspect actual PDF worker containment.

### Changed

- Search ranks posts on Facebook, Instagram, Pinterest, Reddit, Threads, TikTok and X behind other results that match the query, unless a site filter is set or the query names the platform. Each provider is asked for at least 10 results so other sources can take their place. An upgrade skips results cached under the previous ranking.
- Schema catalog 2 requires crawl scope, PDF worker status and separate confirmed and reserved spending fields. Use the catalog version to choose a response validator.
- Automatic and federated searches reserve known credits before dispatch under balanced and free-only. A metered free-only request requires confirmed free status and a known balance. A possible charge stays reserved across cancellation, restart and session clear.
- Long-running requests retain bounded worker, byte and origin permits through cleanup. Public-only routing follows each derived request. The MCP catalog and JSON schemas include the new controls.
- Saved fetches honor source negotiation, write one linked history receipt when history is enabled and preserve original evidence. Feed replies distinguish traversal and wire limits. Small table replies can be retried with a source pin.

- **Codex waits for pleb's tools at startup**: `pleb setup` now adds `startup_readiness = "catalog"` and `startup_timeout_sec = 45` to Codex's `[mcp_servers.pleb]` entry, and `pleb doctor` warns when the first is missing. Without them Codex could start a turn before the `pleb_*` tools were listed. Re-run `pleb setup --target codex` to update an existing entry.

### Fixed

- Recognize complete Firecrawl usage reports with fractional billing timestamps. Keep reservations across ambiguous period boundaries and require separate confirmation of free status.
- Preserve unknown durable fields, interrupted journal entries and opaque history records. Keep intact unlisted evidence in place and pause writes to the affected collection.
- Respect setup scope during removal and keep declined onboarding quiet. Correct daemon restart, renderer navigation, cache clear and cancellation races.
- Check evaluation populations, exact archive citations, backend identity, resource bounds and optimized release controls before counting a pass.
- **Long PDFs stopped at page 200**: pleb now reads up to 3,000 pages, as long as they fit the existing limits on time, memory and text size. A 1,371-page datasheet takes under two seconds. If a PDF is cut short, the warning now says how many of its pages were read.
- **History entries lost during parallel MCP calls**: when an agent fetched several pages at once with `pleb history` on, some entries could be dropped. Calls in one server now queue for the history file, and no fetch waits longer than 250 ms to be recorded.

## [1.0.0-rc.17] - 2026-12-24

The seventeenth release candidate adds opt-in local acquisition history (`pleb history`), fixes a browser renderer memory bug and concealed-content leaks, bounds adversarial CSS/XML/PDF/JSON parsing, speeds up macOS TLS setup, PDF reading, extraction, and MCP concurrency, and closes schema, custody, and durability gaps.

**Upgrading from `1.0.0-rc.16`:** running MCP servers switch to the new binary by themselves. If you use the browser renderer, rebuild it once with `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force` to pick up the preference-error memory fix and immediate capture-buffer release. From `1.0.0-rc.13` or older, also restart each app that uses pleb once.

### Added

- **Opt-in local acquisition history (`pleb history`)**: disabled by default (`mode: off`), creating nothing on disk until enabled via `pleb history config --mode metadata` (receipts, digests, titles, queries) or `--mode rich` (adds headings and bounded snippets). Supports `list`, `search`, `show`, `timeline`, `promote`, `export`, `delete`, `prune`, `clear`, `config`, per-call `--no-history`, and CLI-only `pleb schema history`. Excludes authenticated and passive-CDP reads, redacts sensitive query values and secrets, degrades cookie-reused and navigated-CDP reads to origin-only receipts, and skips local/private hosts unless `--include-local true` is set.

### Security

- **Browser renderer invalid-free fix on preference errors** (renderer): a failing Chromium preference update used to pass a stack string to `cef_string_userfree_free`. Rebuilding the renderer picks up the fix.
- **Tighter concealed-content filtering**: hidden-text stripping now normalizes case and whitespace on `aria-hidden="true"`, blocks hidden text inside SVG `<title>` and disclosure/gate labels, keeps HTML comments out of section slices, and removes `<script>`/`<style>` blocks in `--format text`.
- **Bounded parsing on adversarial CSS, XML, PDF and JSON inputs**: CSS `@media` parsing is now iterative instead of recursive, non-ASCII CSS `transform` values no longer panic, XML namespace tracking and extracted resource metadata stay memory-bounded, PDF destination/name-tree/form-invocation/graphics-state walkers enforce strict step and depth caps, and deeply nested JSON validates depth without unbounded pretty-print allocations.

### Changed

- **Faster first secure connection on macOS**: search, public-only requests, crawl, map, evidence capture and requests through a proxy first load the certificate authorities that macOS trusts. That now takes about a tenth of the time, and simultaneous first connections share one load. pleb trusts the same authorities as before, including any that you or your administrator added or blocked.
- **Faster PDF reading**: each page is now read once instead of three times, and a font is looked up once per document. Apart from the fixes below, the extracted text is the same.
- **Less memory in a long-running MCP server**: reading a large cached PDF again and again no longer leaves a copy behind each time.
- **Faster extraction and lower daemon/MCP overhead**: single-pass CSS cascade, linear-time table/accordion/focus/markdown paths, header-only cache revision checks and zero-clone `304` refreshes, zero-copy daemon digest and renderer HTML framing, reused `robots.txt` rechecks across cached hits and map/sitemap walks, and offloaded blocking work in `pleb mcp` (`pleb_status`, `pleb_extract`, stats) so concurrent MCP calls stay responsive.

### Fixed

- **PDF fonts written inside the page's own settings**: when several such fonts were listed together, text in the second and later ones was decoded with the first one's letters.
- **PDFs with many Chinese, Japanese or Korean fonts**: fonts that use the same built-in character table now share one copy. A long document could exceed the memory limit and fail.
- **PDF image detection and MacRoman decoding**: pages with five or more sibling form XObjects no longer miss embedded images, and MacRoman decoding now covers the complete ISO 32000-1 table.
- **Daemon search timeouts are reported as timeouts**: search calls routed through the daemon that timed out were classified as network errors instead of timeouts.
- **History custody, stats durability and search-cache concurrency**: raw, staged and daemon-replayed fetches now preserve history custody metadata; default (non-Cronet) HTTP/1.1 fetches no longer mark empty-jar requests as having sent cookies; search-cache cleanup no longer races concurrent writes; and usage-ledger compaction preserves healthy months if another fails and refuses corrupt config rather than resetting it.
- **MCP evidence diff ordering**: comparing a pending evidence snapshot against an existing one over MCP now orders the right-hand operand correctly.
- **JSON Schema parity (`pleb schema`)**: schemas now match runtime validation and serialization for `find` projection constraints (including batch `format: "html"`), `stats_error` CLI error envelopes, and `CredentialSource::Bundle` (`"bundle"`) in status outputs.

## [1.0.0-rc.16] - 2026-12-23

The sixteenth release candidate closes a security hole: a web page could send pleb to a service on your computer or your network through a host name. Upgrading is recommended for everyone.

**Upgrading from `1.0.0-rc.15`:** running MCP servers switch to the new binary by themselves. If you use the browser renderer, rebuild it once with `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force`, because it needs the security fix too. From `1.0.0-rc.13` or older, also restart each app that uses pleb once.

### Security

- **A page can no longer reach local services through a host name**: a page on a public site could not redirect pleb to an address such as `127.0.0.1`, but it could redirect to a host name with that address, and pleb then read a service on this computer or its network. pleb now looks up each host that a page chooses before it connects. This covers redirects, meta refreshes, alternate versions, page resources and the browser renderer. You can still fetch local addresses and names yourself, and a page on your own network can still lead to other hosts there. Public-only requests were not affected. [SECURITY.md](SECURITY.md) lists the remaining limits.

### Changed

- **Less waiting on the disk**: an ordinary fetch no longer rewrites `site-cache.json`, which now lists only pages that needed a browser. Those hints last their full 7 days even if you fetch many other sites, and running MCP servers pick up new ones without a restart. Cached pages no longer force a disk flush, and on macOS counted search spend no longer forces a full one. A power loss can cost cached pages, browser hints or the last counted searches. Budgets you declare are now flushed completely.
- **Parallel pleb processes read saved keys at the same time**: they used to queue behind each other's macOS Keychain lookup.
- **Faster first fetch**: pleb notices sooner that its background daemon is ready.

## [1.0.0-rc.15] - 2026-12-22

The fifteenth release candidate closes a security hole in public-only requests on networks with IPv6 and fixes pages that the browser renderer lost or got stuck on. Upgrading is recommended, above all if an agent uses public-only requests.

**Upgrading from `1.0.0-rc.14`:** running MCP servers switch to the new binary by themselves. If you use the browser renderer, rebuild it once with `bash scripts/install-cef-mac.sh --force` or `bash scripts/install-cef-linux.sh --force`, because it needs the security fix too. From `1.0.0-rc.13` or older, also restart each app that uses pleb once.

### Security

- **A computer's own public address counts as local**: with IPv6, this computer and its neighbours usually have globally routable addresses, and pleb treated those as ordinary sites. A redirect to such an address was followed, and public-only MCP requests, crawl, map and evidence capture could read a service on this computer. These addresses now follow the same rules as private ones: you can still fetch one by typing it yourself, but a redirect from a public site to one is refused, and public-only requests refuse them, also when a host name leads there. This covers every address of this computer and other hosts on a directly attached subnet. The renderer has the same rule once rebuilt.

### Changed

- **macOS 14 is now the oldest supported version**: it was macOS 13. The prebuilt binary and the renderer are built for macOS 14.0 and newer.
- **Faster extraction**: pages with many class names extract faster. Over 30 saved real pages the work falls by about 30%, and by half on the heaviest one. Output is unchanged.
- **Faster start and local reads on macOS**: pleb no longer loads AppKit, and it no longer flushes the parent directory to disk each time it opens its state directory.
- **Saved keys are flushed explicitly**: saving or removing a credential now flushes the state directory itself instead of relying on a later write.

### Fixed

- **Deeply nested pages no longer crash pleb**: a page or feed item with a few thousand nested tables or footnotes overflowed the stack and ended the process, including a running `pleb mcp`. These now extract normally.
- **A search no longer fails on a connection the provider closed**: pleb keeps search connections open for up to 30 seconds. If the provider closed one sooner, the next Tavily, Serper, Exa or Firecrawl search on it failed and benched that provider for 60 seconds. pleb now checks a kept connection before it sends anything, and opens a new one if needed.
- **One dead address no longer blocks a host**: search, public-only MCP fetches and the HTTP/1 fallback gave the first address of a host the whole timeout. They now start the next address after 250 ms and use the first that connects.
- **A slow usage endpoint delays one search, not every search**: when Tavily's or Firecrawl's usage endpoint did not answer in time, pleb recorded nothing and asked again on each search, adding up to 750 ms. It now asks again after 5 minutes. Each key has its own schedule, and each provider's answer is stored as it arrives.
- **A new key drops the old key's cooldown everywhere**: when the usage endpoint was the first to accept a new Tavily or Firecrawl key, the old key's 24-hour quota cooldown stayed in place.
- **Rendering a page again with a `#fragment` works** (renderer): it used to wait for the full time limit and return nothing.
- **A stuck image or async script no longer discards a rendered page** (renderer): at the time limit pleb now returns the page with its real HTTP status and a warning that some content may be missing. `--find` does not certify text as absent on such a page. A page whose own parsing is blocked still times out.
- **A page that stops its own load is returned** (renderer): it used to fail as "CEF renderer unavailable".
- **A page stuck in its own script no longer breaks later renders** (renderer): such a page kept the browser busy until the daemon stopped. Now at most one render fails before pleb starts a new browser.
- **Render time limits follow the clock** (renderer): long limits ran a few percent over, so pleb could kill the browser before it answered.
- **The same PDF always gives the same text**: on a page with two page numbers at the bottom, pleb removed one of them at random as the running footer. It now removes the lowest.

## [1.0.0-rc.14] - 2026-12-22

The fourteenth release candidate makes page text visible to agents that read over MCP, and keeps them connected to pleb through an upgrade. A running `pleb mcp` now switches to the new binary by itself.

**Upgrading from `1.0.0-rc.13` or older:** restart each app that uses pleb once after installing, because its running server does not have this fix yet. `pleb doctor` lists the servers that still need it. Upgrades after this one need no restart.

### Added

- **`pleb doctor` lists servers on a replaced binary**: a `processes` check counts running `pleb` processes and names each one whose binary has since been replaced, with its PID and parent app. macOS and Linux only.
- **Build ID in status**: `pleb status`, `pleb status --json` and `pleb_status` report the build ID, which tells apart two builds with the same version.

### Changed

- **MCP page results carry no `structuredContent` *(pre-1.0 breaking)***: in sessions on MCP `2025-06-18` or newer, `pleb_fetch`, `pleb_extract`, `pleb_crawl`, `pleb_search` with `read_bytes` or `outline`, and `pleb_evidence` reads return their metadata as JSON in `content[0].text`, followed by the page text. In a multi-page result each page block starts with `[n/total] url` and belongs to entry `n` of `items` or `pages`, and an entry without text has no block. The metadata fields and the `mcp_structured` schemas are unchanged. Link-only search, map, status, other evidence actions and tool errors keep `structuredContent`.

### Fixed

- **Page text reaches the agent over MCP**: Claude Code and Codex show the model only `structuredContent` when a result has it. pleb kept page text outside that field, so an agent got a successful read with a title, a digest and no text.
- **Stale Cursor skill copies are reported**: `pleb status`, `pleb doctor` and `pleb skill install` now cover an existing `~/.cursor/skills/pleb`. Install does not create one, because Cursor reads `~/.agents/skills`.
- **Commands no longer crash when a reader stops early**: `pleb status | head -1` and other printing commands panicked with "Broken pipe". They now finish their work and keep their usual exit code.
- **MCP servers survive an upgrade**: a running `pleb mcp` used to fail every fetch and search with "running pleb binary was replaced on disk" until its host was restarted. It now switches to the new binary before the next call. Calls that arrive while others are running wait up to 20 seconds for them to finish. The host keeps its connection, no call is lost, and the server sends `notifications/tools/list_changed` so the host reloads the tool schemas. If the new binary does not start, the old one keeps running. Each switch is logged on stderr. Servers started by `1.0.0-rc.13` or older still need one restart.
- **License notices for bundled Cronet code**: `THIRD_PARTY_NOTICES.md` now lists every component inside the Cronet library with its full license text and source link, including BoringSSL, Abseil, Perfetto and NSPR. The SBOM no longer labels the whole library BSD-3-Clause.
- **License notices for Rust code and embedded data**: the notices now include the license text of every crate in `Cargo.lock`, the Rust standard library, the English hyphenation patterns and the Adobe CMaps.

## [1.0.0-rc.13] - 2026-12-22

The thirteenth release candidate stops searches from missing text on long pages. A page saved with `>` or piped to another command now arrives whole. In a replay of 52 real searches under the old 32 KiB default, 3 found nothing although the text was on the page ([docs/65](docs/65-first-read-pilot.md#field-check)).

### Changed

- **A saved or piped page is no longer cut by default *(pre-1.0 breaking)***: `pleb fetch URL > page.md` and `pleb fetch URL | grep price` now get the whole page. The 32 KiB default used to apply there too, so `grep` could miss text that was on the page. Plain multi-URL batches follow the same rule. The default still applies to output shown in a terminal, captured by a program or agent, or appended with `>>`, and an explicit `--max-bytes` always applies. `--jsonl` keeps its 32 KiB budget. macOS and Linux only ([docs/65](docs/65-first-read-pilot.md)).

## [1.0.0-rc.12] - 2026-12-21

The twelfth release candidate makes the first read of a page more reliable ([docs/63](docs/63-first-read-answers.md)). `--find` takes several phrases in one read and no longer certifies a search pattern as absent when it may match. A piped read now shows on stdout when a page was cut or a fetch failed.

### Added

- **Several phrases in one `--find`**: Repeat `--find`, or pass a list to MCP `find`, for up to eight literal phrases in one read. Phrases without a match are named first and matches follow in document order. Under a byte cap each matched phrase gets one excerpt before any phrase gets a second. `find_result.terms` reports `total_matches` and `certified_absent` per phrase, and the top-level `certified_absent` is true only when every phrase is absent. MCP now advertises `find` as a list and still accepts a string. Output for one plain phrase is unchanged ([docs/63](docs/63-first-read-answers.md)).
- **A phrase found only outside the checked text says so**: when an absent phrase does occur elsewhere in the HTML, such as hidden text or product metadata, the reply says so and `terms[].caution` is `outside_scope`. The certificate still covers the checked scope.

### Changed

- **A pipe no longer hides a failed or cut read *(pre-1.0 breaking)***: when `pleb fetch` or `pleb extract` prints Markdown or text into a pipe that does not also carry stderr, a cut page now starts with `[pleb: truncated, showing bytes A-B of N; continue with --offset B]`, inside the same byte cap. Caps under 896 bytes omit that line. A failed read or batch row prints `[pleb: failed with exit code N: ...]` on stdout as well as the error on stderr. Scripts that need the page text alone can pass `-q`. Terminals, redirected files, `2>&1 |`, JSON, `--raw`, `--stage`, `-o` and HTML output are unchanged.

### Fixed

- **`--find` no longer certifies a search pattern as absent when it may match**: `--find` is literal, so `grep` spellings such as `price|stock`, `^Cost`, `colou?r` or `[Uu]pdated` matched nothing and were reported as certified absent on pages with those words. So was a phrase copied with its Markdown marks, such as `**Note:**`. A phrase without a literal match is now also looked up the way `grep` would read it. If it may match, the reply withholds the certificate (`caution: pattern_syntax`) and names the plain text to search where it can. Punctuation that belongs to the text, as in `C++`, `US$`, `8.5` or `^1.2.3`, keeps its certificate.
- **A reader that closes the pipe early no longer crashes pleb**: `pleb fetch URL | head -1` could panic with exit code `101` once the reader had gone. The read now ends normally.

## [1.0.0-rc.11] - 2026-12-20

The eleventh release candidate adds the full agent research loop (`pleb doctor`, universal harness setup + paired `WebSearch` hook, zero-echo `pleb auth import-env`, multi-domain `--site`/`--exclude-site`/`--after`, CLI/MCP search-and-read parity, `--save-evidence`, and `--reveal auto` dominant disclosure recovery), executes the [docs/60 structural hardening and concurrency roadmap](docs/60-structural-hardening-roadmap.md) (Linux seccomp allowlist + macOS Seatbelt PDF sandboxing, concurrent MCP sessions with shared per-origin politeness, daemon-wide CEF slot pooling + OS-native parent-death teardown, pure-Rust bounded Brotli on `http1`, `page_cache` async/shared-lock offloading, `acquire_page_inner` decomposition, and `syn` AST error/DAG gates), and closes stylesheet, color-cloak, and PDF concealed-channel extraction gaps.

### Added

- **Universal harness setup & paired Claude Code `WebSearch` hook**: Extended `pleb setup` to support OpenCode (`~/.config/opencode/opencode.json`), Gemini CLI (`~/.gemini/settings.json`), Cursor (`~/.cursor/mcp.json`), and Claude Desktop (`claude_desktop_config.json`) via atomic JSON writes, added `--profile full|core`, `--public-only`, and `--print-mcp-json`, paired `pleb hook claude-websearch` alongside `claude-webfetch` under `--hooks redirect|fallback|none`, and switched registered binary resolution to the symlink-preserving invocation path so upgrades do not break harness configs.
- **Zero-echo env import, capability coverage, and zero-key recovery hints**: Added `pleb auth import-env [--storage auto|keychain|file] [--force] [--dry-run] [--json]` to sweep currently exported search provider environment variables directly into the local Keychain/vault without echoing secrets, added front-activation to the macOS `osascript` credential dialog, added `search_onboarding.coverage` (`exact`, `semantic`, `unmetered`), and attached actionable onboarding hints to zero-key CLI and MCP `search_error` responses.
- **Multi-domain `--site`, `--exclude-site`, `--after YYYY-MM-DD`, and `site_dropped_results`**: Added comma-separated `--site a.com,b.com`, `--exclude-site x.com,y.com`, and validated `--after YYYY-MM-DD` filters across CLI `pleb search` and MCP `pleb_search` (`core` and `full`), forwarded natively to Tavily (`include_domains`, `exclude_domains`, `start_date`) and Exa (`includeDomains`, `excludeDomains`, `startPublishedDate`) and via inline operators + post-filtering on web engines without dropping undated results. Surfaced `site_dropped_results` in search responses and ensured 0-result site-dropped misses are never cached.
- **CLI/MCP search-and-read parity, `--outline` mode, and `search_snippet` fallbacks**: Brought `--read-bytes`, `--focus`, `--outline` (defaulting to `2000 B` per hit), and `--no-links` to both CLI `pleb search` and MCP `pleb_search` (`core` and `full`). Unscoped search-and-read now uses `SourceMode::Auto` (enabling `raw_source`, `markdown_mirror`, and `feed_rewrite`), strips search operators (`site:`, `-site:`, `after:`) when deriving default focus from `query`, and preserves paid `search_snippet` metadata on failed candidate fetches.
- **Exposed MCP evidence collections in status & single-request `pleb fetch --save-evidence <COLLECTION>`**: Surfaced side-effect-free `evidence_collections` (`[{ "collection", "mcp_access" }]`) in `pleb status` and `pleb_status`, and added `pleb fetch --save-evidence <COLLECTION>` to capture a live public representation into an initialized local evidence collection (enforcing `robots.txt` automatically unless `--robots ignore`) and project the caller's view in one single HTTP request under full public-capture custody.
- **Unified `pleb doctor [--live] [--json]` diagnostics**: Added `pleb doctor` composing binary/symlink, harness registration, Claude hook parity, bundled skill drift, Cronet/CEF/CDP/daemon health, PDF worker sandbox posture, Keychain/credential store readability, search coverage/budget standing, exposed evidence collections, and an optional `--live` 1-query search smoke check.
- **Pure-Rust bounded Brotli (`br`) decoding on `http1`**: Added `brotli-decompressor 6.4.2` with `BROTLI_DECODER_PARAM_LARGE_WINDOW = 0` (enforcing RFC 7932 `<= 16 MiB` pre-allocation), a bounded live allocator (`BoundedBrotliAlloc`, `26 MiB` ceiling), max 1 heavy layer within `MAX_CONTENT_ENCODING_LAYERS = 4`, and `Accept-Encoding: gzip, deflate, br` across `http1` custody, proxied, search, and fallback paths (`zstd` remains fail-closed pending `RUSTSEC-2026-0344`). Bumped `page-cache/` `RECORD_SCHEMA_VERSION` to `6`.
- **Concurrent MCP sessions, shared per-origin politeness, and daemon-wide CEF pooling ([docs/60](docs/60-structural-hardening-roadmap.md))**: Replaced serial MCP dispatch with single-task cooperative concurrency (`MAX_CONCURRENT_MCP_CALLS = 4`, exact `CanonicalRequestId` duplicate rejection `-32600`, atomic `Capture`/`Delete` commit boundaries, write-after-read `Delete` barrier) backed by shared runtime per-origin concurrency (`cap = 2`) and monotonic `robots.txt` `Crawl-delay` spacing (`src/politeness.rs`), plus Stages 1–6 evidence crash-consistency interruption tests. Extended daemon `ProxySlot` with a global `PLEB_CEF_MAX_SLOTS` (`1..=4`, default `2`) cap splitting the `128 MiB` aggregate disk cache (`--disk-cache-size`), secondary idle reaping, and cross-process direct-mode `slot-<k>` leases via `try_acquire_private_lock`.
- **`syn` 2 AST error-typing & module-DAG gates and tracked fuzz regression corpus**: Upgraded the `untyped_error_matches == 0` gate to a `syn` 2 AST visitor skipping only `#[cfg(test)]` items across `transport`/`daemon`/`fetch/acquire`/`mcp` paired with direct/daemon/CLI/MCP error-string invariance tests, added `tests/architecture_dag.rs` enforcing layered crate boundaries, made `cargo deny` (adding `x86_64-apple-darwin`) and MSRV `1.92.0` hard-fail in `.buildkite/scripts/ci-verify.sh`, and checked in 35 synthetic regression seeds (`tests/fixtures/fuzz_regressions/`) covering all 8 fuzz targets.

### Security

- **Linux PDF worker allowlist `seccomp-BPF` & macOS Seatbelt + POSIX containment**: Replaced Linux's seccomp denylist in `src/extract/pdf.rs` with a 25-syscall allowlist (`x86_64`/`aarch64`) blocking `io_uring_*`, path mutations, sockets, `exec*`, `kill`, and `x32`-bit syscalls (`0x4000_0000`) while failing closed on `EINVAL`. Added macOS Layer 1 post-stdin containment (`chdir("/")`, close FDs `> 2`, `RLIMIT_{CORE,FSIZE,NOFILE,NPROC}=0`) and Layer 2 post-stdin Seatbelt (`kSBXProfilePureComputation` via `dlsym`, with graceful `rlimit-only` fallback inside outer sandboxes), verified with independent per-mechanism positive/negative self-tests and surfaced in `pleb doctor`, `pleb status`, and `SECURITY.md` §3.3.
- **CEF `ssrf.h` differential alignment, OS-native parent-death teardown & `lifecycle-v1`**: Extracted pure zero-CEF-SDK `cef/ssrf.h` aligned differentially with `src/policy/source.rs` (closing empty/bracketed/bare/octal IPv4 drift, including macOS `inet_pton` octal handling) under ASan/UBSan C tests; closed inherited FDs `> 2` and added macOS `kqueue` `NOTE_EXIT` / Linux `pidfd_open` parent-death watchers signaling main-thread CEF teardown across all lifecycle phases (`PLEB_RENDERER_LIFECYCLE=lifecycle-v1`, verified 0 surviving orphans on `SIGKILL`).
- **PDF and stylesheet concealed-channel leak closures**: Closed PDF invisible text (`3 Tr`), zero-size fonts (`0 Tf`), off-`/CropBox` text, white-on-white fills, and hidden `/Annots` (`/F 2` Hidden / `/F 32` NoView) leaks alongside `<style>` and inline CSS cloak checks, plus RFC 6455 §5.2 minimal-length WebSocket validation and HTTP/1.1 bare-CR/LF header/status-line rejection.

### Changed

- **Foundation module split, async `page_cache` locking, and `acquire_page_inner` decomposition**: Extracted pure leaf modules (`calendar`, `fs_private`, `http_evidence`, `politeness`), offloaded `page_cache` `flock` I/O into `spawn_blocking` with shared read locks (`acquire_private_lock_shared`), and decomposed `acquire_page_inner` into 15 behavior-preserving transition helpers with zero `too_many_arguments` suppressions in `src/fetch/acquire/`.
- **Typed `SearchResponse.fallback_from` *(pre-1.0 breaking)***: Changed `fallback_from` entries from bare provider name strings to `{ "provider": "<name>", "reason": "exhausted" | "rate_limited" | "cooldown" | "empty" | "timed_out" | "error" }` across search responses, `search-cache/` (schema `v2`), status lines, and JSON schemas.
- **Self-sufficient MCP tool descriptions**: Upgraded terse tool descriptions on `pleb_search`, `pleb_extract`, `pleb_crawl`, `pleb_map`, `pleb_evidence`, and `pleb_status` so standalone MCP hosts without `SKILL.md` surface key workflows (`read_bytes`/`outline`, exposed evidence discovery) while keeping `tools/list` under budget (`3,858 B` / `4,096 B` `core`, `12,145 B` / `12,288 B` `full` at max 1,024-byte ID).
- **`--reveal auto` default for dominant collapsed disclosures *(pre-1.0 breaking)***: `--reveal` (`reveal` on MCP) now defaults to `auto`, which reveals in-landmark disclosure panels already in the DOM only when their hidden text is at least `400` non-whitespace bytes and at least as large as the page's visible text. Tabs stay pruned, no browser is started and nothing is clicked. Pass `--reveal none` for the previous default. On 159 real pages the rule changes two, both accordion pages whose visible text was a short introduction.
- **Headings inside revealed panels nest under the panel heading**: a revealed panel's own headings kept the page's levels, so a heading at or above the `Tab:`/`Disclosure:` heading closed that section and the rest of the panel lost it from `--focus` parent headings, outlines and evidence citation paths. Markdown output now moves a panel's headings down so the shallowest sits one level below the panel heading, capped at level 6, for panels already in the DOM and for panels a browser reveals. Headings already below the panel heading, headings outside panels, and HTML and text output are unchanged. On 159 real pages the default output changes on two, where 22,761 of 29,066 revealed bytes had fallen outside their panel.
- **Evidence snapshots store dominant collapsed disclosures *(pre-1.0 breaking)***: `evidence capture`, `evidence import` and `fetch --save-evidence` now project snapshots under `--reveal auto` and record it in `extract_options`, so a saved page holds the same panels a default fetch prints. `EXTRACTOR_EPOCH` is `7` (`pleb-extract-e7`). Existing snapshots are unchanged: they read and verify as before, and `evidence diff --reextract` replays them under the `none` they recorded. A diff between an older and a newer snapshot of the same bytes reports `extractor_version_changed`. Earlier binaries cannot read snapshots that record `auto`.

### Fixed

- **Images are no longer dropped for a transparent text colour**: the hidden-text check treated `color: transparent`, or a colour matching the background, as hiding the whole element. On images that only hides the alt text while the picture loads, and Next.js sets it on every image, so those pages lost their images. The colour check now applies only to elements that paint text; `img`, `picture`, `video`, `audio`, `canvas`, `iframe`, `embed` and `object` are kept unless something else hides them. On 180 real pages, three lost all 14 images of their default output. `EXTRACTOR_EPOCH` is `7` for the extraction fixes in this list.
- **Responsive pages are read as a desktop browser shows them**: the hidden-text check skipped every `@media` block, so an element hidden by default and shown again on wide screens was removed, and one shown by default and hidden on wide screens was kept. `@media` conditions are now decided for the 1920 by 1080 screen pleb's own browser renders at: media types, `min-`/`max-` and range forms of `width` and `height` in `px`, `em` or `rem`, `orientation`, and `and`, `or`, `not` and comma lists. A block whose condition fails, or turns on anything else (hover, colour scheme, reduced motion, `vw` lengths), is ignored as before, so a rule that can never apply does not bring hidden text back.
- **Panels closed by the page's stylesheet are gated and revealable, not silently dropped**: the hidden-text check removed anything a `<style>` rule hides, but the gate planner never read the stylesheet. An accordion closed by a class rule lost its panels with no gate, no warning and no way to reach them with `--reveal`. The planner and the pruner now share one reading of the stylesheet, so such a panel is a closed panel like any other: an ARIA trigger or tab that points at it gets an in-DOM gate, `--reveal` shows it, and `auto` reveals it when hidden text outweighs the visible text. A plain `<button>` with no ARIA state is now a trigger when a closed block with at least 32 bytes of text directly follows it inside a wrapper, the `button` then `div` accordion many sites copy. A flat run of button, panel, button, panel pairs each button with the panel after it; a single closed block between two buttons is still not guessed at. On 180 real pages this turns one page's 8 silently dropped panels (48% of its text) into a gate, adds one click-to-reveal gate, and removes one gate for menu buttons that the stylesheet hides.
- **Hidden text that no gate names is reported**: text the page closes with CSS, a hiding class or `hidden`, and that no control could be tied to, was dropped without a word. A `clean` or `article` extraction now carries a `warning` giving the size of that text inside the content area when it is at least 400 non-whitespace bytes, and pointing at `--scope full`, which keeps it. Panels a gate already names, revealed panels, site chrome, text hidden only from assistive technology and cloaked text are not counted. On 180 real pages 15 carry the warning; the largest is a 10 KB help overlay on an 8.5 KB extraction.
- **A table cell that shows only an icon reads as the icon's label**: a comparison table built from checkmarks printed blank cells when the icon was kept from assistive technology with `aria-hidden`, or when its label sat on a `role="img"` wrapper instead of on the `<svg>`. A cell that would otherwise print nothing now takes the label of the one icon it shows: an `<svg>` title or `aria-label`, or the wrapper's `aria-label`. Cells with text, screen-reader text, a control, two different icons or an unlabelled icon are unchanged, and so are icons outside tables. On 180 real pages this fills 194 cells on two pricing pages and changes no other page.
- **A rule inside a heading no longer becomes the heading**: Markdown output rendered an `<hr>` nested in a heading element as the heading itself (`### * * *`) and moved the real title into a paragraph below it. Pages that draw a divider inside each accordion header gained one empty section per item. Inside a heading a rule now only separates words, and a heading left with no text is omitted. Rules outside headings are unchanged. On 180 real pages one was affected, with 8 such headings under `--reveal all` and 1 by default.

## [1.0.0-rc.10] - 2026-12-19

The tenth release candidate cuts over structured MCP (`2025-06-18+`) to a single non-redundant output shape by default while retiring the `compact` flag and seven duplicate schemas, adds a 180-second local `search-cache/` plus warm `daemon.sock` `SearchHttp` pooling (`PROTOCOL_VERSION = 7`), extracts static PDF `/Annots` text and `/AcroForm` field values inside the sandboxed worker, enriches `--outline` inline for JSON, NDJSON, CSV/TSV, and feeds, unifies `FetchError` recovery advice across CLI and MCP, and speeds up offline CLI startup, storage walks, and HTML DOM metadata scans.

### Added

- **Local 180 s search cache & daemon `SearchHttp` warm pool (`PROTOCOL_VERSION = 7`)**: Added a bounded 180-second local disk search cache (`<state_dir>/search-cache/`, `0o700` directory, `0o600` atomic `O_NOFOLLOW` entries, 256-entry / 8 MiB / 512 KiB caps) keyed by SHA-256 over query, options, endpoints, active credential fingerprints, and Exa search type. Bypassed via `--no-cache` (`no_cache` on MCP), `PLEB_NO_SEARCH_CACHE=1`, or authenticated sessions; cleared by `pleb session clear`; surfaced via `cached: true`, stderr `| Cached: true`, and `pleb stats` (`queries.cached` and `storage.search_cache_entries` / `search_cache_bytes`). Bumped `daemon.sock` IPC to `PROTOCOL_VERSION = 7` with a narrow `SearchHttp` request backed by a lazy warm HTTP/1.1 connection pool (no Cronet slot spinup, strict same-origin redirect enforcement, redacted debug formatting).
- **Static PDF `/Annots` & `/AcroForm` extraction**: Extended the sandboxed pure-Rust PDF worker (`hayro-syntax`) to extract static text/markup annotation `/Contents` (with optional `/T` author) and `/AcroForm` / `/Widget` field values (`/V`, `/AS`, hierarchical `/Parent` names) into per-page `### Annotations` / `### Form Fields` and document-level `## Form Fields` sections, with cycle/budget/DAG guards and deduplication. Pages with images, `/XFA`, `/Sig`, or opaque/appearance-only annotations continue to withhold `find_result.certified_absent: true`.
- **Enriched `--outline` for structured data and feeds**: Annotated `--outline` lines inline for JSON objects (key counts, scalar previews, nested `object`/`array` shapes and columns, embedded HTML), top-level JSON arrays and single-array envelopes, NDJSON (line counts and columns), CSV/TSV (row counts and column previews across narrow tables and wide schemas), and RSS/Atom/JSON feeds (entry counts and inline publication dates) while preserving exact `[#N]` → `--section "#N"` selection parity.

### Changed

- **Unified `2025-06-18+` structured MCP output shape *(pre-1.0 breaking)***: Structured MCP sessions (`2025-06-18` / `2025-11-25`) now emit the single non-redundant pairing by default (`content[i].text` = clean body paired 1:1 with lean `structuredContent` retaining `strategy`; `content: []` for link-only `pleb_search` and `pleb_map`; one-line `"{kind}: {error} {hint}"` + `structuredContent` on `isError: true`) while preserving graceful 256 KiB batch/crawl wire fitting. Legacy `2024-11-05` / `2025-03-26` clients retain text-only prose. Full `tools/list` fits in `11,462 B` (`826 B` headroom under `12,288 B`) and `core` fits in `3,398 B` (`698 B` headroom under `4,096 B`) at max 1,024-byte request ID.
- **Right-sized CLI runtime & faster storage/DOM paths**: Offline non-PDF `pleb extract` and other synchronous CLI subcommands (`--version`, `schema`, `stats`, `skill`, `hook`, offline `evidence`) now execute without starting a Tokio runtime, single-request network commands use `current_thread`, `pleb stats --section ...` skips the storage walk when `storage` is excluded (using macOS `getattrlistbulk` and a single-pass `page-cache` scan when included), and HTML `<head>`/`<meta>`/JSON-LD/`<base>` and render-hint DOM scans are fused into fewer passes.
- **Unified `FetchError` recovery advice table**: Consolidated CLI, evidence, and MCP fetch error hints into one typed table (`fetch_error_hint_for` / `fetch_error_advice` in `src/fetch/mod.rs`), preserving all frozen exit codes and `kind` strings while replacing generic connectivity hints with specific guidance for `InvalidSelector`, `RedirectBlocked`, `Canceled`, `PublicCaptureDisallowed`, `ProtocolMismatch`, `DigestMismatch`, `ResponseTooLarge`, `CefUnavailable`, and `CdpUnavailable`.

### Removed

- **MCP `compact` parameter & `McpCompact*` schemas *(pre-1.0 breaking)***: Removed the redundant `compact` input flag from `pleb_fetch`, `pleb_extract`, `pleb_crawl`, `pleb_map`, and `pleb_search`, deleted `src/mcp/compact.rs`, and removed all 7 duplicate `McpCompact*` output schemas (~1,231 net lines removed).

## [1.0.0-rc.9] - 2026-12-18

The ninth release candidate adds verified raw download receipts and local SHA-256 pinning, compact structured MCP replies and single-call `pleb_search` reading, focused `map`/`crawl` link ranking and `focus_section` hints, real-page focus ranking repairs, empty-body extraction recovery, native PDF visual/annotation absence honesty, and dual-binary daemon reuse protection—while trimming 9 transitive crates (`tiktoken-rs`), −4.86 MB of release binary size, and reclaiming 6.4× more MCP catalog wire headroom ahead of `1.0.0`.

### Added

- **Verified raw download receipts & local digest pinning**: `pleb fetch --raw -o <PATH> --json` now checks media type (`--expect-content-type`), response classification, and optional `--expect-sha256` before atomic file replacement and emits a JSON receipt with `acquired_sha256`. Added `--expect-sha256` (alias `--expected-sha256`) to `pleb extract` and `pleb evidence import` so offline reads and local citations pin to the exact downloaded bytes.
- **Compact structured MCP replies & single-call `pleb_search` reading**: Structured MCP clients (`2025-06-18` / `2025-11-25`) can pass `"compact": true` on `pleb_fetch`, `pleb_extract`, `pleb_crawl`, `pleb_map`, and `pleb_search` to emit each body once in `content[i].text` paired with ordered metadata in `structuredContent`. `pleb_search` also accepts `"read_bytes"` (`1..=12000`) to search and read up to 10 public pages in one structured MCP call while enforcing a single site constraint across redirects.
- **Focused `map` & `crawl` link ranking and `focus_section` hints**: Added `--focus` (`focus` on MCP) to `pleb map`, prioritized matching links during focused crawls, expanded accessible link labels (`aria-label`/`title`), and surfaced `focus_section` on `missing_literal` public Markdown excerpts when an omitted literal sits under a unique heading.

### Changed

- **Standalone Cronet cache isolation**: Standalone `--no-daemon` Cronet sessions now use ephemeral in-memory engines while the shared `daemon.sock` process owns persistent on-disk storage.
- **Real-page focus ranking repair & exception preservation ([docs/56-real-page-focus-ablation.md](docs/56-real-page-focus-ablation.md), [docs/57-real-page-claim-conflict-test.md](docs/57-real-page-claim-conflict-test.md))**: Kept the strongest BM25 section first for focused questions, matched bare dotted version numbers (e.g., `2.4`) against `v`-prefixed labels (`v2.4`), preserved sibling exception/scope caveats alongside focused rules, and kept `FocusOutcome` strictly structural (`ranked`, `missing_literal`, `no_match`).

### Fixed

- **Dual-binary daemon ping-pong prevention**: When two distinct live, capability-compatible `pleb` binaries concurrently share one `--state-dir`, `daemon.sock` clients now reuse an actively busy or freshly started (`< 30s`) live compatible daemon via a `build_id`-pinned retry instead of triggering alternating `rpc_shutdown` restarts and 5-second drain timeouts, while still restarting replaced on-disk upgrades immediately.
- **Empty-body extraction recovery & honest PDF absence**: Recovered main text held inside `<noscript>` fallbacks or dominant `<main>` `role="contentinfo"` containers, emitted a warning when a `clean`/`article` extraction returns no body text from a non-empty page, recovered pending `aria-busy` content regions without retrying login walls in Chromium, and withheld `find_result.certified_absent: true` on native PDF pages containing images or annotations.

## [1.0.0-rc.8] - 2026-12-16

The eighth release candidate adds the local zero-telemetry usage ledger and redacted recent-failure diagnostics (`pleb stats`), fixes extraction and evidence-search defects surfaced by SREP09 ([docs/53-srep09-and-pre-ga-diagnostics.md](docs/53-srep09-and-pre-ga-diagnostics.md)), removes experimental WebMCP and CDP AXTree surfaces ahead of `1.0.0`, and decomposes `src/extract/dom.rs` behind semantic property fuzz oracles.

### Added

- **Local usage ledger & `pleb stats` ([docs/54-usage-ledger-and-stats.md](docs/54-usage-ledger-and-stats.md))**: Added a zero-dependency, strictly local daily usage ledger under `<state_dir>/stats/` (`journal.jsonl` shared-lock `O_APPEND` writes lazily compacted into `YYYY-MM.json` monthly rollups; durable across `pleb session clear`; strictly skipped during authenticated `--storage-state` / `--cookie-header` runs) and the synchronous `pleb stats` CLI command (`--since`, `--month`, `--daily`, `--section`, `--provider`, `--refresh`, `--json`, and `pleb stats reset [--before YYYY-MM]`). Reports per-provider search requests, weighted credits, Exa `lite`/`auto` spend, burn rate vs. budgets, fetch cache hit rate, browser escalation rescue rate, byte/token compression, crawl/map/extract/evidence activity, and physical-block-clamped `<state_dir>` disk footprint.
- **Granular failure counters, bounded redacted failure log, and opt-out config**: Split fetch error counters into typed buckets (`cef_unavailable`, `cdp_unavailable`, `http_401`/`403`/`404`/`4xx`/`5xx`, `rate_limited`, and every `TransportErrorKind` variant), added per-strategy failure counts and error maps for search providers and offline `extract`, and added a bounded 200-entry redacted recent-failure ring buffer (`<state_dir>/stats/failures.jsonl`, `0o600`, cleared by `pleb session clear` and `pleb stats reset [--failures]`, inspected via `pleb stats --failures [--limit N]` / `--section failures`) with persistent and env-var opt-out (`pleb stats config --failure-log on|host|off`, `PLEB_FAILURE_LOG=on|host|off`).
- **Enclosing parent heading context in `--find`**: Surfaced the enclosing parent heading above matched subsection snippets in `--find` so nested reference matches (such as Rustdoc `impl` blocks) keep their parent context without extra fetches.
- **Semantic property fuzz oracles**: Added targeted regression and property oracle tests (`tests/parser_fuzz_regression_tests.rs`) covering citations, cache merge invariants, `--find` completeness, and concealed HTML.

### Changed

- **Extraction and acquisition module decomposition**: Split `src/extract/dom.rs` into cohesive submodules (`src/extract/dom/`), broke `policy -> fetch` coupling, unified CEF probe discovery (`RuntimeConfig::probe_cef_renderer`), and replaced positional acquisition arguments with `AcquireRequest`.
- **Compact evidence workflow in `SKILL.md`**: Documented the `evidence init -> capture/import -> outline/search/read --verify-blob -> verify/diff` workflow directly in `skills/pleb/SKILL.md` to eliminate repeated `--help` discovery churn.

### Fixed

- **SREP09 inline cross-reference & article-scope recovery**: Preserved repeated inline cross-reference anchors in running prose (preventing silent deletion of Sphinx/RFC/API cross-references) while deduplicating same-page fragment chrome, ignored detached pre-prune `baseline_root_id` in `--scope article`, enforced body-share guards on multi-article and non-H1 `<main>` landmarks with post-prune root fallback when pruning empties a non-body root, and demoted dot-leader TOC lines behind body passages in `pleb evidence search`.
- **Accurate failed-escalation and sparse-file stats**: Propagated attempted `strategy` and `escalated` status on fetch errors so failed browser escalations count accurately against escalation rescue rate, and clamped `StorageFootprint` file sizes to physical allocated blocks so sparse Chromium cache files report real disk usage.
- **Lazy native TLS root-store initialization in `http1`**: Deferred native root-certificate loading inside `Http1Client` until the first `https://` hop (off the async executor via `spawn_blocking`) and pre-warmed `ctx.http_client()` before per-search deadlines in `search_auto`, eliminating cold-start multi-second stalls on plain `http://` targets and preventing macOS Security.framework initialization from consuming short timeouts.

### Removed

- **WebMCP tool indexing & CDP AXTree format *(pre-1.0 breaking)***: Removed experimental WebMCP manifest/declarative tool extraction (`--tools`, `WebMcpToolDescriptor`, `ToolPolicy`, CDP `WebMCP.*`) and the CDP accessibility tree format (`--format axtree`, `Accessibility.getFullAXTree`, `src/extract/axtree.rs`), unifying `DocumentFormat` into `OutputFormat` and trimming ~4,100 lines ahead of `1.0.0`.

## [1.0.0-rc.7] - 2026-12-15

The seventh release candidate hardens Chromium CEF egress and cache isolation (`egress-v1`), protects upgraded shared daemons from stale long-lived MCP/CLI clients, and adds daemon-only UTC lifecycle logging and abandoned atomic-temp cleanup.

### Security

- **CEF `egress-v1` background-traffic suppression & policy verification**: Suppressed Chromium 154 browser-process background networking, component updates (`component_updates.component_updates_enabled=false`, `--component-updater=disable-background-downloads,disable-pings,url-source=http://127.0.0.1:0`), GAIA (`--gaia-url=http://127.0.0.1:0`, `signin.allowed=false`, `signin.allowed_on_next_startup=false`), and search preconnects (`PreconnectToSearch` merged into `--disable-features`, `net.network_prediction_options=2`), empirically verified via NetLog on macOS `arm64` and Linux `arm64` (direct and controlled local proxy, zero unexpected external egress). Added exact `PLEB_RENDERER_POLICY=egress-v1` binary and ready-banner enforcement across Rust and both CEF installers, nonempty joined-only `--log-net-log=<path>` / `--proxy-server=<value>` launcher allowlisting, `--disk-cache-size=128 MiB`, and fail-closed `cef-cache/` containment (rejecting `..` traversal and symlinked descendants—including `/tmp` ↔ `/private/tmp` aliases—before launching Chromium).
- **Backup-exclusion `CACHEDIR.TAG` markers**: Wrote standard `CACHEDIR.TAG` markers via descriptor-anchored, symlink-refusing I/O inside owned disposable cache directories (`data/`, `page-cache/`, `artifacts/`, and `cef-cache/`).

### Changed

- **Stale-client daemon guard & capability-verified reuse**: Captured startup executable identity (`exe_path`, `(dev, ino)`, executable-checked bare `argv[0]` `PATH` scan matching `exe_id`, and `PLEB_DAEMON_EXECUTABLE` / programmatic overrides resolved once to preserved absolute invocation paths) across CLI and daemon-capable library constructors. Replaced, deleted, or Homebrew symlink-retargeted clients never stop or auto-spawn over an upgraded daemon; cross-build reuse requires explicit daemon capability parity (`protocol_version`, `cef_policy_revision`, `cronet_enabled`) and build-pinned retries, and automatic restarts use conditional `Shutdown { expected_build_id }` plus explicit `version_rejected_before_exec` wire signaling.
- **Daemon-only UTC lifecycle logging & operational warnings**: Prefixed background `pleb daemon run` stderr (`daemon.log`) with UTC ISO-8601 timestamps and compact `daemon ready` / `daemon stopped` `INFO` lines (suppressed under foreground `--quiet` and `--json` without changing CLI stderr or golden schemas), and emitted warnings on 64-connection saturation and forced shutdown drain aborts.

### Fixed

- **Abandoned atomic temp reclamation**: Added symlink-safe `cleanup_abandoned_atomic_temps` under exclusive locks across `site-cache.json`, `search-state.json`, `search-budget.json`, credential vault/plaintext files (including interrupted first writes during idempotent removal), `page-cache.gen`, and `clear_state_dir()`.
- **Daemon error classification & truncated-frame safety**: Stopped HTTP daemon protocol mismatches from mapping to `cef_unavailable` (exit `8`), propagated non-OK error frames on explicit `pleb daemon stop` instead of reporting the daemon absent, and wrapped mid-header / mid-body daemon disconnects in non-retryable `DaemonTruncatedFrameError` so neither daemon IPC nor CEF acquisition replays partial frames.

## [1.0.0-rc.6] - 2026-12-15

The sixth release candidate improves article recovery and lets MCP clients cancel queued or active work. [Qualification results](docs/50-rc6-candidate.md) cover all three supported binary targets.

### Changed

- If a CEF renderer exits before its ready message, pleb collects the last 64 KiB of diagnostics within the existing 250 ms exit grace. A child holding the pipe open cannot extend that wait.
- Article extraction keeps wrapped introductions, linked result rows and member names with dates beside longer descriptions. [The extraction report](docs/48-article-recovery.md) covers the four repaired examples and cases that now include extra text.
- MCP answers pings during waiting tool calls and accepts `notifications/cancelled` for active and queued tools. [Client guidance](README-FULL.md) covers reply ordering, queue limits and work that can still complete.
- CLI help shows environment variable names without printing local paths or endpoint values.
- The full MCP greeting explains ranked passages, literal checks and certified absence in fewer tokens. [Paired offline results](docs/47-rc6-integration.md) include startup costs, recovery and citation replay.
- Release smoke tests now measure both MCP profiles at the maximum accepted request ID. The daemon stress test checks that the same process drains before reporting success.
- Corrected the rc.4 digest buffer description. CEF and CDP responses are excluded. This clarification leaves storage behavior unchanged.

## [1.0.0-rc.5] - 2026-12-15

Fifth `1.0.0` release candidate landing the zero-waiver WebMainBench Wave 2 extraction hill-climb (`A20`–`A23`, verified at Barrier 2 on `6,220` open pages and `434` fine-subset pages in [docs/35-hillclimb-record-and-sota-comparison.md](docs/35-hillclimb-record-and-sota-comparison.md)), BM25 stopword and inflectional ranking in `--focus`, and a net-negative extraction subtraction pass.

### Changed

- **Landmark-free article root selection (`A20`)**: Require a non-landmark `div`/`section` root candidate in `select_article_landmark_id` (`src/extract/dom.rs`) to hold at least half of body prose when bare body or table-layout content is dominant, preventing footer/sidebar `<div>` hijacking while keeping dominant-article narrowing intact.
- **One-dimensional & single-row `<pre>` layout table unwrapping (`A21`)**: Unwrap headerless 1-active-column and single-row `<pre>` wrapper tables in `is_nested_layout_table` (`src/extract/dom.rs`) while preserving genuine multi-column headerless data tables, raising WebMainBench open-subset `table_TEDS` (`0.5725 → 0.6000`), `table_edit` (`0.3853 → 0.4005`), and `code_edit` (`0.7918 → 0.7978`).
- **Link-dominated sidebar & non-ASCII link-density pruning (`A22`, `A23`)**: Lift flat `180 B`/`240 B` non-link caps for link-dominated (`>= 5` links, `>= 65%` link text) `aside` and `is_link_chrome` panels while preserving landmark/H1/code/table-header guards and explanatory prose sidebars; measure average link length in Unicode scalar characters (`NodeMetrics::link_text_chars`) with exact `<= 20 * link_count` / `<= 32 * link_count` multiplication so multi-byte CJK/Arabic/Cyrillic nav and recirculation bars prune fairly without clipping prose controls.
- **Natural-language `--focus` BM25 ranking (`src/extract/focus.rs`)**: Filter unquoted English function stopwords when content terms exist and apply zero-allocation light English inflectional stemming (`panic`/`panicked`, `error`/`errors`, `entry`/`entries`, `drop`/`dropped`, `sign`/`signing`, preserving `-us`/`-ss`/`-is` words and atomic identifiers) in `QueryTermIndex`, lifting blind natural-question SREP retrieval from `7/9` to `8/9` (`original` `9/9`, `outline_then_sections` `9/9`, `absent`/`present` `24/24`).
- **Extraction subtraction pass**: Consolidated `NodeMetrics` text/element constructors and `has_class_token` across `dom.rs` and `ui_gates.rs`, unified hex decoding (`url::hex_byte`), `trim_trailing_spaces`, `QueryTermIndex` feed focus, `RowFocus` helpers, and binary-searched lookup tables across `src/extract/` (`-55` prod LOC, `ΔF1 +0.0000` across all `1,497` dev pages).
- **Evaluation & roadmap documentation**: Added Barrier 2 verification (`6,220` open ROUGE climb `0.7323`, holdout `+0.0043` `[+0.0023, +0.0064]`, holdout tail `442 → 383`, open fine `overall` `0.5529 → 0.5729`, Scrapinghub `0.912`), paired evidence-relationship checks in `bench/task_eval/`, unpaired-run guards in `bench/webmainbench/score.py`, and post-rc.5 planning docs ([docs/44-post-rc5-engineering-roadmap.md](docs/44-post-rc5-engineering-roadmap.md), [docs/45-meta-hillclimb-protocol.md](docs/45-meta-hillclimb-protocol.md)).

## [1.0.0-rc.4] - 2026-12-15

Fourth `1.0.0` release candidate consolidating pre-GA defaults tightening ([docs/41-pre-ga-tradeoff-tightening.md](docs/41-pre-ga-tradeoff-tightening.md)), `only-cli/oc` ergonomics & security adoption ([docs/40-oc-lessons-swarm-plan.md](docs/40-oc-lessons-swarm-plan.md)), Exa `lite` search routing & key onboarding, dual-model `xhigh` hardening, and the 4-wave extraction parser consolidation & completeness ledger ([docs/42-extract-parser-consolidation.md](docs/42-extract-parser-consolidation.md)).

### Security

- **Terminal escape & control-byte neutralization**: Stripped complete ANSI CSI/OSC/DCS/SOS/PM/APC sequences, C0 controls, DEL, and C1 controls before offset measurement across clean/article extraction (including Markdown, structured data cells, PDF outlines, titles, and warnings) and search ingestion, and routed all plain TTY stdout/stderr remote-content sinks (`fetch`, `extract`, `search`, `map`, `evidence read`, and plain errors) through a single TTY-gated sanitizer while keeping pipes, `-o`, `--raw`, and `--json`/`--jsonl` byte-exact.
- **Per-hop proxy boundary enforcement**: Replaced `RuntimeConfig::proxy` with a unified `ProxyPolicy` across transport, CEF, CDP, page cache, `evidence capture`, and `--public-only` guards; stripped `Proxy-Authorization` on direct hops; and blocked cross-boundary proxy↔direct redirects with `TransportErrorKind::RedirectBlocked` when credentials, Web Bot Auth signing, or public-only policy are active.

### Added

- **Whole-document `--find <QUERY>` / MCP `find`**: Added exact case-insensitive phrase search to `pleb fetch` and `pleb extract` (and MCP `pleb_fetch` / `pleb_extract`), with additive `find_result` output schema, single-match enclosing section auto-expansion (`8 KiB` default budget), compact absence output, and honest `certified_absent` reporting (`false` on incomplete shells or truncated extractions).
- **Opt-in slim MCP profile (`pleb mcp --profile core` / `PLEB_MCP_PROFILE=core`)**: Exposes a compact three-tool surface (`pleb_fetch` core reading arguments, `pleb_search` core arguments including `budget`, and `pleb_status`) under `4,096 B` (~900 tokens) with readable descriptions on every exposed property, alongside the default `--profile full` 7-tool catalog under `12,288 B` with 100% top-level property descriptions.
- **Bounded in-memory daemon digest buffer (`daemon.sock`)**: Replays exact `(proxy_key, request_url, class_key, acquired_sha256)` representations from bounded RAM (32 entries / 64 MiB / 300s TTL, zero disk writes under `<state_dir>`) exclusively when `--expect-sha256` / `expected_sha256` is explicitly passed, avoiding repeat requests for eligible HTTP responses on two-step `--outline`/`--find` → `--section` workflows for `Vary: Cookie`, `Set-Cookie`, and `Cache-Control: private` while fail-closing on bare URL lookups, `--no-cache`, `Cache-Control: no-store`, `evidence capture`, CEF, CDP, Web Bot Auth, and authenticated sessions.
- **Opt-in environment proxy mode (`--proxy env` / `PLEB_PROXY=env`)**: Added opt-in per-hop `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` support (exact host, `.suffix`, `*.suffix`, `host:port`, `[IPv6]:port`, IPv4/IPv6 CIDR, `*`; explicitly ignoring `ALL_PROXY`) running on direct `http1` with zero daemon wire-protocol churn, while preserving 1.0 behavior when `--proxy env` is not passed and failing closed for `--render cef` when `NO_PROXY` or split HTTP/HTTPS proxies are active.
- **Ephemeral stdin-only `--cookie-header -`**: Added domain-pinned raw `Cookie:` header handoff (`<= 16 KiB` zeroized stdin read, RFC 6265 validation, `__Host-`/`__Secure-` HTTP `localhost` refusal, TTY and batch-stdin collision refusal) across `pleb fetch` and `pleb crawl` via a unified `JarSource` abstraction.
- **Structural `--source auto` rewrites**: Added Codeberg/Forgejo `/src/` → `/raw/` raw-source rewriting, Discourse `<meta name="generator">` `/raw/<id>` mirror discovery via `markdown_advertisement`, and anonymous Reddit `.rss` rewriting (`strategy: "feed_rewrite"`, separate from forge raw-source rewrites so `pleb evidence capture` is never redirected, terminal on `403`/`429`/challenge with zero HTML fallback).
- **Evaluation harnesses & protocol records**: Added the WebMainBench evaluation harness (`bench/webmainbench/`), the hill-climb record and SOTA comparison ([docs/35-hillclimb-record-and-sota-comparison.md](docs/35-hillclimb-record-and-sota-comparison.md)), the WebMainBench hill-climb protocol with tail-recall guard and holdout look counter ([docs/36-webmainbench-hillclimb-protocol.md](docs/36-webmainbench-hillclimb-protocol.md)), the Goodhart-risk analysis ([docs/37-goodhart-risks-blind-spots-and-automated-climbing.md](docs/37-goodhart-risks-blind-spots-and-automated-climbing.md)), and the `only-cli/oc` comparative adoption plan ([docs/40-oc-lessons-swarm-plan.md](docs/40-oc-lessons-swarm-plan.md)).
- **Homebrew formula update**: Rendered `packaging/homebrew/pleb.rb` for `v1.0.0-rc.3`.
- **Agent-guided search key onboarding**: `pleb setup --json`, `pleb status --json`, and `pleb_status` report `search_onboarding` (`pending`, `declined`, `configured`, with the missing providers while pending). `pleb auth setup` gains `--providers` to ask about named providers only, `--dialog` to ask through a secure-input dialog when there is no terminal (`osascript` on macOS, `zenity`/`kdialog` on Linux, or the `PLEB_ASKPASS` program), and `--decline` to record that the user wants no keys. `pleb auth set` gains `--dialog`.

### Changed

- **Extraction parser consolidation & completeness ledger ([docs/42-extract-parser-consolidation.md](docs/42-extract-parser-consolidation.md))**: Replaced three hand-rolled grammars across `src/extract/` and `src/crawl.rs` with spec-compliant Rust parsers and a typed bitflag ledger (`-2,100` prod LOC, `+2 / 0` direct/transitive crates, `+258.5 KiB` release binary, zero CLI/JSON/MCP/`cite:` wire changes, `src/extract/html_markdown.rs` and `src/extract/dom.rs` untouched):
  - *Wave 1 (`serde_json` `raw_value`)*: Replaced the custom `RawJson` parser/pretty-printer in `src/extract/data.rs` with budget-bounded `O(N)` `&RawValue` streaming while preserving verbatim JSON number spellings for `--find`.
  - *Wave 2 (`pulldown-cmark` `0.13`, `default-features = false`)*: Unified CommonMark/GFM block/inline/link/reference scanning across `focus.rs`, `native_markdown.rs`, `markdown.rs`, and `mod.rs` via `src/extract/cmark.rs`, and emitted standalone top-level code fences on mid-block `--focus`/`--find`/`--offset` excerpts.
  - *Wave 3 (`quick-xml` `0.42`, `default-features = false`)*: Unified namespace-aware streaming XML parsing via `src/extract/xml.rs` (`NsReader`, strict `O(N)` duplicate-attribute checking, `MAX_XML_DEPTH = 64` early abort, XXE/DTD rejection) across RSS/Atom/RDF feeds (`feed.rs`), TimedText XML (`transcript.rs`), and sitemaps (`crawl.rs`), and simplified feed teaser deduplication onto `pulldown-cmark` plain-text projection with `--find` alternate-match protection.
  - *Wave 4 (`bitflags` `CompletenessFlags`)*: Replaced scattered `source_incomplete: bool` flags across `src/extract/` and `src/fetch/` with a 10-flag `CompletenessFlags` ledger (`UPSTREAM_CLIPPED`, `REVEAL_CAPPED`, `MALFORMED_RECORD`, `ALTERNATE_OMITTED`, `LOSSY_DECODE`, `ROW_CAP_TRUNCATED`, `SCANNED_PDF_PAGES`, `INCOMPLETE_SHELL`, `TRANSCRIPT_OMITTED`, `EXCERPT_CLIPPED`).

- **Exa defaults to `lite` search**: pleb now sends Exa `type: lite` ($4 per 1,000 requests instead of $7); `PLEB_EXA_SEARCH_TYPE=auto` restores `auto`. The built-in free-tier allowance follows the type: 2,500 searches a month for `lite`, 1,428 for `auto`. A paired 240-query pilot (docs/39, `scripts/eval/exa_ab.py`) found `lite` 2.9× faster and 43% cheaper with no significant quality loss overall.

- **Free-tier budget defaults**: without a declared budget, Serper is treated as a one-time signup credit pool (conserved, tried after on-pace providers) and Exa as its $10 monthly free grant, 2,500 `lite` searches per UTC month counted locally, which can slow Exa when spend runs ahead but never moves it ahead of the intent order; `--budget free-only` refuses an undeclared Serper. `pleb auth budget` replaces either default; status shows `source: default` while it applies. `pleb auth setup` names each provider's free credits.

- **Search routing third pass**: exact routing now recognises errno names (`ECONNREFUSED`), `CVE-` ids, compiler codes (`TS2345`, `LNK2019`), exception type names (`TypeError`, `java.lang.NullPointerException`) and `file.ext:line`, while `async/await`, `TCP/IP` and `HTTP/2` read as prose; exact queries with `--extra-snippets` try snippet-less providers last; federated fusion weights Exa and Tavily up for `--mode semantic` and Serper for exact queries; an HTTP `400` that names exhausted credits benches the provider like a `402`; Tavily snapshots, which carry no billing cycle, are no longer paced against the calendar month; a long-lived MCP server reuses resolved credentials for up to 5 minutes while the credential files and variables are unchanged.

- **Search routing second pass**: `--site` (and a single inline `site:`) is now enforced on returned results; federated RRF uses `k = 10` over each provider's distinct pages and stops waiting `1.5s` after the first answer; each provider request is capped at `10s` and `--timeout` bounds the whole `auto` chain; the usage refresh delays an answer by at most `750ms`; a Brave burst no longer spills onto a `conserve` provider; fusion and dedup treat scheme, `www.` and mobile `m.` variants as one page and keep hash routes apart; same-host pages with a shared boilerplate snippet are no longer merged unless their titles are aliases. Onboarding: the key dialog closes after 3 minutes and says it is waiting, `setup --json` reports `search_onboarding.state: unknown` instead of dropping the field, the hook entry carries `effect` and `undo`, and CEF install hints name the script shipped beside the binary.
- **Search routing and onboarding audit fixes**: `auto` search moves past an empty answer from SearXNG or DuckDuckGo to the next provider (an empty answer from a metered provider still stands) and returns the empty answer only if every later provider fails. `--budget balanced` now tries providers with unknown remaining credits (a metered Brave plan, Serper or Exa without `pleb auth budget`) after those with known headroom. Each search reads stored credentials once, off the async workers, instead of once for routing and again for the usage refresh, and `search-state.json` writes no longer fsync. Setup and onboarding: `pleb setup --json` reports `restart_hint`, the MCP server instructions and the skill's new First Run section point agents at `search_onboarding`, and an unavailable key dialog fails with kind `dialog_unavailable` and a hint that never suggests piping a key.

- **Pre-GA budget, help, focus, and skill tightening ([docs/41-pre-ga-tradeoff-tightening.md](docs/41-pre-ga-tradeoff-tightening.md))**: Compacted CLI `-h` short help (`fetch -h` -35.7%, `search -h` -47.3%) without altering `--help`; tightened `--focus` with exact-phrase / short-query literal pruning, BM25 tail stop-early, and unmatched long-H1 intro restraint; lowered `DEFAULT_FOCUS_MAX_BYTES` from `16,000` to `8,000` bytes and `pleb search` default `--limit` from `8` to `5`; raised the MCP full-catalog `tools/list` cap from `9,216 B` to `12,288 B` to expose `find`, `budget`, and 100% readable property descriptions; and refined `skills/pleb/SKILL.md` (plain `pleb status`, nuanced search snippet-stop rule, opt-in `--no-links`, and official public JSON API fallback on Exit 2).
- **Article-scope extraction root**: Narrowed `--scope article` selection to the dominant prose container when an article wraps sidebar or secondary blocks (`src/extract/dom.rs`), preserving split-section articles via an inverse corpus guard.
- **Extraction & additive JSON API distillation**: Added `<pre>` sibling-only code toolbar stripping (preserving CodeMirror `.cm-line` wrappers), repeated href-less `<button>` / action-`<a>` micro-control pruning (preserving distinct destination links like arXiv `[pdf]` and rustdoc `source`), single-hop rendered-link tracking-redirect unwrapping in Markdown anchors only (preserving `img src`, crawl discovery, and signed URLs), and additive JSON distillation (single-array envelope unwrapping preserving JSON:API `{data, included}`, wide non-focused constant-field hoisting, 1-level scalar flattening with omitted-column footers, additive `<raw> (YYYY-MM-DD HH:MM:SS UTC)` epoch annotations, and per-record embedded HTML rendering).

### Fixed

- **Charset sniffing (`src/extract/charset.rs`)**: Ignored ASCII-sniffed `utf-16*` declarations in `<meta>` / `<?xml>` (mapping to UTF-8 per WHATWG while preserving BOM and `Content-Type` UTF-16) and added `<?xml encoding="..."?>` sniffing in the first 256 bytes.
- **Visible non-redirect `LoginWall` classification & auth hint**: Classified HTTP 200 non-redirect pages carrying a visible login `<form>` (outside hidden/header/nav/aside/dialog containers) and login title/auth path as `BlockReason::LoginWall` before the `prose_bytes >= 600` early return (preserving hidden login modals and direct `/login` navigation), and emitted a session-expired refresh hint when authenticated requests hit a `LoginWall`.
- **Whole-document pre-projection `--focus` literal verification**: Verified requested literal focus anchors against the complete extracted document before focus projection slices blocks so `missing_literal` warnings accurately distinguish excerpt-only vs whole-document absence.
- **Wave 2.1 dual-model audit hardening (Astra 6.3 + Opus 1M)**: Fixed a single-match `--find` slice panic inside Markdown fence openers (`src/extract/focus.rs`); hardened `--find`/`--focus` completeness honesty across offline JS shells, feed 360 B excerpts and `--max-bytes` pre-clips, partial/scanned PDFs, lossy JSON/NDJSON summaries and 200-row sampling caps, browser `reveal_capped`, lossy unsupported charsets, Unicode case-fold expansions (`sß`), Markdown unescaping/emphasis/code-span visibility, trailing unclosed fences, and batch wire cuts; replaced quadratic DOM micro-control ancestor checks and multi-match `--find` line scans with `O(N)` passes; protected nested `.cm-line` wrappers, `<figcaption>`/filename code headers, global distinct `#fragment` links, `<form>` buttons, Discourse post/page anchors, and presigned URLs during redirect unwrapping; hardened JSON typed-value hoisting, flattening collision disambiguation, embedded-HTML tag parsing (`Vec<B>`/`0<i && i>n`), and GFM table escaping; blocked `SessionCookieJar` cookies from crossing proxy↔direct redirect boundaries; prevented schemeless proxy URL usernames from leaking into error output; required parseable feed bodies before accepting Reddit `feed_rewrite`; narrowed `LoginWall` tutorial-title matching; normalized CEF env-proxy URL comparison; checked CDP+proxy compatibility before touching `--output-dir`; and enforced exact `OsStr == "-"` on `--cookie-header`.
- **Dual-model `xhigh` convergence hardening (Rounds 1–10, Astra 6.3 + Opus 1M)**: Fixed a literal-`\` infinite loop in `--find` and eliminated quadratic hot paths across Markdown line/link/table-column compaction, sparse HTML table padding, MCP metadata budgeting (`ByteCounter` prefix-sum binary search), and CLI `--jsonl` batch fitting; unified CommonMark container/fence tracking, inline-code backtick formatting (normalizing embedded `<br>`/newlines), and literal metadata/frontmatter escaping (`--find` optimistic snippet packing, clipped inline-code protection, literal YAML titles/frontmatter, static `--reveal disclosures` cap completeness propagation, consistent JSON/NDJSON numeric `--find` spelling, 4 MiB clipped CSV/TSV/NDJSON tail dropping, and ragged HTML rowspan expiration); hardened RSS/Atom/JSON Feed coverage and RFC 4287 plain-text entity handling without double-decoding; unified WebVTT/SRT/TimedText transcript parsing (YouTube auto-caption whitespace lines, multi-speaker & multiline `<v>` turns, caption-only inline tag stripping preserving `<10 && size>` and `<email>`, and partial-parse `source_incomplete` propagation); bumped page cache schema to v5 with absolute receipt-time redirect freshness deadlines, stale mirror/redirect origin rediscovery, `406` conditional-validator reset, and sticky `no-store` hop-evidence merging (`HttpCacheEvidence::merge_hop`); and hardened CDP/HTTP/1 escalation (authenticated & passive-attach challenge fail-fast, preserved rendered `DiagnosticHeaders`, HTTP `429` fallback & escalation preservation, and status-200 SPA login/soft-404 hydration).
- **Pre-RC4 ASan libFuzzer & release-harness hardening**: Added `fuzz_markdown_and_data` (`fuzz/fuzz_targets/fuzz_markdown_and_data.rs`) covering `pulldown-cmark`, `serde_json` `raw_value`, and VTT/SRT/`quick-xml` transcript parsers; fixed a bare-CR (`\r`) CommonMark setext-heading slice panic in `src/extract/{cmark,focus,native_markdown}.rs` uncovered by `fuzz_citation_and_cache` (passing `410,268` ASan fuzz executions across all 7 targets with 0 crashes); and updated `scripts/test-release.sh` and `scripts/soak-daemon-mcp.sh` MCP catalog assertions to match the `12,288 B` / `1,536 B` caps.

### Removed

- **Local engineering devlog**: Deleted `docs/devlog.html` and removed its `.gitignore` and `Cargo.toml` `exclude` entries; consolidated release history into `CHANGELOG.md`.

## [1.0.0-rc.3] - 2026-12-13

Third `1.0.0` release candidate and first pre-release published to `MeSH-Inc/homebrew-tap` (see [docs/34-search-credit-budgets.md](docs/34-search-credit-budgets.md)).

### Added

- **Firecrawl search provider**: Added `--provider firecrawl` (`FIRECRAWL_API_KEY`, `pleb auth set firecrawl`) calling `POST /v2/search` without scraping, and included it in `auto` and `federated` routing.
- **Credit-aware search routing**: Weighted `auto` and `federated` routing by each metered provider's remaining credits using Brave `X-RateLimit-*` headers, Tavily `/usage`, Firecrawl `/v2/team/credit-usage`, and user-declared allowances. Added `pleb search --budget <balanced|free-only|ignore>`, `pleb auth budget` (`--monthly`, `--once`, `--paid`, `--policy`), and an additive `budget` object on `SearchProviderStatus`. MCP `pleb_search` follows the saved default `--policy`.
- **Cross-host container packaging**: Extended `scripts/package-release.sh --container` to build Linux release archives (`x86_64`, `aarch64`) from macOS via `--platform` and in-container Cronet downloads.

### Fixed

- **Multi-identifier `--focus` slicing**: Preserved matches across code blocks and excerpt boundaries when multiple identifiers are queried.
- **Brave uncapped monthly limit**: Treated a `0` monthly `X-RateLimit-Limit` header from Brave as uncapped rather than exhausted, and dropped stale snapshots when a header-reporting provider omits cap headers.

## [1.0.0-rc.2] - 2026-12-12

Second `1.0.0` release candidate and first `1.0.0` pre-release published to `crates.io` and GitHub Releases.

### Added

- **macOS notarization tooling**: Added `scripts/notarize-macos.sh` and `--require-notarized` verification via `xcrun notarytool` in `scripts/test-release.sh`.
- **Qualification records**: Recorded libFuzzer/ASan runs across all 6 parser targets, AlmaLinux 9 `x86_64`/`aarch64` kernel tests, `crates.io` dry-run packaging, Apple Developer ID notarization acceptance, and 10-minute daemon/MCP stress soak results in [docs/33-v1-qualification-report.md](docs/33-v1-qualification-report.md).

### Fixed

- **Linux `aarch64` build & container smoke tests**: Removed an `unused_mut` warning in the Linux `aarch64` PDF `seccomp-BPF` filter (`src/extract/pdf.rs`), unset `PLEB_RELEASE_RPATH` during `.buildkite/scripts/ci-verify.sh` container runs so `cargo test` resolves checkout `libcronet.so`, and added `diffutils` plus a Python `cmp` fallback for AlmaLinux 9 release smoke tests.
- **Documentation & metadata parity**: Corrected exit code `2` (`robots.txt` disallowed) vs. `4` (partial batch failure) in `CHANGELOG.md` and [docs/32-migration-0x-to-1.0.md](docs/32-migration-0x-to-1.0.md), aligned `STABILITY.md`, `SECURITY.md`, `README.md`, and `build.rs` on `http1/rustls`, and scrubbed local `file://` links from `docs/18-security-boundaries-citation-integrity-and-retrieval-scaling.md`.

## [1.0.0-rc.1] - 2026-12-12

First `1.0.0` release candidate. Freezes CLI, exit code, schema, MCP, `cite:`, and durable `<state_dir>` contracts; replaces remaining heavy external crates; and incorporates ergonomics and extraction rounds `SREP01`–`SREP07`. See [docs/32-migration-0x-to-1.0.md](docs/32-migration-0x-to-1.0.md) for upgrade details and [docs/33-v1-qualification-report.md](docs/33-v1-qualification-report.md) for qualification evidence.

### Breaking Changes

- **Binary-only `1.0` SemVer boundary (`S01`)**: Marked `[lib]` modules `#[doc(hidden)]` and excluded Rust library APIs from SemVer; compatibility covers the `pleb` CLI binary, exit codes, Draft 2020-12 `pleb schema` contracts, `pleb mcp`, `cite:` URIs, and durable `<state_dir>` formats.
- **Split CLI exit codes (`S04`)**: Separated invalid input (`6`: CLI arguments, malformed URL, invalid `cite:` handle), retryable network/timeout errors (`7`), and integrity/limit/unavailable-renderer errors (`8`: digest mismatch, response too large, evidence tamper/unsupported schema, CEF/CDP unavailable) from generic runtime errors (`1`), challenges/blocks/rate limits/`robots.txt` denials (`2`), HTTP `4xx`/`5xx` status errors (`3`), partial batch failures (`4`), and unsupported/encrypted content (`5`).
- **`"reqwest"` renamed to `"http1"` (`S09`)**: Reported `"http1"` in `FetchOutput.strategy`, `pleb status`, and logs; legacy `"reqwest"` entries in `site-cache.json` and `0.10.0` evidence snapshots normalize on read.
- **Strict RFC 9309 `robots.txt` & fail-closed `map` (`S10`)**: HTTP `429`, `5xx`, timeouts, network failures, and oversized `robots.txt` bodies fail closed (disallow) without caching the failure for 1 hour; other `4xx` responses continue to allow. `pleb map` under public-only policy rejects private/local seed URLs before sitemap discovery.
- **Refusal of credentialed proxy URLs in CEF (`S06`)**: Rejected `--proxy` URLs containing `user:pass@` before spawning `pleb-renderer` so credentials never appear on process `argv`.
- **Explicit error on unsupported `Content-Encoding` (`S09`)**: Built-in `http1` fallback returns a typed `ProtocolMismatch` error on `br`, `zstd`, or non-ASCII `Content-Encoding` instead of passing raw compressed bytes to extractors.
- **Additive-open output schemas (`S04`)**: Allowed additive future fields on `pleb schema` output objects (with explicit `"not": {"required": ["content"]}` on metadata-only output) while retaining `additionalProperties: false` on input schemas.
- **Default `32 KiB` stdout budget & `--raw` bounds**: Plain single-URL `pleb fetch` and multi-URL plain/`--jsonl` batches default to `32,768` bytes on stdout (disabled by `--scope full` or explicit `--max-bytes`; excluded on `--json`, `--raw`, `-o`, `--focus`, `--section`, `--outline`, `--metadata-only`, `pleb extract`, and MCP). `--raw` rejects `--max-bytes`.

### Security

- **Secret & proxy redaction (`S06`)**: Redacted `Debug` output on `RuntimeConfig`, `ProxyConfig`, and `DaemonRequest` (including Web Bot Auth headers); scrubbed `PLEB_PROXY`, `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY` from child processes.
- **Hardened `daemon.sock` (`S06`, `S12`)**: Enforced mutual `peer_cred` UID verification on server and clients, `O_NOFOLLOW` and owner/mode checks on `daemon.lock` and `daemon.log`, `umask(0o077)` in `pleb daemon run`, symlink-refusing state directory cleanup, a 64-connection concurrency cap with bounded error framing, and `4 MiB` `daemon.log` rotation.
- **Public-only MCP mode (`S05`)**: Added `pleb mcp --public-only` (`PLEB_MCP_PUBLIC_ONLY=1`) enforcing DNS-pinned public-IP egress on single-URL `pleb_fetch` and disabling passive `no_navigate` CDP attach and `--proxy`.
- **Pure-safe PDF parsing & worker isolation (`S13`)**: Removed the `unsafe` feature from `hayro-syntax`, added a cross-OS `512 MiB` parent RSS watchdog (`100 ms` poll, `SIGKILL` + reap), and added a Linux (`x86_64`/`aarch64`) post-stdin `seccomp-BPF` filter denying filesystem opens/mutations, sockets, `exec`, and child spawning before parsing PDF bytes.
- **Native dependency SHA-256 pinning (`S11`)**: Upgraded CEF macOS/Linux installers from SHA-1 to SHA-256 verification, added `data/native-deps.json`, and enabled mirror-first Cronet downloads (`MeSH-Inc` release mirror with SHA-256 fallback).
- **Supply-chain policy & advisories (`S16`)**: Added `deny.toml` (`cargo-deny`), deterministic SPDX 2.3 SBOM generation (`scripts/generate-sbom.py`), Buildkite OIDC Cosign attestation, [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md), and patched 6 `RUSTSEC-2026-*` advisories in `Cargo.lock`.

### Added

- **Governance & release infrastructure (`S01`–`S03`)**: Added [STABILITY.md](STABILITY.md), [SECURITY.md](SECURITY.md), [docs/31-native-deps-bump-runbook.md](docs/31-native-deps-bump-runbook.md), `.buildkite/` multi-arch CI/signing pipelines (Tier-1: macOS `arm64`, Linux `x86_64` & `aarch64` on AlmaLinux 9 `glibc <= 2.34`), and `scripts/render-homebrew-formula.py`.
- **Frozen wire contracts & MCP `2025-11-25` (`S04`–`S05`)**: Added typed `block_reason` across challenge errors (including `cookie_wall` for sparse HTTP 200 cookie walls and `rate_limited` for HTTP 429), recovery `hint` fields on CLI JSON errors, guaranteed 1-record-per-input `--jsonl` via compact `{"index":N,"omitted":true,...}` stubs on budget overflow, MCP `2025-11-25` default protocol support, MCP annotations on all 7 tools, and golden contract snapshots (`tests/golden/`).
- **Evidence tooling & versioning (`S07`)**: Added `pleb evidence outline <collection>/<id>` (`--offset`, `--limit`, `--json`) and `pleb evidence verify [collection]` (exits `0` intact, `8` on tamper or `unsupported_schema_version`), decoupled `extractor_version` (`"pleb-extract-e2"`), checked `schema_version` prior to deserialization, unified `@@` diff output with water-filling budget summaries in `pleb evidence diff`, added `--expected-sha256` as an alias for `--expect-sha256`, and froze a `v0.10.0` compatibility fixture.
- **Feed & CLI ergonomic controls (`SREP01`–`SREP07`)**: Added `--max-entries <N>` (default `50`, preserving whole entries under byte limits) on `pleb fetch` and `pleb extract`, `Next-Offset` continuation hints, stderr mirror/negotiation notices and `--verify-blob` confirmation, and support for hyphen-prefixed literal `--focus` / `--section` selectors (e.g. `--focus -shm`, `--section -v`).
- **Versioned site cache (`S08`)**: Upgraded `site-cache.json` to `{ schema_version: 1, entries }` with upgrade from `v0.10.0`, safe fail-to-miss on future schema versions, symlink refusal, and path-scoped CEF cache entries.
- **Fuzzing & conformance suites (`S09`, `S10`, `S13`)**: Added standalone `fuzz/` (`cargo-fuzz`) harnesses across all 6 parser boundaries plus deterministic `tests/parser_fuzz_regression_tests.rs`, `tests/http1_conformance_tests.rs`, and `tests/egress_and_robots_tests.rs`.
- **Rollback-safe `pleb setup` (`S15`)**: Attempted `mcp add` before destructive `mcp remove` and printed a plain-English summary with exact `--hooks fallback` and `--remove` undo commands.

### Changed

- **Owned core dependencies**: Replaced `reqwest` with an owned async HTTP/1.1, `rustls`, and proxy client; replaced `scraper` and `ego-tree` with an owned `html5ever` arena and CSS selector validator; eliminated `brotli` and `brotli-decompressor` via a gzipped PDF CMap bundle; and replaced `tracing` and `serde_path_to_error` with owned implementations (reducing `Cargo.lock` from `222` to `138` packages).
- **Extraction & `--focus` improvements (`SREP01`–`SREP07`)**: Added recursive XY-cut multi-column PDF reading order, whole-document PDF dehyphenation (`hypher`), ligature and CMMI math-glyph repair, Cronet-first `in_dom` reveal, `Vary: Accept` cache isolation, YouTube chapters and stable IDs, headerless GFM tables, CSS-collapsed disclosures, responsive grid deduplication, exact/atomic identifier and structured-data `--focus` (including short pages and explicit miss reporting), and cleanup of copy-page, `docs.rs`, and MediaWiki chrome.
- **Module layout (`S15`)**: Split `src/mcp.rs` into `src/mcp/`, `src/fetch/acquire.rs` into `src/fetch/acquire/`, extracted CLI helpers (`src/auth_command.rs`, `src/cli_output.rs`, `src/skill_setup_command.rs`) from `src/main.rs`, and renamed wave-numbered integration tests by domain.

## [0.10.0] - 2026-12-08

Dependency reduction and hot-path optimization release.

### Changed

- **MSRV raised to Rust `1.92`**: Updated `Cargo.toml` `rust-version` from `1.89` to `1.92`.
- **Owned parser & protocol replacements**: Replaced `pdf_oxide` with an owned `hayro-syntax` + `hayro-cmap` PDF extractor, `htmd` with a direct `ego_tree` Markdown renderer, `tokio-tungstenite` and `futures-util` with owned RFC 6455 CDP WebSocket and `BatchRequestSource` implementations, `robotstxt` with a cached RFC 9309 parser, `psl` with a flattened embedded Mozilla PSL trie, `csv` with an owned RFC 4180 scanner, `tracing-subscriber` with a lightweight stderr subscriber, `reqwest` cookie/decompression features with `SessionCookieJar` and a streaming `Content-Encoding` decoder, and removed `cc` and `urlencoding` (reducing `Cargo.lock` from `376` to `222` packages).
- **Startup & extraction hot paths**: Fast-pathed synchronous CLI commands ahead of Tokio runtime startup, deferred `TransportClient` and `SiteCache` initialization, cached PDF fonts per document, streamed block frames, borrowed lines/section bodies in Markdown compaction and focus/evidence scoring, and tuned `[profile.release]` (`lto = "fat"`, `codegen-units = 1`, `opt-level = "s"`, `strip = "symbols"`, `opt-level = 3` for crypto/compression/PDF crates).

### Fixed

- **PDF rotation & pre-release audit items**: Fixed rotated PDF coordinate mapping and addressed audit findings across evidence capture, DOM pruning, tables, and release profile settings.

## [0.9.2] - 2026-12-08

Egress parity, parser hardening, and CEF lifecycle containment release.

### Security

- **Egress parity**: Enforced fail-closed `--proxy` routing via the HTTP/1.1 client (bypassing Cronet where `proxy_rules` are ignored) and aligned egress checks across sitemaps, subresources, raw fetches, and CEF (`cef/renderer_core.h`).
- **Iterative parser & framing bounds**: Replaced recursive DOM walks with iterative traversals, bounded MCP and CLI stdin framing, and isolated CEF child process groups.

### Fixed

- **macOS CEF code-sign clone leak**: Disabled Chromium code-sign app bundle cloning in `cef/renderer.m` and cleaned stale clone directories during `scripts/install-cef-mac.sh`.
- **UTF-8 & schema edge cases**: Fixed UTF-8 slicing panics, MCP provenance schema mismatches, and standalone skip-link/breadcrumb extraction.

## [0.9.1] - 2026-12-08

Native OS CEF subprocess sandboxing release.

### Security

- **Native CEF subprocess sandboxing (`sandbox-v1`)**: Enabled macOS Seatbelt sandboxing with dynamic framework loading and signed helper bundles, and Linux seccomp/namespace sandboxing verified from browser-side `/proc` (including space-separated zygote cmdlines). Added fail-closed sandbox handshake verification and typed startup errors with no `--no-sandbox` opt-out.
- **Dependency hygiene**: Updated yanked `pin-project-lite` to `0.2.19` in `Cargo.lock`.

### Added

- **Sandbox status reporting**: Surfaced CEF sandbox verification state in `pleb status --json` and canonical macOS CEF launch checks in release smoke tests.

### Changed

- **Extraction & table compaction**: Improved React streaming SSR detection, diagram salience, academic/thread formatting, challenge detection, and blank spacer row/column compaction in Markdown tables.

## [0.9.0] - 2026-12-03

Exact evidence snippet citations, typed privacy refusals, and credential bundles release.

### Security

- **Public-egress & search hardening**: Blocked IANA special-purpose IP ranges on public egress, enforced origin-locked search redirects with a response size cap, hardened `Cache-Control` directive token parsing, and updated `rustls`.
- **Redacted public capture refusals**: Added typed `PublicCaptureRefusal` errors with secret redaction and explicit acquisition mode checks on evidence capture.

### Added

- **Exact snippet citations & Unicode evidence search**: Added byte-offset snippet citations (`cite:<collection>/<id>#<locator>@start..end`) and memory-bounded single-pass Unicode search across evidence collections.
- **Portable credentials & interactive setup**: Added `PLEB_CREDENTIALS` single-env bundles, `pleb auth export`, guided `pleb auth setup` with verification queries, and MCP credential/sandbox state-dir status diagnostics.

### Changed

- **Linearized `--focus` & citation-preserving diffs**: Linearized `--focus` scoring to `O(N)` and preserved stored citation identity during `pleb evidence diff --reextract`.

### Fixed

- **Interstitials & Markdown comments**: Classified hidden JavaScript challenge form interstitials as challenges and fixed Markdown comment headings and reference link handling.

## [0.8.1] - 2026-12-01

Evidence durability and MCP discovery budget hardening release.

### Changed

- **MCP schema caching & wire cap**: Cached MCP schemas via `OnceLock` and tightened the `tools/list` discovery budget below `9,216` bytes.

### Fixed

- **Evidence durability & lifecycle**: Hardened evidence storage durability, file locking, representation provenance, and daemon/CEF shutdown lifecycle.

## [0.8.0] - 2026-12-01

Typed option contract and local verifiable evidence store release.

### Breaking Changes

- **Option vocabulary consolidation**:
  - Renamed `--extract` / `extract` to `--scope` / `scope`.
  - Replaced `--respect-robots`, `--no-robots`, and MCP `respect_robots` with `--robots respect|ignore` (`robots`); renamed MCP `use_sitemap` to `no_sitemap`.
  - Replaced `--format raw` with `--raw` (mutually exclusive with `--format`, `--scope`, and projection flags).
  - Replaced `--no-rewrite` and `--source none` with `--source literal`.
  - Merged `--expand` into `--reveal` (static DOM rescue for `cronet`, passive attach, batches, and `extract`; interactive clicking for `cef` and `cdp`).
  - Removed enum aliases, case folding, and singular MCP `section`.

### Added

- **Local evidence snapshots & `cite:` URIs**: Added `pleb evidence` (`init`, `capture`, `import`, `read`, `search`, `diff`, `list`, `delete`) storing immutable snapshots under `<state_dir>/evidence/` (`0o700` dirs, `0o600` files) with exact UTF-8 citation handles, plus the opt-in `pleb_evidence` MCP tool (`--mcp-access none|read-only|read-write`).
- **Typed option contract & generated schemas**: Added typed argument modules (`src/arguments/`, `src/cli.rs`), generated Draft 2020-12 input schemas via `schemars`, added pre-runtime MCP call planning, and pinned CLI/MCP/documentation parity tests.
- **Signing status**: Reported Web Bot Auth signing status in `pleb auth status`.

### Changed

- **Scoped network options & dev builds**: Scoped network flags to commands that perform network I/O, cached native TLS roots, generated the CEF reveal header at build time, and disabled DWARF debuginfo in `[profile.dev]`.

## [0.7.1] - 2026-12-01

Authority boundary and release binary slimming release.

### Changed

- **Shared request authority**: Extracted a shared validated `PublicRequest` boundary across fetch and exploration paths.
- **Binary & allocation trimming**: Stripped release binaries, trimmed `scraper` crate features, and reduced per-call MCP allocations.

## [0.7.0] - 2026-11-30

Offline machine contracts and structured MCP release.

### Added

- **Offline contract catalog**: Added `pleb schema [operation]` emitting Draft 2020-12 JSON Schemas for CLI outputs, errors, and MCP inputs offline.
- **Multi-section & integrity preconditions**: Added repeatable `--section` / `sections` projection, resource filtering, and `--expect-sha256` digest preconditions.
- **Structured MCP & streaming batch contracts**: Added heterogeneous MCP batch requests, bounded `--jsonl` streaming, negotiated MCP `2025-06-18` `structuredContent` responses, and a compact `tools/list` catalog.

### Fixed

- **Cache & projection edge cases**: Hardened authenticated cues, cache digest ordering, slicing offsets, and OpenAPI truncation handling.

## [0.6.0] - 2026-11-30

OpenAPI operation reader, document outlines, and Linux portability release.

### Added

- **OpenAPI 3.x & Swagger 2.0 reader**: Projected OpenAPI/Swagger JSON specifications into operation sections navigable via `--section "<METHOD> <path>"`.
- **Document outlines & cues**: Added `--outline` and `Sections:` cues to `pleb fetch` and `pleb extract`, and unified ATX/Setext heading navigation.
- **Linux `glibc` packaging guard**: Added container `glibc <= 2.31` mode in `scripts/package-release.sh` and `--max-glibc` verification in `scripts/test-release.sh`.
- **CLI & environment ergonomics**: Made `pleb extract --url` optional, accepted `1`/`0` and `yes`/`no` for boolean `PLEB_*` environment variables, and honored `CODEX_HOME` in `pleb skill install`.

### Security

- **Universal concealed-Unicode stripping**: Extended invisible Unicode tag/control stripping across all cleaned content types and hardened PDF/manifest sanitization.
- **Dependency hygiene**: Updated yanked `sha2` to `0.11.3` in `Cargo.lock`.

### Changed

- **Budget & feed caps**: Capped single-URL `pleb_fetch` output at the MCP document budget and capped content-only multi-entry feed digests to clean excerpts.

### Fixed

- **Challenge & parser edge cases**: Preserved challenge classification on CEF-first and CEF-escalated paths, fixed feed code-fence closure, and fixed OpenAPI operation lookups.

## [0.5.1] - 2026-11-29

Prebuilt Cronet binary distribution release.

### Added

- **Prebuilt Cronet packaging**: Added `scripts/package-release.sh`, `scripts/test-release.sh`, `$ORIGIN` ELF RPATH handling for Linux `libcronet.so`, and prebuilt binary archive support for the Homebrew formula.

### Changed

- **Clean feed summaries**: Preferred concise feed summaries in clean mode with fallback to full entry content.

### Fixed

- **Platform compilation**: Gated a macOS-only hex helper for non-macOS targets.

## [0.5.0] - 2026-11-29

Bounded multi-page exploration and managed skill freshness release.

### Added

- **Bounded `crawl` & `map`**: Unified `pleb crawl` and `pleb map` discovery with pre-dispatch attempt budgets, deterministic BFS ordering, URL alias deduplication, shared `page-cache` reuse, CLI/MCP parity, and `256 KiB` MCP wire caps.
- **Managed skill updates**: Auto-updated managed `SKILL.md` installations on upgrade, added `pleb setup --force`, and reported skill freshness in `pleb status`.

## [0.4.1] - 2026-11-29

### Fixed

- **Tables, fences, CSV, and search pacing**: Fixed HTML `rowspan`/`colspan` rendering, MCP batch code-fence closure, `text/plain` CSV projection, and Brave search burst pacing.

## [0.4.0] - 2026-11-29

Process-isolated PDF/data extraction, anonymous page cache, and MCP batching release.

### Added

- **Isolated PDF & structured data extractors**: Added supervised child-process PDF extraction (`--internal-pdf-extract`) and structured JSON, NDJSON, and CSV extractors.
- **Anonymous `page-cache/`**: Added strictly unauthenticated HTTP pagination caching with conditional `304` revalidation and CAS integrity checks.
- **MCP batching, offline extract, & Linux CEF parity**: Added multi-URL `pleb_fetch` batching, FD-confined offline `pleb_extract`, Linux CEF `v6-meta` parity, and daemon protocol `v6`.

### Security

- **Cache privacy & worker bounds**: Enforced anonymous-only cache admission, `304` CAS race protection, PDF worker supervision/environment scrubbing, auth redaction, and MCP/feed size bounds.

## [0.3.1] - 2026-11-29

### Fixed

- **Progressive tab reveal & wrapped code**: Added scoped `MutationObserver` LCA reveal for non-tabpanel tab widgets, added a brief progressive hydration wait for SSR landmark tablists, preserved wrapped code-block lines, and classified large-bundle human challenges.

## [0.3.0] - 2026-11-29

UI-gated disclosure rescue, declarative reveal, passive CDP attach, and domain-pinned authenticated handoff release.

### Added

- **Visibility, ARIA rescue, & offline extract**: Added 3-state DOM visibility tracking, `--expand` disclosure rescue, `ui_gates` affordance indexing, and the offline `pleb extract` subcommand.
- **Passive CDP attach**: Added `--render cdp --no-navigate` for document-bound snapshots of an already-open loopback CDP tab, with MCP parity.
- **Declarative reveal, scroll, & XHR datasets**: Added `--reveal` and `--scroll`, passive XHR dataset indexing, CEF `v6-meta` protocol, and daemon protocol `v5`.
- **Domain-pinned `storageState.json` handoff**: Added `--storage-state`, `--cookie-domain`, and `--output-dir` with isolated `AuthenticatedRuntime` HTTP execution, an RFC 6265 cookie jar, disposable CDP `BrowserContext` seeding, and enforced Document CSP.
- **Deterministic slicing**: Added `--section` and `--offset` slicing across CLI and MCP fetch.

### Changed

- **Default hook mode & transport resilience**: Changed `pleb setup` Claude Code `WebFetch` hook default to `redirect`, switched resource IDs to deterministic URL hashes, surfaced Cronet internal diagnostics with transient-reset retries, and added bounded HTTP/1.1 fallback on retryable network errors.

### Fixed

- **Extraction noise & login blocks**: Pruned promoted ads, non-landmark upsell sidebars, unconditional hidden classes, decorative empty-alt images, closed dialogs, collapsed ARIA banners, equation layout tables, and duplicate permalinks; classified HTTP `403` login redirects.

## [0.2.0] - 2026-11-27

MCP server, harness setup, encrypted credential vault, and BM25 `--focus` release.

### Added

- **MCP server & harness setup**: Added local stdio `pleb mcp`, `pleb setup` for Claude Code and Codex, Claude Code `WebFetch` hooks (`pleb hook claude-webfetch`), and `pleb auth init-web-bot-auth`.
- **BM25 `--focus` & task eval**: Added `--focus` BM25 section projection on `pleb fetch` and the held-out `bench/task_eval` evaluation harness.
- **Typed content outcomes**: Propagated typed content outcomes and representation identity across fetch and crawl results.

### Security

- **Encrypted credential vault**: Replaced per-provider Keychain fan-out with an AES-256-GCM encrypted credential vault and isolated CEF keyring access.
- **Cloaked-text defenses**: Stripped concealed inline CSS (`opacity:0`, `font-size:0`) and invisible Unicode tag characters during extraction.

### Removed

- **Legacy Reddit rewrite**: Removed the bundled `old.reddit.com` host rewrite rule.

### Fixed

- **Challenge & status handling**: Classified HTTP `200` bot challenges and boilerplate login redirects, hardened `403` diagnostics, cookie jar handling, `406`/`429` recovery, and Markdown angle-bracket unescaping.

## [0.1.0] - 2026-11-26

Initial `pleb` release, forked from `wickproject/wick`, relicensed MIT, and rebuilt as a zero-telemetry local web acquisition CLI.

### Added

- **Transport & warm daemon**: Chromium 154 Cronet + pure-Rust TLS fallback, offscreen CEF (`v5-meta` readiness observer on macOS `arm64`, Linux `x86_64`, and Linux `aarch64` Ozone headless), WebSocket CDP/Kitesurf renderer (`--render cdp`), idle-timeout Unix-socket unified daemon (`daemon.sock` with proxy-partitioned slots), structured `TransportErrorKind`, redirect-time SSRF protection, and RFC 9421 Ed25519 Web Bot Auth signing.
- **Extraction & source negotiation**: Single-pass `O(N)` DOM pruning and Markdown compaction, charset decoding, native Markdown and RFC 8288 `Link` mirror negotiation with forge raw-source resolution (`--source`), RSS 2.0 / Atom 1.0 / JSON Feed 1.1 digests, YouTube metadata and captions, WebVTT/SRT transcripts, inline SVG rescue, resource salience indexing and content-addressed staging (`--stage`), declarative WebMCP tool extraction, and `--format axtree`.
- **Search, exploration, & CLI**: Multi-provider RRF search (Brave, Tavily, Serper, Exa, SearXNG, DuckDuckGo), 3-tier credential storage (`pleb auth`), concurrent multi-URL/stdin batch fetch (`--jsonl`), `pleb crawl` and `pleb map` (recursive gzip sitemaps, `robots.txt`), `pleb skill print`, `pleb status`, and the two-tier corpus evaluation ratchet (`tests/corpus/`).

### Removed

- **Telemetry, hosted services, & anti-bot evasion**: Deleted upstream usage telemetry, hosted Cloudflare worker, Pro tier, CAPTCHA auto-clicker, and browser stealth patches; renamed package and binary to `pleb`.

[Unreleased]: https://github.com/MeSH-Inc/pleb/compare/v1.2.2...HEAD
[1.2.2]: https://github.com/MeSH-Inc/pleb/compare/v1.2.1...v1.2.2
[1.2.1]: https://github.com/MeSH-Inc/pleb/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/MeSH-Inc/pleb/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.19...v1.0.0
[1.0.0-rc.19]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.18...v1.0.0-rc.19
[1.0.0-rc.18]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.17...v1.0.0-rc.18
[1.0.0-rc.17]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.16...v1.0.0-rc.17
[1.0.0-rc.16]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.15...v1.0.0-rc.16
[1.0.0-rc.15]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.14...v1.0.0-rc.15
[1.0.0-rc.14]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.13...v1.0.0-rc.14
[1.0.0-rc.13]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.12...v1.0.0-rc.13
[1.0.0-rc.12]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.11...v1.0.0-rc.12
[1.0.0-rc.11]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.10...v1.0.0-rc.11
[1.0.0-rc.10]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.9...v1.0.0-rc.10
[1.0.0-rc.9]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.8...v1.0.0-rc.9
[1.0.0-rc.8]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.7...v1.0.0-rc.8
[1.0.0-rc.7]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.6...v1.0.0-rc.7
[1.0.0-rc.6]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.5...v1.0.0-rc.6
[1.0.0-rc.5]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.4...v1.0.0-rc.5
[1.0.0-rc.4]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.3...v1.0.0-rc.4
[1.0.0-rc.3]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.2...v1.0.0-rc.3
[1.0.0-rc.2]: https://github.com/MeSH-Inc/pleb/compare/v1.0.0-rc.1...v1.0.0-rc.2
[1.0.0-rc.1]: https://github.com/MeSH-Inc/pleb/compare/v0.10.0...v1.0.0-rc.1
[0.10.0]: https://github.com/MeSH-Inc/pleb/compare/v0.9.2...v0.10.0
[0.9.2]: https://github.com/MeSH-Inc/pleb/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/MeSH-Inc/pleb/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/MeSH-Inc/pleb/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/MeSH-Inc/pleb/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/MeSH-Inc/pleb/compare/v0.7.1...v0.8.0
[0.7.1]: https://github.com/MeSH-Inc/pleb/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/MeSH-Inc/pleb/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/MeSH-Inc/pleb/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/MeSH-Inc/pleb/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/MeSH-Inc/pleb/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/MeSH-Inc/pleb/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/MeSH-Inc/pleb/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/MeSH-Inc/pleb/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/MeSH-Inc/pleb/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/MeSH-Inc/pleb/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/MeSH-Inc/pleb/releases/tag/v0.1.0
