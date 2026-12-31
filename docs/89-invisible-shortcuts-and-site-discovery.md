# 89 — Invisible Shortcuts: Anchor Window-Starts, Deep-JSON Distillation, Escalation APIs & Universal Docs-Index Discovery

**Status:** Approved Architecture Specification (v2 — Reconciled Post-6-Auditor Review & `/grill-me`)  
**Target Releases:** Wave 0 standalone hardening commit on `main` (patch-eligible `1.1.1`); Tracks 1–3 in `pleb 1.2.0` (strictly additive Minor under [STABILITY.md](../STABILITY.md))  
**Baseline:** `main` @ `8c5cd09` (`pleb 1.1.0`, Rust MSRV `1.92`, `EXTRACTOR_EPOCH = 10`, `page-cache` `RECORD_SCHEMA_VERSION = 7`, `search-cache` `v5`, `site-cache` `v2`, `McpProfile::Core` `4,055 B < 4,096 B`, `McpProfile::Full` `12,248 B < 12,288 B`, `ratchet == 1.000` across `241` contracts, `untyped_error_matches == 0`)  
**Research & Audit Lineage:** Comparative teardown of `only-cli/oc` (`v0.5.10`, `4d645bc`), deferred `docs/42` static docs-index scope from [docs/40](40-oc-lessons-swarm-plan.md), empirical round-trip & profile benchmarks in [docs/83](83-round-trip-efficiency-and-acquisition-reuse.md), [docs/84](84-pleb-vs-parallel-mcp-evaluation.md), and [docs/86](86-c6-hosted-competitors-evaluation.md), and independent read-only v1 specification audits by GPT-6.3-Astra (`xhigh`), Claude Opus 5.6 (`xhigh`), and four orthogonal native Gemini auditors (Security/Counterexamples, Architecture/Simplicity, Contracts/State-Machines, Product/Strategic Ceilings).

---

## 1. Problem Statement & Architectural Thesis

### 1.1 Why `oc`-Style Named CLI Shortcuts Do Not Fit `pleb`
`only-cli/oc` (`v0.5.10`) ships `44` JSON site files (`149` verbs, `30` short aliases, `11` DuckDuckGo `site:` fallbacks, `5` MkDocs commands across `4` site files) exposing commands like `oc npm pkg react`, `oc osv vuln CVE-2021-44228`, and `oc astral uv lockfile`. That design solves `oc`'s constraints (CLI-only with no MCP, no BYO multi-provider search, no JS renderer, stateful terminal browsing), but fits `pleb` poorly:

1. **Discovery paradox vs. schema economics:** In [docs/84](84-pleb-vs-parallel-mcp-evaluation.md) §2.4, moving from `McpProfile::Core` (`4,081 B`) to `McpProfile::Full` (`12,248 B`, `+4` tools) increased Claude cache-read tokens by **`+36.0%`** (`p = 0.0001`). Putting `44` site commands into always-loaded prompts/schemas taxes every unrelated task; omitting them leaves LLMs unaware of them or forces a discovery turn (`pleb shortcuts`) costing more than direct `fetch`/`search`.
2. **CLI/MCP split & bitrot:** Top-level site commands leave MCP `pleb_fetch` / `pleb_search` untouched, collide with `pleb`'s verb-first CLI grammar, and create a maintenance treadmill of hardcoded third-party versions (`javase/26`, Ruby `3.4`).

### 1.2 Core Thesis: One Trustworthy Acquisition, Multiple Exact Projections
In [docs/83](83-round-trip-efficiency-and-acquisition-reuse.md) §1, `pleb`'s own tool execution accounted for **~14%** of wall time across the `26` non-pricing Codex tasks; the dominant cost and latency drivers were **extra LLM round trips** (`fetch` → `outline` → `section`, `search` → `fetch` → `outline` → `section`, or `fetch` → `4–8s` CEF SPA render / exit-`2` wall → `search` pivot).

`pleb 1.2.0` eliminates those round trips **without adding 44 CLI aliases or growing `McpProfile::Core`** by unifying acquisition identity, representation relationship, and derivative custody across four sequential workstreams:

- **Wave 0 — Pre-`1.2.0` Hardening Prerequisites (Patch-Eligible `1.1.1`):** Close four pre-existing custody/correctness seams surfaced by the v1 audit (`evidence capture` `SiteRules` rewrite isolation, `SiteRules` `O_NOFOLLOW` + `!is_shared_public_suffix` + per-field merge, `CachedPageEntry::is_mirror_representation()`, and `CompletenessFlags::ALTERNATE_SUBSET` blocking `certified_absent` on partial feeds).
- **Track 1 (Wave 1) — Anchor / `#page=N` / `#L10-L20` Window-Starts & Request-Local Multi-Anchor Reads:** Treat validated URL fragments as **document-absolute window-starts** on bounded Markdown reads (leaving piped/redirected stdout whole, keeping `next_offset` valid, resolving single requested targets cleanly, and acquiring multi-anchor search-read hits once per page).
- **Track 2 (Wave 2) — Generic Deep-Object JSON Distillation, Escalation-Only Structured APIs & Stack Overflow Feeds:** Fix deep REST JSON bloat universally inside `write_json_object` (plus minimal opt-in CLI `--fields`), route alternate representations through shared acquisition/`SessionDigestBuffer` plumbing with typed `RepresentationRelation`, trigger structured APIs **strictly as escalation after `incomplete_shell` (before CEF)** for SPAs (`crates.io`, `osv.dev`, JS-empty `npmjs.com`) with correlated safety/version formatters, and add pre-request Stack Overflow `/feeds/question/<id>` under `--source auto` (mirroring Reddit `.rss`).
- **Track 3 (Wave 3) — Parameterized `PageCache` Docs-Index Discovery, Passive Flywheel & `fuse_rrf`:** Complete deferred `docs/42` for **Sphinx**, **MkDocs/Material**, **`llms.txt`**, and **rustdoc `all.html`** via parameterized `PageCache` (`DiskCacheProfile`) with active discovery in `pleb map`, zero-cost passive generator recording on `pleb fetch`, and cached-only `fuse_rrf` fusion in `pleb search --site` (zero speculative cold probes on unknown hosts, zero unconfigured third-party query transmission).

Track 4 (user-authored `site-rules.json` acquisition recipes) is explicitly **deferred** out of `docs/89` (§9).

---

## 2. Invariant Classification & Scope Boundaries

Every constraint is separated into **Hard Invariant** (release-blocking, `0%` tolerance), **Empirical Design Constraint** (reversible via paired A/B evidence), or **Explicit Deferral / Post-`89` Backlog**.

| Constraint | Class | Guarantee Protected | Concrete Failure If Relaxed | Notes / Narrower Scope |
| :--- | :--- | :--- | :--- | :--- |
| **Zero telemetry & explicit network attribution** ([STABILITY.md](../STABILITY.md) §1.1, [SECURITY.md](../SECURITY.md) §3.1) | **Hard Invariant** | Every outbound request and query recipient is explicitly authorized and documented. | Link-only `pleb search --site` silently sends user queries to unconfigured third parties or probes internal hosts. | Eliminates unconsented `site_search_api` endpoints and speculative cold `--site` probes in Track 3. |
| **Zero anti-bot evasion** ([STABILITY.md](../STABILITY.md) §1.2, [AGENTS.md](../AGENTS.md)) | **Hard Invariant** | Immediate exit `2` on active challenges with zero fingerprint switching or duplicate retries. | Post-challenge retries on `structured_api` `200 OK` WAF pages or multi-probe `docs_index` loops. | Always run `probe_classification` before any fallback; halt remaining origin probes immediately on `403`/`429`/challenge. |
| **Archive immutability & evidence capture identity** ([STABILITY.md](../STABILITY.md) §2–§3) | **Hard Invariant** | Byte-exact `cite:` replay across upgrades; `evidence capture` never silently substitutes partial feeds, lossy views, or user `site-rules.json` rewrites. | Archiving partial API/feed subsets or redirected hosts under a publisher URL; breaking historical `cite:` ranges. | Wave 0 removes `resolve_target_url` from `representation.rs:146`; `CanonicalExtractOptions::canonical()` disables `fragment`, `fields`, and escalated views. Lossless `raw_source` capture remains permitted as today. |
| **Fail-closed SSRF, DNS-pinned `--public-only` & derivative custody** ([SECURITY.md](../SECURITY.md) §3.1) | **Hard Invariant** | Prevents loopback/LAN/IMDS pivots, cross-session credential leaks, and retention of `no-store`/`Set-Cookie` material in caches or derived search results. | Split-horizon LAN replay under `pleb mcp --public-only`; `search-cache` persisting `no-store` index snippets; `<script src>` SSRF. | Applies to raw indexes, negative tombstones, `search-cache` derivatives, and all `docs_index` URLs. Exact TTL/size caps are tunable choices. |
| **Bounded execution** ([STABILITY.md](../STABILITY.md) §1.4) | **Hard Invariant** | Prevents memory, CPU, disk, and latency DoS from adversarial JSON, HTML, or docs indexes. | $O(N^3)$ wildcard traversal on null leaves, 16 MiB gzip/JSON bombs, Tokio worker stalls. | Enforced via `MAX_VIEW_NODE_VISITS`, streaming decompressed byte caps, `crate::work::admit_cpu()`, depth/entry caps, and `<= 3` anchors/page. |
| **Honest completeness & truthful citation** ([STABILITY.md](../STABILITY.md) §1.5) | **Hard Invariant** | Prevents false `certified_absent: true` and unverifiable quotes against mismatched publisher URLs. | `--find` certifying absence on partial npm/crates/SO representations; quoting API JSON while citing HTML URL. | `CompletenessFlags::ALTERNATE_SUBSET` blocks `certified_absent`; typed `RepresentationRelation` directs citations accurately; structured coverage metadata survives wire trimming. |
| **Frozen `1.x` CLI / MCP / Schema compatibility** ([STABILITY.md](../STABILITY.md) §2–§3) | **Hard Invariant** | Preserves existing defaults (incl. whole piped stdout), exit codes `0`–`8`/`130`, additive-open output schemas, and `< 4,096 B` Core / `< 12,288 B` Full wire caps. | Piped `URL#anchor > file.md` silently truncating; required `MapResult` field breaking `1.x` clients; `--no-site-index` leaking into MCP `Full`. | Track 1 window-start preserves piped stdout; Track 2 escalation preserves working HTML; new fields use `skip_serializing_if`; CLI-only flags live in `*CommandLine` structs. |
| **`0 B` net growth on `McpProfile::Core`** (`4,055 B` current, `40 B` under `4,096 B`) | **Empirical Constraint** | Keeps per-turn prompt overhead minimal unless an A/B campaign proves net savings. | Unmeasured token overhead on unrelated tasks. | Soft target under the hard `< 4,096 B` cap (`docs/84` tested `+8.2 KiB`, not `+30 B`). Reversible with paired ablation data. |
| **Deferred avenues** (Track 4 `site-rules.json` DSL, 44 named CLI aliases, RDoc, Node.js `all.json`, Wikipedia REST HTML, GitHub Atom feeds, deterministic entity routing, rustdoc roaring-bitmap shards) | **Deferred (§9)** | Keeps `docs/89` bounded to highest-leverage, low-bitrot primitives first. | Scope bloat and unvalidated maintenance burden. | Tracked explicitly in §9 for post-`89` evaluation. |

---

## 3. Wave 0 — Standalone Hardening Prerequisites (Patch-Eligible `1.1.1`)

Land Wave 0 as a clean standalone commit on `main` before Wave 1 begins. Every item fixes a concrete custody or correctness seam verified in the current `1.1.0` tree:

1. **Remove `SiteRules::rewrite_url` from `pleb evidence capture` (`src/fetch/representation.rs:146`):**
   - `acquire_public_representation_for_evidence_inner` currently calls `super::resolve_target_url(ctx, &requested, options.applies_rewrites())`, letting a local `<state_dir>/site-rules.json` `rewrite_host` rule silently redirect `evidence capture` to another host.
   - Pass `&requested` directly to `resolve_raw_source_candidate` inside `PublicEvidenceCapture`, keeping `site-rules.json` strictly out of immutable evidence capture.
2. **Harden `SiteRules` loading, inheritance, and overlay merging (`src/policy/rules.rs:38-98`):**
   - Load `<state_dir>/site-rules.json` using `fs_private::open_path_without_symlinks` + `owned_by_current_user` + `<= 256 KiB` cap (matching `src/policy/cache.rs` / `src/search/cache.rs`).
   - Enforce `version <= 1` (rejecting unknown future versions with a clear warning).
   - Parse per-host entries independently so one malformed host entry does not discard the entire overlay file.
   - Merge overlay `SiteRule` fields **per-property** over bundled rules rather than whole-host `HashMap::insert` replacement (preventing an overlay tweak from silently erasing bundled `render`/`wait_for_selector` rules).
   - Require `!crate::net_identity::is_shared_public_suffix(parent)` in `SiteRules::get` (`rules.rs:65-70, 94-98`) so a rule on `github.io` or `co.uk` never inherits across unrelated tenant subdomains.
3. **Fix `CachedPageEntry::is_mirror_representation()` (`src/policy/page_cache.rs:241`):**
   - Change `is_mirror_representation()` to test `self.strategy == "markdown_mirror"` rather than `self.extract_base_url.is_some()` (updating the unit test at `page_cache.rs:2485`), so future non-mirror representations that carry an extraction base URL are never misclassified as Markdown mirrors or disqualified from conditional `304` revalidation.
4. **Block `certified_absent` on partial alternate representations (`src/extract/mod.rs`, `src/extract/find.rs`, `src/fetch/acquire/source.rs`):**
   - Add `CompletenessFlags::ALTERNATE_SUBSET` (non-breaking internal bit checked in `find.rs` `certified_absent` gating; preserve existing bit assignments for archived `e2..e10` compatibility).
   - Set `ALTERNATE_SUBSET` on `feed_rewrite` (immediately fixing anonymous Reddit `.rss`, which omits comments/scores/collapsed replies, and covering Wave 2's Stack Overflow feeds and escalated metadata APIs).
   - Add `stateless_anonymous: true` and `named_host: Some(original_host)` on `try_fetch_feed_rewrite` (`src/fetch/acquire/source.rs:1036`), and reject input URLs carrying userinfo, non-default ports, or `credential_query(url)` in `resolve_feed_rewrite` (`src/policy/source.rs:55`) without forwarding sensitive query parameters.

---

## 4. Track 1 (Wave 1) — Exact Anchor / `#page=N` / `#L10-L20` Window-Starts

### 4.1 Core Design: Window-Start in Document-Absolute Coordinates
Track 1 is a **post-acquisition projection convenience on `OutputFormat::Markdown`** that never alters HTTP requests, `PageCacheKey`, `acquired_sha256`, or canonical evidence projections:

1. **Activation rules (strictly additive `1.x` compatible):**
   - Input URL carries a non-empty fragment that passes safe target validation (§4.2).
   - `OutputFormat::Markdown` only (matching `--section` and `--outline` in `src/extract/mod.rs:511-516`; `OutputFormat::Text` and `OutputFormat::Html` leave fragments untouched).
   - `ExtractionScope::Clean` or `ExtractionScope::Article` (never `Full`).
   - Caller passed **none** of `--section`, `--focus`, `--find`, `--outline`, `--structure`, `--offset > 0`, `--raw`, `--metadata-only`, or `--save-evidence`.
   - **Window-start gating (preserves piped/saved stdout):** Apply the anchor jump **only when output is bounded** (MCP single/batch reads, `pleb search --read-bytes`, CLI stdout with `--max-bytes` or default interactive TTY `32 KiB` guard). When CLI output is unbounded (redirected to a file `>` or piped `|`, or `--scope full` without `--max-bytes`), deliver the **whole document from byte `0`** unchanged!
2. **Coordinate & continuation contract (eliminates `next_offset` corruption):**
   - Rather than replacing `doc.content` with a standalone section buffer whose offsets start at `0`, Track 1 slices the **full extracted Markdown starting at the resolved target's document-absolute byte offset `start_offset`** for up to `max_bytes` (preserving clean Markdown fence closure via `truncate_markdown_with_source` and enclosing heading context when jumping into a sub-block).
   - `next_offset` is emitted in **document-absolute coordinates** (`start_offset + consumed_bytes`, or `None` if EOF reached). Calling `--offset <next_offset>` on the same URL resumes at the exact next byte of the document without coordinate drift!
   - `doc.truncated` is set to `true` whenever bytes exist before `start_offset` or after the window end. `options.shows_sections_cue()` stays **enabled** on auto-fragment jumps so sibling/exception headings remain visible (`SKILL.md` compliance).
   - Emit a surface-aware cue (via `Surface` / `SourceAccess`, never hardcoding CLI flags in MCP): e.g., `"Jumped to #<target> (bytes A..B of C); fetch without fragment or inspect outline with expected_sha256 for full page."`

### 4.2 Safe Fragment Validation & Redaction
Parse `ExtractOptions.fragment: Option<FragmentTarget>` explicitly in live fetch / extract (always `None` in `CanonicalExtractOptions::canonical()`, checked in `has_projection_or_slice()` and `matches_canonical_options()`):

- Decode percent-encoding strictly once (valid UTF-8, `<= 128` bytes, zero control chars or concealed Unicode).
- **Special forms (parsed first):**
  - PDF page: case-insensitive `page=<u32>` (`1 <= N <= 10_000`; ignores `&...` trailing viewer params without echoing them) → `FragmentTarget::PdfPage(u32)`.
  - Forge raw-source line range: `L<u32>` or `L<u32>-L?<u32>` (`1 <= start <= end <= 1_000_000`) on `ProjectionRecipe::RawForgeCode` / `RawForgeMarkdown` → `FragmentTarget::SourceLines { start, end }`.
- **Document anchor (`FragmentTarget::Anchor(String)`):**
  - Reject any fragment containing `=`, `&`, `/`, `?`, whitespace, `:~:` (text directives), or matching secret/JWT heuristics (`looks_like_secret_token` / `looks_like_jwt` from `src/history/redact.rs:242-270`, plus opaque `>= 32`-char high-entropy single tokens without word separators). Allow safe UTF-8 letters/digits and standard doc punctuation (`.`, `_`, `:`, `+`, `-`, `(`, `)`) so Unicode headings, Javadoc signatures, and Wikipedia parentheses work.
  - **Landmark wrapper denylist:** Ignore generic page-shell IDs (`top`, `main`, `content`, `main-content`, `body`, `page`, `root`, `app`, `wrapper`, `header`, `footer`, `nav`, and `skip-*`) as whole-document targets (start from byte `0`, no jump).
  - **Zero secret echoing:** When a fragment fails validation or fails to match on the page, **never echo the raw fragment string** in `FetchOutput.warning` or logs — emit the generic message `"Requested URL fragment not found; returning document from start."` (keeping `FetchOutput.url` unchanged for `1.x` compat and `failure_url()` redacting arbitrary fragments as today).

### 4.3 Exact Target-Directed Resolution (Four Anchor Kinds)
Instead of building an arbitrary 4,096-entry ID table across every DOM node, resolve **only the requested target** (`O(N)` single pass, zero overhead on fragment-free fetches):

1. **HTML `#<id>` (`src/extract/dom/mod.rs`, `src/extract/html_markdown.rs`):**
   - Locate the exact matching `NodeId` in the pruned `HtmlTree` (`id` or `<a name>`, exact match first, then `user-content-<id>` for GitHub-rendered HTML, then ASCII case-insensitive fallback).
   - If the target is on `<h1..h6>` or an enclosing `<section id>` whose first block is a heading, or on a root-level content block (`<dt id="json.dumps">`, `<div id="method-i-dig">`, `<p id>`), emit a single ephemeral sentinel marker (stripped before final delivery) that rides safely through `Frame.buf`, `compact_traced_html_markdown`, masthead trimming, and `# {title}` prepending — yielding the **exact post-normalization byte offset** (or withholding the jump cleanly if the node was pruned or dropped inside a nested table/layout frame).
2. **Native Markdown `#<slug>` (`src/extract/focus.rs`):**
   - Exact normalized GitHub/CommonMark slug match against `MarkdownAnalysis::headings()`. Never fall back to fuzzy substring/prefix matching.
3. **PDF `#page=N` (`src/extract/pdf/mod.rs:1024-1044`):**
   - Resolve directly via exact integer lookup in the worker's `page_starts: Vec<(usize, usize)>` (plus `doc.page_count()` and `truncated_by_budget`), **never** via fuzzy heading selector `"Page N"` (which prefix-matched `"Page 4"` → Pages `40–49` when Page `4` was scanned/empty!).
   - Report distinct miss warnings: out-of-range (`N > page_count`), no extractable text (scanned/blank page), or beyond `4 MiB` / `3,000`-page extraction cap.
4. **GitHub/GitLab/Codeberg `#L10` / `#L10-L20` (`src/fetch/representation.rs`, `src/extract/mod.rs`):**
   - On `RawForgeCode` / `RawForgeMarkdown`, compute the exact document-absolute byte offset of 1-based line `start` (with optional `3`-line leading context or exact `start..=end` highlight inside the code fence) — turning one of the highest-frequency coding-agent links into an instant hit!

### 4.4 Wire Metadata & Request-Local Multi-Anchor Search-Read Grouping
- **Unified additive field:** `#[serde(default, skip_serializing_if = "Option::is_none")] pub fragment_matched: Option<String>` (never `fragment_target`) wired consistently across `FetchOutput` (`src/fetch/mod.rs:896`), `FetchMetadataOutput` (`src/fetch/mod.rs:1016`), `BatchItemSuccess` (`src/fetch/batch.rs`), `trim_document_headers` (`src/mcp/fetch.rs`), and `src/schema.rs` (omitted from `ExtractOutput` if `extract` uses `--url` only as base, or explicitly wired identically). Populate `FetchOutput.sections` **only** when a round-trippable Markdown heading selector exists (never raw DOM IDs).
- **Request-local acquisition sharing (`src/search/read.rs`):**
  - Keep `scoped` search reads' `no_cache: true` and `SourceMode::Literal` safety boundaries intact!
  - Fix duplicate network fetches cleanly by **grouping compatible search-read hits by fragment-free acquisition identity (`read_destination(url)`) before dispatch**: acquire each underlying page **once** inside that search-and-read operation, then project the single acquired representation independently for each hit's validated `#anchor` (or `derive_read_focus(query)` fallback when no anchor or anchor misses), preserving original hit order, per-hit `max_bytes`, per-hit errors, and `SearchSnippetFallback`.
  - Update search deduplication (`src/search/mod.rs:1559, 3241, 3325` and `src/search/providers.rs:1410`) to preserve document diversity while attaching up to `3` distinct validated `#anchor` targets per page (never letting one anchor-dense page crowd out distinct domains).

---

## 5. Track 2 (Wave 2) — Deep-Object JSON Distillation, Escalation-Only Structured APIs & Stack Overflow Feeds

### 5.1 Universal Branch-Capped Deep-Object JSON Distillation (`src/extract/data.rs`)
Rather than inventing a 7-primitive DSL to patch 6 registries, fix the root cause in `write_json_object` (`src/extract/data.rs:2120-2214`) so **every REST JSON API on the web** (PyPI, Stripe, GitHub, Kubernetes, AWS, Jira, internal APIs) reads cleanly on turn 1:

- **Two-pass shallow-first projection when `scope == Clean` and `focus.is_none()`:**
  1. Emit top-level scalar and compact inline fields first (preserving key signal like `info.name`, `info.version`, `summary`, `status`, `deprecated`, `yanked`).
  2. Apply a **sibling-branch byte/item budget** to bulky nested subtrees (maps with `> 16` keys or arrays with `> 8` complex objects, such as PyPI `releases` / `urls` or crates.io `versions`): summarize each collapsed branch inline with exact cardinality, estimated byte weight, and key preview (e.g., `- **releases**: object (412 keys, ~11.2 MiB) — keys: 0.1.0, 0.2.0, ..., 2.32.3; inspect with --section releases`), letting agents drill down via existing `--outline` and `--section <key>` (`data.rs:3875`)!
  3. Preserve `ExtractionScope::Full` (`render_full_mode`, bounded `4 MiB` input / `2 MiB` output) and `--find` / `--focus` whole-document semantics unchanged.
  4. Handle the `> 4 MiB` PyPI JSON cliff cleanly: when a `structured_api` JSON body exceeds `MAX_DATA_EXTRACT_BYTES` (`4 MiB`), fall back cleanly instead of returning a `4 KiB` malformed raw excerpt.

### 5.2 Minimal Opt-In CLI `--fields`
Add `--fields <PATH,...>` strictly on CLI `FetchCommandLine` and `ExtractCommandLine` (`hide_short_help = true`, `0 B` in `McpProfile::Core` and `McpProfile::Full`):
- **Minimal, safe path grammar (zero DSL templates, zero predicates, zero link-builders in `data.rs`):**
  - Comma-separated selectors (max `32`), supporting dot paths (`info.version`), array index (`versions.0.num`), and bounded wildcard flatten (`affected[*].package.name`, bounded by `MAX_VIEW_NODE_VISITS = 8_192` visited JSON nodes and `<= 64` scalars per selector).
  - Unmatched selectors are explicitly listed in the coverage metadata (never silently dropped).
- **Structural omission reporting (survives body truncation):**
  - Report projected vs. omitted keys/branches structurally in `ExtractedDocument.warning` (which survives `--max-bytes` and MCP `cut_body`) and additive optional `omitted_fields: Vec<String>` (capped at 16 names + count), with `Surface`-aware recovery text stating bounded `Full` caps (`4 MiB` input / `2 MiB` output) rather than falsely promising "all fields" or printing CLI flags inside MCP. Set `doc.truncated = true` whenever `--fields` omits keys.
- **Validation & canonical isolation:**
  - Validate `--fields` conflicts (`--scope full`, `--raw`, `--stage`, `--outline`, `--section`, `--structure`, `--find`, `--focus`, `--offset > 0`, `--metadata-only`, `--format html`) inside CLI validation (`src/cli.rs` / `src/main.rs`, exit `6`), keeping `tests/arguments_tests.rs:407` (`rule_sites() == 26`) CLI/MCP parity untouched.
  - Pass `ExtractOptions.fields: Vec<FieldPath>` explicitly (always empty in `CanonicalExtractOptions::canonical()`, checked in `has_projection_or_slice()` and `matches_canonical_options()`).

### 5.3 Unified Alternate-Representation Boundary & Escalation-Only `structured_api`
Address the architectural split across `src/fetch/mod.rs:2669-2715`, `src/fetch/acquire/source.rs`, and `src/fetch/acquire/cache.rs`:

1. **Shared acquisition, replay & provenance (`One Acquisition, Multiple Projections`):**
   - Route `raw_source`, `feed_rewrite`, and `structured_api` through shared `SessionDigestBuffer`, daemon `DigestStore`, `PageCache` (`AcceptClass::Raw` under actual endpoint URL with `extract_base_url: None`), `CustodyAdmission::check`, `stateless_anonymous: true`, and `named_host` plumbing.
   - Update `digest_buffer_meta_compatible` (`src/fetch/acquire/cache.rs:538`) and `page_cache_entry_compatible` to admit `"structured_api"` and `"feed_rewrite"` under `SourceMode::Auto` while **excluding both under `SourceMode::Literal`** (so `--source literal --expect-sha256` never replays rewritten API bytes).
   - Introduce typed `RepresentationRelation`:
     - `EquivalentMirror` (`markdown_mirror`, `markdown_negotiated`) → existing canonical-citation note.
     - `RawSource` (`raw_source`) → lossless source file note.
     - `MetadataApi` (`structured_api`) → honest note: `"Structured API representation ({rep_url}) escalated from JS shell at {canonical_url}; cite {rep_url} for quoted API fields and {canonical_url} for the publisher page. API may omit page README prose."` (never calling JSON a "mirror", keeping `verify_quotes` honest!).
     - `PartialFeed` (`feed_rewrite`) → honest note disclosing feed subset semantics + `CompletenessFlags::ALTERNATE_SUBSET`.
2. **Escalation-only `structured_api` (strictly after `incomplete_shell`, before CEF):**
   - When an anonymous `--source auto` HTML fetch classifies as **`incomplete_shell`** (never replacing working server-rendered HTML like `pypi.org`, `rubygems.org`, or `endoflife.date`!), check `resolve_spa_api_escalation(&effective)` **before** escalating to CEF:
     - `crates.io/crates/<name>` → `https://crates.io/api/v1/crates/<name>` (explicitly allowed same-origin API, honest `pleb/<version>` User-Agent per `src/transport/http1.rs:401`, correlated Rust formatter selecting the version matching `crate.max_stable_version` — never blind `versions[0]` — and explicitly noting README absence with `documentation`/`repository` links).
     - `osv.dev/vulnerability/<id>` → `https://api.osv.dev/v1/vulns/<id>` (explicitly allowed host pair, correlated Rust formatter emitting **one structured row per `(package, ecosystem, range, introduced, fixed/last_affected)`** plus `withdrawn`, `aliases`, `severity`, `summary`, `details` — preserving full relational safety semantics!).
     - `www.npmjs.com/package/<name>` (including `@scope/name`, percent-encoded `@scope%2Fname`) → `https://registry.npmjs.org/<encoded>/latest` (explicitly allowlisted cross-domain pair — **not** claimed as same-parent-domain — correlated formatter surfacing `deprecated`, `version`, `license`, `engines`, `dependencies`, `peerDependencies`, and explicitly noting README absence).
   - **Strict guards:**
     - Skipped on `--source literal`, `--raw`, `--format html`, `--render cef|cdp`, `--find` (so `certified_absent` never runs against a partial metadata API!), `collect_links` (`crawl`/`map` preserve HTML link inventory), authenticated contexts, `AcquisitionMode::PublicEvidenceCapture`, `ScopedSearch` (unless the target passes `allowed_hosts` + canonical `ensure_search_site`), or input URLs with userinfo / non-default ports / `credential_query`.
     - Run `probe_classification` **before** JSON parsing so a `200 OK` WAF/Cloudflare HTML challenge terminates immediately (exit `2`, zero retry/fallback). On clean `404` or non-challenge `403`/`429` or `> 4 MiB` JSON, fall through cleanly to normal CEF/incomplete handling rather than turning a renderable page into an API error.
     - Always sets `CompletenessFlags::ALTERNATE_SUBSET`.
3. **Pre-request Stack Overflow `/feeds/question/<id>` under `--source auto` (`src/policy/source.rs`):**
   - Because Stack Overflow HTML returns Cloudflare `bot_challenge` (exit `2`, where zero post-challenge retry applies), extend `resolve_feed_rewrite` cleanly to anonymous `stackoverflow.com/questions/<digits>[/<slug>]` and `/q/<digits>` → `https://stackoverflow.com/feeds/question/<digits>`.
   - **Guards:** Skip when the URL carries a validated numeric `#<answer_id>` fragment (preserving direct answer links), `collect_links` (`crawl`/`map`), `--source literal`, `--raw`, `--format html`, `--render cef|cdp`, authenticated contexts, `PublicEvidenceCapture`, or userinfo/port/`credential_query`. Never forward original query string. Terminal on `403`/`429`/challenge with zero HTML retry. Sets `CompletenessFlags::ALTERNATE_SUBSET` (blocking `certified_absent`) and `RepresentationRelation::PartialFeed`.

---

## 6. Track 3 (Wave 3) — Parameterized `PageCache` Docs-Index Discovery, Passive Flywheel & `fuse_rrf`

Completes deferred `docs/42` cleanly while preserving `SECURITY.md` egress boundaries, zero cold-probe stalls, and `PageCache` code reuse.

### 6.1 Four Universal Multi-Site Producers (`src/docs_index/`, DAG Layer 7)
Register `docs_index` at **Layer 7** (alongside `fetch`, below `crawl` [Layer 8], `search` [Layer 10], `stats` [Layer 11], and `context` [Layer 12]) in `tests/architecture_dag.rs`:

| Producer | Artifact & Discovery Signal | Capability-Specific Retrieval |
| :--- | :--- | :--- |
| **Sphinx** | `searchindex.js` (`Search.setIndex({...})`), detected via `<meta name="generator" content="Sphinx...">` or `<script src="...searchindex.js">` | Exact `objects` symbol lookup → declared `#anchor` (incl. `'-'` sentinel → `{objtype}-{fullname}`), plus `titleterms`/`terms` ranking (no fabricated excerpts). |
| **MkDocs / Material** | `search/search_index.json`, detected via `<meta name="generator" content="mkdocs...">` or `<script src="...search/main.js">` | Section-level title + body scoring with stopword/stem handling, word-boundary body excerpts, and deduplicated repeated headings (`Example (Page)`). |
| **`llms.txt`** | `<root>/llms.txt` (or `<origin>/llms.txt`, `<= 2 MiB`) | Curated Markdown heading + `- [Title](url): desc` inventory (`src/extract/resources.rs:797`). Marked as curated index (lower confidence than full-text index). |
| **Rustdoc `all.html`** | `<crate_root>/all.html` (detected via `<meta name="generator" content="rustdoc">` or `docs.rs/<crate>/<ver>/<crate>/` root) | Pure-HTML item inventory parsed via existing `HtmlTree` (`structs`, `traits`, `fns`, `macros`, `enums`) linking directly to item pages (restores `docs/40` scope without unstable roaring-bitmap JS shards!). |

**Hard parser & security bounds across ALL 4 producers:**
- Execute parsing and ranking inside `crate::work::admit_cpu()` with cooperative `checkpoint()` cancellation.
- Enforce `MAX_DOCS_INDEX_ENTRY_BYTES = 16 MiB` (checked on Content-Length AND streaming decompressed bytes), JSON nesting depth `<= 32`, and `MAX_INDEX_ENTRIES = 50_000`.
- Validate **every** discovered artifact URL (including `<script src>`) and **every** emitted entry URL through one shared same-origin/safe-URL validator (`is_safe_sitemap_url` + per-hop redirect/`robots.txt`/`public_only`/`named_host` enforcement; zero cross-origin, private/loopback, userinfo, or HTTPS→HTTP downgrade URLs).
- Mark declared anchors vs. synthesized anchors distinctly in `IndexCandidate` provenance.

### 6.2 Parameterized `PageCache` (`DiskCacheProfile`) — Zero Duplicate Cache Infrastructure
Instead of writing a second 2,758-LoC disk cache or polluting `site-cache.json` (`v2`):

1. **Parameterize `PageCache` (`src/policy/page_cache.rs`):**
   - Extract `DiskCacheProfile { dir_name, lock_name, gen_name, max_total_bytes, max_entries, default_ttl_secs, max_ttl_secs }` (updating `http_evidence.rs` overflow fallback so profile `max_ttl_secs` governs).
   - Keep `page-cache/` unchanged (`64 MiB` / `256` entries / `300s` default / `3,600s` max, `RECORD_SCHEMA_VERSION = 7`).
   - Instantiate a second `PageCache` for **`<state_dir>/docs-index-cache/`** (`32 MiB` total / `16 MiB` entry / `16` entries / `86_400s` [`24h`] max TTL, always capped by stricter origin `Cache-Control: max-age` / `Expires` / `Age`, inheriting `O_NOFOLLOW`, `0o700`/`0o600`, `CACHEDIR.TAG`, SHA-256 trailers, `CustodyAdmission::check` [`no-store`, `private`, `Set-Cookie`, `Vary`, `transport_used_cookies`, `WebBotAuth`, `verified_public_egress`, `proxy_key`, `redirect_urls` robots replay], `.gen` CAS fencing, LRU, and **`304 Not Modified` revalidation**!).
   - **Parse-before-cache:** Validate the index parser succeeds cleanly before committing bytes to `docs-index-cache/`.
   - **Co-located negative discovery tombstones:** Store short-TTL (`1h`) tombstones for clean HTTP `404`/`410` probes inside `docs-index-cache/` keyed by `sha256(proxy_key || normalized_root_url)` (zero plaintext paths; never cache `429`/5xx/timeouts/challenges; leave `site-cache.json` `v2` completely untouched!).
   - **In-process parsed-index LRU (`RuntimeContext`):** Cache up to `4` parsed `DocsIndex` instances in memory keyed by `(root_url, acquired_sha256)` so repeated MCP queries avoid re-parsing megabyte JSON/JS files.
   - **Lifecycle wiring:** Wire `docs-index-cache.gen` bump + cleanup into `clear_state_dir_with_locks` (`src/context.rs:172-225`), expose counts in `pleb status`, and classify `docs-index-cache/` distinctly in `src/stats/storage.rs` (preventing double-counting under generic storage).

### 6.3 Integration: Active `map`, Zero-Cost Passive `fetch`, and Cached-Only `search --site` (`fuse_rrf`)

1. **Active discovery in `pleb map` / `pleb_map` (`src/crawl.rs`):**
   - Inspect seed HTML for generator hints (`<meta name="generator">`, `<script src>`) alongside `sitemap.xml` and `/llms.txt` (reusing `get_sitemap`'s bounded redirect/`robots.txt`/`public_only` fetch helper; zero disk cache under `AuthenticatedContext`; halt remaining origin probes immediately on `403`/`429`/challenge; never record speculative 404 probes in `failed_pages`).
   - Track URL provenance (`Seed | Sitemap | Html | DocsIndex`) on `RankedUrl` rather than re-probing `discovery.matches` by fragment-stripped URL; rank across all sources before truncation and attach up to `<= 3` subordinate `#anchor` targets per page.
   - Add strictly optional fields to `MapResult` (`src/crawl.rs:1501`) and `format_structured_map` (`src/mcp/explore.rs`):
     - `#[serde(default, skip_serializing_if = "is_zero_usize")] pub from_docs_index: usize`
     - `#[serde(default, skip_serializing_if = "Option::is_none")] pub docs_index_format: Option<String>`
2. **Zero-cost passive flywheel on `pleb fetch` (`src/fetch/mod.rs`):**
   - During ordinary anonymous public HTML extraction (when `verified_public_egress` holds and `!no_cache`), passively note any detected Sphinx/MkDocs/rustdoc generator root in a lightweight metadata hint inside `docs-index-cache/` (`0` extra network requests, `0 ms` added latency!).
3. **Cached-only `fuse_rrf` integration in `pleb search --site` (`src/search/mod.rs`, `src/search/cache.rs`):**
   - **Zero speculative cold probes & zero unconfigured third-party APIs:** Link-only `pleb search --site <host>` NEVER probes unknown hosts cold (no `5s` stalls on WAF sites, no SSRF from `--site`, no query leaks to `api.stackexchange.com` or MDN!).
   - **Strict trigger:** Runs **only** when:
     1. `options.provider == SearchProvider::Auto` (never hijacking explicit `--provider` or `--provider federated`, even when saved `--budget free-only` is active!),
     2. `site_constraints` yields a single normalized host/path (parsed cleanly via `SiteProbeTarget`, rejecting userinfo, ports, `?`, `#`, and private/loopback hosts),
     3. `exclude_site_constraints` is empty, `options.after` and `options.freshness` are `None`, and no inline `after:`/`before:`/`filetype:`/`ext:`/`inurl:`/`intitle:` operators exist (inline `site:` is stripped cleanly from the query before index scoring),
     4. CLI `--no-site-index` (on a new CLI-only `SearchCommandLine` struct with `hide_short_help = true`, leaving `SearchArguments` and MCP `Full` unchanged!) is false,
     5. No `--proxy` is active, and a **fresh or conditionally revalidatable cached index** (or previously passively-discovered root) exists in `docs-index-cache/` with `verified_public_egress == true` (revalidation uses DNS-pinned `TransportClient::public_only` + `robots.txt`).
   - **Fusion instead of premature suppression:**
     - When configured web search providers are available and budgeted, **fuse** verified `docs_index` hits into the ranked result list via existing `fuse_rrf` (`src/search/mod.rs:3228`) — preventing 1 sparse `llms.txt` match from hiding full-text web results on subdomains!
     - Short-circuit web search (spending `0` metered credits, skipping `BudgetRefresh` wait) **only** when (a) no keyed search provider is active / `--budget free-only` has no free-allowance provider, OR (b) the local index returns a high-confidence exact symbol hit (e.g., Sphinx `objects` exact match or rustdoc exact item name) matching all query terms.
   - **Derivative custody in `search-cache` `v6` (`src/search/cache.rs`):**
     - Bump `CACHE_SCHEMA_VERSION` `"v5"` → `"v6"`.
     - Extend `known_provider_name` (`src/search/cache.rs:72`) with non-billable `"docs_index"` (preventing cache-read rejection of both hits and `fallback_from` chains — avoiding paid re-billing!).
     - Include `no_site_index`, `proxy_key`, and active index `acquired_sha256` / `docs_index` state in `compute_cache_key`, and store `verified_public_egress` + effective expiry on `CachedSearchEntry`.
     - **Hard derivative custody rule:** If an index response was `no-store` / `Set-Cookie` (usable in-memory only) or has `< 180s` remaining freshness, propagate that restriction into `search-cache`: never persist `no-store` derivatives, and cap `search-cache` TTL to `min(180s, index_remaining_ttl)`.
     - Wire optional `site_source: Option<String>` across `SearchResponse`, `CachedSearchEntry`, `SearchReadCliOutput`, and `read_search_results`.
   - Update [SECURITY.md](../SECURITY.md) §3.1 to explicitly document DNS-pinned public conditional revalidation of cached docs indexes during `pleb search --site`.

---

## 7. SemVer, Cache Bumps & Contract Matrix

| Surface | Change in Wave 0 (`1.1.1`) / `1.2.0` | `STABILITY.md` Compliance |
| :--- | :--- | :--- |
| **CLI** | Additive `--fields` (`FetchCommandLine`, `ExtractCommandLine`) and `--no-site-index` (`SearchCommandLine`), both `hide_short_help = true`. Existing defaults & piped stdout unchanged. | Compliant (`1.2.0` Minor); short-help budgets (`fetch <= 3,200 B`, `search <= 1,400 B`) preserved. |
| **MCP** | **`0 B` added to `McpProfile::Core`** (`4,055 B < 4,096 B`) and `0 B` added to `McpProfile::Full` input schemas (`12,248 B < 12,288 B`). | Compliant. |
| **Output Schemas (`pleb schema`)** | Strictly optional additive fields (`skip_serializing_if`): `fragment_matched`, `omitted_fields`, `from_docs_index`, `docs_index_format`, `site_source`. Regenerate `tests/golden/{cli_help.txt,schema_all.json}`. | Compliant (additive-open output objects, `contract_version = 2` preserved). |
| **Durable Configs** | `<state_dir>/site-rules.json` backward-readable (`version <= 1`, per-field merge, per-host error isolation). | Compliant. |
| **Disposable Caches & Epoch** | `search-cache` `"v5"` → `"v6"`; `page-cache` stays `v7` (or bumps to `v8` only if stored header changes); `site-cache.json` stays `v2` untouched; new `docs-index-cache/` reuses `PageCache` binary framing. Bump `EXTRACTOR_EPOCH` `10` → `11` **only** when Wave 2 alters canonical `write_json_object` output (updating `tests/golden/contracts-v2.json` and verifying `scripts/check-contract-examples.py` + immutable `e2..e10` replay!). | Compliant. |

---

## 8. Implementation Waves & Verification Gates

Follow [AGENTS.md](../AGENTS.md) Tier 3 Cross-Seam Wave protocol (Wave Header Commit on `main` whenever `sol > 1`; strict Generator–Verifier separation on `tests/corpus/`; full parent loopback + `clippy` + `fmt` + golden verification).

### Wave 0 — Standalone Hardening Commit (`1.1.1`-Eligible)
- **Files:** `src/fetch/representation.rs`, `src/policy/rules.rs`, `src/policy/page_cache.rs`, `src/policy/source.rs`, `src/extract/{mod,find}.rs`, `src/fetch/acquire/source.rs`, `tests/`.
- **Gates:** Verify `evidence capture` ignores local `site-rules.json` `rewrite_host`; `SiteRules` rejects symlinks/`> 256 KiB`/shared public suffixes (`github.io`) and merges per-field; `is_mirror_representation()` passes updated unit tests; `feed_rewrite` sets `ALTERNATE_SUBSET` and never emits `certified_absent: true`.

### Wave 1 — Track 1: Exact Anchor / `#page=N` / `#L10-L20` Window-Starts & Multi-Anchor Grouping
- **Files:** `src/extract/{mod,dom/mod,html_markdown,focus,pdf/mod}.rs`, `src/fetch/{mod,representation,batch}.rs`, `src/search/{mod,read,providers}.rs`, `src/mcp/fetch.rs`, `src/cli_output.rs`, `src/schema.rs`, `tests/corpus/`, `tests/`.
- **Gates:**
  - Offline fixtures: HTML `<h2 id>`, `<section id>`, Sphinx `<dt id="json.dumps">`, GitHub `user-content-*`, Unicode & `()` anchors, Markdown slug, exact PDF `page_starts` `#page=N` (including scanned/empty Page `4` NOT matching `Page 40`!), raw-source `#L10` / `#L10-L20`.
  - Inverse & adversarial gates: piped stdout `URL#anchor > file.md` delivers whole page; `next_offset` continues at document-absolute coordinate; landmark wrappers (`#top`/`#main-content`) deliver from byte `0`; JWT/`ghp_`/`#access_token=` fragments never echo in `warning`; `evidence capture` & `import` ignore fragments; `pleb search --site <loopback> --read-bytes 2000` with 2 anchors on 1 page issues **1** HTTP request while keeping `no_cache: true` + `Literal` intact.

### Wave 2 — Track 2: Universal Deep-Object JSON Distillation, `--fields`, Escalation-Only APIs & SO Feeds
- **Files:** `src/extract/{data,mod}.rs`, `src/policy/source.rs`, `src/fetch/{mod,representation,acquire/{mod,cache,source}}.rs`, `src/cli.rs`, `src/main.rs`, `src/cli_output.rs`, `src/mcp/fetch.rs`, `src/schema.rs`, `tests/corpus/`, `tests/golden/`, `tests/`.
- **Gates:**
  - Offline fixtures: deep arbitrary REST JSON (`write_json_object` branch-capped summary + `--section <key>` drill-down), PyPI `> 4 MiB` fallback, `--fields` path + `MAX_VIEW_NODE_VISITS` DoS bound + `omitted_fields` surviving tight `--max-bytes` / MCP `cut_body`, `crates.io` (`max_stable_version` over yanked/prerelease `versions[0]`), `osv.dev` (correlated multi-package/multi-range `introduced`+`fixed` + `withdrawn`), `npm` (`@scope%2Fname` + `deprecated`), Stack Overflow feed (skipping `#<answer_id>`).
  - Contract gates: server-rendered PyPI/RubyGems/endoflife HTML is **never** silently replaced; `structured_api` fires only after `incomplete_shell` (before CEF) with `pleb/<version>` UA and honest `representation_url` citation note; `probe_classification` catches `200 OK` Cloudflare challenges with zero retry; `SessionDigestBuffer` serves `--scope full --expect-sha256` with zero refetch (and excludes `structured_api`/`feed_rewrite` under `SourceMode::Literal`); `--find` never certifies absence on `ALTERNATE_SUBSET`; `evidence capture` & `evidence diff --reextract` remain byte-exact; `scripts/check-contract-examples.py` and `tests/arguments_tests.rs` green.

### Wave 3 — Track 3: Parameterized `PageCache` Docs-Index Discovery, Passive Flywheel & `fuse_rrf`
- **Files:** `src/policy/page_cache.rs`, `src/http_evidence.rs`, `src/docs_index/{mod,sphinx,mkdocs,llms_txt,rustdoc_all}.rs`, `src/crawl.rs`, `src/fetch/mod.rs`, `src/search/{mod,cache}.rs`, `src/cli.rs`, `src/context.rs`, `src/runtime.rs`, `src/stats/{storage,report}.rs`, `src/mcp/explore.rs`, `src/cli_output.rs`, `src/schema.rs`, `SECURITY.md`, `tests/architecture_dag.rs`, `tests/`.
- **Gates:**
  - Offline parser/ranker suites for Sphinx, MkDocs/Material, `llms.txt`, and rustdoc `all.html` (all via `work::admit_cpu()`, `<= 16 MiB` decompressed cap, `<= 50_000` entries, `<= 32` depth).
  - Security & custody suites: `<script src="http://169.254.169.254/...">` & off-origin index entry rejection; `search-cache` `v6` refusing `no-store` index derivatives and caching both `docs_index` hits and paid fallback chains without re-billing; `verified_public_egress` gating under `pleb mcp --public-only`; `.gen` CAS fencing on `pleb session clear`; zero disk cache under `AuthenticatedContext`; zero speculative cold network probes on unknown `--site` searches; `site-cache.json` untouched at `v2`.
  - End-to-end hermetic loopback test: `pleb map` / passive `pleb fetch` warms `docs-index-cache/` → `pleb search --site <loopback-mkdocs> "lockfile" --read-bytes 2000` fuses/resolves `#anchor` and reads the exact passage in 1 call.

### Wave 4 — Per-Track Paired Ablations (`ab-harness-v6`) Before Tagging `1.2.0`
Before tagging `1.2.0`, run **independent per-track paired ablations** (matching [docs/86](86-c6-hosted-competitors-evaluation.md)'s parent-commit ablation methodology) rather than one confounded combined run:
1. **Track 1 ablation:** Anchor/page/`#L10-L20` window-start + request-local multi-anchor grouping (measuring turn reduction, wrong-target rate, sibling-exception recall, scanned PDF `#page=N` accuracy).
2. **Track 2 ablation:** Generic deep-object JSON distillation vs. escalation-only `structured_api` + SO feeds (measuring CEF escalations avoided, README/quickstart accuracy, `certified_absent` honesty, and neutral `verify_quotes` compliance).
3. **Track 3 ablation:** Cold vs. warm docs-index discovery (`pleb map` + passive `fetch` → `search --site` `fuse_rrf`), including adversarial controls (non-docs WAF `--site` queries, sparse `/llms.txt` recall traps, cold multi-MB index latency).
4. **Regression & unseen confirmation:** Zero regression on `dev_26` and `c6_fresh_16`, plus final confirmation on an unseen family-disjoint developer-research holdout panel.

---

## 9. Deferred Post-`89` Backlog

Explicitly out of scope for `docs/89`, tracked cleanly for future specifications if Wave 4 data warrants them:
- **Track 4 user-local `site-rules.json` acquisition recipes** (typed-slot `api_rewrites`, multi-root `Vec<(path_prefix, docs_index)>`, `pleb doctor` validation) — wait until Tracks 1–3 prove baseline value.
- **Deterministic zero-credit entity routing in `pleb_search`** (`CVE-*`, `GHSA-*`, `RFC NNNN`, `PEP NNNN`, Rust `E####`, extending `is_cve_id` at `src/search/mod.rs:952`).
- **Keyless GitHub Atom feeds** (`/releases.atom`, `/commits.atom`, `/tags.atom`).
- **Unpinned short-TTL same-session acquisition reuse** (addressing the `104` same-trial repeat fetches measured in [docs/84](84-pleb-vs-parallel-mcp-evaluation.md)).
- **Additional docs-index producers** (Ruby RDoc `js/search_index.js`, Node.js `all.json`) and **Wikimedia REST HTML** (`/w/rest.php/v1/page/<title>/html`) if corpus benchmarks demonstrate net value.
- **Optional user-overlay-only CLI alias expander (`pleb go`)** if human CLI workflows demand local bookmarks.
