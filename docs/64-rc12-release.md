# 64 — Published rc.12 verification

Published [v1.0.0-rc.12](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.12)
as a prerelease on 2026-12-21. The annotated tag resolves to
[`0e4f783`](https://github.com/MeSH-Inc/pleb/commit/0e4f783ed3b200ce0724b6fa668ea1ba295a31ee).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.12) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/f0655cb/Formula/pleb.rb)
both serve `1.0.0-rc.12`. It ships steps A and B of
[docs/63](63-first-read-answers.md).

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte for byte, and [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.12/SHA256SUMS)
verified. The SPDX 2.3 SBOM lists 148 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.12/pleb-v1.0.0-rc.12-aarch64-apple-darwin.tar.gz) | `037c8dfb67645033e601629ff6df10daa853da66a0713a87081d3990d5ac40e2` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.12/pleb-v1.0.0-rc.12-aarch64-unknown-linux-gnu.tar.gz) | `cbdde31f435d1981f3750d12cbcf547da3ced323192a49f9c9c54dfc5dbe3e7b` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.12/pleb-v1.0.0-rc.12-x86_64-unknown-linux-gnu.tar.gz) | `e1bfdb6e8c5f7defcd360f04c1c8cd6b35e0d3e4c2f6d650bc516f0ab321d073` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.12/pleb-v1.0.0-rc.12.sbom.json) | `6ab71d831f18d8c2f0c28a79c6863ff24e9bfacc2a53f19fb61ece518da57fd7` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.12/download) | `df1e6f55745136ac6221ae8f3d00cf041b993b66ccd31d2c1e2e2cda7fbf2030` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.12.tar.gz) | `c79c7509d320fe66a14e7c1e808a0595daa608dad420b18f15b2b6e7f0b5cd07` |

Apple accepted the Developer ID signed, hardened and timestamped macOS `arm64`
CLI (`submission=79f67ee5-cfc6-4241-969b-053550fa085e`,
`CDHash=7e5b7ab2bdfa030ecc37075a94ec60d743278aa4`). The CLI uses Apple's online
ticket. This release used the manual publishing path, so there are no Buildkite
OIDC bundles.

The archives were built just before three commits that touch only tests and the
changelog. No file they are built from or contain changed between the build and
the tag.

## Test suites

| Platform | Features | Passed | Failed | Ignored |
| --- | --- | ---: | ---: | ---: |
| macOS arm64 | Cronet | 1,372 | 0 | 8 |
| macOS arm64 | default | 1,369 | 0 | 8 |
| Linux arm64 | Cronet | 1,370 | 0 | 8 |
| Linux arm64 | default | 1,367 | 0 | 8 |
| Linux x86_64 (Rosetta) | Cronet | 1,368 | 2 not run | 8 |

- Linux ran in AlmaLinux 9. The container has no Node, so the two Node tests of
  the reveal and poller scripts ran only on macOS. On arm64 they skip and count
  as passed. Under Rosetta a missing program looks like exit code 127, so they
  report a failure instead.
- The x86_64 default-feature suite was not run.
- On x86_64, one command-line test timed out in the parallel run. A repeat froze
  with 21 threads of the test runner waiting on a lock inside Rosetta, held by a
  thread also waiting inside Rosetta. Run one at a time, all 107 command-line
  tests passed. The packaged rc.11 and rc.12 binaries each answered 380 local
  requests on x86_64 and 300 on arm64 without a stall.
- `corpus_evaluation`: `ratchet = 211/211 (1.000)`, `0/559` silent losses.

Formatting, clippy and rustdoc with warnings denied (default and Cronet),
`cargo deny check`, Rust 1.92 checks (default and Cronet) and all 163 offline
Python evaluation tests passed. A 20 s
[soak](../scripts/soak-daemon-mcp.sh) made 688 fetches and 172 MCP sessions with
nothing left active.

All three archives passed [scripts/test-release.sh](../scripts/test-release.sh),
macOS with `--require-notarized` and Linux with `--max-glibc 2.34`. The MCP
catalogs measure 3,900 B (core) and 12,267 B (full), against limits of 4,096 B
and 12,288 B.

## Found while qualifying

rc.11 ran its test suites only on macOS. Running them on Linux showed:

- `extract_tests` had not compiled on Linux since the seccomp runtime test was
  added on 2026-12-19. It now compiles, and the seccomp allowlist passes its
  runtime checks on arm64.
- Three tests depended on timing or on the C library's error number. All are
  fixed in `a4eec1f`. No shipped code was wrong.
- One unused import failed clippy on Linux. It is fixed after the tag.

To repeat the Linux suites, unset `PLEB_RELEASE_RPATH`. The release image sets
it, and the PDF worker then cannot find `libcronet.so`. The 4 GB Podman VM also
needs `CARGO_BUILD_JOBS=3`.

## Distribution parity

- **Homebrew**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb) was
  rendered from the hosted files, passed `--check` and `ruby -c`, and matches
  `MeSH-Inc/homebrew-tap` at `f0655cb`. `brew install` itself was not run.
- **crates.io**: published with `cargo publish --locked` from the tagged commit.
  A clean `cargo install pleb --version '=1.0.0-rc.12' --locked` built and
  reported `1.0.0-rc.12`.
