# 68 — Published rc.15 verification

Published [v1.0.0-rc.15](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.15)
as a prerelease on 2026-12-22. The annotated tag resolves to
[`2f75153`](https://github.com/MeSH-Inc/pleb/commit/2f75153bc5d70bddc8d902875faa691b18f26501).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.15) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/92551aa/Formula/pleb.rb)
both serve `1.0.0-rc.15`. Public-only requests now refuse this computer's own
public addresses, the renderer returns pages it used to lose, and macOS 14 is the
oldest supported version.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte for byte, and [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.15/SHA256SUMS)
verified. The SPDX 2.3 SBOM lists 148 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.15/pleb-v1.0.0-rc.15-aarch64-apple-darwin.tar.gz) | `c42873e3e3e6de554e498dbefc4c87387c677d212ba96e5ccabff8b2be63a0ab` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.15/pleb-v1.0.0-rc.15-aarch64-unknown-linux-gnu.tar.gz) | `628c24bc763ef30ec954a5577c491096f634a1fa4bb8b61a8ba0738682b5deb6` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.15/pleb-v1.0.0-rc.15-x86_64-unknown-linux-gnu.tar.gz) | `9a10ead5d42ab70018e349501d4183d7b142886131ae5a1173a49e700b5d31af` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.15/pleb-v1.0.0-rc.15.sbom.json) | `e59a9f45f8d62b9fb42ac97116b58ac94ba53105ba1a24ab20752c89e2740067` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.15/download) | `fa98101995d4b07dd3fb9154dc255c9a144018e2385f45d21dcb1f4887688929` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.15.tar.gz) | `4d4b4117ca38319964ed9cc4b04345cbc40446947bdb51a6b9c90f74cb1c5e88` |

Apple accepted the Developer ID signed, hardened and timestamped macOS `arm64`
CLI (`submission=cca4ab06-3d68-492e-9a97-502c43d31660`,
`CDHash=225b1ec50a3c3a47f7f1dd3ca524b62107b503e0`). The CLI uses Apple's online
ticket. This release used the manual publishing path, so there are no Buildkite
OIDC bundles. The archives were built from the tagged commit.

## Test suites

Every suite ran on the tagged commit, and nothing failed.

| Platform | Features | Passed | Failed | Ignored |
| --- | --- | ---: | ---: | ---: |
| macOS arm64 | Cronet | 1,394 | 0 | 9 |
| macOS arm64 | default | 1,391 | 0 | 9 |
| Linux arm64 | Cronet | 1,391 | 0 | 9 |
| Linux arm64 | default | 1,388 | 0 | 9 |
| Linux x86_64 (Rosetta) | Cronet | 1,391 | 0 | 9 |
| Linux x86_64 (Rosetta) | default | 1,388 | 0 | 9 |

These totals count each test program's final result line. x86_64 ran only under
emulation, not on x86_64 hardware.

The five live renderer tests, which the suites ignore, were run separately. On
Linux arm64 they passed on the tagged commit with a renderer built by
`install-cef-linux.sh` in an AlmaLinux 9 container. On macOS they passed at
`a7b996c`, whose renderer code is the same, with a renderer built for macOS 13.0.
The renderer was not run on Linux x86_64.

The macOS binary targets 14.0, but ran only on macOS 26.7. Its imported system
functions all exist in Apple's 15.4 SDK, and none is marked as newer than 14.0.
Neither macOS 14 nor 15 was tried.

Formatting, clippy and rustdoc with warnings denied (default and Cronet; Linux
ran clippy only), `cargo deny check`, the crate notice check, Rust 1.92 checks
(default and Cronet) and all offline Python evaluation tests passed. A 20 s
[soak](../scripts/soak-daemon-mcp.sh) made 648 fetches and 162 MCP sessions with
nothing left active.

All three archives passed [scripts/test-release.sh](../scripts/test-release.sh),
macOS with `--require-notarized` and Linux with `--max-glibc 2.34`. The
`THIRD_PARTY_NOTICES.md` and skill in each match the tagged commit. The MCP
catalogs measure 3,900 B (core) and 12,267 B (full), against limits of 4,096 B
and 12,288 B.

## Upgrades with a running server

`brew upgrade` from rc.14 on macOS arm64 is now tested, which rc.14 could not do:
the running rc.14 server kept its PID, logged one switch, sent
`notifications/tools/list_changed` and fetched normally before and after.

## Distribution parity

- **Homebrew**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb) was
  rendered from the hosted files, passed `--check` and `ruby -c`, and matches
  `MeSH-Inc/homebrew-tap` at `92551aa`. `brew install`, `brew upgrade` and
  `brew test` ran against the public tap.
- **crates.io**: published from the tagged commit. A clean
  `cargo install pleb --version '=1.0.0-rc.15' --locked` built, reported
  `1.0.0-rc.15` and fetched a page.
