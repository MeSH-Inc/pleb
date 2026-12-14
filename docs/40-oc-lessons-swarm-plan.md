# Swarm Plan: Adopting `only-cli/oc` Lessons into `pleb`

**Baseline:** `pleb` `1.0.0-rc.3` (`HEAD` `eecc778`, Rust MSRV `1.92`, `ratchet == 1.0.0` across `140` on-disk fixtures / `147` contracts, `untyped_error_matches == 0`, MCP `tools/list` exact-pinned at `9,208 B < 9,216 B`).  
**Reference Checkout:** `research/oc` (`only-cli/oc` `v0.5.10`, gitignored).  
**Protocol:** Tier 3 Cross-Seam Capability Wave ([AGENTS.md](../AGENTS.md), [Swarm Hillclimb Protocol](02-swarm-hillclimb-protocol.md), [STABILITY.md](../STABILITY.md)).  
**Audit Lineage:** Independently audited against `HEAD` by Claude Opus 5.5 (`claude-opus-5-5`, high effort) and a native codebase auditor; all critical and high findings resolved in this specification.

---

## 1. SemVer Release Split (`STABILITY.md` Compliance)

Per [STABILITY.md](../STABILITY.md), patch releases (`1.0.x`) permit only deterministic bug fixes and security hardening; structural extraction improvements and additive CLI flags belong in minor releases (`1.1.0`); incompatible default changes or lossy projection redesigns are forbidden in `1.x`.

This plan partitions work into **two active waves** plus **one deferred follow-up spec**:

1. **Wave 1 (`1.0.x` Security & Correctness Patch — Zero Schema, Flag, or Extraction-Heuristic Churn)**
   - Complete ANSI/OSC/C0/DEL/C1 terminal escape neutralization (pre-offset inside `strip_concealed_unicode` + a single TTY-gated CLI output writer covering `fetch`, `extract`, `search`, `map`, and `evidence read`).
   - `charset.rs` bug fix: ignore ASCII-sniffed `utf-16*` (map to UTF-8 per WHATWG) and add `<?xml encoding="..."?>` sniffing.
   - Visible non-redirect `LoginWall` classification (`DomTextMetrics::has_visible_login_form`, excluding hidden/header/nav/aside/dialog forms and preserving direct `/login` navigation) plus an authenticated session-expired hint at `CliError::from_fetch`.
   - Whole-document focus-literal verification before projection in `finalize_document` (improving SREP08 `missing_literal` honesty with zero flag changes).

2. **Wave 2 (`1.1.0` Minor Release — Structural Extraction, Additive JSON, Source Negotiation, CLI `--find`, Opt-In Env Proxy, Ephemeral `--cookie-header`)**
   - `<pre>` sibling-only toolbar stripping (preserving CodeMirror `.cm-line` fold widgets).
   - Repeated non-navigation micro-control suppression extending `is_layout_action` (href-less buttons and `#`/action links only; never drops distinct-href links; `verbose` logging only).
   - Single-hop tracking-redirect unwrapping strictly in rendered-link output (`html_markdown.rs`, never mutating crawl/resource/CDP/`<img src>` URLs).
   - **Additive-only** JSON API distillation (`data.rs`: single-array envelope unwrap, non-focused wide-table constant-field hoisting, 1-level flattening + variance/width selection with omitted-column listing, additive `<epoch> (YYYY-MM-DD HH:MM:SS UTC)` formatting via `crate::search::civil_from_days`, per-record embedded HTML rendering).
   - Structural `--source auto` rewrites: Discourse `/raw/<id>` inside `dom.rs::markdown_advertisement` (reusing `try_fetch_markdown_mirror`), Codeberg/Forgejo raw files, and anonymous Reddit `.rss` on the normal transport (zero TLS-fingerprint evasion, zero HTML fallback on `403`/`429`/challenge).
   - CLI-only whole-document phrase `--find <QUERY>` (`FetchCommandLine` / `ExtractCommandLine`, `0 B` added to MCP `tools/list`, explicit `certified_absent` completeness honesty + 1-match section auto-expand).
   - **Opt-in** `--proxy env` / `PLEB_PROXY=env` (`HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` with CIDR/wildcard/`host:port`) via unified `ProxyPolicy` replacing `RuntimeConfig::proxy: Option<String>` across every guard, executing hop-by-hop on `http1` (bypassing Cronet/daemon when active, refusing CEF when `NO_PROXY` is set).
   - Ephemeral stdin-only `--cookie-header -` reusing `CookieDomainPin` / `PinnedCookieJar` across `fetch` and `crawl` via a unified `JarSource` enum.

3. **Deferred Follow-Up Spec (`docs/41-static-docs-index-discovery.md`, Post-`1.1.0`)**
   - Universal static docs-index search (`Sphinx`, `MkDocs`, `RDoc`, `Node.js all.json`, and rustdoc via `<crate>/all.html`) using seed-HTML generator detection, existing `page-cache/` (`AcceptClass::Raw`) with full custody gates, `#[doc(hidden)]` module boundaries, and CLI-only `MapCommandLine`.

### Explicit Cuts & Non-Goals
- **Cut:** Soft `4 KiB` finish headroom on default `32 KiB` plain pagination (breaks `tests/cli_tests/cli.rs` `<= 32768 B` atomic recovery tests).
- **Cut:** Reddit `403`/`429` -> `http1` TLS-fingerprint fallback and `redd.it`/`/s/` Cronet hop rewriting (contradicts `STABILITY.md` and `src/fetch/acquire/mod.rs`).
- **Cut:** Stack Overflow `/feeds/question/<id>` via `site-rules.json` (requires durable config schema extension).
- **Cut:** `<script>`-skipping and JSON-charset-ignoring in `charset.rs` (diverges from WHATWG/Chromium prescan and risks regressing Latin-1 JSON).
- **Cut:** Stateful session files / numbered handles, 45 hardcoded site CLI subcommands, persistent on-disk cookie jars, `libcurl-impersonate`, and modern rustdoc roaring-bitmap shard parsing.

---

## 2. Swarm Roster, Worktree Isolation & Disjoint Ownership

External build directories isolate `libcronet.a` target artifacts outside `$PWD`:

```bash
EXT_BUILD=/Volumes/rabbitx10/build/pleb-workers   # fallback: ${TMPDIR:-/tmp}/pleb-workers
```

All tests use `/tmp/pleb-t-<pid>-<seq>` (`0o700`), `PLEB_NO_HOME_CEF=1`, and `RuntimeConfig::daemon_executable` from `env!("CARGO_BIN_EXE_pleb")`.

| Roster Name | Workspace | `CARGO_TARGET_DIR` | Wave 1 (`1.0.x`) Owned Paths | Wave 2 (`1.1.0`) Owned Paths | Forbidden |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `coordinator` | `inherit` | `/target` | `main`, `docs/`, Header Commit, Barrier rebases, `README*.md`, `llms*.txt`, `skills/pleb/SKILL.md` | Same + `src/cli.rs`, `src/arguments/`, `src/schema.rs`, `src/context.rs`, `src/policy/mod.rs`, `tests/golden/*` & `tests/cli_tests/schema.rs` in Wave 2 Header Commit | Mid-wave feature edits |
| `corpus-verifier` | `share` | `${EXT_BUILD}/verifier` | `tests/corpus/`, `tests/` | `tests/corpus/`, `tests/` | `src/`, `cef/`, `scripts/` |
| `extract-author` | `share` | `${EXT_BUILD}/extract` | `src/extract/{mod,dom,charset,focus}.rs`, `src/policy/classify.rs` | `src/extract/{mod,dom,url,html_markdown,data,focus}.rs` | `tests/corpus/`, `src/transport/`, `src/fetch/`, `src/main.rs` |
| `transport-fetch-author` | `share` | `${EXT_BUILD}/transport` | `src/cli_output.rs`, `src/main.rs`, `src/search/mod.rs`, `src/evidence_command.rs` | `src/policy/source.rs`, `src/transport/{proxy,mod,http1,cef}.rs`, `src/auth/storage_state.rs`, `src/fetch/{mod,public,representation}.rs`, `src/fetch/acquire/{mod,source,cache}.rs`, `src/evidence_command.rs`, `src/cli_output.rs`, `src/main.rs` | `tests/corpus/`, `src/extract/` |
| `subtraction-reducer` | `share` | `${EXT_BUILD}/reducer` | Wave 1 Barrier only (repo minus `tests/corpus/`) | Wave 2 Barrier only (repo minus `tests/corpus/`) | Edits mid-wave; `tests/corpus/` |

---

## 3. Wave 1 (`1.0.x`) — Security & Correctness Patch

### Wave 1 Header Commit (`coordinator` on `main`)
1. `src/extract/dom.rs`: add `pub has_visible_login_form: bool` (default `false`) to `DomTextMetrics`.
2. `src/extract/mod.rs`: implement `strip_terminal_escapes_and_controls`, `sanitize_terminal_text` (multiline, maps lone `\r` -> `\n`), and `sanitize_terminal_line` (single-line, strips `\r`/`\n` too). Fold `strip_terminal_escapes_and_controls` into private `strip_concealed_unicode` (keeping `pub fn is_concealed_unicode(c: char)` unchanged) so `feed.rs`, `openapi.rs`, `pdf.rs`, `raw_code_draft`, and `sanitize_extracted_document` strip before recording byte offsets.

### Wave 1 Slices
- **`corpus-verifier`**: add `expected_block_reason: Option<BlockReason>` to `FixtureSpec` in `tests/corpus_evaluation.rs`; seed `frontier_terminal_controls.html`, `frontier_charset_utf16_meta.html`, `frontier_charset_xml_decl.xml`, `frontier_login_wall_no_redirect.html`, plus hidden-modal login inverse fixture; gate author/subtraction commits via detached checkout and promote solved `"frontier"` -> `"ratchet"`.
- **`extract-author`**: sanitize `doc.warning` in `sanitize_extracted_document`; ignore ASCII-sniffed `utf-16*` and add `<?xml encoding="..."?>` sniffing in `charset.rs`; compute `has_visible_login_form` in `dom.rs` (`O(N)`, same `<form>`, visible password + visible login submit, outside `in_hidden`/`header`/`nav`/`aside`/`dialog`) and gate non-redirect `LoginWall` in `classify.rs` before the `prose_bytes >= 600` early return (preserving direct `/login` in `tests/policy_tests.rs`); add whole-document focus-literal verification before projection in `finalize_document` (`extract/mod.rs`, `extract/focus.rs`).
- **`transport-fetch-author`**: add one TTY-gated terminal output writer in `cli_output.rs` covering `fetch`, `extract`, `search`, `map`, `evidence read`, and plain errors (keeping pipes, `-o`, `--raw`, and `--json`/`--jsonl` byte-exact); sanitize search provider result fields on ingestion in `src/search/mod.rs`; pass `authenticated: bool` into `CliError::from_fetch` for an explicit session-expired `LoginWall` hint.
- **Wave 1 Barrier**: `coordinator` updates `README.md` on-disk fixture count and rebases linearly; `subtraction-reducer` runs Wave 1 Subtraction Pass unifying `cli_output::printable` with `sanitize_terminal_line` and verifying `untyped_error_matches == 0`.

---

## 4. Wave 2 (`1.1.0`) — Minor Capabilities & Ergonomics

### Wave 2 Header Commit (`coordinator` on `main`)
1. CLI-only `--find <QUERY>` on `FetchCommandLine` / `ExtractCommandLine` (`0 B` in MCP `tools/list`), `literal_selector` support (`src/cli.rs`), `ExtractOptions::find`, and additive `FindResult` on `FetchOutput` / `ExtractOutput`.
2. Unified `ProxyPolicy` (`Direct`, `Explicit(String)`, `Env { http_proxy, https_proxy, no_proxy }`) replacing `RuntimeConfig::proxy: Option<String>` across every guard (`public.rs`, `cache.rs`, `fetch/mod.rs`, `acquire/mod.rs`, `evidence_command.rs`, `arguments/mod.rs`, `context.rs`, `cli_output.rs`, `main.rs`) with opt-in `--proxy env` / `PLEB_PROXY=env`.
3. `--cookie-header` (`value_name = "-"`) on `StorageStateArguments` + `JarSource` enum + `StorageStateArguments::is_authenticated()` + `--no-navigate` conflict in `src/arguments/fetch.rs`.
4. Separate `FeedRewriteCandidate` / `resolve_feed_rewrite` in `src/policy/source.rs` + `src/policy/mod.rs` (kept separate from `resolve_raw_source_candidate` so `pleb evidence capture` is never redirected to a feed).
5. Update `tests/golden/{cli_help.txt,schema_all.json}` keeping `mcp_tools_list.json` unchanged at `9,208 B`.

### Wave 2 Slices
- **`extract-author`**: `<pre>` sibling-only toolbar stripping (`<= 32 B`, preserving `.cm-line` fold widgets); repeated href-less button & `#`/action link pruning via `is_layout_action` (`verbose` only); Discourse `/raw/<id>` inside `dom.rs::markdown_advertisement`; single-hop `unwrap_tracking_redirect` strictly in rendered-link output (`html_markdown.rs`); additive JSON distillation (`data.rs`: single-array unwrap, wide non-focused constant hoisting, 1-level flattening + variance/width selection, additive epoch timestamp annotation via `crate::search::civil_from_days`, per-record embedded HTML only); whole-document phrase `--find` with `certified_absent` honesty and 1-match section auto-expand (`extract/mod.rs`, `extract/focus.rs`).
- **`transport-fetch-author`**: Codeberg/Forgejo raw files + anonymous Reddit `.rss` via `resolve_feed_rewrite` (normal transport, terminal on `403`/`429`/challenge, zero HTML retry); per-hop `ProxyPolicy` in `http1` (bypassing Cronet & daemon when active, refusing CEF when `NO_PROXY` is set, ignoring `ALL_PROXY`); ephemeral stdin-only `--cookie-header -` wired through `fetch`, `crawl`, `is_auth_cmd`, stdin-collision guards, and `__Host-`/`__Secure-` localhost checks; CLI `--find` output wiring (`main.rs`).
- **`corpus-verifier`**: scrub all 6 proxy env vars in `tests/common/mod.rs` + `tests/cli_tests/main.rs`; add offline + loopback + adversarial inverse tests for every Wave 2 slice; verify `ratchet == 1.000`, `tools/list == 9,208 B`, and SREP08 absence-check efficiency (`< 2k` tokens on `I1`/`J3`).
- **Wave 2 Barrier**: `coordinator` updates `README.md`, `README-FULL.md`, `llms.txt`, `llms-full.txt`, `skills/pleb/SKILL.md`, and `CHANGELOG.md`; `subtraction-reducer` runs Wave 2 Subtraction Pass (keeping NDJSON/CSV separate from JSON constant hoisting); `coordinator` runs full Gate 0, pushes linear `main`, runs `cargo install --path . --features cronet --locked`, and runs `pleb skill install`.

---

## 5. Standing Acceptance Gates

1. `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, `cargo test`, `cargo test --features cronet`.
2. `ratchet == 1.000` in `tests/corpus_evaluation.rs`; `dom_node_visits_ratio <= 12.0`.
3. `untyped_error_matches == 0` across `src/`.
4. `tests/cli_tests` green (README parity, `pleb schema`, goldens, MCP `tools/list == 9,208 B < 9,216 B`).
5. Zero credential leakage, zero TLS-fingerprint evasion or post-challenge retries, zero `~/.pleb` touches in tests.
6. SREP08 offline `bench/task_eval`: `6/6` absent-literal accuracy and `< 2,000` tokens on whole-document absence checks (`I1`/`J3`).
