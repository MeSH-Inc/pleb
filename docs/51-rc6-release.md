# 51 — Published rc.6 verification

Published [v1.0.0-rc.6](https://github.com/MeSH-Inc/pleb/releases/tag/v1.0.0-rc.6)
as a prerelease on 2026-12-15. The annotated tag resolves to
[`c419f53`](https://github.com/MeSH-Inc/pleb/commit/c419f53ae2e03cc5556a9dd9c7f4fef836fc59d3).
The [registry crate](https://crates.io/crates/pleb/1.0.0-rc.6) and
[Homebrew tap](https://github.com/MeSH-Inc/homebrew-tap/blob/51653ad218cbf2c4d919496299b6865ec18249fe/Formula/pleb.rb)
both serve rc.6.

## Published files

All nine assets downloaded through public GitHub URLs matched the
staged files, API digests and sizes. All four checksum sidecars and
the combined [SHA256SUMS](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.6/SHA256SUMS)
verified. The SPDX 2.3 SBOM identifies rc.6 and lists 145 packages.

| File | SHA-256 |
| --- | --- |
| [macOS arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.6/pleb-v1.0.0-rc.6-aarch64-apple-darwin.tar.gz) | `789301cefeae21e2ff59183a7930295af56b02d9f8ce7fe5e00b9ab99108b193` |
| [Linux arm64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.6/pleb-v1.0.0-rc.6-aarch64-unknown-linux-gnu.tar.gz) | `7672c7349530a550d1d38d6f28456fa9e07fb7018f5040fcac362ec0877f63ac` |
| [Linux x86_64](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.6/pleb-v1.0.0-rc.6-x86_64-unknown-linux-gnu.tar.gz) | `9dca4ff92ebc12fba22cc609ca4ba696dc217aa280398047a52be80676fcf812` |
| [SPDX SBOM](https://github.com/MeSH-Inc/pleb/releases/download/v1.0.0-rc.6/pleb-v1.0.0-rc.6.sbom.json) | `f561493bd0d14173c6bbc10e2b44cd51b1c267a2761ccd0dec9daff6841f8b4b` |
| [crates.io package](https://crates.io/api/v1/crates/pleb/1.0.0-rc.6/download) | `8790f2638a4ad3a69961390e358ae033c41a6e27e4febb177293573c968e9784` |
| [Tagged GitHub source](https://github.com/MeSH-Inc/pleb/archive/refs/tags/v1.0.0-rc.6.tar.gz) | `20a04c87c38b8ad05bfbc6e45abad132faf7f79cac6cff92a89e6c175fb69ba1` |

Apple accepted the Developer ID signed, hardened and timestamped CLI.
The downloaded executable passed strict signature verification. Its
CDHash `fa30b9c7a726edcb2b77259941874843eb8f32ca` matches the Apple
ticket. The standalone CLI uses Apple's online ticket. This release
used the manual publishing path. No Buildkite OIDC bundles were issued.

The hosted source matched all 469 tracked files at the tag. The 360-file
crate matched the publish dry run, registry API and sparse index. Its
VCS metadata points to the tag commit. The original manifest, lockfile
and packaged source files matched the tag, with no prebuilt libraries.
The [formula generator](../scripts/render-homebrew-formula.py) used the
four hosted archive hashes. The [in-tree copy](../packaging/homebrew/pleb.rb)
was updated after publication because the source hash depends on the tag.

## From qualification to release

The [six full suites](50-rc6-candidate.md#qualification-on-the-versioned-tree)
covered the final production and test code. The release commit changed
the changelog and install documentation. The CLI, corpus and cancellation
targets passed again on macOS with both transports, 102 passes and one
opt-in capture test skipped per mode. The configured capture had already
passed during qualification. The Linux archives are byte-identical to
the qualified ones. The macOS archive now carries the distribution
signature. The crate includes the final install instructions.

Each downloaded archive passed [release smoke](../scripts/test-release.sh)
and the four [article regression cases](48-article-recovery.md). Both Linux
executables required at most GLIBC 2.34 and the bundled Cronet libraries
at most 2.17. Each binary ran five direct and five daemon-backed MCP
cancellations. All 30 closed the held origin connection, answered a ping
within 500 ms, served the next tool listing and emitted no late result.
Each daemon kept its PID and drained after each call.

## Clean installs

| Target | GitHub archive | Homebrew install and test | Locked crates.io install |
| --- | --- | --- | --- |
| macOS arm64 | Pass | Pass | Pass |
| Linux arm64 | Pass | Pass | Pass |
| Linux x86_64 | Pass | Pass | Pass |

The macOS runs used Apple Silicon. Linux ran in an arm64 VM with
Rosetta for x86_64. Archive and registry tests used AlmaLinux 9.
Homebrew tests used fresh Linux Homebrew containers and the native
macOS tap. The formula test exercised version reporting, skill
output, schema and transport status. Each Homebrew executable matched
the corresponding downloaded binary byte for byte. Both Linux installs
also matched the bundled library and resolved the executable through
the `bin` symlink to `libexec`.

The locked registry installs used isolated roots. Each reported
`1.0.0-rc.6` and the default Rust HTTP/1.1 transport. They passed
skill parity, schema, literal search, loopback fetch with and without
the daemon, the four article checks and ten cancellation cycles each.
The existing macOS checkout installation still uses Cronet.

For the source-only Intel Mac target, both the registry crate and the
tagged GitHub source built with `--target x86_64-apple-darwin`. Both
x86_64 executables passed the same checks under Rosetta on Apple
Silicon. This covers the source used by the fallback. I did not run
an Intel Homebrew installation or test on physical Intel Mac hardware.

### Repeating the checks

Use a clean prefix or disposable environment for each route. Run
the [release smoke script](../scripts/test-release.sh) from the tagged
checkout against the downloaded archive and its adjacent sidecar.
For Linux pass `--max-glibc 2.34`. For macOS pass `--require-notarized`.
The Apple check above also verified the online acceptance record and
matched the CDHash.

```sh
brew install MeSH-Inc/tap/pleb
brew test MeSH-Inc/tap/pleb
"$(brew --prefix pleb)/bin/pleb" --version

prefix="$(mktemp -d)"
cargo install pleb --version '=1.0.0-rc.6' --locked --root "$prefix"
"$prefix/bin/pleb" --version
```

The release remains a candidate. The [independent extraction barrier
and GA observations](50-rc6-candidate.md#remaining-work) retain their
own schedules. These install results measure the released packages and
short sessions. They cannot establish long-term stability.
