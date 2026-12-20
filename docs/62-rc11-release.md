# 62 — Published rc.11 verification

Published [v1.0.0-rc.11](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.11)
as a prerelease on 2026-12-20. The annotated tag resolves to
[`4f642e0`](https://github.com/MeSH-Inc/pleb/commit/4f642e0eea96b1e19bb3d0cc0c96564a96bd9dc1).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.11) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/5c68c81/Formula/pleb.rb)
both serve `1.0.0-rc.11`.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte-for-byte, and all checksum sidecars plus the combined
[SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.11/SHA256SUMS)
verified cleanly. The SPDX 2.3 SBOM identifies `1.0.0-rc.11` and lists 148 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.11/pleb-v1.0.0-rc.11-aarch64-apple-darwin.tar.gz) | `53c1b8c95d36f9dbf340c048627134faf59d6ca9e57d4b5a157fa4a8990af25f` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.11/pleb-v1.0.0-rc.11-aarch64-unknown-linux-gnu.tar.gz) | `2868f8915c97d09a715ff950b7b64e3c6ea8f97778626d3a6f7d05a4217e0db2` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.11/pleb-v1.0.0-rc.11-x86_64-unknown-linux-gnu.tar.gz) | `b6043e43f83c5442b973cde70f93baf99f9337a10fd544e229a8710820eedf22` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.11/pleb-v1.0.0-rc.11.sbom.json) | `c5613bcd84bbd63a7d28919a4992607f283a1f988dafb30ce2e7f83228861e8f` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.11/download) | `8522ad057fffe1908489e7dccf7b92b7b9135c090990b0a960ba9d86a7f37661` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.11.tar.gz) | `74f125258728a0b9a25b8cee55c698916c2fafd17c10594968bea562ff0fcc37` |

Apple accepted the Developer ID signed, hardened, and timestamped macOS `arm64`
CLI (`submission=d6ba811d-3d8b-4909-97e8-2d704bcbc838`,
`CDHash=06cdc7104ff604b0cffb610fc7336c2fdba3548f`). The standalone CLI uses
Apple's online ticket. This release used the manual publishing path; no
Buildkite OIDC bundles were issued.

## Pre-cut qualification and release smoke

Before cutting `v1.0.0-rc.11`, qualification passed `cargo fmt --check`,
`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked` (default + Cronet),
default and Cronet `cargo clippy --all-targets --locked -- -D warnings`,
`cargo deny check`, MSRV `1.92.0` checks (default + Cronet), offline Python
evaluation suites (`163/163`: `bench/task_eval` `30/30` + `research` `4/4`,
`bench/webmainbench` `4/4`, `bench/test_eval_contract.py` + `bench/test_scorecard.py`
`28/28`, `bench/structural` `36/36`, `bench/eval_e1` `11/11`, `bench/eval_e3` `13/13`,
`bench/eval_e4` `7/7`, `bench/eval_e5` `11/11`, `bench/eval_e6` `10/10`,
`bench/eval_e7` `9/9`), `corpus_evaluation` (`ratchet = 209/209 (1.000)`,
`0/559` Wave 2 silent losses), the full Cronet and default HTTP/1.1 test suites
across all 20 test targets (`0` failed, `untyped_error_matches == 0`,
`architecture_dag` `2/2`, `cli_tests` `97/97` including contract golden snapshots
and reference blocks), and a 20 s [scripts/soak-daemon-mcp.sh](../scripts/soak-daemon-mcp.sh)
soak (`cli_fetches=620`, `mcp_sessions=155`, `active_end=0`).

All three packaged Cronet archives passed [scripts/test-release.sh](../scripts/test-release.sh):
- macOS `arm64` passed `--require-notarized` (including rebuilding `v6-meta` /
  `sandbox-v1` CEF with `cef/ssrf.h` from the packaged `share/pleb/` assets,
  macOS Seatbelt PDF worker, daemon, schema, and max-ID MCP catalogs: core
  `3,858 B`, full `12,145 B`).
- Both Linux `aarch64` and `x86_64` archives passed `--max-glibc 2.34` inside
  AlmaLinux 9 (`pleb` max `GLIBC_2.34`, `libcronet.so` max `GLIBC_2.17`, core
  `3,858 B`, full `12,145 B`), with active `seccomp-allowlist` verified in
  `pleb doctor --json` on native Linux `aarch64` and `PR_GET_SECCOMP`
  `degraded-enosys` parity verified under Rosetta-translated `x86_64`.

## Distribution parity

- **In-tree formula**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb)
  was rendered from the four hosted archive hashes, passed `--check` and
  `ruby -c`, and matches `MeSH-Inc/homebrew-tap` at `5c68c81`.
- **`crates.io` (`pleb =1.0.0-rc.11`)**: Verified and published with `cargo publish --locked`.
