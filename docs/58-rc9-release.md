# 58 — Published rc.9 verification

Published [v1.0.0-rc.9](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.9)
as a prerelease on 2026-12-18. The annotated tag resolves to
[`13ab34c`](https://github.com/MeSH-Inc/pleb/commit/13ab34c107d87a30193d6ddb123b54762023a329).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.9) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/5e4c74b/Formula/pleb.rb)
both serve `1.0.0-rc.9`.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte-for-byte, and all checksum sidecars plus the combined
[SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.9/SHA256SUMS)
verified cleanly. The SPDX 2.3 SBOM identifies `1.0.0-rc.9` and lists 145 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.9/pleb-v1.0.0-rc.9-aarch64-apple-darwin.tar.gz) | `7ce68f616f1cb97551a5088488c46346fe82981298ab3805568e0afbc9a5abdc` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.9/pleb-v1.0.0-rc.9-aarch64-unknown-linux-gnu.tar.gz) | `28dfa116ea3e838b8785902694736839be37379869e901c6b5dc880de631a0e0` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.9/pleb-v1.0.0-rc.9-x86_64-unknown-linux-gnu.tar.gz) | `a06dd503d83f693fb787dfe6be09e4608c6daff8c69ffddc96939f1353965ade` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.9/pleb-v1.0.0-rc.9.sbom.json) | `d593f69320bcf82729df67d9545063d5108c2f9c90e82b8b74f37efc10d76c38` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.9/download) | `4285176dc72e6ef0c213ceb8395106a27c05e42a9948013cb547db8742c797e6` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.9.tar.gz) | `16d12f2b4f482518aa85faaa6e4dd1e07dfa4e3cee2df2d1c9dbc7ddfb5cbe92` |

Apple accepted the Developer ID signed, hardened, and timestamped macOS `arm64`
CLI (`submission=98d80fb7-6f52-4d59-a029-2482b2798b89`,
`CDHash=90b121d33a5c3a89891a9bc1063c6950008b0b66`). The standalone CLI uses
Apple's online ticket. This release used the manual publishing path; no
Buildkite OIDC bundles were issued.

## Pre-cut qualification and release smoke

Before cutting `v1.0.0-rc.9`, qualification passed `cargo fmt --check`,
`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked` (default + Cronet),
default and Cronet `cargo clippy --all-targets --locked -- -D warnings`,
`cargo deny check`, MSRV `1.92.0` checks (default + Cronet), offline Python
evaluation suites (`bench/task_eval` `30/30`, `bench/webmainbench` `4/4`),
`corpus_evaluation` (`ratchet = 198/198 (1.000)`, `0/559` Wave 2 silent losses),
and the full Cronet test suite (`1,210` passed, `0` failed, `5` live-network
ignored across 19 suites).

All three packaged Cronet archives passed [scripts/test-release.sh](../scripts/test-release.sh):
- macOS `arm64` passed `--require-notarized` (including rebuilding `egress-v1`
  CEF from the packaged `share/pleb/` assets, PDF worker, daemon, schema, and
  max-ID MCP catalogs: core `3,473 B`, full `11,753 B`).
- Both Linux `aarch64` and `x86_64` archives passed `--max-glibc 2.34` inside
  AlmaLinux 9 (`pleb` max `GLIBC_2.34`, `libcronet.so` max `GLIBC_2.17`, core
  `3,473 B`, full `11,753 B`).

## Distribution parity

- **In-tree formula**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb)
  was rendered from the four hosted archive hashes, passed `--check` and
  `ruby -c`, and matches `MeSH-Inc/homebrew-tap` at `5e4c74b`.
- **`crates.io` (`pleb =1.0.0-rc.9`)**: Verified and published with `cargo publish --locked`.
