# rc.18 release verification

Published [v1.0.0-rc.18](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.18) as a prerelease on 2026-12-28 UTC.
The annotated tag resolves to [`9354c86`](https://github.com/MeSH-Inc/pleb/commit/9354c86df5918a7f9e33a39eda0ba229aa4caa66).
The [crate](https://crates.io/crates/pleb/1.0.0-rc.18) and
[Homebrew formula](https://github.com/MeSH-Inc/homebrew-tap/blob/56b85fa44f84d2dec57a6780db148cea6a407795/Formula/pleb.rb)
deliver the same version. The [qualification record](qualification-9354c86.json)
identifies the exact source tree, package digests, test counts and measured outcomes.

## Before upgrading

Preview `pleb session migrate --json` before metered search. A `fresh` or
`current` directory needs no conversion. For `ready` or `resume`, follow the
[coordinated migration guide](32-migration-0x-to-1.0.md). Drain all writers,
keep a private backup and upgrade every client sharing the directory before
confirming `--writers-drained`. Verify `current` before resuming work.
A known balance and confirmed free status are separate requirements for
metered free-only use.

CEF users should stop the daemon and rerun this release’s installer. The
required policy marker is now `egress-v2`. The protocol remains `v6-meta`.
The [changelog](../CHANGELOG.md) covers structured reads, saved evidence,
search ranking and Firecrawl’s fractional billing timestamps.

## Distribution

All nine GitHub assets matched the staged files byte for byte through public
download URLs. [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.18/SHA256SUMS) and the four individual
checksums verified. The SPDX 2.3 inventory covers the 156 locked Rust packages,
three Cronet libraries and two embedded resources. Each library matched its
listed digest.

| Public file | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.18/pleb-v1.0.0-rc.18-aarch64-apple-darwin.tar.gz) | `c327c77c1d85bee6f1b667f1c0931d134cdfcef1ac7918af38baea876fdcbf5f` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.18/pleb-v1.0.0-rc.18-aarch64-unknown-linux-gnu.tar.gz) | `c42294cb528e52a0cc7eecd8b05f785708d86a9ebba17ea5bbe83de305c9e68b` |
| [Linux x86-64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.18/pleb-v1.0.0-rc.18-x86_64-unknown-linux-gnu.tar.gz) | `c32aab76353841d864a1ab93ff4e88bc86aba0c6b40a9cad31029d22a8eb6600` |
| [SPDX inventory](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.18/pleb-v1.0.0-rc.18.sbom.json) | `24397ea8de13a59c760c6ccc86b58ea491326345edecfe8c444e4a8e05c0011e` |
| [Registry crate](https://crates.io/api/v1/crates/pleb/1.0.0-rc.18/download) | `9a6b4c286fbed5c1e73118ba1264e5e76b33c2f25dd03728bb62066dfdcfba9b` |
| [Tagged source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.18.tar.gz) | `56fbdd4ebf4ffdcbe8670c6c32e75398a565a7da163d02781681360585f658fa` |

Apple accepted the Mac executable for notarization. It carries a timestamped
Developer ID signature and uses the hardened runtime. The online ticket for submission
`076ce92c-5982-439c-af1c-2eee51de4166` names CDHash
`51ffa4ef71c06b72e4e4d4f3bd84624f0f3cfe03` and reports no issues.
The [package verifier](../bench/corpus_controls.py) checked the expected team
and signature before comparing executable content against an independent build
on private copies. The final Mac archive omits the local account name and
extended attributes. All entries matched in content and permissions before
the final smoke test. Publication followed the manual release path. There are no
Buildkite OIDC attestations for this release.

## Native checks

Each row covers the tagged revision with Rust 1.99.1. The two Rust columns
show passes and ignored tests. No test failed. The renderer column counts
separately invoked live tests. [Five-minute soaks](../scripts/soak-daemon-mcp.sh)
used each relocated release executable and overlapped four CLI fetches with
one MCP session per round.

| Platform | Default | Cronet | Live CEF | CLI fetches | MCP sessions | Late RSS change (KiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| macOS arm64 | 1,845 / 13 | 1,854 / 13 | 5 | 43,036 | 10,759 | +48 |
| Linux arm64 | 1,839 / 12 | 1,848 / 12 | 5 | 111,092 | 27,773 | +48 |
| Linux x86-64 | 1,839 / 12 | 1,848 / 12 | 5 | 40,856 | 10,214 | +32 |

All three daemons finished with zero active requests and no child leaks.
They removed their sockets and stayed within the memory and descriptor limits.
These are bounded local workloads.

Formatting, dependency policy and license notice checks passed.
Rust 1.92 passed `cargo check` with default features and with Cronet.
Clippy and rustdoc passed with warnings denied. The dependency policy
allows the existing duplicate `syn` versions. Each platform passed 224
offline contract tests and the [CLI and negotiated MCP examples](../tests/golden/contracts-v2.json)
on the source build and again on the relocated release. With a 1,024-byte
JSON ID and the final newline, core and full responses used 4,059 and 12,212
bytes respectively, below 4,096 and 12,288.

### Upgrades and operation

- [Migration checks](../scripts/check-migration.py) used the released
  `c64af53` and the later `c9f8ba8` as real writers. Both report rc.17.
  The checks exercised interruption and recovery, old MCP replacement,
  preservation of the activated ledger and withholding of uncertain estimates.
  Each package also completed 16 MCP session combinations and 300 synthetic
  writes to the credit ledger.
- A loopback search fixture offered a social post and an official page
  with a result limit of one. Each older writer returned the post twice
  with one request. The new binary fetched once, returned the official page and
  reused it on the next call. Search cache version 3 prevents reuse of
  the already truncated earlier ranking.
- On each platform the standard CEF installer replaced the previous renderer
  without `--force`. A repeat preserved the new binary. Chromium sometimes
  recorded the local fixture as an HTTP origin in resolver events. After
  correcting that exact comparison and checking wrong schemes and ports,
  all five live controls passed on every target. Calibrated Linux counters
  and the macOS process-group sample agreed with the expected local traffic.
- Both Linux packages passed all [page destination checks](../scripts/test-page-destinations.py)
  in isolated environments, 48 without CEF and 78 with it. Each
  [capture probe](../bench/public_capture.py) replayed one eligible record
  and withheld the cookie-setting and `no-store` responses.

### Interpretation

Each package matched the [pre-GA reference](77-architecture-qualification.md)
across 17 studies and 27 arms. All **96 required observations** were
evaluated on each package with zero violations, missing outcomes or unknowns.
Of all 450 observations per package, 372 passed, 70 were non-blocking misses
and eight were inapplicable. The misses include existing reading, Markdown,
allocation and comparison results. The same cases ran on all three builds.

The corpus passed 222 of 222, with no silent losses across 559 transformations
and zero untyped cross-layer error matches. All nine held-out template checks
passed in aggregate. All three difference controls passed against each older
writer. On Linux x86-64, eight fuzz targets compiled and 106 fixed witnesses
replayed under each of two dependency selections. The Mac package also ran
paired table reads at fixed byte and token limits and a 30-document PDF panel. The
[methods](../bench/QUALIFICATION.md) and [receipts](qualification-9354c86.json)
separate measured limits from hard failures.

## Consumer verification

### GitHub

All three [release smoke runs](../scripts/test-release.sh)
passed. Each archive contained 30 supporting files that matched the tag.
The macOS check required notarization and built CEF from the archive.
Both Linux archives ran in AlmaLinux 9 containers on native CPUs.
The highest required GLIBC symbol versions were 2.34 for `pleb` and 2.17 for `libcronet.so`. The tagged
GitHub source matched the Git tree, including executable modes.
Each Linux worker independently downloaded its public archive and ran
the smoke suite again.

### crates.io

All 578 packaged files matched the dry run. The registry,
index and downloaded crate agreed on the SHA-256 digest. The revision
in `.cargo_vcs_info.json` matched the tag. Locked registry installs for
macOS arm64, macOS x86-64, Linux arm64 and Linux x86-64 passed direct
and daemon HTTP/1.1 fetches, both migrations, cache checks, the CLI/MCP
examples and 224 contract tests each. Cargo warned that the local
`preview` profile’s package override did not match. All four installs
used the release profile.

### Homebrew

The [generated formula](../packaging/homebrew/pleb.rb)
matched the public tap at [`56b85fa`](https://github.com/MeSH-Inc/homebrew-tap/commit/56b85fa44f84d2dec57a6780db148cea6a407795).
All four upstream digests, regeneration and Ruby syntax verified.
`brew install mesh-inc/tap/pleb` and `brew test mesh-inc/tap/pleb` passed
on all three native targets. Each installation passed both migrations,
direct and daemon Cronet fetches, the cache upgrade, the CLI/MCP examples
and 224 contract tests. The executables and both Linux shared libraries
matched the GitHub files byte for byte. Homebrew installed the migration
guide and renderer scripts and displayed the upgrade caveats. The Intel
Mac selection used the correct tagged source under a simulated macOS
environment on an x86-64 worker.

### Platform coverage

The signed Apple Silicon executable targets macOS 14.0. The registry binary
built on the same host reports a deployment target of 11.0. Support starts
at macOS 14.0 for both builds. All Mac executions used macOS 26.7.4.
The Intel Mac fallback ran through Rosetta on Apple Silicon, with
1,845 default-feature passes, 13 ignored, 224 contract tests
and both migrations. Native Intel Mac hardware and older macOS versions
remain untested.
