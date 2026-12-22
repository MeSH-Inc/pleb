# 66 — Published rc.13 verification

Published [v1.0.0-rc.13](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.13)
as a prerelease on 2026-12-22. The annotated tag resolves to
[`d55efb8`](https://github.com/MeSH-Inc/pleb/commit/d55efb87ce81a04e876fe28807e44ace3eff8b33).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.13) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/2733f45/Formula/pleb.rb)
both serve `1.0.0-rc.13`. It ships step E of
[docs/65](65-first-read-pilot.md#step-e-result): a saved or piped page is no
longer cut by default. Transport, extraction, rendering and MCP code are
unchanged since rc.12.

## Published files

All nine release assets downloaded through public GitHub URLs matched the
staged files byte for byte, and [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.13/SHA256SUMS)
verified. The SPDX 2.3 SBOM lists 148 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.13/pleb-v1.0.0-rc.13-aarch64-apple-darwin.tar.gz) | `d2299bd758f1984d30d7e3af2a3e4c3ebf343ffe96c3fa9d2900df00d1048d9b` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.13/pleb-v1.0.0-rc.13-aarch64-unknown-linux-gnu.tar.gz) | `7d57f8991aec953a079bff2f1a6bfdecde15706a2c7c3c8d6d5db7327ea780ad` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.13/pleb-v1.0.0-rc.13-x86_64-unknown-linux-gnu.tar.gz) | `bf2d686442c6f262845d2860092518ec599d59a2d82cd4f1dd1f7df7da644969` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.13/pleb-v1.0.0-rc.13.sbom.json) | `d6198289d720ee09f7f94298ed16f58f8efa56d69731107c6ce1b30aaf06bbe7` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.13/download) | `74ba55493470f3723a638a29c3c7270e091267749f73618e83326d27e3ea77aa` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.13.tar.gz) | `f3c4a32fa233d580035dc58b21cf0e027449970df737fdd3bbfe586d6ccd39ef` |

Apple accepted the Developer ID signed, hardened and timestamped macOS `arm64`
CLI (`submission=ffa1b9f0-4f55-4057-8560-7e525848937a`,
`CDHash=ca92fa23713d149d3f89b4a29ff40afb27cf86a6`). The CLI uses Apple's online
ticket. This release used the manual publishing path, so there are no Buildkite
OIDC bundles. The archives were built from the tagged commit.

## Test suites

| Platform | Features | Passed | Failed | Ignored | Passed only on a rerun |
| --- | --- | ---: | ---: | ---: | ---: |
| macOS arm64 | Cronet | 1,374 | 0 | 8 | 0 |
| macOS arm64 | default | 1,371 | 0 | 8 | 0 |
| Linux arm64 | Cronet | 1,372 | 0 | 8 | 1 |
| Linux arm64 | default | 1,369 | 0 | 8 | 1 |
| Linux x86_64 (Rosetta) | Cronet | 1,372 | 0 | 8 | 8 |

- **arm64, Cronet**: ran on `68af84b`, which has the same code without the
  version change. One CEF process test needs `ps`, which the build image lacks.
  It passed with `procps-ng` installed.
- **arm64, default**: `cell_alternatives_scale_through_pruning_and_rendering`
  compares elapsed times and failed while the Mac's load average was about 150.
  It passed five of five repeats, and its whole file passed, once the load fell.
- **x86_64**: eight timeout and timing tests failed under the same load. Their
  three files, 278 tests, passed one test at a time.
- The Linux runs for the version commit had Node installed, so the two Node
  tests ran there for the first time.
- The x86_64 default-feature suite was not run.
- `corpus_evaluation`: `ratchet = 211/211 (1.000)`.

Formatting, clippy and rustdoc with warnings denied (default and Cronet),
`cargo deny check`, Rust 1.92 checks (default and Cronet) and all 163 offline
Python evaluation tests passed. A 20 s
[soak](../scripts/soak-daemon-mcp.sh) made 524 fetches and 131 MCP sessions with
nothing left active.

All three archives passed [scripts/test-release.sh](../scripts/test-release.sh),
macOS with `--require-notarized` and Linux with `--max-glibc 2.34`. Their 22
bundled files match the tagged commit. The binary in each archive also passed 30
checks that piped and saved pages arrive whole while captured pages and
`--max-bytes` are still cut. The MCP catalogs measure 3,900 B (core) and
12,267 B (full), against limits of 4,096 B and 12,288 B.

## Distribution parity

- **Homebrew**: [packaging/homebrew/pleb.rb](../packaging/homebrew/pleb.rb) was
  rendered from the hosted files, passed `--check` and `ruby -c`, and matches
  `MeSH-Inc/homebrew-tap` at `2733f45`. `brew install` itself was not run.
- **crates.io**: published with `cargo publish --locked` from the tagged commit.
  A clean `cargo install pleb --version '=1.0.0-rc.13' --locked` built, reported
  `1.0.0-rc.13` and passed the same 30 checks.
