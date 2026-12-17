# 55 — Published rc.8 verification

Published [v1.0.0-rc.8](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.8)
as a prerelease on 2026-12-16. The annotated tag resolves to
[`982859d`](https://github.com/MeSH-Inc/pleb/commit/982859d).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.8) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/752e77e/Formula/pleb.rb)
both serve `1.0.0-rc.8`.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte-for-byte, and all checksum sidecars plus the combined
[SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.8/SHA256SUMS)
verified cleanly. The SPDX 2.3 SBOM identifies `1.0.0-rc.8` and lists 145 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.8/pleb-v1.0.0-rc.8-aarch64-apple-darwin.tar.gz) | `40bae2fbc4a70c69ee8a4de636460707d198122526e07e16d86c14513fcb67f0` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.8/pleb-v1.0.0-rc.8-aarch64-unknown-linux-gnu.tar.gz) | `cb5c55d2eaf44961e3e8839d14fec8fd90c1850e66f21103ef6f4575d279e5b2` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.8/pleb-v1.0.0-rc.8-x86_64-unknown-linux-gnu.tar.gz) | `85929281601f2f2cf3bf36ce411cc2de8064dd3c3c8df8b7e156bf1f61a9a926` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.8/pleb-v1.0.0-rc.8.sbom.json) | `8898a711ce224f6bdba17e180c723b8e8b4627fe5ca56b41505837af52b6e4f6` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.8/download) | `c757f41acc6b75040b544daffa3d7e8ad5ddb65613302752571beec36e57e51d` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.8.tar.gz) | `a03f101cfbe51b16f545ea1b42b41b994e4e1688aa3fe5595abb2fd390302781` |

Apple accepted the Developer ID signed, hardened, and timestamped macOS `arm64`
CLI (`submission=4809acc8-d730-4e8c-aa44-4bd9cec26f23`,
`CDHash=aad8c3a28cc696d021ec65fc53d8800c21e31712`). The standalone CLI uses
Apple's online ticket. This release used the manual publishing path; no
Buildkite OIDC bundles were issued.

## Pre-cut qualification and release smoke

Before cutting `v1.0.0-rc.8`, qualification passed `cargo fmt --check`,
`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked` (default + Cronet),
default and Cronet `cargo clippy --all-targets --locked -- -D warnings`,
`cargo deny check`, MSRV `1.92.0` checks (default + Cronet), offline Python
evaluation suites (`bench/task_eval` 18/18, `bench/webmainbench` 4/4),
`corpus_evaluation` (`ratchet == 1.000`), and default + Cronet test suites.

All three packaged Cronet archives passed [scripts/test-release.sh](../scripts/test-release.sh):
- macOS `arm64` passed `--require-notarized` (including rebuilding `egress-v1`
  CEF from the packaged `share/pleb/` assets, PDF worker, daemon, schema, and
  max-ID MCP catalogs: core `3,230 B`, full `11,228 B`).
- Both Linux `aarch64` and `x86_64` archives passed `--max-glibc 2.34` inside
  AlmaLinux 9 (`pleb` max `GLIBC_2.34`, `libcronet.so` max `GLIBC_2.17`, core
  `3,230 B`, full `11,228 B`).

## Distribution parity

- **In-tree formula**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb)
  was rendered from the four hosted archive hashes, passed `--check` and
  `ruby -c`, and matches `MeSH-Inc/homebrew-tap` at `752e77e`.
- **`crates.io` (`pleb =1.0.0-rc.8`)**: Verified and published with `cargo publish --locked`.
