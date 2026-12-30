# 83 — Post-Wave-5 Hardening, Round-Trip Efficiency & Acquisition Reuse

**Status:** Complete through `v1.1.0` readiness — **Landed:** Tracks A, B, C1, C2a, C2b, C4a/b/c, and C5 confirmation (`c5-confirmation-holdout-v1`). **Closed / Deferred:** C3-Exp1 confirmed `McpProfile::Core` as default, C3-Exp2 skipped, C3-Exp3 deferred. *(Synthesized from independent read-only `xhigh` audits by GPT-6.3-Astra and Claude Opus 5.6 against `9314129..c7af292` and Wave 5 campaigns.)*  
**Date:** 2026-12-29  
**Baseline:** `main` @ `c7af292` (`docs/81` Waves 1–4 at `6537299` + `docs/82` W1–W4 at `c7af292`; `Cargo.toml` `1.0.0`, `rust-version = "1.92"`)  
**Empirical trigger:** Wave 5 paired campaigns `parallel-vs-pleb-v2` (28-task regression panel, immutable `pleb-6537299`) and `parallel-vs-pleb-v2-holdout` (14-task disjoint holdout), followed by independent forensic audits (`/tmp/codex-wave5-audit.out.md`, `/tmp/claude-wave5-audit.out.md`).

---

## 1. Reconciled Audit Diagnosis

Both independent audits confirmed that all primary pass counts, dollar sums, API credit counts, and quote-category counts in Wave 5 reproduce from raw JSON, and that `6537299` eliminated the pathological Airtable/T-Mobile acquisition loop (**98.6%** of Codex credit savings `455 -> 32` and **94.4%** of Codex LLM savings `$12.55 -> $8.93` came from those two tasks; Claude reached `28/28` at `$8.08` and `33` credits).

At the same time, both audits surfaced three distinct classes of consequential gaps that govern the execution order below:

1. **Pre-`1.1.0` code seams on `c7af292` (Track A — fix immediately before tagging `1.1.0`):**
   - **P0 CEF TLS propagation:** `cef/renderer_core.h:3045` serializes Chromium main-frame certificate errors under generic `"load_error"`, so `src/transport/cef.rs:1232` loses `TransportErrorKind::TlsCertificate` and bypasses the no-retry / no-fallback guards on CEF-first paths.
   - **P1 TLS exit-code contract:** `src/fetch/mod.rs:271-274` maps `TlsCertificate` into `_ => 1` (shifted from `7` when cert failures were `Network`). Because TLS certificate failures are explicitly non-retryable while exit `7` is defined in `STABILITY.md` §3 as *timeout / retryable transport error*, `exit_code = 1` is semantically aligned — provided `CHANGELOG.md` documents the contract clearly and structured diagnostics expose `tls_certificate`.
   - **P1 Startup `pleb_status` tax:** `src/mcp/mod.rs:381,385` unconditionally instructs fresh MCP sessions to inspect `pleb_status` (`search_onboarding.state`), triggering `25–27` status calls and `39–42` metadata-only turns across the 28 Codex v2 trials (`0` on Parallel).
   - **P1 Post-render `aria-busy` & `W1a` find-miss seams:** `src/classify.rs:1038-1040` triggers `incomplete_shell` (`"visible content region is still aria-busy"`) unconditionally even when `rendered == true` and primary content is populated (the real cause of T-Mobile's post-CEF `incomplete_shell`, not the `90%` binding threshold). `src/fetch/mod.rs:2811-2873` returns escalated renders without checking whether static `find` matches or `docs/82` paywall truncation were lost, and emits `render:"cef"` advice even when `public_only`/authenticated/pinned options disallow CEF. `src/fetch/mod.rs:1684` tells callers hitting `digest_mismatch` on dynamic live pages to keep re-pinning.
   - **P1 Stale cache versions, `EXTRACTOR_EPOCH`, and `docs/82` seams:** `src/search/cache.rs:28` stayed `v4` after `docs/82` W3 tightened snippet sanitization; `src/policy/page_cache.rs:30` stayed `v6` across `docs/81` W1a and `docs/82` W1; `src/extract/mod.rs:52` stayed `EXTRACTOR_EPOCH = 9` across W4, W5, and `docs/82` W1; `src/fetch/acquire/mod.rs:1965-1975` drops `is_paid_content` on HTML-to-Markdown mirrors; `src/extract/mod.rs:2034-2055` short-circuits `looks_paywall_truncated` to `false` at `>= 6,000 B` before scanning explicit paywall phrases; `src/mcp/thrash.rs:13-15,179` leaves `by_host`/`by_stem` unbounded and prints stem count `sc` as host count on walled-host stem warnings; `src/mcp/fetch.rs:232-240` records requested rather than final authority on redirected blocks.

2. **Benchmark instrumentation & scoring defects (Track B — fix before `wick`, `firecrawl-cli`, or `mcp.exa.ai`):**
   - `adapters/codex.py:220-228` (plus `adapters/claude.py:479`, `compliance.py:328`) uses `str.splitlines()` and silently drops valid JSONL lines containing `U+2028`/`U+2029` (**26** lost completions across v1+v2, including `B@e8f83fcc:26` — a `182,017 B` second CEF fetch on Codex T-Mobile).
   - `adapters/codex.py:48-107` isolates `CODEX_HOME` but not `HOME`, leaking `~/.agents/skills/pleb/SKILL.md` into Codex `pleb_mcp_core` trials (`0/42` on Parallel).
   - `uk_ico` (`6dcd49da`) retrieved the real ICO guide on Claude Parallel (`mode: "advanced"`), so the holdout rubric encoded `pleb`'s 403 as ground truth (and that one `93.3s` trial created the entire `"3.3× lower max latency"` claim).
   - `verify_quotes.py` + `neutral_render.mjs`: silent Node-shim fallback when real Node/Chrome fails, unarchived rendered pages, `textContent` matching hidden/script text, operator-erasing fallback tokenization (`<` vs `>`), whole-PDF matching ignoring `#page=N`, asymmetric zero-claim `blocked` credit (`:775`), unguarded clicking in `neutral_render.mjs`, and double-serialized Codex output-byte totals (`1.7–2.0×` true textual ratio, not `3.4–4.1×`).

3. **Highest-leverage product opportunity (Track C — "One Acquisition, Fewer Round Trips"):**
   - On the 26 non-pricing Codex tasks, `pleb`'s own tool time is only **~14%** of wall time. The latency (`+6.5s` median) and LLM-cost (`$0.731` of `$0.778`) gap is driven by extra model round trips (**`194 vs 120`** dispatcher executions, `r = 0.914` with `+44.8%` cache reads) and uncached repeated reads (**`38`** repeated URL slots; `0/34` CEF renders reused because `src/fetch/acquire/cache.rs:549-550` bans `cef`/`cdp` from the daemon digest buffer; `15` identical-digest re-downloads totaling `79.4 MB`; RP2350 `11.1 MB` PDF downloaded **6 times** despite fitting under `MAX_DIGEST_ENTRY_BYTES = 16 MiB`; T-Mobile rendered **4 times** in `d209fcc8` = `39s`).
   - Secondary high-value levers: combining `outline` + `find` + bounded excerpt in one read, profiling the bimodal `>= 8.5s` vs `<= 5.7s` CEF settle plateau, merging wrapped PDF table row labels (`RP2350` `(RP2350 only)a`) & fixing letter exponents (`2ⁿ -> 2n`), surfacing canonical publisher URLs on `.md` mirrors, and experiment-gated re-evaluation of Core `urls` batching & explicit opt-in `objective`/multi-query search.

---

## 2. Track A — Immediate Pre-`1.1.0` Fixes (`src/`, `cef/`, `tests/`, `CHANGELOG.md`)

All Track A fixes stay strictly within `STABILITY.md` §2 `1.x` compatibility rules (immutable archived replay, closed `FindCaution`, `< 4,096 B` core / `< 12,288 B` full wire caps, `ratchet == 1.000`, `untyped_error_matches == 0`).

### A1. End-to-End CEF TLS Certificate Propagation & Exit-Code Documentation
- **Files:** `cef/renderer_core.h`, `src/transport/cef.rs`, `src/transport/mod.rs`, `src/fetch/mod.rs`, `tests/wave1_tls_adversarial.rs`, `CHANGELOG.md`.
- **Changes:**
  1. In `cef/renderer_core.h:3040-3049`, map Chromium certificate error codes (`-219 | -217 | -215..-210 | -208..-200`, matching `src/transport/cronet.rs`) to wire `error_kind = "tls_certificate"` instead of `"load_error"`.
  2. Verify `src/transport/cef.rs` preserves `TransportErrorKind::TlsCertificate` directly through `is_non_retryable_cef_error` and `is_non_fallback_render_error` with zero retries and zero Cronet/HTTP1 fallback.
  3. Add protocol/unit tests exercising a CEF `error_kind: "tls_certificate"` reply end-to-end (zero retry, zero fallback, actionable `TLS_CERTIFICATE_HINT`, `untyped_error_matches == 0`).
  4. Document non-retryable TLS certificate exit-code behavior (`exit_code = 1`, `kind = "transport"`, structured `tls_certificate` detail) explicitly in `CHANGELOG.md`.

### A2. Onboarding-Gated MCP `initialize` Instructions (Eliminate Startup `pleb_status` Tax)
- **Files:** `src/mcp/mod.rs`, `tests/cli_tests/schema.rs`, `tests/cli_tests/mcp_and_setup.rs`.
- **Changes:**
  1. In `src/mcp/mod.rs` `initialize` handler, inspect `search::zero_key_search_hint(&ctx.config.state_dir).is_some()` (fast check: returns `false` immediately when `onboarding.json` is declined or any keyed search provider is configured via env/vault).
  2. Emit the `"search_onboarding"` / `"Never ask for API keys"` onboarding prompt ONLY when onboarding is actually `Pending` (keeping `tests/cli_tests/schema.rs:1367` green on fresh unconfigured state directories).
  3. On `Configured` or `Declined` sessions, omit the `pleb_status` onboarding check from `McpProfile::Core` and `McpProfile::Full` `initialize` instructions so agents call `pleb_fetch`/`pleb_search` directly on turn 1 (`pleb_status` remains available on demand for diagnostics).
  4. Add explicit tests verifying `initialize` includes `search_onboarding` when pending and omits it when a search provider is configured or onboarding is declined.

### A3. Post-Render `aria-busy`, `W1a` Find-Miss Guard, `digest_mismatch` Hint & `docs/82` Seams
- **Files:** `src/classify.rs`, `src/fetch/mod.rs`, `src/fetch/acquire/mod.rs`, `src/extract/mod.rs`, `src/extract/native_markdown.rs`, `src/mcp/thrash.rs`, `src/mcp/fetch.rs`, `tests/wave2_w1a_adversarial.rs`, `tests/corpus/`, `tests/corpus_evaluation/ratchet.txt`.
- **Changes:**
  1. **Post-render `aria-busy` (`src/classify.rs:1038-1047`):** When `rendered == true`, only classify as `incomplete_shell` for `has_pending_content` when visible document text is still sparse (e.g., `< 600` chars or visible main landmark `< 200` chars); if rendered output already populated substantial primary content while an auxiliary widget retains `aria-busy="true"`, classify `complete` (avoiding spurious T-Mobile post-CEF `incomplete_shell` while preserving `incomplete_shell` on unrendered HTML and genuinely empty rendered busy pages).
  2. **`W1a` find-miss guard (`src/fetch/mod.rs:2739-2873`):**
     - Split fallback warning text so when browser rendering is disallowed (`public_only`, authenticated, `expected_sha256`, or non-empty `search_site`), `pleb` warns honestly that absence is not certified without recommending an impossible `render:"cef"` retry.
     - If static HTML already had partial matches (`total_matches > 0`) and the escalated render drops matches or hits paywall truncation (`CompletenessFlags::PAYWALL_TRUNCATED`), revoke `certified_absent` cleanly rather than certifying absence on a paywalled or regressed render.
  3. **Dynamic-page `digest_mismatch` hint (`src/fetch/mod.rs:1684`):** Clarify that live dynamic/rendered pages may change bytes across requests (`omit expected_sha256` if intentionally reading fresh content, or inspect a fresh outline if pinning a stable document).
  4. **Mirror `is_paid_content` preservation (`src/fetch/acquire/mod.rs:1965-1975` -> `src/extract/`):** Carry `is_paid_content` on `MirrorMetadata` into `extract_native_markdown_with_bases` so Markdown mirrors of paid HTML origins preserve `CompletenessFlags::PAYWALL_TRUNCATED` and paywall warnings when truncated.
  5. **`looks_paywall_truncated` long-teaser fix (`src/extract/mod.rs:2034-2055`):** Check explicit paywall truncation phrases up to `24_000` bytes (instead of short-circuiting `false` at `6_000` bytes), keeping `< 2_500` bytes auto-truncated on paid pages.
  6. **Bounded `mcp::thrash` & accurate host-count/authority (`src/mcp/thrash.rs`, `src/mcp/fetch.rs`):** Cap `by_host` and `by_stem` at `256` entries (matching `walled_hosts` with deterministic eviction), pass `walled_host_count` (never stem count `sc`) into `format_walled_thrash_warning`, and record final authority (falling back to requested URL) when an acquisition error carries a redirected `url`.

### A4. Cache Schema Bumps, `EXTRACTOR_EPOCH` & `CHANGELOG.md`
- **Files:** `src/search/cache.rs`, `src/policy/page_cache.rs`, `src/extract/mod.rs`, `tests/golden/contracts-v2.json`, `tests/wave1_extract_adversarial.rs`, `CHANGELOG.md`.
- **Changes:**
  1. Bump `src/search/cache.rs` `CACHE_SCHEMA_VERSION` `"v4"` -> `"v5"` (retires pre-`docs/82` unsanitized search entries).
  2. Bump `src/policy/page_cache.rs` `RECORD_SCHEMA_VERSION` `6` -> `7` (retires pre-`W1a`/`docs/82` HTML entries lacking current completeness semantics).
  3. Bump `src/extract/mod.rs` `EXTRACTOR_EPOCH` `9` -> `10` (reflecting `W4`, `W5`, and `docs/82` W1 extraction updates while preserving byte-identical replay of stored `e2..e9` evidence snapshots), and sync `tests/golden/contracts-v2.json` + `tests/wave1_extract_adversarial.rs`.
  4. Update `CHANGELOG.md` with an `[Unreleased]` / `1.1.0` section covering `docs/81`, `docs/82`, and Track A (including the non-retryable TLS certificate exit-code documentation).

---

## 3. Track B — Wave 5 Accounting Errata & `ab-harness-v5` Hardening (`research/ab-campaigns/`, Gitignored)

### B1. Publish Wave 5 Accounting Errata
Append concise, transparent audit errata to `research/ab-campaigns/campaigns/parallel-vs-pleb-v2/RESULTS.md` and `parallel-vs-pleb-v2-holdout/RESULTS.md` preserving frozen strict scores while recording:
- Recovered `26` `U+2028`-dropped Codex MCP completions (including Codex T-Mobile's actual 2 CEF fetches / `222.56 KiB` output),
- Single-serialized textual output-byte medians (`1.7–2.0×`, not `3.4–4.1×`),
- Codex host `~/.agents/skills/pleb/SKILL.md` visibility contamination,
- `uk_ico` Parallel Claude retrieval (`87.7 KB` guide via `advanced` mode) and its effect on Claude holdout max latency (`27.1s` vs `28.3s` excluding that trial),
- Holdout Codex paired median latency (`+7.3s`, slower on `10/14`), Claude `read_bytes = 13` unchanged from v1, and T-Mobile's post-CEF `aria-busy` cause.

### B2. Mandatory `ab-harness-v5` Fixes (Before `wick`, `firecrawl-cli`, or `mcp.exa.ai`)
1. **Physical LF JSONL parsing (`adapters/codex.py`, `adapters/claude.py`, `compliance.py`):** Replace `str.splitlines()` with `.split("\n")` after `\r\n` normalization; fail loud (`instrumentation_failures`) on malformed non-empty JSONL lines instead of silently dropping completions; add end-to-end `U+2028`/`U+2029` adapter regression tests in `test_harness.py`.
2. **True Codex `HOME` isolation & expanded freeze manifest (`adapters/codex.py`, `freeze.py`):** Set `HOME` to an isolated per-trial directory (symlink only required auth inside `CODEX_HOME`, zero `~/.agents/skills` leakage); record CLI binary versions, skill hashes, Node version, and Playwright browser path in `freeze.json`.
3. **Single-serialized output accounting & custody reporting (`adapters/codex.py`, `compliance.py`):** Deduplicate `content` vs `structuredContent` when computing textual `tool_output_bytes`, log Codex `exec` command contents when present, and emit separate `origin_custody` metrics flagging third-party proxy URLs (`r.jina.ai`, `wsrv.nl`, `web.archive.org`, `markdown.new`) distinctly from tool compliance.
4. **Hardened quote verification (`verify_quotes.py`, `neutral_render.mjs`):**
   - Fail scoring preflight immediately if `--render` is requested and real Node `>= 22` + Playwright Chrome for Testing cannot run (never silently skip rendering on a broken shim),
   - Archive rendered text snapshots alongside curl snapshots for reproducibility,
   - Strip hidden/script `textContent` in `neutral_render.mjs` (use visible `innerText` + visible open shadow roots only) and add a definitive challenge-page guard before any click reveal,
   - Preserve comparison/sign operators (`<`, `>`, `<=`, `>=`, `±`, `-`, `%`) in fallback quote matching and constrain `#page=N` PDF citations to the cited page,
   - Remove the zero-claim `blocked` asymmetry at `verify_quotes.py:775` (credit successful Parallel calls identically to `pleb`),
   - Fix `analysis.py` quote-category key lookup (`outcome` / `detail`).

---

## 4. Track C — `docs/83` Capability Waves ("One Acquisition, Fewer Round Trips")

### Wave C1 — Policy-Safe Session Acquisition Reuse & PDF Digest Buffer Fix
- **Target files:** `src/fetch/acquire/cache.rs`, `src/daemon/protocol.rs`, `src/fetch/acquire/mod.rs`, `src/fetch/mod.rs`, `src/mcp/fetch.rs`.
- **Goal:** Eliminate repeated network/CEF acquisitions within one MCP session (`38` repeated URL slots on Codex v2; `0/34` CEF renders reused; `6×` download of `11.1 MB` RP2350 PDF; HubSpot/Fly/Best Buy `digest_mismatch` loops).
- **Design:**
  1. Diagnose and fix why the `11.1 MB` RP2350 PDF missed the `16 MiB` daemon digest buffer (`src/daemon/protocol.rs:31` / `maybe_store_daemon_digest`), adding typed refusal diagnostics in trace/debug logs.
  2. Add a bounded, in-memory **session acquisition buffer** (scoped strictly to one `RuntimeContext` / MCP session, capped at e.g. `<= 8` entries / `<= 32 MiB`, zero disk persistence) that stores custody-eligible acquisitions — **including CEF renders** when anonymous, non-`no-store`, non-`Set-Cookie`, non-authenticated, and non-attached-tab — keyed by `(normalized_url, render_family, acquired_sha256)`.
  3. Serve digest-pinned follow-ups (`expected_sha256` with `sections`, `find`, `structure`, `offset`, `focus`) directly from the session buffer when the pin matches (preserving exact digest integrity: a mismatched pin still fails with `digest_mismatch`, and `no_cache: true` bypasses the buffer).
  4. **Hard custody invariant:** Authenticated, `--storage-state`, `--cdp-url` attached-tab, `Set-Cookie`, `Cache-Control: no-store`, and incomplete-header responses NEVER enter shared or disk caches (and `no-store` stays strictly excluded from cross-call reuse unless explicitly permitted by single-call multi-projection in C2).

### Wave C2 — Single-Acquisition Multi-Projection & CEF Settle-Time Profiling
- **Target files:** `src/arguments/fetch.rs`, `src/extract/mod.rs`, `src/mcp/fetch.rs`, `src/mcp/catalog.rs`, `cef/renderer_core.h`.
- **Goal:** Cut repeated reads of the same page (`outline` -> `find` -> text) and reduce the `>= 8.5s` CEF render plateau.
- **Design:**
  1. Allow combining `outline: true` alongside `find` (or bounded excerpt) on a single `pleb_fetch` call (relaxing unnecessary mutual-exclusion rules cleanly while keeping schema strictly additive/backward-compatible and `< 4,096 B` core).
  2. Profile `cef/renderer_core.h` settle timing on T-Mobile-class pages to identify why `12/34` renders hit `>= 8.5s` while the rest finished `<= 5.7s`, and tighten subresource/mutation idle gating without regressing passive CEF fact recall.

### Wave C3 — Experiment-Gated Core `urls` Batching & Explicit Search Intent (Deferred Pending `ab-harness-v5`)
- **Pre-code gate (mandatory):** Run controlled `ab-harness-v5` experiments on the 26-task development panel (3 replicates):
  1. Core ± `urls` (verifying all 3 `bench/mcp_guidance.py` projections fit `< 4,096 B`),
  2. `McpProfile::Core` vs. `McpProfile::Full` (`pleb setup` default),
  3. Single-query vs. explicit opt-in `objective` / bounded multi-query search (keeping `focus` strictly local and `limit = 5` / `extra_snippets = false` frozen).
- Ship only interventions showing verified paired round-trip / cache-read wins without accuracy or custody regression.

### Wave C4 — PDF Wrapped Row-Label Merging, Letter Exponents & Canonical Mirror URLs
- **Target files:** `src/extract/pdf_engine/layout.rs`, `src/extract/pdf_engine_tests.rs`, `src/fetch/mod.rs`, `src/mcp/fetch.rs`.
- **Design:**
  1. Fix wrapped table row-label placement (e.g., RP2350 Table 1688 `(RP2350 only)` emitted after its row values) while keeping raised footnote markers cleanly attached and preserving `pdf_engine_tests.rs:316` (`10x`) and `raised_footnotes_and_split_fences_are_literal`.
  2. Fix `P3` letter exponent flattening (`2ⁿ` -> `2^n` vs `2n`, guarded by mathematical-base context so footnote markers stay literal).
  3. Surface canonical publisher `final_url` clearly alongside `representation_url` whenever a Markdown mirror is served, guiding agents to cite the canonical publisher URL rather than a mirror URL that may 403 neutral verifiers.

### Wave C5 — Powered `ab-harness-v5` Qualification & Next Competitor Waves
- Repair the 5 defective holdout rubrics (`ico`, `w3c`, `linear`, `canada_opc`, `nist`) and author a fresh, uncontaminated family-disjoint confirmation holdout without using `pleb` to select restricted tasks.
- Run `>= 3` replicates + same-arm noise floor + complete human audit review before general competitive claims, then run paired `wick`, `firecrawl-cli`, and `mcp.exa.ai` waves.

---

## 5. Verification Gates

Every code commit on linear `main` must pass:
- `ratchet == 1.000` (`tests/corpus_evaluation/ratchet.txt`), `untyped_error_matches == 0`,
- `~/.local/bin/cargo fmt --check`, `~/.local/bin/cargo clippy --all-targets --features cronet -- -D warnings`, `~/.local/bin/cargo test --features cronet`, and default `http1`-only `check --all-targets` + `test --lib`,
- `bench/mcp_guidance.py` (`< 4,096 B` across live, `BASELINE`, and `CANDIDATE` projections), `scripts/check-contract-examples.py`, `tests/cli_tests/`, and `clang-format --dry-run --Werror cef/*.c cef/*.h cef/*.m` (whenever `cef/` changes),
- Host sync after pushing: `~/.local/bin/cargo install --path . --features cronet --locked`, `pleb skill install`, and `pleb daemon stop || true && bash scripts/install-cef-mac.sh --force` whenever `cef/` changes.
