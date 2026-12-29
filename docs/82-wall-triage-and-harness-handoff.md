# 82 — Wall Triage, Paywall Honesty & First-Party Harness Handoff (`1.1.0`)

**Status:** Audited & Revised (two-pass independent audit against `main` @ `9314129`, synced to landed `docs/81` baseline `6537299`: Pass 1 across 4 read-only lenses — Contract/Types, Security/Custody, Reliability/Testing, Simplicity/Strategy — plus Pass 2 closing adversarial counterexample verification; all findings verified against source and reconciled below)  
**Date:** 2026-12-28  
**Baselines & Release Target:**
- **Baseline:** linear `main` @ `6537299` (incorporating `5fe9916` Parallel.ai search provider and all landed `docs/81` W1–W6 waves; published `v1.0.0` is tagged at `f3e11ea`).
- **Release target:** **`1.1.0`** cut from linear `main` (aligned with [docs/81](81-post-1.0-parallel-gap-upgrades.md) §2). Because `main` already carries additive Parallel provider and schema changes beyond `v1.0.0`, a `1.0.x` patch cannot be cut from linear `main` under [STABILITY.md](../STABILITY.md) §2; each workstream below is classified individually as *patch-eligible bug fix* (backportable to a `v1.0.0` maintenance branch if ever cut) or *`1.1.0` minor additive*.
- **Compatibility envelope:** [STABILITY.md](../STABILITY.md) and [SECURITY.md](../SECURITY.md).

---

## 1. Problem Statement, Upstream Context & Design Premise

`pleb` treats anti-bot evasion, CAPTCHA solving, stealth browser patching, and paywall circumvention as permanent non-goals ([STABILITY.md](../STABILITY.md) §1.2, [SECURITY.md](../SECURITY.md) §3.4). In live research passes inside first-party coding harnesses (Claude Code, Codex CLI, Gemini CLI, Antigravity, Cursor, OpenCode), failing fast with exit code `2` and a typed `block_reason` prevents blind retries — **but codebase inspection isolated five concrete gaps:**

1. **Soft-paywall-truncated pages certify false absence (`certified_absent: true`) and have three edge-case holes.**
   - In [src/extract/mod.rs](../src/extract/mod.rs#L1788-L1812) (`extract_html_draft`, starting at line 1699), when `meta.is_paid_content && options.format != OutputFormat::Html && looks_paywall_truncated(&raw_content)` matches, `pleb` emits a prose warning but sets no `CompletenessFlags` bit (`src/extract/mod.rs:698` is a full 16-bit `u16`). Consequently, `--find` / `find` reports `complete: true, certified_absent: true` on a paywall teaser — violating [STABILITY.md](../STABILITY.md) §1.5 (*Honest completeness*).
   - Under `ExtractionScope::Full`, `looks_paywall_truncated(&raw_content)` (`src/extract/mod.rs:1968-1988`) checks full rendered byte length including nav/footer chrome (`>= 6,000 B` returns `false`), allowing `--scope full` to flip a paywall teaser back to `certified_absent: true`.
   - `no_body_text_warning` sits in the `else` branch (`src/extract/mod.rs:1796`), so a paid/metered JS-empty page swallows the `--render cef` / `--scope full` rescue cue.
   - `walk_json_ld_metadata` (`src/extract/dom/media_and_tables.rs:2037-2058`) reads `isAccessibleForFree` (and `hasPart` items) *before* `if json_ld_is_excluded_type(map) { return; }`, letting an embedded `Offer`/`Comment`/`VideoObject` on a free short page falsely trip `is_paid_content = true` (and `src/extract/dom/mod.rs:254` claims `<meta>` paywall support that `scan_head_and_metadata` does not yet implement).
2. **All seven `BlockReason` variants collapse into one blunt hint, with authority/surface leaks and stderr contradictions.**
   - [src/fetch/mod.rs](../src/fetch/mod.rs#L1404-L1457) (`fetch_error_hint_for`) specializes only authenticated `LoginWall` (`AUTH_LOGIN_WALL_HINT`). Every other `BlockReason` (`cloudflare_challenge`, `bot_challenge`, `edge_waf_block`, `origin_forbidden`, unauthenticated `login_wall`, `cookie_wall`, `rate_limited`) receives `"Do not retry through pleb. Use an authorized alternative source."`, while real HTTP `401` (`src/classify.rs:229`) and HTTP `402` fall through to generic `HttpError` (`exit 3`, generic hint).
   - `fetch_error_hint_for` collapses callers via `surface.is_command_line()`, and `src/evidence_command.rs:41`, `src/mcp/evidence.rs:877`, `src/main.rs:1690` (`crawl`/`map`), `src/mcp/explore.rs:595` (`pleb_crawl`/`pleb_map`), and passive CDP attach (`FetchTarget::AttachCdp`, `src/transport/cdp/attach.rs:904-925`) all route through `CliFetch` / `McpFetch` without carrying public-only, evidence-capture, passive-attach, or `McpProfile::Core` authority context.
   - [src/cli_output.rs](../src/cli_output.rs#L853-L877) suppresses wall hints on plain CLI stderr for everything except authenticated `LoginWall`, and `plain_error_message` stamps `[block_reason: rate_limited; do not retry via pleb]` even on transient `429` rate limits.
3. **Batch, search-read, and traversal failure surfaces are out of sync and lack unconditional snippet sanitization.**
   - Plain `pleb search --read-bytes` / `--outline` (`src/main.rs:1643-1688`, `print_search_read_items`) omits `fail.block_reason`, omits `snippet.published_date` and `extra_snippets`, prints bare `Search-Snippet:` without unverified index provenance, and relies on TTY-only `println_terminal` (`src/cli_output.rs:772`) — leaving piped agent stdout open to concealed Unicode (Tags/bidi) and `\n`/`\r`/`U+0085`/`U+2028`/`U+2029` header spoofing (`## [2/3] ...`) because `sanitize_search_result` (`src/search/mod.rs:3295`) uses `strip_concealed: false` and has no per-snippet byte cap.
   - Plain multi-URL `pleb fetch` batch (`src/main.rs:1525-1544`) hardcodes only `is_auth && LoginWall` for hints; legacy MCP text batch (`src/mcp/fetch.rs:851-862`) omits `block_reason`, unverified snippet labeling, and `extra_snippets`; structured JSON/MCP `SearchSnippetFallback` (`src/fetch/batch.rs:163`) carries no `origin_verified: false` flag; and `CrawlFailure` (`src/crawl.rs:246`) drops `block_reason` completely across CLI and MCP `crawl`/`map`.
4. **Search-pivot advice interacts with `docs/81` W3 thrash warnings.**
   - Without session-scoped walled-host awareness, telling an agent to pivot via `pleb_search` after an exit-2 challenge can trip [docs/81](81-post-1.0-parallel-gap-upgrades.md) W3's per-host repeat-search warning (which recommends `pleb_fetch(render="cef")`), risking a challenge retry loop (`friction:challenge_retry`).
5. **Documentation splits escalation guidance and under-specifies custody tiers.**
   - [skills/pleb/SKILL.md](../skills/pleb/SKILL.md#L27) has one sparse sentence on `block_reason`, while [README-FULL.md](../README-FULL.md#L983-L993) (`Deterministic Escalation Matrix`) omits `edge_waf_block`, `origin_forbidden`, `rate_limited`, `402`, paywall truncation, least-privilege browser-handoff boundaries, and the note that `pleb setup` default `--hooks redirect` leaves interactive browser tools untouched.

### Upstream (`wickproject/wick`) & First-Party Harness Context

Inspecting upstream `wickproject/wick` through `v0.13.18` (2026-12-01) reinforces why `pleb` must stay evasion-free:
- Wick added CEF 158 `stealth.h` + cross-iframe/worker Chrome brand spoofing (PRs #41, #43), AWS WAF HTTP `202` PoW token harvesting (`rust/src/waf_token.rs`, PR #33), DataDome CapSolver integration (`rust/src/captcha_auto.rs`, PR #34), a macOS-only `WKWebView` CAPTCHA popup (`rust/captcha/solver.m`), headless fallback to the user's installed Google Chrome (`rust/src/chrome.rs`, PR #40 — risking IP/fingerprint co-scoring and macOS Dock/link-click hijacking), and Cloudflare D1 telemetry (`telemetry-d1`).
- Conversely, **every major first-party coding harness** (Claude Code, Codex CLI, Gemini CLI, Antigravity, Cursor, OpenCode) keeps its stateless fetcher evasion-free and resolves walls via **search-index grounding** (Codex `cached`, Gemini `urlContext`, Exa/Parallel/Tavily excerpts) or **real-browser human-in-the-loop handoff** (`claude --chrome`, Antigravity `browser` pane, Cursor Browser, `chrome-devtools-mcp --autoConnect`).

`pleb` already owns the right local primitives (`BlockReason`, `SearchSnippetFallback`, isolated `--storage-state --cookie-domain [--render cdp]` disposable `BrowserContext`, 6-method read-only passive `cdp_attach`, `pleb extract`, local-only `pleb evidence import`, and RFC 9421 `web-bot-auth`). The workstreams below close the completeness bugs, enforce custody-safe surface routing, and align all surfaces cleanly.

---

## 2. Compatibility & Release Classification (`STABILITY.md` §2)

All changes land on linear `main` targeting **`1.1.0`** (alongside [docs/81](81-post-1.0-parallel-gap-upgrades.md)):

| Workstream | Contract Class (`STABILITY.md` §2) | Schema / Exit-Code / Storage Impact |
| :--- | :--- | :--- |
| **W1** (Paywall `CompletenessFlags`, `Scope::Full`, `no_body_text_warning`, JSON-LD scope) | Patch-eligible bug fix (`1.1.0` delivery) | Widens internal `CompletenessFlags` `u16 -> u32` (matches existing on-disk `SnapshotRecord.completeness_flags: Option<u32>`); preserves archived snapshots & `EXTRACTOR_EPOCH = 9`; preserves `ContentOutcome` |
| **W2** (Authority- & surface-aware wall hints + bounded `SessionWalledHosts` for `docs/81` W3) | Patch-eligible bug fix (`1.1.0` delivery) | Preserves frozen exit codes (`401`/`402` stay `exit 3`, `kind: "http_error"`), JSON `ErrorEnvelope` & `McpToolError` 4-key shapes, and `pleb_trace.py` regex; zero MCP `tools/list` wire-cap impact |
| **W3a** (Ingestion & render-time snippet sanitization + plain/legacy batch & search-read parity) | Patch-eligible hardening (`1.1.0` delivery) | Zero JSON/MCP schema changes; hardens piped non-TTY & structured snippet sanitization and caps |
| **W3b** (`SearchSnippetFallback.origin_verified` optional `const: false` + `CrawlFailure.block_reason`) | `1.1.0` Minor additive | Strictly optional additive properties under frozen `contract_version = 2` (`STABILITY.md` §3); `1.0.0`-shaped payloads stay schema-valid; updates `tests/golden/schema_all.json` & `tests/cli_tests/schema.rs` |
| **W4** (Lean `SKILL.md` invariants + consolidated `README-FULL.md` Escalation Matrix & Harness Handoff) | Patch-eligible docs/skill (`1.1.0` delivery) | Preserves all `tests/cli_tests/cli.rs` capability anchors, `tests/cli_tests/documentation.rs` invocation checks, and `SKILL.md` checksum upgrade path |

**Zero MCP `tools/list` budget impact:** `docs/82` adds zero MCP tools and zero input parameters, leaving `docs/81`'s `< 4,096 B` core and `< 12,288 B` full catalog caps untouched.

---

## 3. Workstreams

### W1 — Paywall-Truncated Completeness Honesty (Patch-Eligible, `1.1.0` Delivery)

**Target files:** `src/extract/mod.rs`, `src/extract/dom/media_and_tables.rs`, `src/extract/dom/mod.rs`, `src/evidence/store.rs`, `tests/extract_tests.rs`, `tests/evidence_tests.rs`, `tests/corpus/`, `tests/corpus_evaluation/ratchet.txt`, `README.md`, `README-FULL.md`.

#### Problem & Verified Storage Invariants
- `CompletenessFlags` (`src/extract/mod.rs:698`) is currently `u16` with all 16 bits (`0..=15`) full. **It is NOT in-memory only:** `SnapshotRecord.completeness_flags: Option<u32>` (`src/evidence/store.rs:425, 600`) persists `.bits()` to `<state_dir>/evidence/<col>/snapshots/<id>.json`, hashes it into `structure_digest` (`src/evidence/store.rs:452`), and drives `StructureSource.incomplete` (`src/evidence/ops.rs:1058`).
- Because the on-disk column is already `Option<u32>` and `ops.rs:1058` checks `bits != 0`, widening `CompletenessFlags` to `u32` and assigning bit `1 << 16` (`65536`) is 100% backward-readable and preserves archived snapshot immutability (`STABILITY.md` §2).
- Widening `u16 -> u32` turns the two `u32::from(...bits())` sites in the repo — **`src/evidence/store.rs:600`** and **`tests/evidence_tests.rs:4141`** — into `clippy::useless_conversion` under `-D warnings`; both must be simplified to direct `.bits()`.
- *(Verified closed)* `check_projection` (`src/extract/mod.rs:514-530`) and `src/schema.rs:789-801` already reject `--find`/`--focus`/`--structure` with `OutputFormat::Html`, so `--format html` + `--find` cannot occur.

#### Refactor Design
1. **Shared durable bit-allocation table (`src/extract/mod.rs:698`):**
   - Widen `pub struct CompletenessFlags: u32`.
   - Assign `const PAYWALL_TRUNCATED = 1 << 16;` (`65536`).
   - Reserve `1 << 17` explicitly in a doc comment for [docs/81](81-post-1.0-parallel-gap-upgrades.md) W1a (partial-hydration completeness, if needed) so parallel waves never collide on durable `structure_digest` bit positions.
   - Keep `EXTRACTOR_EPOCH = 9` (`src/extract/mod.rs:52`); existing archived snapshots remain untouched and byte-identical, while new paywalled-teaser captures persist `completeness_flags: Some(65536)` and surface `StructureSource.incomplete = true` honestly.
2. **Fix all three paywall-honesty holes cleanly:**
   - **Wire `PAYWALL_TRUNCATED` on paywall truncation (`src/extract/mod.rs:1788-1812`):** Set `completeness |= CompletenessFlags::PAYWALL_TRUNCATED` whenever paywall truncation triggers. Downstream effects of `source_complete = false`: `FindResult.complete = false` and `certified_absent = false`; `StructureView` reports `Partial` (`incomplete_document`); `--focus` switches to `WholeDocLiteralCheck::Unknown` (disabling whole-doc absence claims).
   - **Decouple `ExtractionScope::Full` from chrome inflation (rare-path `Clean` check, NOT `metrics.prose_bytes`):**
     - `extract_html_draft` (`src/extract/mod.rs:1699-1788`) consumes `doc: ParsedHtml` by value before line 1788, and `doc.text_metrics().prose_bytes` (`src/extract/dom/metrics.rs:254, 326-331`) accumulates unpruned `<body>` text including `<nav>`/`<footer>`/`<aside>` chrome (so neither is usable for `Scope::Full`).
     - Instead, strictly on the rare path `meta.is_paid_content && options.format != OutputFormat::Html && options.scope == ExtractionScope::Full`, clone the inner `Html` tree before consuming `doc` (matching `ParsedHtml::satisfies_reveal` at `src/extract/dom/mod.rs:766`) and run uncapped `ExtractionScope::Clean` plain-text extraction to feed `looks_paywall_truncated(&clean_probe)`. On `Clean`/`Article`, keep using `&raw_content` with zero extra work.
   - **Compose `no_body_text_warning` instead of suppressing it (`src/extract/mod.rs:1788-1798`):** Replace the `if / else` with warning composition (joining with `; ` alongside `withheld_hidden_text_warning`) so a paid/metered page with pruned/JS-empty body text still surfaces the `--render cef` / `--scope full` rescue cue. Update `README-FULL.md:991` from `` `warning` beginning `no body text was extracted` `` to `` `warning` containing `no body text was extracted` ``.
   - **Fix JSON-LD `excluded_type` ordering (including `hasPart`) & `<meta>` parity (`src/extract/dom/media_and_tables.rs:2037-2058`, `src/extract/dom/mod.rs:254`):** Check `if json_ld_is_excluded_type(map) { return; }` *before* inspecting `isAccessibleForFree` / `hasPart`, and also check `!json_ld_is_excluded_type(part_obj)` inside `hasPart` objects/arrays so an embedded `Offer`, `Comment`, or `VideoObject` on a free short page cannot falsely trigger `is_paid_content = true`. Either add `<meta itemprop="isAccessibleForFree" content="false">` / `<meta property="article:content_tier" content="locked">` support (gated by inverse tests) or update the comment at `src/extract/dom/mod.rs:254` to reflect JSON-LD-only behavior accurately.
3. **Fixtures & `README.md` parity:**
   - Add sanitized `frontier_` → `ratchet` corpus fixture(s) in `tests/corpus/`, update `tests/corpus_evaluation/ratchet.txt` (`corpus_evaluation.rs:1244-1251`), AND update the on-disk fixture count in `README.md:78` (hard-asserted by `tests/cli_tests/documentation.rs:398-410`).
   - Because `ExpectedFind` (`tests/corpus_evaluation.rs:114-117`) checks only `(total_matches, certified_absent)`, put explicit assertions for `find_result.complete == false`, `CompletenessFlags::PAYWALL_TRUNCATED`, `warning.is_none()`, and `SnapshotRecord.completeness_flags == Some(65536)` in `tests/extract_tests.rs` and `tests/evidence_tests.rs` across all bands:
     - `< 2,500 B` paid teaser (`PAYWALL_TRUNCATED`, `complete == false`, `certified_absent == false`);
     - `2,500..6,000 B` paid teaser *with* paywall prompt (`PAYWALL_TRUNCATED`);
     - `2,500..6,000 B` paid article *without* paywall prompt (**inverse:** `warning.is_none()`, `certified_absent == true`);
     - `>= 6,000 B` full subscriber article even mentioning `"already a subscriber"` in prose (**inverse:** `warning.is_none()`, `certified_absent == true`);
     - `Scope::Full` paid teaser (`400 B` article + `6,500 B` `<nav>`/`<footer>`/`<aside>` chrome) → `PAYWALL_TRUNCATED`, `complete == false`, `certified_absent == false`;
     - Free short page with embedded JSON-LD `Offer { isAccessibleForFree: false }` or `Article { hasPart: [VideoObject { isAccessibleForFree: false }] }` (**inverse:** `warning.is_none()`, `certified_absent == true`);
     - Paid JS-empty page with `>= 200 B` pruned chrome (both paywall and `no_body_text_warning` composed);
     - Multi-term `--find`, `--focus`, `pleb extract`, and `pleb evidence import` persistence.

---

### W2 — Authority- & Surface-Safe Wall Recovery Hints + `docs/81` Coordination (Patch-Eligible, `1.1.0` Delivery)

**Target files:** `src/fetch/mod.rs`, `src/cli_output.rs`, `src/evidence_command.rs`, `src/main.rs`, `src/mcp/mod.rs`, `src/mcp/fetch.rs`, `src/mcp/explore.rs`, `src/mcp/evidence.rs`, `src/fetch/tests.rs`, `src/mcp/wire_tests.rs`, `tests/daemon_tests.rs`, `tests/cli_tests/cli.rs`, `bench/ergonomics/test_harness.py`, `bench/eval_e4/`.

#### Refactor Design
1. **Explicit `ErrorAdviceContext` (enforcing surface, custody, and `McpProfile::Core` invariants at compile time):**
   Replace binary `surface.is_command_line()` wall-hint branching with a small typed context enum in `src/fetch/mod.rs` (keeping `CLI_UNSUPPORTED_CONTENT_HINT` scoped strictly to `CliFetch { .. }`):
   - `CliFetch { authenticated: bool }` (`pleb fetch`, single & batch — non-attach)
   - `CliAttachCdp` (`pleb fetch --render cdp --no-navigate` — private/non-public tab custody per [SECURITY.md](../SECURITY.md) §3.3; never advises external `pleb search` or opening another browser)
   - `CliTraversal { authenticated: bool }` (`pleb crawl`, `pleb map` via `traversal_error` at `src/main.rs:1690` — never emits `map`-invalid bare `--storage-state` or fetch-only `--no-navigate`/`--stage`)
   - `CliEvidence` (`pleb evidence capture` & `pleb fetch --save-evidence` via `From<EvidenceError> for CliError` at `src/evidence_command.rs:36` — strictly public-capture guidance; preserves `RobotsDisallowed` hint at line 42 without double `; hint:`)
   - `McpFetch { public_only: bool }` (`pleb_fetch` non-attach via `tool_error_from_fetch` at `src/mcp/mod.rs:720` — valid across **both** `McpProfile::Core` and `McpProfile::Full`; **never** names `pleb_extract`, **never** emits CLI flags, and under `public_only == true` **never** advises handing an untrusted URL to an interactive/signed-in browser)
   - `McpAttachCdp` (`pleb_fetch(render="cdp", no_navigate=true)` — private tab custody; never advises external `pleb_search` or opening another browser)
   - `McpTraversal` (`pleb_crawl`, `pleb_map` via `traversal_tool_error` at `src/mcp/explore.rs:593` — strictly public-only guidance, identical custody posture to `McpFetch { public_only: true }`)
   - `McpEvidence` (`pleb_evidence(action="capture")` via `evidence_tool_error` at `src/mcp/evidence.rs:873` — strictly public-source guidance only; never mentions signed-in browsers or `pleb_extract`)

2. **Collapse 7 `BlockReason`s + `401`/`402` into 4 clean, non-redundant semantic classes (all compile-time `&'static str`, zero untrusted interpolation, zero `CLAP_ERROR_MARKERS`):**

   | Wall Class | `CliFetch { auth: false }` | `CliFetch { auth: true }` | `CliAttachCdp` / `McpAttachCdp` | `CliEvidence` / `McpEvidence` | `McpFetch { public_only: false }` | `McpFetch { public_only: true }` & `McpTraversal` |
   | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
   | **Wait / Backoff** (`RateLimited`) | `"Rate limited by origin; pause before retrying, or pivot to another domain via pleb search --exclude-site or official APIs."` | `"Rate limited by origin; pause before retrying rather than sending private URLs to external search."` | `"Rate limited on the attached browser tab; pause before retrying rather than sending tab context to external search."` | `"Rate limited by origin; pause before retrying or capture an alternate permitted public source."` | `"Rate limited by origin; pause before retrying, or pivot to another domain via pleb_search (exclude_site) or official APIs."` | Same as `McpFetch { public_only: false }` |
   | **Access / Bot / WAF / Cookie Gate** (`CloudflareChallenge`, `BotChallenge`, `ChallengeBlocked`, `EdgeWafBlock`, `OriginForbidden`, `CookieWall`) | `"Pivot to another source via pleb search --exclude-site or official APIs, or open in a browser and read a saved file with pleb extract <file>."` | `CookieWall`: `"Session or consent cookies were rejected; refresh --storage-state <file> --cookie-domain <host> or read a saved file with pleb extract <file>."` Other: `"Access blocked for this authenticated target; do not send private URLs to external search—save locally for pleb extract <file>."` | CLI: `"Blocked in the attached browser tab; resolve directly in that tab or save locally for pleb extract <file> (do not send private URLs to external search)."` MCP: `"Blocked in the attached browser tab; resolve directly in that browser tab rather than sending tab context to external search."` | CLI: `"Public capture cannot fetch walled pages; pivot to a permitted public source, or use local-only pleb evidence import for authorized files."` MCP: `"Public capture cannot fetch walled pages; pivot to a permitted public source."` | `"Pivot to another source via pleb_search (exclude_site) or official APIs, or for user-trusted URLs hand off to an interactive browser."` | `"Pivot to another public source via pleb_search (exclude_site) or official APIs; do not hand untrusted URLs to a signed-in browser."` |
   | **Auth Gate** (`LoginWall`, plus `HttpError { status: 401 }` keeping exit `3`) | `"Use a public API/source, or if authorized pass --storage-state <file> --cookie-domain <host> or save locally for pleb extract <file>."` | `AUTH_LOGIN_WALL_HINT` (`"Session cookies expired or rejected; refresh --storage-state or --cookie-header."`) | Same as Access Gate (`CliAttachCdp` / `McpAttachCdp`, advising sign-in directly in the attached tab) | Same as Access Gate (`CliEvidence` / `McpEvidence`) | `"Use a public API/source, or if user-authorized read via an interactive signed-in browser."` | `"Origin requires authentication; pivot to an authorized public source via pleb_search or official APIs."` |
   | **Payment Gate** (`HttpError { status: 402 }`, keeping frozen exit `3`) | `"Origin requires payment (HTTP 402). Pivot to open primary sources via pleb search, or if subscribed save locally for pleb extract <file>."` | `"Origin requires payment (HTTP 402); do not send private URLs to external search—if subscribed save locally for pleb extract <file>."` | CLI: `"Origin requires payment (HTTP 402) in the attached tab; if subscribed resolve in that tab or save locally for pleb extract <file>."` MCP: `"Origin requires payment (HTTP 402) in the attached tab; if subscribed resolve in that browser tab."` | Same as Access Gate (`CliEvidence` / `McpEvidence`) | `"Origin requires payment (HTTP 402). Pivot to open primary sources via pleb_search, or if subscribed use an interactive browser."` | `"Origin requires payment (HTTP 402). Pivot to open public primary sources via pleb_search."` |

   - **`CliTraversal { auth: false }` (`pleb crawl` & `pleb map`):**
     - Wait/Backoff, Access Gate, Payment Gate: same as `CliFetch { auth: false }`.
     - Auth Gate: `"Use a public API/source, or if authorized fetch with pleb fetch --storage-state <file> --cookie-domain <host> or save locally for pleb extract <file>."` (Explicitly names `pleb fetch` so callers of `pleb map` — which does not accept `--storage-state` — never hit exit `6`.)
   - **`CliTraversal { auth: true }` (`pleb crawl --storage-state ...`):** same as `CliFetch { auth: true }` (none of those cells suggest `--render cdp` or `--no-navigate`).

   **Hard invariants enforced across every cell:**
   - **Zero `pleb_extract` mentions on MCP:** `pleb_extract` is absent from `McpProfile::Core` and confined to `<state_dir>/artifacts/` (`0600`, no binary PDFs inline) in `McpProfile::Full`, so advising it for user-saved files causes `-32602` errors or nudges users to copy private files into anonymous `artifacts/`.
   - **Zero CLI flags on MCP:** `AUTH_LOGIN_WALL_HINT` is gated strictly on `matches!(ctx, CliFetch { authenticated: true } | CliTraversal { authenticated: true })`.
   - **Zero invalid partial CLI invocation flags:** Every CLI hint proposing a new `--storage-state` invocation includes `--cookie-domain <host>` (and `pleb fetch` on `CliTraversal`); `AUTH_LOGIN_WALL_HINT` remains the preserved existing-session refresh message (`src/fetch/mod.rs:1373`); full passive CDP attach syntax (`--render cdp --cdp-url ... --no-navigate <ORIGIN>`) lives in `README-FULL.md`.
   - **Zero `CLAP_ERROR_MARKERS`:** Never emit `"requires --"`, `"must be used with"`, `"cannot be used with"`, `"cannot be combined with"`, or `"Usage:"` inside exit-2 hints so `bench/ergonomics/pleb_trace.py:41-53, 135` never misclassifies walls as CLI syntax errors.
   - **Zero external search leakage on private custody:** Neither `authenticated == true` nor `CliAttachCdp`/`McpAttachCdp` ever advises sending targets to `pleb search` / `pleb_search`.

3. **Fix `RateLimited` stderr contradiction, `CliError` plumbing, and double-stutter (`src/cli_output.rs`):**
   - In `plain_error_message` (`src/cli_output.rs:866-877`), specialize `BlockReason::RateLimited` to emit `[block_reason: rate_limited; wait before retrying]` while keeping `[block_reason: {reason}; do not retry via pleb]` for all other exit-2 `BlockReason` values (preserving `bench/ergonomics/pleb_trace.py:108`'s `r"\[block_reason: ([a-z_]+);"` parser and all existing non-`RateLimited` tests).
   - Add an explicit `show_plain_hint: bool` field to `CliError` (`src/cli_output.rs:27-33`), set to `true` by `CliError::from_fetch_with_context` when:
     - `err.block_reason().is_some()`, OR
     - `matches!(err, FetchError::HttpError { status: 401 | 402, .. })`, OR
     - `matches!(err, FetchError::Transport(inner) if transport_error_kind(inner) == Some(TransportErrorKind::ChallengeBlocked))`
     (plus `EvidenceError::InvalidCitation`).
     This avoids string-sniffing `err.message` (`untyped_error_matches == 0`), keeps `InvalidSelector`/`RedirectBlocked`/`Canceled` hint-free on plain stderr (`src/cli_output.rs:1162`), surfaces `ChallengeBlocked` consistently across plain/JSON/MCP, and avoids double-printing `; hint:` when `evidence_command.rs:42` handles `RobotsDisallowed`.
   - Update affected unit tests deliberately: `src/cli_output.rs:1080-1130` (unauth `LoginWall` and auth `EdgeWafBlock`), `src/fetch/tests.rs:2322-2343, 2543-2558`, and `tests/daemon_tests.rs:1472, 1477, 1623, 1627` (verify `fetch_error_advice` signatures/assertions).

4. **Bounded `SessionWalledHosts` tracker for `docs/81` W3 coordination (kills the search↔CEF challenge retry loop):**
   - Because [docs/81](81-post-1.0-parallel-gap-upgrades.md) W3's per-host repeat-search thrash warning is not yet landed on `main` @ `9314129`, land a small, bounded in-memory `SessionWalledHosts` table (capped at `<= 256` normalized host entries with LRU/FIFO eviction per [STABILITY.md](../STABILITY.md) §1.4; zero disk writes, zero telemetry) in `pleb mcp`'s session state recording exit-2 `BlockReason` per host, with unit tests verifying its lookup/eviction/suppression-note API.
   - Distinguish **permanent/access walls** (`CloudflareChallenge`, `BotChallenge`, `LoginWall`, `CookieWall`, `EdgeWafBlock`, `OriginForbidden` → `"<host> already returned <block_reason> in this session; stop searching this host or pass exclude_site"`) from **transient rate limits** (`RateLimited` → `"<host> returned rate_limited in this session; pause before querying this host or pass exclude_site"`).
   - Wire `docs/81` W3's repeat-search warning to consult `SessionWalledHosts` when `docs/81` W3 lands (and gate the end-to-end thrash-suppression integration test on `docs/81` W3 landing), ensuring W2 search pivots never trigger W3 into a `friction:challenge_retry` loop.

---

### W3 — Cross-Surface Batch, Search-Read & Traversal Parity + Unconditional Snippet Sanitization (`1.1.0` Delivery)

**Target files:** `src/main.rs`, `src/search/mod.rs`, `src/fetch/batch.rs`, `src/crawl.rs`, `src/mcp/fetch.rs`, `src/mcp/explore.rs`, `src/schema.rs`, `tests/golden/schema_all.json`, `tests/cli_tests/`.

#### W3a — Ingestion & Render-Time Snippet Sanitization + Plain/Legacy Failure Parity (Patch-Eligible)
1. **Ingestion-time + render-time unconditional snippet sanitization & bounds (`src/search/mod.rs:3295-3316`, `src/main.rs:1643-1688`):**
   - `println_terminal` only sanitizes when `stdout.is_terminal()` is `true` (`src/cli_output.rs:772`), and `sanitize_search_result` (`src/search/mod.rs:3295`) currently leaves concealed Unicode (`strip_concealed: false`), newlines, and unbounded `extra_snippets` intact — exposing JSON CLI, structured MCP `McpFetchFailure.search_snippet`, and piped plain CLI alike.
   - Harden `sanitize_search_result` at ingestion time to strip ANSI/OSC/C0/C1 **and** concealed/bidi controls via `is_stripped_control` (`src/extract/mod.rs:1087`, which covers Unicode Tags `U+E0000..U+E007F`, bidi overrides/isolates `U+202A..U+202E`, `U+2066..U+2069`, **and** `U+061C` / `U+200E..U+200F` that `is_concealed_unicode` excludes) and collapse `\r`, `\n`, `U+0085`, `U+2028`, and `U+2029` to single spaces.
   - In plain CLI `print_search_read_items` (`src/main.rs:1643-1688`) and legacy MCP text batch (`src/mcp/fetch.rs:851-862`), apply the single-line sanitizer unconditionally (independent of `is_terminal()`) and enforce explicit per-field character caps when rendering fallback snippets (`title <= 200` chars, `snippet <= 400` chars, up to `2` `extra_snippets` each `<= 300` chars — matching `src/mcp/fetch.rs:855-860` and keeping 10 blocked hits well below `CONTEXT_BLOWUP_BYTES`, while preventing `## [2/3]` / `Status: 200` header spoofing in piped agent stdout).
2. **Fix all three plain/legacy batch failure renderers consistently:**
   - **Plain CLI `pleb search --read-bytes` / `--outline` (`src/main.rs:1674-1685`, `print_search_read_items`):**
     - Render `fail.block_reason` when present: `Error: {} (kind={}, block_reason={})`.
     - Surface `snippet.published_date` when present (sanitized single-line).
     - Label fallback explicitly: `Search-Snippet (provider-indexed, unverified): {}`, plus up to 2 bounded single-line `Search-Extra-Snippet (provider-indexed, unverified): {}` lines.
   - **Plain CLI multi-URL `pleb fetch` batch (`src/main.rs:1525-1544`):**
     - Replace the hardcoded `is_auth && LoginWall` check with W2's `block_reason_hint(reason, CliFetch { authenticated: is_auth })` on `stderr` (`eprintln_terminal_line`) for all 7 `BlockReason` variants.
     - Keep piped stdout `failure_line` compact (`plain_error_message` only, without appending the long hint) so per-row piped URL budgets (`tests/cli_tests/piped_output.rs:160-198`) never regress.
   - **Legacy MCP text batch (`src/mcp/fetch.rs:851-862`):**
     - Include `block_reason={}` when `f.block_reason` is `Some(_)`, update label to `Search-Snippet (provider-indexed, unverified):`, and render bounded sanitized `extra_snippets` under `headers`. *(Note: because `src/mcp/mod.rs:433-439` rejects `pleb_search(read_bytes=...)` on non-structured legacy MCP with `-32602`, the `search_snippet` branch at `src/mcp/fetch.rs:854-861` is exercised via direct Rust unit test on `fit_mcp_batch_output`, while loopback legacy-MCP tests exercise `pleb_fetch(urls=[...])` `block_reason={}`.)*

#### W3b — Machine-Readable Provenance & Traversal Parity (`1.1.0` Minor Additive)
Because linear `main` targets `1.1.0` under frozen `contract_version = 2` (`STABILITY.md` §3, additive-open output schemas):
1. **`SearchSnippetFallback.origin_verified` (`src/fetch/batch.rs:163`, `src/schema.rs:515`):**
   - Runtime struct: add `pub origin_verified: bool` (always `false` on search-index fallbacks, serialized on all `1.1.0` responses).
   - **Schema compatibility (`src/schema.rs:515`):** Declare as **optional** in `def_obj!` using **`?origin_verified: json!({"const": false})`** (NOT required!). Adding a new required field would break `1.0.0`-shaped payloads under `CONTRACT_VERSION = 2` (including `tests/cli_tests/schema.rs:972-977`). Assert in `tests/cli_tests/schema.rs` that BOTH `1.0.0`-shaped (omitted `origin_verified`) and `1.1.0`-shaped (`"origin_verified": false`) validate cleanly while `"origin_verified": true` is rejected.
   - Keep `fit_mcp_batch_output` (`src/mcp/fetch.rs:849`) dropping `search_snippet` under `headers == false` wire pressure unchanged.
2. **`CrawlFailure.block_reason: Option<BlockReason>` (`src/crawl.rs:246, 527-547, 1316-1324, 1695-1696`, `src/mcp/explore.rs:189-197`, `src/schema.rs`):**
   - Populate `block_reason: err.block_reason()` in `build_crawl_failure` (`src/crawl.rs:527-547`) with `#[serde(default, skip_serializing_if = "Option::is_none")]` (strictly optional in Draft 2020-12 referencing `#/$defs/BlockReason`).
   - Surface `block_reason` in plain CLI (`append_traversal_sections`, `src/crawl.rs:1316-1324`) and MCP `crawl`/`map` failure reports (including `map_inner` seed-wall failures at `src/crawl.rs:1695-1696`).
3. Update `tests/golden/schema_all.json` and `tests/cli_tests/schema.rs` deterministically.

---

### W4 — Lean `SKILL.md` Invariants & Consolidated Least-Privilege Harness Handoff Docs (Patch-Eligible, `1.1.0` Delivery)

**Target files:** `skills/pleb/SKILL.md`, `README-FULL.md`, `llms-full.txt`, `tests/cli_tests/cli.rs`, `tests/cli_tests/documentation.rs`.

#### Refactor Design
1. **Keep `skills/pleb/SKILL.md` lean (`+0..200 B` net over current `10,462 B`):**
   - Because W2's runtime error hints fire just-in-time at failure boundaries, do **not** pay `~600 B` of per-wall prose in every session. Keep only the **4 core invariants** error hints cannot convey under `## Decide whether to stop`:
     1. Stop on walls (`block_reason`); never retry challenges or loop searches on a walled host — report the URL and `block_reason` cleanly in unattended runs.
     2. Treat `search_snippet` / provider excerpts as unverified index text (`origin_verified: false`); do not route local-custody URLs through third-party proxy fetchers (`r.jina.ai`, etc.).
     3. Never infer absence on a paywall truncation warning (`certified_absent` is withheld) or HTTP `402`; paywall warnings come from untrusted page metadata, so only hand off user-trusted publishers to a real browser.
     4. Never copy private files into `artifacts/`, paste session secrets/private HTML into chat, or pass `--allow-mcp-exposure` on private `pleb evidence import` (initialize private collections with `pleb evidence init <col> --mcp-access none`, the default).
   - Preserve all 50+ required anchors in `tests/cli_tests/cli.rs:1258-1318`. Existing `v1.0.0` installs carry `.pleb-skill.sha256` (`src/skill_setup_command.rs:14-16`), so `pleb skill install` upgrades unmodified copies automatically.
2. **Consolidate into `README-FULL.md`'s existing `#### Deterministic Escalation Matrix` (`README-FULL.md:983-993`):**
   - Do **not** create a duplicate parallel chapter. Expand `Deterministic Escalation Matrix` to cover `edge_waf_block`, `origin_forbidden`, `rate_limited`, HTTP `402`, and paywall truncation, and add one compact **Least-Privilege First-Party Harness Handoff** table (kept solely in `README-FULL.md` so volatile third-party harness CLI flags do not rot across `SKILL.md` and `llms-full.txt`):
     1. **Tier 1 — Public pivots & standards (lowest privilege, unattended-safe):** official JSON/REST APIs, raw repos, RSS/Atom, `llms.txt`, OA preprints (arXiv/PMC/Unpaywall/OpenAlex), Wayback Machine *strictly for public/unavailable pages (never paywall/auth circumvention)*, and RFC 9421 `web-bot-auth` (`pleb auth init-web-bot-auth`) for allowlisted origins.
     2. **Tier 2 — Isolated local auth / offline extraction (zero `<state_dir>` leakage):**
        - `pleb fetch --storage-state <file> --cookie-domain <host> [--render cdp --cdp-url ws://127.0.0.1:<port>/devtools/browser/<id>] <url>` (disposable `/devtools/browser` `BrowserContext` when JS rendering is needed — strictly stronger isolation than live-profile browser attach!).
        - User-saved HTML/PDF or Playwright `page.content()` pipe → `pleb extract <file>` / local-only `pleb evidence import` into a private collection (`pleb evidence init <col> --mcp-access none`, preserving `local_import`, never passing `--allow-mcp-exposure` for private pages).
     3. **Tier 3 — Passive read-only `cdp_attach`:** `pleb fetch --render cdp --cdp-url ws://127.0.0.1:<port>/devtools/page/<id> --no-navigate <ORIGIN>` (loopback-only, 6-method read-only allowlist, explicit `<ORIGIN>` pin; pass `PLEB_FAILURE_LOG=off` for sensitive tabs until `AttachCdp` is excluded from `stats/failures.jsonl`). Note default non-`--public-only` Full MCP also supports `pleb_fetch(render="cdp", no_navigate=true)` when `PLEB_CDP_URL` is explicitly configured.
     4. **Tier 4 — Active interactive harness browsers (highest ambient authority):** Claude Code (`claude --chrome`), Antigravity (built-in `browser` subagent), Cursor (built-in Browser pane), or Chrome 144+ `chrome-devtools-mcp --autoConnect` / Playwright `--extension` — **strictly** with explicit human-in-the-loop approval, a dedicated/isolated browser profile (never a daily-driver profile holding banking/SSO/password-manager tabs), and **only** on user-trusted URLs (never untrusted URLs in `--public-only` setups).
   - Clarify in `README-FULL.md` that `pleb setup` default `--hooks redirect` intercepts only stateless `WebFetch`/`WebSearch` (Claude Code) and `search_web` (Antigravity), leaving interactive browser tools untouched.
   - Verify every backticked `pleb ...` command in `SKILL.md`, `README-FULL.md`, and `llms-full.txt` uses only valid subcommand options (`--mcp-access` only on `pleb evidence init`, `--render cdp` with `--no-navigate`, `--cookie-domain` with `--storage-state`, `--cdp-url` with authenticated `--render cdp`) and passes `tests/cli_tests/documentation.rs`.

---

## 4. Boundaries: Permanent Non-Goals vs. Preserved Next-Wave Ceilings

### 4.1 Permanent Non-Goals (Never)
1. **No `WKWebView` / native CAPTCHA-solver popup (`wick`'s `solver.m`):** OS-specific, fragile cookie transfer, breaks SSH/container parity, redundant with native harness browsers and passive `cdp_attach`.
2. **No headless fallback to the user's installed `Google Chrome.app` (`wick`'s `chrome.rs`):** macOS Dock/link-click hijacking hazard and IP/fingerprint co-scoring against the user's own browser; `pleb` already provides sandboxed `egress-v2` CEF and explicit `--cdp-url`.
3. **No AWS WAF PoW token harvesting (`waf_token.rs`), `stealth.h`, brand spoofing, or CapSolver / CAPTCHA-solving APIs (`captcha_auto.rs`):** Permanent [STABILITY.md](../STABILITY.md) §1.2 violation.
4. **No paywall-bypass URL rewriters (`archive.today`, `12ft`, etc.) or `Referer` spoofing:** Violates honest acquisition; legitimate public archival/OA pivots remain explicit and user/agent-chosen.
5. **No automatic silent routing from `pleb fetch` to cloud unblocking proxies:** Violates local-only zero-telemetry custody ([SECURITY.md](../SECURITY.md) §3.1).
6. **No `1.x` exit-code renumbering for HTTP `401` / `402`:** Reclassifying `401` or `402` from `HttpError` (exit `3`) to `Blocked` (exit `2`) changes frozen exit-code semantics ([STABILITY.md](../STABILITY.md) §2) and is strictly **`2.0.0`-only**.

### 4.2 Reversible High-Ceiling Non-Evasion Avenues (Preserved for `1.1.x` / `1.2.0` — Not Closed)
The following strictly zero-evasion, zero-telemetry structural upgrades are deliberately deferred out of this wave rather than rejected:
1. **Passive `cdp_attach` ergonomics & privacy hardening:**
   - Allow `--no-navigate` to imply `--render cdp` (`src/arguments/fetch.rs:193`) unless `--render cronet|cef` is explicitly passed.
   - Accept a loopback CDP origin (`ws://127.0.0.1:9222`) with `--no-navigate <URL>` to query loopback `/json/list` read-only (verifying `peer_addr().is_loopback()`) and attach only when a **unique** open tab matches `<URL>`'s origin (failing closed with tab IDs on 0 or `> 1` matches; disabled under `--public-only`).
   - Exempt `FetchTarget::AttachCdp` from writing attached-tab URL paths to anonymous `stats/failures.jsonl` (`src/fetch/mod.rs:1962-1985`).
2. **Same-origin publisher canonical metadata & `--source auto` pivots (zero third-party egress):**
   - Extract publisher-embedded `citation_doi` / `citation_arxiv_id` / `citation_pdf_url` on paywall-truncated pages so agents can pivot directly to the exact open-access preprint/DOI in 1 call with zero third-party disclosure by `pleb`.
   - Extend `src/policy/source.rs` to additional publisher-intended same-origin machine representations (e.g., `arxiv.org/abs/<id>` → `arxiv.org/html/<id>`).
3. **Sanitized HTTP `402` diagnostic headers + RFC 9421 `web-bot-auth` linkage:**
   - Capture bounded, sanitized `crawler-price`, `payment-required`, and `www-authenticate` headers in `DiagnosticHeaders` (`src/http_evidence.rs`) and surface them on `402` diagnostics (plus `402 => "http_402"` in `fetch_error_kind` stats, preserving exit `3`).
4. **Structured `retry_after_secs` on `RateLimited` & optional `pleb mcp --allow-extract-dir <DIR>`:**
   - Preserve parsed `retry_after_secs` (`src/classify.rs:212`) as an additive optional field on `RateLimited` error envelopes if agents need machine-readable backoff.
   - Evaluate an explicit opt-in `pleb mcp --allow-extract-dir <DIR>` startup flag if MCP-only clients (Claude Desktop, non-shell Cursor) demonstrate a need for confined local-file extraction outside `<state_dir>/artifacts/`.

---

## 5. Sequenced Execution & Honest Verification Plan

| Order | Workstream | Release Target | Pre-Code Gate | Required Verification Gates |
| :---: | :--- | :---: | :--- | :--- |
| 1 | **W1** Paywall `CompletenessFlags` (`u16 -> u32`, bit `1 << 16`), rare-path `Scope::Full` clean probe, `no_body_text_warning` composition, JSON-LD `excluded_type` (+ `hasPart`) | `1.1.0` (patch-eligible) | Sanitized paywall teaser + `Scope::Full` + subscriber + excluded-JSON-LD (`Offer`/`hasPart`) inverse tests | `tests/extract_tests.rs` (all length/prompt/`Scope::Full`/warning-composition bands + `find_result.complete == false`), `tests/evidence_tests.rs` (`completeness_flags == Some(65536)` + archived `--structure` incomplete), `tests/corpus_evaluation.rs` + `ratchet.txt` (`ratchet == 1.000`), `README.md` count (`tests/cli_tests/documentation.rs`), `cargo clippy --all-targets --features cronet -- -D warnings` (verifies `u32::from` removal) |
| 2 | **W2** `ErrorAdviceContext` 4-class wall hints (`BlockReason` + `401`/`402`, incl. `CliAttachCdp`/`McpAttachCdp`), `RateLimited` bracket fix, `CliError.show_plain_hint` (incl. `ChallengeBlocked`), bounded `SessionWalledHosts` | `1.1.0` (patch-eligible) | Enumerate all callers (`main.rs`, `evidence_command.rs`, `mcp/{mod,fetch,explore,evidence}.rs`, `tests/daemon_tests.rs`) | Exhaustive `(7 BlockReason + ChallengeBlocked + 401 + 402 + RobotsDisallowed) × ErrorAdviceContext` unit matrix (0 CLI flags on MCP, 0 `pleb_extract` on `McpFetch`, 0 browser/auth hints on `public_only`/`Evidence`, 0 external search on `authenticated`/`AttachCdp`, 0 `map`-invalid `--storage-state`, 0 `CLAP_ERROR_MARKERS`), `src/mcp/wire_tests.rs`, `src/cli_output.rs`, `src/fetch/tests.rs`, `tests/daemon_tests.rs`, `SessionWalledHosts` unit tests (eviction + permanent vs `RateLimited` suppression note; end-to-end thrash integration test sequenced with `docs/81` W3), `bench/ergonomics/test_harness.py`, `bench/eval_e4/test_e4.py` offline smoke |
| 3 | **W3a + W3b** Ingestion + render-time snippet sanitization (`is_stripped_control` + `U+2028`/`U+2029`), plain/legacy batch & search-read parity, optional `SearchSnippetFallback.origin_verified: const false`, `CrawlFailure.block_reason` | `1.1.0` (W3a patch-eligible; W3b minor additive) | Confirm piped stdout `failure_line` stays compact & `1.0.0`-omitted `SearchSnippetFallback` stays schema-valid under `contract_version = 2` | `tests/cli_tests/schema.rs` (omitted + `false` pass, `true` rejected) + `tests/golden/schema_all.json`, `tests/search_tests.rs`, `tests/cli_tests/piped_output.rs`, **new** loopback tests: CLI `search --read-bytes` (plain & JSON), CLI `fetch` batch (plain/piped), `crawl`/`map` `CrawlFailure.block_reason`, legacy MCP `pleb_fetch(urls=[...])` (`block_reason={}`), structured MCP (`2025-06-18+`) `pleb_search(read_bytes=...)` (`origin_verified: false` + `headers == false` drop), direct unit test on `fit_mcp_batch_output` (`!budget.structured` `Search-Snippet`), and adversarial non-TTY snippet ANSI/Unicode-Tag/bidi/`\r\n`/`U+0085`/`U+2028`/`U+2029` spoofing tests |
| 4 | **W4** Lean `SKILL.md` (`+0..200 B`) + consolidated `README-FULL.md` `Deterministic Escalation Matrix` & Least-Privilege Harness Handoff | `1.1.0` (patch-eligible) | Confirm every backticked `pleb ...` command passes `documentation.rs` (`--mcp-access` only on `evidence init`) | `tests/cli_tests/documentation.rs`, `tests/cli_tests/cli.rs` (`pleb skill print`, `pleb skill install`, all capability anchors, `SKILL.md` size check), `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, `cargo test --features cronet` |
