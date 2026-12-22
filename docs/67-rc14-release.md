# 67 — Published rc.14 verification

Published [v1.0.0-rc.14](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.14)
as a prerelease on 2026-12-22. The annotated tag resolves to
[`0d5d923`](https://github.com/MeSH-Inc/pleb/commit/0d5d923421ae6631b30a9d7dbb4abbc4cc10978b).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.14) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/c2b03ae/Formula/pleb.rb)
both serve `1.0.0-rc.14`. MCP page results now show their text in Claude Code
and Codex, running MCP servers switch to an upgraded binary without a restart,
and the archives carry the license texts of all bundled code.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte for byte, and [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.14/SHA256SUMS)
verified. The SPDX 2.3 SBOM lists 148 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.14/pleb-v1.0.0-rc.14-aarch64-apple-darwin.tar.gz) | `fe9264313fcb43ccf9054f87d2f5243b0159e80b396666c69c4c836238541d6a` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.14/pleb-v1.0.0-rc.14-aarch64-unknown-linux-gnu.tar.gz) | `d8ae157bd1cf7f5519ae4f89fc32cb0fa5a2a490638e1b37ced26cf030f7d9ec` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.14/pleb-v1.0.0-rc.14-x86_64-unknown-linux-gnu.tar.gz) | `5d71dc5cdfbfc3f5a32c46f5af3bd21748572c6fb924751ad774828afdbf640e` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.14/pleb-v1.0.0-rc.14.sbom.json) | `a511fab2e8457f77365081d859572017e23206afbfc7e42985e0d23bf29fb3b3` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.14/download) | `6f065f5a78879a86df29bb20deb99d42ac29ad25d30c4c9ce8175b2fe4b92186` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.14.tar.gz) | `1cb977974d01967214a9efca9f691bae3a3a764689dc649c20db741ce8e9ae60` |

Apple accepted the Developer ID signed, hardened and timestamped macOS `arm64`
CLI (`submission=a648d1ef-57df-4686-8608-94a19caa8d05`,
`CDHash=57ee4dbe73197bbdde1dcbb9fdfacaf6c52ce26b`). The CLI uses Apple's online
ticket. This release used the manual publishing path, so there are no Buildkite
OIDC bundles. The archives were built from the tagged commit.

## Test suites

Every suite ran on the tagged commit. Nothing failed or needed a rerun.

| Platform | Features | Passed | Failed | Ignored |
| --- | --- | ---: | ---: | ---: |
| macOS arm64 | Cronet | 1,375 | 0 | 8 |
| macOS arm64 | default | 1,372 | 0 | 8 |
| Linux arm64 | Cronet | 1,372 | 0 | 8 |
| Linux arm64 | default | 1,369 | 0 | 8 |
| Linux x86_64 (Rosetta) | Cronet | 1,372 | 0 | 8 |
| Linux x86_64 (Rosetta) | default | 1,369 | 0 | 8 |

These totals count each test program's final result line. Earlier records may
also count results printed by helper processes.

An earlier candidate failed one x86_64 test, because `pleb doctor` called every
server outdated under Rosetta. `63a2c11` fixed that before the tag. x86_64 ran
only under emulation, not on x86_64 hardware.

Formatting, clippy and rustdoc with warnings denied (default and Cronet; Linux
ran clippy only), `cargo deny check`, the crate notice check, Rust 1.92 checks
(default and Cronet) and all offline Python evaluation tests passed. A 20 s
[soak](../scripts/soak-daemon-mcp.sh) made 568 fetches and 142 MCP sessions with
nothing left active.

All three archives passed [scripts/test-release.sh](../scripts/test-release.sh),
macOS with `--require-notarized` and Linux with `--max-glibc 2.34`. The
`THIRD_PARTY_NOTICES.md` and skill in each match the tagged commit. The MCP
catalogs measure 3,900 B (core) and 12,267 B (full), against limits of 4,096 B
and 12,288 B.

## Upgrades with a running server

Run with Homebrew on macOS arm64, with the daemon stopped after each upgrade:

- **`brew upgrade` from rc.13**: the running rc.13 server failed its next fetch
  with "running pleb binary was replaced on disk". It needs the one restart that
  the release notes describe.
- **`brew reinstall` of rc.14**: the running rc.14 server kept its PID, logged one
  switch, sent `notifications/tools/list_changed` and fetched normally.

No newer release exists yet, so `brew upgrade` from rc.14 to another version is
untested. An earlier signed rc.14 candidate and a different build did switch
both ways without a restart.

## Distribution parity

- **Homebrew**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb) was
  rendered from the hosted files, passed `--check` and `ruby -c`, and matches
  `MeSH-Inc/homebrew-tap` at `c2b03ae`. `brew upgrade`, `brew reinstall` and
  `brew test` ran against the public tap.
- **crates.io**: published from the tagged commit. A clean
  `cargo install pleb --version '=1.0.0-rc.14' --locked` built, reported
  `1.0.0-rc.14` and fetched a page.
