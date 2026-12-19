# 59 — Published rc.10 verification

Published [v1.0.0-rc.10](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.10)
as a prerelease on 2026-12-19. The annotated tag resolves to
[`b54098a`](https://github.com/MeSH-Inc/pleb/commit/b54098a65d7ee326b1e5745a3300b543e8f664d2).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.10) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/eca77c7/Formula/pleb.rb)
both serve `1.0.0-rc.10`.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte-for-byte, and all checksum sidecars plus the combined
[SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.10/SHA256SUMS)
verified cleanly. The SPDX 2.3 SBOM identifies `1.0.0-rc.10` and lists 145 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.10/pleb-v1.0.0-rc.10-aarch64-apple-darwin.tar.gz) | `97039edf0f1144c6c03d469a5af143f1cd145b12041981f81c851f993ff04a7a` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.10/pleb-v1.0.0-rc.10-aarch64-unknown-linux-gnu.tar.gz) | `0d2912fb4009b434b494f1c8940e18ab97e7b398d8df1c5a2a460c7a6011be35` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.10/pleb-v1.0.0-rc.10-x86_64-unknown-linux-gnu.tar.gz) | `1ae6173f1c2c643396f42008da3346abf13b937995a89036bbd2c105696985bb` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.10/pleb-v1.0.0-rc.10.sbom.json) | `85dc8fb7e729b3de480828a20a53066fd32e2c9418cec84d410f14633cb8e886` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.10/download) | `c272e6f811d1b71dfc49294e977c029d4d0c273a9a65c336d5db65b37ee544bd` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.10.tar.gz) | `14173d74cd8665ad3ee41e15ebdca3cb5fbcfc4292b82771110a2306710c0a73` |

Apple accepted the Developer ID signed, hardened, and timestamped macOS `arm64`
CLI (`submission=7c771ff0-670d-4e4c-bd04-d591137595ae`,
`CDHash=371d5e45ac8ec33fca905489183de52818f80907`). The standalone CLI uses
Apple's online ticket. This release used the manual publishing path; no
Buildkite OIDC bundles were issued.

## Pre-cut qualification and release smoke

Before cutting `v1.0.0-rc.10`, qualification passed `cargo fmt --check`,
`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked` (default + Cronet),
default and Cronet `cargo clippy --all-targets --locked -- -D warnings`,
`cargo deny check`, MSRV `1.92.0` checks (default + Cronet), offline Python
evaluation suites (`bench/task_eval` `30/30` + `research` `4/4`,
`bench/webmainbench` `4/4`), `corpus_evaluation` (`ratchet = 198/198 (1.000)`,
`0/559` Wave 2 silent losses), and the full Cronet test suite across all 19
test targets (`0` failed, `untyped_error_matches == 0`), plus a live
isolated-state smoke pass covering daemon `PROTOCOL_VERSION = 7` `SearchHttp`
connection reuse, 180 s `search-cache/` hit/bypass/stats/clear, live GitHub
JSON and Rust Blog Atom `--outline` → `--section` round-trips, PDF `/Annots` +
`/AcroForm` extraction, and unified `2025-11-25` structured MCP.

All three packaged Cronet archives passed [scripts/test-release.sh](../scripts/test-release.sh):
- macOS `arm64` passed `--require-notarized` (including rebuilding `v6-meta` /
  `sandbox-v1` CEF from the packaged `share/pleb/` assets, PDF worker, daemon,
  schema, and max-ID MCP catalogs: core `3,398 B`, full `11,462 B`).
- Both Linux `aarch64` and `x86_64` archives passed `--max-glibc 2.34` inside
  AlmaLinux 9 (`pleb` max `GLIBC_2.34`, `libcronet.so` max `GLIBC_2.17`, core
  `3,398 B`, full `11,462 B`).

## Distribution parity

- **In-tree formula**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb)
  was rendered from the four hosted archive hashes, passed `--check` and
  `ruby -c`, and matches `MeSH-Inc/homebrew-tap` at `eca77c7`.
- **`crates.io` (`pleb =1.0.0-rc.10`)**: Verified and published with `cargo publish --locked`.
