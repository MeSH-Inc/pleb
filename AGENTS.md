# Repository Agent Rules (pleb)

pleb (Cargo crate `pleb`, binary `pleb`, by Memory Sync Hub LLC) is a solo-owned, greenfield Rust + C/Objective-C CLI providing local, zero-telemetry web acquisition and search for AI agents.

## Claim-Comparison Freeze (owner decision, 2026-12-18)

The question lexicon and the `focus_support` verdict were removed on 2026-12-18. They changed no outcome on real pages (`docs/56-real-page-focus-ablation.md`).

The remaining claim-comparison code is still frozen because it has no real-page evidence yet: `src/extract/claims.rs` and `src/fetch/claims.rs`.

- Do not add word lists, phrase cues or question patterns to it, new `bench/task_eval` panels for it, or public fields that report its conclusions.
- Allowed: crash fixes, custody fixes and removing a false certification, each with a fixture.
- The freeze ends when a real-page test of `claim_conflict` on page pairs with independently written cases is recorded and the owner decides to keep, narrow or delete it. Delete this section then.

## Git Flow and Host Binary Sync

- Work directly on linear `main` (`git rebase`, zero merge commits). Temporary worker worktree branches (`swarm/*`) must fast-forward onto `main` and be deleted upon wave completion.
- After pushing code changes on `main`, keep the local `pleb` installation synchronized:
  - Rust changes: `cargo install --path . --features cronet --locked` (compile-time `PLEB_BUILD_ID` automatically restarts any running `daemon.sock` process on the next invocation).
  - Bundled skill changes: after reinstalling the binary, run `pleb skill install` and report any modified copies left untouched.
  - `cef/` changes: `pleb daemon stop || true && bash scripts/install-cef-mac.sh --force` (or `install-cef-linux.sh --force` on Linux).

## Hermetic Build and Test Rules

- Never place `target-*` directories inside the repository working tree. Use the default `/target` symlink or external build storage (`/Volumes/rabbitx10/build/...` when present, else `${TMPDIR:-/tmp}/pleb-workers/<role>`).
- Never touch `~/.pleb` in tests. Every test must allocate a short-path temporary state directory `/tmp/pleb-t-<pid>-<seq>` (`0o700`, staying below the 100-byte / 104-byte Unix domain socket `sun_path` ceiling), set `PLEB_NO_HOME_CEF=1`, and populate `RuntimeConfig::daemon_executable` from `env!("CARGO_BIN_EXE_pleb")` when testing daemon auto-spawn.
- Behavioral boundary: never implement CAPTCHA solving, synthetic challenge clicking, or anti-bot evasion scripts. Active bot challenges must classify immediately into `FetchError::Challenge` (exit code `2`) with zero duplicate CEF retries.

## Three-Tier Iteration Protocol

### Tier 1 — Single-Defect Flywheel (Default: 1 Agent on `main`)
1. **Fixture First**: Capture a minimal (`< 15 KB`), sanitized HTML/text reproducer in `tests/corpus/frontier_<slug>.html` with a line-1 `<!-- pleb-fixture: {"tier":"frontier", ...} -->` contract. Verify `cargo test --test corpus_evaluation` preserves `ratchet == 1.000` while recording the new `"frontier"` failure before editing `src/`.
2. **Structural Fix**: Solve the general HTML5 / ARIA / CSS / HTTP pattern in `src/extract/`, `src/policy/`, or `cef/`, paired with an inverse false-positive test. Reserve `data/site-rules.json` strictly for structural host/source rewrites or mandatory `render = "cef"` overrides that cannot be inferred from response bytes.
3. **Promote**: Promote `"tier"` from `"frontier"` to `"ratchet"` and verify `cargo fmt --check`, `cargo clippy --all-targets --features cronet -- -D warnings`, and `cargo test --features cronet`.

### Tier 2 — Batch Canary Wave (3-Worker `/swarm`)
- **Trigger**: `>= 5` `"frontier"` fixtures accumulate, Chromium/Cronet/CEF SDK versions bump, or an out-of-loop 20–30 URL live domain audit is warranted.
- **Topology**: `corpus-verifier` (`share`, owns `tests/`) + `author` (`share`, climbs `"frontier"` -> `"ratchet"`) + `shepherd` (`inherit`, rebases linearly onto `main`, runs one closing whole-repo Subtraction Pass, pushes `main`, and runs `cargo install`).

### Tier 3 — Cross-Seam Capability Wave (`docs/0N-*.md` -> 4-Worker `/swarm`)
- **Trigger**: A capability alters transport, policy, extraction, and CLI contracts simultaneously.
- **Protocol**: Commit a specification in `docs/0N-*.md`, land one compiling **Wave Header Commit** on `main` defining shared types/signatures, execute parallel `share` worktree slices with strict Generator–Verifier separation (authors never edit `tests/corpus/`), and close behind a Wave Barrier Subtraction Pass per `docs/02-swarm-hillclimb-protocol.md`.

## Default Astra/Sol Iterative Loop (Codex Delegation)

When iterating with `codex exec -p audit` (`astra`, read-only) and `codex exec -p implement` (`sol`, `workspace-write`), keep concurrency asymmetric around `pleb`'s single-crate `libcronet.a` build and macOS Seatbelt boundaries:

1. **Stakeout Audit (`astra`)**: **2** parallel read-only audits by default (**1** for single-subsystem work, hard ceiling **3**), partitioned by orthogonal domains (e.g., `transport`/`daemon`/`cef`/`policy` vs. `extract`/`evidence`/`mcp`/`cli`). Parent synthesizes findings into `docs/NN-<slug>.md`.
2. **Wave Header Commit (parent on `main`)**: Required whenever `sol > 1`. Parent lands shared types, error variants, and cross-seam signatures (`src/transport/mod.rs`, `src/schema.rs`, `src/arguments/`, `src/context.rs`, `src/lib.rs`) in one compiling commit before fanning out.
3. **Implementation (`sol`)**: **1** `sol` per wave sequentially by default. Scale to **2** `sol` workers (`--worktree`) only when two waves touch strictly disjoint `src/` and `tests/` files—never edit shared hubs (`src/mcp.rs`, `src/main.rs`, `src/schema.rs`, `src/arguments/`, `src/fetch/`, `tests/common/mod.rs`, `tests/cli_tests/`, `README*.md`, `llms-full.txt`, `skills/pleb/SKILL.md`) concurrently. Assign persistent per-slot `CARGO_TARGET_DIR` paths (`/Volumes/rabbitx10/build/pleb-workers/slot-{1,2}`, else `${TMPDIR:-/tmp}/pleb-workers/slot-{1,2}`). Hard ceiling **3** only for Tier 2/3 corpus climbs.
4. **Verification & Landing (parent on `main`)**: Under Seatbelt `workspace-write`, `sol` cannot bind `127.0.0.1`, run daemon/CEF sockets, or write `.git/index.lock`; scope `sol` checks to `cargo check`, `cargo test --lib`, and offline `corpus_evaluation`. Parent executes all loopback integration tests (`cargo test --features cronet`), `cargo clippy --all-targets --features cronet -- -D warnings`, `cargo fmt --check`, linear `git` commits/rebases, push, and host binary sync.
5. **Diff Review (`astra`)**: **1** diff-piped `astra` review by default (**2** split-lens reviews only for diffs crossing security, wire-protocol, or C/CEF boundaries).
6. **Fixup (`sol`)**: **1** targeted `sol` pass (or direct parent edit for small fixes) on deduplicated Stage 5 findings, followed by full parent verification.

## Standing Non-Regression Gates

- `ratchet == 1.000` across all `tests/corpus/` and binary magic-byte cases in `tests/corpus_evaluation.rs`.
- `untyped_error_matches == 0`: all cross-layer transport/daemon/CEF errors use `TransportError` / `TransportErrorKind` (zero `.contains(` / `.starts_with(` string sniffing).
- `README.md` and `README-FULL.md` CLI and environment contract parity verified by `tests/cli_tests.rs`.
