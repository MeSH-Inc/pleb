# rc.19 release verification

Published [v1.0.0-rc.19](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.19) as a prerelease on 2026-12-28 UTC.
The annotated tag points to [`301425e`](https://github.com/MeSH-Inc/pleb/commit/301425ec68f46a182e1cd0b65afd1ec4c235035f).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.19) and
[Homebrew formula](https://github.com/MeSH-Inc/homebrew-tap/blob/de5706e4510ee958576135c95d2d6b813a1beff5/Formula/pleb.rb) deliver the same version.
The [qualification record](qualification-301425e.json) contains per-platform results,
source and binary digests, and the public installation checks.

An activated rc.18 directory needs no migration. Its saved evidence and
`egress-v2` renderer remain usable. For earlier installations, preview
`pleb session migrate --json` and follow the [upgrade guide](32-migration-0x-to-1.0.md)
before metered search. A balance by itself cannot establish free eligibility.

## What the three changes accomplish

[Reading contracts](../bench/test_read_recovery.py) exercise the CLI and MCP
against generated documents and local providers. These results describe the
tested follow-up procedures. An agent still has to decide whether the
returned evidence supports a claim.

- **Table relationships.** All 18 table editions produced the same Markdown
  as rc.18. The advisory appeared on all ten risky editions and
  none of the eight controls. The default Markdown reader recovered 8 of
  18 exact answers. The [structured row](74-structured-document-reads.md)
  recovered 18 of 18 in both text and JSON. Each native package passed
  54 MCP follow-ups across core fetch, full fetch and full extract.
  All 18 undersized CLI reads recovered after a bounded retry, all 18
  mismatched digests were rejected and 102 archived cell and context
  quotations replayed exactly. Two rc.18 snapshots with identical Markdown
  kept their original citations, bytes and relationships. Only the snapshot
  with a hidden relationship received the warning.
- **Publisher and edition.** A known source scope excluded a mirror with
  matching prose in both result orders. A separate local reader tried two
  topics across five layouts and two orders. Each trial used one search, two
  560-byte sections and at most one digest-pinned retry at 1,024 bytes.
  It required the fixture's publisher and exact printed edition, plus the
  claim and exception together. Four answers were complete immediately and
  four recovered on retry. The reader withheld eight for uncertain edition
  and four for a clipped exception. Reversing provider order changed no
  decision. This procedure does not change the default search allocator.
- **Heading-only focus.** The German warranty example and its edited version
  recovered their respective terms on one pinned section read at 256 bytes.
  Swapping source versions was rejected. An unrelated shipping section
  remained a suggestion to inspect. The first ranked excerpt alone provides
  no evidence of the warranty terms.

An advisory can be conservative when identical rows occur in separate
excerpts. Its absence cannot certify a simple layout. Check the source
relationships before relying on a table value.

## Qualification

Each native archive passed all **96 required observations** without a
violation, unknown or missing result. Each ran the same 17 studies and
27 arms as [rc.18](78-rc18-release.md). The [reviewed inventory](../bench/offline_inventory.py)
changed only the protected corpus digest. Its two additional HTML fixtures
raised the ratchet to **224 of 224**. The package verifier now uses the
digest-bound manifest and seven inline cases. A negative test rejects a
perfect score on a smaller set. The 559 transformations produced no
silent losses. The cross-layer error audit found zero untyped matches.

The original comparisons still report 372 passes, 70 misses and eight
inapplicable observations per package. Across all 450 observations, status,
failure reason, required observations and vetoes agreed with rc.18.
The follow-up trials above are separate. The [evaluation methods](../bench/QUALIFICATION.md)
explain why these numbers cannot estimate a live-user error rate.

| Comparison | Misses |
| --- | ---: |
| Plain Markdown on complex tables | 21 |
| Experimental blank filling and cell repetition | 16 |
| Older edition selected by a fixed reader | 16 |
| Fixed reader withheld with both editions clipped | 8 |
| Heading-only warranty result at three budgets | 3 |
| Copied passage selected from another source | 1 |
| PDF literal spelling | 1 |
| Historical MCP guidance | 4 |

## Native checks

Rust 1.99.1 passed both feature configurations on each native target.
Each Rust column shows passes and ignored tests. Live renderer tests were
run separately. The [five-minute soaks](../scripts/soak-daemon-mcp.sh) ran
four concurrent CLI fetches and one MCP session per round on the relocated
release binaries.

| Platform | Default | Cronet | Live CEF | CLI fetches | MCP sessions | Late RSS change (KiB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| macOS arm64 | 1,847 / 13 | 1,856 / 13 | 5 | 48,588 | 12,147 | +752 |
| Linux arm64 | 1,841 / 12 | 1,850 / 12 | 5 | 118,028 | 29,507 | +64 |
| Linux x86-64 | 1,841 / 12 | 1,850 / 12 | 5 | 110,536 | 27,634 | +64 |

All three daemons exited with zero active requests, no leaked children and
no remaining socket. Each stayed within its descriptor and memory limits.
These are bounded local workloads. Every package also completed 16 MCP
session combinations and 300 synthetic ledger writes. A maximum-size
request ID produced 4,087 bytes in core and 12,237 bytes in full, including
the newline. The remaining margins are 9 and 51 bytes, respectively.

- Formatting, Clippy, rustdoc, dependency policy and license checks passed.
  The existing duplicate `syn` versions are allowed. Rust 1.92 checked
  both feature configurations. Each source build and each relocated package
  passed the CLI and negotiated MCP examples and 231 offline contracts.
- [Migration trials](../scripts/check-migration.py) used the two older
  writers `c64af53` and `c9f8ba8`. They covered interruption, recovery,
  live MCP replacement, preservation of the active ledger and withholding
  of uncertain estimates. Cache tests verified that the new ranking was
  fetched once and reused. All nine held-out template cases and three
  difference controls against each older writer passed.
- Renderer checks covered replacement of an outdated policy and reuse of
  the current installation. Both Linux platforms passed 48 destination
  checks without CEF and 78 with CEF. Calibrated network counters and the
  Mac process-group sample observed the expected loopback traffic. Both
  Linux packages replayed the eligible public capture and refused the
  cookie-setting and `no-store` responses.
- Linux x86-64 built eight regression targets and replayed the same 106
  fixed inputs with independent and application-matched dependency locks.
  The independent selection emitted a deprecation warning for the ring
  provider in rustls 0.23.49. The application pins rustls 0.23.46.
- On Apple Silicon, all 18 plain structured rows fit 512 bytes and 128 tokens.
  None fit 200 bytes and 96 tokens. These budgets cover row delivery alone.
  In the 30-PDF panel, literal spelling matched three of 12 wrapped terms.
  Focus, archive and snippet checks recovered all 12.
  See the [measured outcomes](qualification-301425e.json).

## Distribution

All nine public GitHub assets matched the staged bytes. The combined
[SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.19/SHA256SUMS) and four individual checksums verified.
Each archive shipped 30 supporting files from the tag. The SPDX 2.3
inventory lists 156 locked Rust packages, three pinned Cronet libraries
and two embedded resources. The three library digests matched the input files.

| Download | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.19/pleb-v1.0.0-rc.19-aarch64-apple-darwin.tar.gz) | `2e8093e233404796f311843653f14d8ec7a618ec92bee889afc45282e71a6699` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.19/pleb-v1.0.0-rc.19-aarch64-unknown-linux-gnu.tar.gz) | `6fddb9d8bc19217ccddb2bb12e9596c06fb2d021b3c37751a2e7a2bc09601bf6` |
| [Linux x86-64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.19/pleb-v1.0.0-rc.19-x86_64-unknown-linux-gnu.tar.gz) | `fc36e44f3c57278af6c709e961b1646098b450fb7f6f407077f5dcc341e2fb86` |
| [SPDX inventory](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.19/pleb-v1.0.0-rc.19.sbom.json) | `f68d04f5faf374ece12a8487077264f934ecf5434d0d2716e75bc9ac524f3988` |
| [Registry crate](https://crates.io/api/v1/crates/pleb/1.0.0-rc.19/download) | `b90cb0427c2af3561bb039d33623937ac255e61309004a8590a19e2aa9140372` |
| [Tagged source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.19.tar.gz) | `a3e02a7e9ae06742d10ed3b4e633c9408603c46a69e580afd088476fd7735465` |

Apple accepted the timestamped, hardened Developer ID executable with no
issues. The ticket for submission `68af74fb-d105-4ea3-bf29-fa2e468b765c` matches
CDHash `170733ec66d51475fb2934cbe086091b0dad57d7`. The [package verifier](../bench/corpus_controls.py)
compared private copies with an independent release build. The final
Mac archive uses the commit timestamp, numeric owner zero and no extended
attributes. The public archive passed the [release smoke test](../scripts/test-release.sh)
with notarization required, including a renderer build. This manual
release has no Buildkite OIDC attestations.

Both Linux archives passed the smoke suite again after downloading the
public files on their native architectures. The maximum required glibc
symbol versions were 2.34 for pleb and 2.17 for libcronet. The tagged
source matched the Git tree, including executable modes.

The crates.io index, registry and downloaded crate agreed on the checksum.
All 580 files matched the dry run and the recorded revision
matched the tag. Locked registry installs on macOS and Linux, each on
arm64 and x86-64, passed the HTTP/1.1 checks. Cargo warned that the local
`preview` profile's package override did not match during registry installs.
All four used the release profile.

The [formula](../packaging/homebrew/pleb.rb) matched the tap at
[`de5706e`](https://github.com/MeSH-Inc/homebrew-tap/commit/de5706e4510ee958576135c95d2d6b813a1beff5). After the first tap update, the
[generator](../scripts/render-homebrew-formula.py) consolidated the HEAD
declaration and shared install steps. Homebrew inferred rc.19 from all
four URLs. The URLs and checksums stayed identical. Homebrew style and
audit passed. Homebrew installed and tested the three native packages.
Each executable and both Linux shared libraries matched the public archives.
Homebrew selected the tagged source for a simulated Intel Mac.

All seven installed builds passed 231 offline contracts apiece,
direct and daemon fetches, CLI and MCP examples, both migration paths
and the cache upgrade. The Intel Mac source build passed
1,847 default-feature tests under Rosetta, with 13 ignored.
All Mac runs used macOS 26.7.4 on Apple Silicon. The signed build targets
macOS 14.0. Native Intel hardware and older macOS releases remain untested.
