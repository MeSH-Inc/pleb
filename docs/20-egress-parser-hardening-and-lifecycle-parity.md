# Milestone 20: Egress Parity, Parser Hardening, and Lifecycle Containment

## Purpose

Close the concrete security-boundary, crash/DoS, RFC-policy, schema-contract, and daemon/CEF lifecycle defects surfaced by the `v0.9.1` 24-URL live domain canary sweep and dual-domain codebase audit across `transport`/`daemon`/`policy`/`auth`/`cef` and `extract`/`fetch`/`crawl`/`evidence`/`mcp`/`schema`.

All decisions below resolve directly from existing repository invariants (`AGENTS.md`, Milestones 15–19): fail closed at security boundaries, eliminate remote-triggered panics and unbounded recursion/quadratic scans, preserve typed cross-layer errors (`untyped_error_matches == 0`), and keep CLI/MCP machine contracts strictly aligned.

## Dependency-Ordered Wave Structure

### Wave 1 — Immediate Crash, Schema, and Canary Extraction Fixes (No Cross-Seam Signature Churn)
1. **Remote UTF-8 Slicing Panic Elimination**:
   - `src/extract/dom.rs` (`decode_cf_email_hex`): validate ASCII hex bytes via `as_bytes().chunks_exact(2)` before hex decoding so multi-byte UTF-8 inputs (e.g., `data-cfemail="🚀"`) return `None` instead of panicking on `&hex[..2]`.
   - `src/extract/feed.rs` (`detect_xml_feed_root`): check `s.as_bytes().get(..9).is_some_and(|b| b.eq_ignore_ascii_case(b"<!doctype"))` instead of `&s[..9]`.
   - `src/crawl.rs` (`parse_sitemap_xml`): step by UTF-8 character width (`xml[tag_start..].chars().next().map_or(1, char::len_utf8)`) when `<` is not followed by an ASCII XML name byte so `<é>` or `<\u{FFFD}>` never advances `idx` mid-character.
   - `src/extract/mod.rs`: replace `&str` `[len - 4..]` suffix checks with byte-slice checks (`as_bytes().get(..)` / `ends_with`).
2. **MCP Output Schema Provenance Parity**:
   - `src/schema.rs` (`mcp_document_optional`): add `"author"` and `"published_date"` so `McpFetch`, `McpFetchSuccess`, and `McpExtract` (which enforce `additionalProperties: false`) match the runtime fields emitted by `src/mcp.rs` and `src/fetch/mod.rs`.
3. **Canary Extraction Fixes (`svelte.dev` Fixture-First Tier 1)**:
   - `src/extract/dom.rs` (`standalone_skip_link_detach_target`): detach standalone skip-to-content fragment anchors (`<a href="#main">Skip to main content</a>`) even when their direct parent is `<body>` or an app-root wrapper alongside `<nav>`/`<main>`, while preserving prose sentences containing skip phrases.
   - `src/extract/dom.rs`: preserve readable spacing between adjacent inline breadcrumb segments (e.g., `<div class="breadcrumbs"><span>SvelteKit</span><span>Getting started</span></div>` where visual separators are CSS pseudo-elements) without collapsing or stripping real article text.
   - Corpus fixture `tests/corpus/frontier_standalone_skip_and_css_breadcrumbs.html` promoted from `"frontier"` to `"ratchet"`, paired with an inverse false-positive fixture/test.

### Wave 2 — Egress & Security Boundary Parity
1. **Fail-Closed `--proxy` Routing (`src/transport/mod.rs`, `src/transport/cronet.rs`)**:
   - `libcronet.a` (`SagerNet/cronet-go` Chromium 154) ignores the unsupported experimental option `"proxy_rules"`, causing `--features cronet` builds to fail open to direct egress when `--proxy` is configured.
   - Decision: route any explicit `--proxy` configuration to `TransportBackend::Reqwest` (native HTTP/HTTPS/SOCKS proxy support with fail-closed behavior when the proxy is unreachable) and delete the dead `"proxy_rules"` JSON block in `src/transport/cronet.rs`. Rationale: zero silent bypasses and immediate cross-platform proxy reliability without custom C dialer shims.
   - Verification: loopback proxy integration test proving traffic traverses the proxy and fails closed when the proxy port refuses connections.
2. **Sitemap, Subresource, and Raw/Staged Fetch Egress Parity (`src/crawl.rs`, `src/policy/source.rs`, `src/fetch/`)**:
   - Validate every `robots.txt` `Sitemap:` URL and `<sitemapindex>` child `<loc>` URL with `is_safe_subresource_url` + redirect safety checks (blocking localhost/LAN/IMDS SSRF and HTTPS-to-HTTP downgrades unconditionally).
   - Reject embedded URL userinfo (`username`/`password`) in `is_safe_subresource_url`.
   - Thread `options.public_only` through `enrich_document_resources` -> `fetch_single_subresource` (for both robots checks and HTTP requests).
   - Add post-redirect `resp.final_url` robots checks and definitive bot-challenge (`FetchError::Challenge`, exit code `2`) classification to `fetch_raw` and `fetch_staged_asset`.
3. **CEF Renderer SSRF & Scheme Parity (`cef/renderer_core.h`, `src/transport/cef.rs`)**:
   - Enforce `http`/`https` scheme allowlisting and redirect/subresource SSRF guards (`on_before_browse`, `on_resource_redirect`, `on_before_resource_load`) in `cef/renderer_core.h` matching Cronet/Reqwest/CDP, returning `error_kind = "redirect_blocked"` on blocked transitions.
   - Re-validate `CefRenderResult.final_url` in `src/transport/cef.rs` as defense in depth.
   - Rebuild and re-verify CEF on both macOS arm64 and Linux x86_64.

### Wave 3 — Bounded Parser Traversal, Evidence Scaling, and MCP Framing
1. **Bounded, Non-Recursive DOM & Markdown Traversal (`src/extract/dom.rs`, `ui_gates.rs`, `resources.rs`, `native_markdown.rs`)**:
   - Replace OS-stack recursive HTML DOM walkers (`walk_node_metrics`, `walk_bounded_visible_text`, `serialize_pruned_html`, `ui_gates::analyze_tree`, `resources::walk_for_resources`) with explicit heap-stack iterative traversals guarded by `MAX_DOM_DEPTH`, removing `hidden_chain_stack.clone()` $O(D^2)$ cloning in `ui_gates.rs`.
   - Eliminate unbounded recursion and $O(N^2)$ scans in `native_markdown.rs` (`rewrite_inline_segment`, `strip_inline_markdown`, `match_html_or_mdx_tag`) using pre-indexed bracket/backtick spans and ASCII-case-insensitive byte-window search.
2. **Scalable Non-Blocking Evidence Store (`src/evidence/store.rs`, `ops.rs`, `search.rs`, `src/mcp.rs`)**:
   - Replace full-collection $O(N^2)$ `verify_membership()` scans on `commit` and `delete_snapshot` with incremental verification of touched snapshots/blobs, reserving full-collection scrubs for `init`/explicit repair.
   - Remove `verify_membership()?` from `delete_collection` so corrupted collections remain deletable via `pleb evidence delete <collection> --all`.
   - Move synchronous `flock()`, disk I/O, and BM25 search onto `tokio::task::spawn_blocking`.
3. **MCP Framing & CLI Stdin Hardening (`src/mcp.rs`, `src/main.rs`, `src/fetch/representation.rs`)**:
   - Return JSON-RPC `-32700` on invalid UTF-8 stdin lines in `serve_io` instead of terminating the `pleb mcp` process.
   - Bound non-JSONL `pleb fetch -` stdin reads using streaming line limits matching `batch_stdin_requests`.
   - Narrow `ContentOutcome::IncompleteShell` in `project_representation_offline` to HTML recipes.

### Wave 4 — CEF/Daemon Lifecycle Containment & Policy RFC Tightening
1. **CEF Process-Group Isolation, Crash Recovery, and Bounded Wire Frames (`cef/renderer_core.h`, `src/transport/cef.rs`, `src/daemon/server.rs`)**:
   - Spawn `pleb-renderer` with `.process_group(0)` and signal `-pgid` on forced teardown so Chromium helper subprocesses never orphan or hold `SingletonLock`.
   - Exit `pleb-renderer` cleanly after reporting `g_render_process_terminated` and treat the failure as non-reusable in `CefRenderer::render_direct` so pooled slots never brick or run an unverified respawned renderer.
   - Replace unbounded `stdout.read_line` in `perform_render` with `read_bounded_sync_line`, cap `g_html`/`final_url` in `cef/renderer_core.h`, preserve typed `ResponseTooLargeError`/`CefProtocolError` without `.to_string()` type-erasure, and propagate `ResponseTooLargeError` through `daemon/server.rs`.
   - Reset `g_browser` to `about:blank` between CEF renders (preventing same-URL `#fragment` commit timeouts).
   - Offload `SlotPool` construction, eviction drops, and `KillOnDrop` waits to `spawn_blocking`, and fix `SlotPool::stats` so `cef_renderers_alive` reflects active renders accurately.
2. **Wire Contract, CDP, Auth, and Policy RFC Fixes (`src/policy/`, `src/transport/`, `src/daemon/`, `src/auth/`)**:
   - `src/policy/page_cache.rs`: honor `Expires: 0` / past-dated `Expires` even when `Date` is absent (RFC 9111 §5.3).
   - `src/policy/robots.rs`: evaluate RFC 9309 §2.2.1 group precedence (`one_agent_allowed_by_robots(&body, "pleb", url)` without `&& "*"`) and cap `robots.txt` fetches/cache entries at `512 KiB`.
   - `src/transport/web_bot_auth.rs` & `src/daemon/`: preserve `force_http1` and hop-0 validators in `execute_signed_get`; embed shared `RequestHeaderOptions` in `DaemonRequest::HttpGet`; decouple generic daemon timeouts/protocol errors from CEF-specific error types.
   - `src/transport/cdp/`: use disposable `BrowserContext` (`disposeOnDetach: true`) for non-auth `/devtools/browser` sessions; check `Cronet_UrlRequest_FollowRedirect` return status in `src/transport/cronet.rs`.
   - `src/auth/storage_state.rs` & `src/auth.rs`: use `validate_target_url_str` for `localStorage` origins (preserving explicit `:80`) and reap `/usr/bin/security` child processes on `EPIPE` in `keychain_set_vault_key`.

## Standing Verification Gates

Every wave must land linearly on `main` with:
- `cargo fmt --check`
- `cargo clippy --all-targets --features cronet -- -D warnings`
- `cargo test --features cronet` (`ratchet == 1.000`, `untyped_error_matches == 0`)
- Wave 2 & Wave 4 `cef/` changes additionally verified live on macOS arm64 (`install-cef-mac.sh --force` + `test-release.sh`) and Linux x86_64 (`install-cef-linux.sh --force` + headless and X11 `cef_protocol_tests`).
