# 52 — Published rc.7 verification

Published [v1.0.0-rc.7](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.7)
as a prerelease on 2026-12-15. The annotated tag resolves to
[`7522a57`](https://github.com/MeSH-Inc/pleb/commit/7522a5737b5e7dbda54eab5c96e2e040eff70a62).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.7) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/e25c59e7ac289d6d82530b6963a92724a21e87af/Formula/pleb.rb)
both serve `1.0.0-rc.7`.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte-for-byte, and all checksum sidecars plus the combined
[SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.7/SHA256SUMS)
verified cleanly. The SPDX 2.3 SBOM identifies `1.0.0-rc.7` and lists 145 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.7/pleb-v1.0.0-rc.7-aarch64-apple-darwin.tar.gz) | `f6d3074c56d8579a42fa4dcc97591cd2c2c003db90f188dcb479b03c13dfd35a` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.7/pleb-v1.0.0-rc.7-aarch64-unknown-linux-gnu.tar.gz) | `c34f462ab7f281227a9260c08c0603080e7facee9beecf2f7ce6d2f7b7258fbf` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.7/pleb-v1.0.0-rc.7-x86_64-unknown-linux-gnu.tar.gz) | `a562b1c6e934ec7515f7ae1fffb769ac51dc7aaee9620e8f7b991fcfc4dc97c1` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.7/pleb-v1.0.0-rc.7.sbom.json) | `f1d86188604f7da9e781609640e2cd0592b3a8f19523314c987d7b5ef687125d` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.7/download) | `9718e958437b659da38d2364483e53666d1f274012cef5304a5ef96006f07039` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.7.tar.gz) | `369ac3142c5cd61ba5417be89698ef06a6d70b8a72e8d0b880628d74103cef60` |

Apple accepted the Developer ID signed, hardened, and timestamped macOS `arm64`
CLI (`submission=9c9f53f7-8c2f-4a18-ab72-1b93b0834041`,
`CDHash=6c0b9601bde5ccf4bc2a36bb6cf99fc071a6c60b`). The standalone CLI uses
Apple's online ticket. This release used the manual publishing path; no
Buildkite OIDC bundles were issued.

## Pre-cut qualification and release smoke

Before cutting `v1.0.0-rc.7`, all three Tier-1 platforms passed the full
qualification matrix (`cargo fmt --check`, `RUSTDOCFLAGS="-D warnings" cargo doc`,
default and Cronet `cargo clippy --all-targets -- -D warnings`, `cargo test --locked`,
`cargo test --features cronet --locked`, `corpus_evaluation`, offline Python
evaluation suites, SBOM generation, and MSRV `1.92.0` default + Cronet checks):

- **macOS `arm64`**: Full default + Cronet test suites (`584` lib + all
  integration suites), `cargo deny check`, 60s daemon/MCP soak (`3,028` CLI
  fetches, `757` MCP sessions, single daemon PID, `active_end=0`), live macOS
  CEF sandbox tests (`2/2`), and empirical `egress-v1` NetLog verification
  (cold 68s direct session + controlled proxy + persisted preferences +
  split-arg rejection).
- **Linux `aarch64` (AlmaLinux 9 container)**: Full default + Cronet test suites
  + MSRV `1.92.0`, native `scripts/install-cef-linux.sh --force` + idempotent
  skip, live `linux_namespace_seccomp` sandbox tests (`2/2`), and empirical
  `egress-v1` NetLog verification (cold 83.1s direct session across 14 renders /
  3,584 events + controlled local proxy across 341 events + persisted
  `component_updates_enabled=false`, `network_prediction_options=2`,
  `signin.allowed=false` + zero component payload directories + split-arg
  rejection).
- **Linux `x86_64` (AlmaLinux 9 container under Rosetta)**: Full `.buildkite/scripts/ci-verify.sh`
  matrix (default + Cronet + MSRV `1.92.0` + `corpus_evaluation`).

All three packaged Cronet archives passed [scripts/test-release.sh](../scripts/test-release.sh):
- macOS `arm64` passed `--require-notarized` (including rebuilding `egress-v1`
  CEF from the packaged `share/pleb/` assets, PDF worker, daemon, schema, and
  max-ID MCP catalogs: core `3,230 B`, full `11,425 B`).
- Both Linux `aarch64` and `x86_64` archives passed `--max-glibc 2.34` inside
  AlmaLinux 9 (`pleb` max `GLIBC_2.34`, `libcronet.so` max `GLIBC_2.17`, core
  `3,230 B`, full `11,425 B`).

## Clean installs

- **Homebrew (`MeSH-Inc/tap/pleb` on macOS `arm64`)**: Installed
  `/opt/homebrew/Cellar/pleb/1.0.0-rc.7`, passed `brew test MeSH-Inc/tap/pleb`,
  reported `1.0.0-rc.7` with `cronet_enabled: true`, and matched the hosted
  notarized macOS archive executable byte-for-byte.
- **`crates.io` (`pleb =1.0.0-rc.7`)**: Clean locked install into an isolated
  root built cleanly and reported `1.0.0-rc.7` with `cronet_enabled: false`.
- **In-tree formula**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb)
  was rendered from the four hosted archive hashes, passed `--check` and
  `ruby -c`, and matches `MeSH-Inc/homebrew-tap` at `e25c59e`.
