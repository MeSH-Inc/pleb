# 69 — Published rc.16 verification

Published [v1.0.0-rc.16](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.16)
as a prerelease on 2026-12-23. The annotated tag resolves to
[`fce9788`](https://github.com/MeSH-Inc/pleb/commit/fce9788dfc54149649187ee43959edeb7519928c).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.16) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/d9ad995/Formula/pleb.rb)
both serve `1.0.0-rc.16`. A page can no longer send pleb to a local service through
a host name; [SECURITY.md](../SECURITY.md) lists the remaining limits.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte for byte, and [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.16/SHA256SUMS)
verified. The SPDX 2.3 SBOM lists 148 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.16/pleb-v1.0.0-rc.16-aarch64-apple-darwin.tar.gz) | `bb13382de97ff0c8cfd24448f388962dbcbb86a9ed90c59c138e3f2636b5272e` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.16/pleb-v1.0.0-rc.16-aarch64-unknown-linux-gnu.tar.gz) | `9b4df0ec8966f6aa22c5b5936d57ce2c2b3d2f2c951ec2db26ed5e8c50ee3ba5` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.16/pleb-v1.0.0-rc.16-x86_64-unknown-linux-gnu.tar.gz) | `74fe23e9c7dd77d67020af44667a327f0364d1012c2688ea8d73e43ace7efafe` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.16/pleb-v1.0.0-rc.16.sbom.json) | `77991c08a31ce5d291e960c1dd87ac9e05b7a7acc1b375ba7ed347bb99ec41b3` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.16/download) | `b6e205239a4eb0276779c6e9e6dddfb393dcf29c892bf74595b41df000d34f55` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.16.tar.gz) | `41059c5649fa51d386f6cdcb9778500e82c7f99522eaf20dd228c9a3412e7d48` |

Apple accepted the Developer ID signed, hardened and timestamped macOS `arm64`
CLI (`submission=51842b29-0874-4ae0-aff7-43a812bb3982`,
`CDHash=2a5c8f040a16accd59dcd83e79cacaa7d2358f3c`). The CLI uses Apple's online
ticket. This release used the manual publishing path, so there are no Buildkite
OIDC bundles. The archives were built from the tagged commit.

## The security fix in the published files

[scripts/test-page-destinations.py](../scripts/test-page-destinations.py) builds a
small internet whose pages name local services. The published Linux arm64 and
x86_64 programs each passed all 48 checks, without a renderer. rc.15 fails this
test. The fix itself, at `d0d5907`, also passed with the renderer and daemon on Linux
arm64 (78 checks). The macOS binary has not run this test, which needs Linux.

## Test suites

Every suite ran on the tagged commit.

| Platform | Features | Passed | Failed | Ignored |
| --- | --- | ---: | ---: | ---: |
| macOS arm64 | Cronet | 1,403 | 0 | 9 |
| macOS arm64 | default | 1,399 | 0 | 9 |
| Linux arm64 | Cronet | 1,400 | 0 | 9 |
| Linux arm64 | default | 1,396 | 0 | 9 |
| Linux x86_64 (Rosetta) | Cronet | 1,395 | 5 | 9 |
| Linux x86_64 (Rosetta) | default | 1,394 | 2 | 9 |

These totals count each test program's final result line. x86_64 ran only under
emulation, not on x86_64 hardware.

The seven x86_64 failures were time limits missed while other test programs ran
beside them. Each of those tests then passed three times out of three when run
alone:

- Cronet: `node_vm_harness_verifies_reveal_scroll_security_and_nav_guards`,
  `deeply_nested_hidden_divs_wrapping_h1_prune_in_linear_time`,
  `cronet_enforces_max_body_bytes_and_handles_timeout_cancel_on_drop`,
  `execute_http1_hops_evaluates_env_proxy_per_hop_and_blocks_auth_boundary_crossings`,
  `batch_cancel_drops_all_active_workers_and_never_dispatches_the_tail`.
- Default: `cell_alternatives_scale_through_pruning_and_rendering`,
  `nested_utilities_and_shared_preview_scale_linearly`.

In the first x86_64 Cronet run `cli_tests` froze for almost two hours: its threads
waited on priority-inheritance locks taken by Rosetta's own code. It was stopped, and
`cli_tests` and `daemon_tests` then passed with `--test-threads=1`, as did the whole
default suite apart from the two tests above. Use one thread and a time limit per
program for x86_64 under Rosetta.

`daemon_tests` can fail with "Text file busy" on Linux, before this release too. It
did not happen in these runs, and it is not fixed.

The five live renderer tests, which the suites ignore, passed on macOS with a
renderer built from the tagged commit. On Linux arm64 they passed at `d0d5907`, whose
renderer code is the same. The renderer was not run on Linux x86_64.

The macOS binary targets 14.0, but ran only on macOS 26. Neither macOS 14 nor 15 was
tried.

Formatting, clippy and rustdoc with warnings denied (default and Cronet; Linux
ran clippy only), `cargo deny check`, the crate notice check, Rust 1.92 checks
(default and Cronet) and all offline Python evaluation tests passed. A 20 s
[soak](../scripts/soak-daemon-mcp.sh) made 776 fetches and 194 MCP sessions with
nothing left active.

All three archives passed [scripts/test-release.sh](../scripts/test-release.sh),
macOS with `--require-notarized` and Linux with `--max-glibc 2.34`. The
`THIRD_PARTY_NOTICES.md` and skill in each match the tagged commit. The MCP
catalogs measure 3,900 B (core) and 12,267 B (full), against limits of 4,096 B
and 12,288 B.

## Upgrades with a running server

`brew upgrade` from rc.15 on macOS arm64: the running rc.15 server kept its PID,
logged one switch, sent `notifications/tools/list_changed` and fetched normally before
and after.

## Distribution parity

- **Homebrew**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb) was
  rendered from the hosted files, passed `--check` and `ruby -c`, and matches
  `MeSH-Inc/homebrew-tap` at `d9ad995`. `brew upgrade` and `brew test` ran against the
  public tap.
- **crates.io**: published from the tagged commit. A clean
  `cargo install pleb --version '=1.0.0-rc.16' --locked` built, reported
  `1.0.0-rc.16` and fetched a page.
