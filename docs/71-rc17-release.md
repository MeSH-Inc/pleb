# 71 — Published rc.17 verification

Published [v1.0.0-rc.17](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.17)
as a prerelease on 2026-12-24. The annotated tag resolves to
[`c64af53`](https://github.com/MeSH-Inc/pleb/commit/c64af53a187da16566655e92ea382c824af4e3ed).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.17) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/62fb8ab/Formula/pleb.rb)
both serve `1.0.0-rc.17`. This release adds opt-in local acquisition history
(`pleb history`), fixes a browser renderer invalid-free bug on preference errors,
tightens concealed-content filtering and adversarial CSS/XML/PDF/JSON bounds,
speeds up macOS TLS setup, PDF reading, extraction, and MCP concurrency, and
closes schema, custody, and default HTTP/1.1 cookie-tracking gaps.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte for byte, and [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.17/SHA256SUMS)
verified. The SPDX 2.3 SBOM lists 148 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.17/pleb-v1.0.0-rc.17-aarch64-apple-darwin.tar.gz) | `338b644ded6dd214c9185012fcacf6b6b8e4bf2d801024f2169ef625f1bb4595` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.17/pleb-v1.0.0-rc.17-aarch64-unknown-linux-gnu.tar.gz) | `3b70c6ca6b0ffda765c9f339a58335dbc1198e1d1fc115483601b5fef6a61626` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.17/pleb-v1.0.0-rc.17-x86_64-unknown-linux-gnu.tar.gz) | `5835c093c956d4fd78918aa73ce2c24c779e7c3d132de5427746902d7d8a87ea` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.17/pleb-v1.0.0-rc.17.sbom.json) | `4d7191ae3e0cfaa61ebd2b520a8ed0e79486acd19e4f4b67efb0978843217edf` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.17/download) | `2e5543b1cc42ca7a070b7c82dfb6c4900137e1ab88f4738c8b4ce1d869d4c54e` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.17.tar.gz) | `aa9e12bbf6af621b58629de6f0d0beca61518ee88668b6f4e8812cd5b747afd2` |

Apple accepted the Developer ID signed, hardened and timestamped macOS `arm64`
CLI (`submission=33264279-9392-495e-8dc5-6444def42b8a`,
`CDHash=cd7b053a865f4c5b4feb0e81ec9b4ed56733c0ed`). The CLI uses Apple's online
ticket. This release used the manual publishing path, so there are no Buildkite
OIDC bundles. The archives were built from the tagged commit.

## Page-destination SSRF verification

[scripts/test-page-destinations.py](../scripts/test-page-destinations.py) builds a
small internet whose pages name local services. The packaged Linux `arm64` and
`x86_64` binaries each passed all 48 checks (`0 failed`), without a renderer,
inside throwaway AlmaLinux 9 containers.

## Test suites

Full test suites ran at [`a04a2be`](https://github.com/MeSH-Inc/pleb/commit/a04a2be),
whose Rust and C sources are identical to the tagged commit `c64af53` (which only
bumped the package version and documentation); formatting, crate notices, and
`cli_tests` (115 passed, 0 failed, 1 ignored) also re-ran directly on `c64af53`.

| Platform | Features | Passed | Failed | Ignored |
| --- | --- | ---: | ---: | ---: |
| macOS arm64 | Cronet | 1,485 | 0 | 10 |
| macOS arm64 | default | 1,481 | 0 | 10 |
| Linux arm64 | Cronet | 1,478 | 0 | 9 |
| Linux arm64 | default | 1,474 | 0 | 9 |

These totals count each test program's final result line. Linux `x86_64` ran
packaged archive smoke (`scripts/test-release.sh --max-glibc 2.34`) and
`scripts/test-page-destinations.py` under Rosetta emulation, not the full `cargo test`
suite.

The five live renderer tests, which the suites ignore, passed on macOS against a
`v6-meta`/`sandbox-v1` renderer rebuilt from the updated `cef/` sources. The live
CEF renderer was not built or run on Linux in this pass (`cef/protocol.h` passed
`gcc -std=c11 -Wall -Wextra -Werror` on Linux `arm64`).

The macOS binary targets 14.0, and ran on the local Apple Silicon host. Neither
macOS 14 nor 15 was tried.

Formatting, clippy with warnings denied (macOS and Linux `arm64`, default and
Cronet), rustdoc with warnings denied (default and Cronet), `cargo deny check`,
the crate notice check, all 8 `fuzz/` targets compile-check, Rust 1.92 MSRV
checks (default and Cronet), and all 167 offline Python evaluation tests under
`bench/` passed. A 20 s [soak](../scripts/soak-daemon-mcp.sh) made 1,676 CLI
fetches and 419 MCP sessions (`rss_kb=26560->28752`, `active_end=0`).

All three release archives passed [scripts/test-release.sh](../scripts/test-release.sh),
macOS with `--require-notarized` (including building the CEF renderer from the
archive's bundled scripts) and Linux `arm64` and `x86_64` with `--max-glibc 2.34`
(`pleb`: `GLIBC_2.34`, `libcronet.so`: `GLIBC_2.17`). The MCP catalogs measure
3,900 B (core) and 12,267 B (full), against limits of 4,096 B and 12,288 B.

## Distribution parity

- **Homebrew**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb) was
  rendered from the hosted files, passed `--check` and `ruby -c`, and matches
  `MeSH-Inc/homebrew-tap` at `62fb8ab`. `brew update`, `brew install mesh-inc/tap/pleb`,
  and `brew test mesh-inc/tap/pleb` all passed against the public tap.
- **crates.io**: published from the tagged commit. A clean
  `cargo install pleb --version '=1.0.0-rc.17' --locked` built, reported
  `pleb 1.0.0-rc.17`, and fetched a local HTTP page cleanly.
