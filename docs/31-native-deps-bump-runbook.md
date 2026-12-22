# Native Dependency Mirror, Bump, and Rollback Runbook (`S11` / `S12`)

`data/native-deps.json` is the single machine-readable manifest pinning Chromium Cronet (`libcronet.a` / `libcronet.so`) and Chromium Embedded Framework (`cef_binary_*_minimal.tar.bz2`) versions and SHA-256 checksums across all Tier-1 targets (`darwin_arm64`, `linux_amd64`, `linux_arm64`).

## 1. Mirroring Verified Cronet Artifacts Under `MeSH-Inc`

To eliminate third-party release availability risk on `SagerNet/cronet-go`:

1. Fetch each Tier-1 Cronet binary at the pinned upstream commit (`upstream_commit`) and verify its SHA-256 matches `data/native-deps.json`:
   ```bash
   shasum -a 256 lib/darwin_arm64/libcronet.a lib/linux_amd64/libcronet.so lib/linux_arm64/libcronet.so
   ```
2. Publish an immutable GitHub release tag `native-cronet-<CHROMIUM_VERSION>` on `MeSH-Inc/pleb` containing:
   - `libcronet-darwin_arm64.a`
   - `libcronet-linux_amd64.so`
   - `libcronet-linux_arm64.so`
   - `SHA256SUMS.txt`
3. `scripts/download-cronet-macos.sh` and `scripts/download-cronet-linux.sh` try `PLEB_CRONET_MIRROR_URL` (defaulting to the `MeSH-Inc` release URL in `data/native-deps.json`) first, fall back to the pinned upstream commit URL if the mirror tag is not yet published, and **always enforce the pinned SHA-256 fail-closed**.

## 2. Rehearsed Chromium / Cronet / CEF Version Bump Procedure

1. **Select aligned Chromium major version**: Verify `CHROME_MAJOR` and `CHROME_FULL` in `src/transport/mod.rs` match the target Cronet Chromium build and CEF major version (`tests/cef_protocol_tests.rs::chromium_cronet_cef_version_and_keyring_parity` enforces alignment mechanically).
2. **Compute & verify SHA-256 digests**:
   - For Cronet: hash `darwin_arm64/libcronet.a`, `linux_amd64/libcronet.so`, `linux_arm64/libcronet.so`.
   - For CEF: verify Spotify CDN's published `index.json` SHA-1 against the downloaded stream and compute the exact SHA-256 for `macosarm64`, `linux64`, and `linuxarm64`.
3. **Update pins atomically in one commit**:
   - `data/native-deps.json`
   - `src/transport/mod.rs` (`CHROME_MAJOR`, `CHROME_FULL`)
   - `scripts/download-cronet-macos.sh` and `scripts/download-cronet-linux.sh`
   - `scripts/install-cef-mac.sh` and `scripts/install-cef-linux.sh`
   - `THIRD_PARTY_NOTICES.md`: compare every `README.chromium` in the new `SagerNet/naiveproxy` commit with the Cronet table, match new components against `ar t libcronet.a`, and refresh Appendix A. Keep the `license` expression in `data/native-deps.json` in step; the SBOM copies it.
4. **Qualify across all Tier-1 targets**:
   - Run `cargo test --features cronet --test cef_protocol_tests` (parity test + mocked protocol tests).
   - Rebuild CEF via `pleb daemon stop || true && bash scripts/install-cef-mac.sh --force` (and Linux `install-cef-linux.sh --force` on Buildkite queues) and execute live sandbox tests (`cargo test --features cronet --test cef_protocol_tests -- --ignored`).
   - **Empirical NetLog zero-egress audit (mandatory on every Chromium/CEF bump across macOS and Linux):** Launch the rebuilt `pleb-renderer` against an empty temporary `--cache-dir` with diagnostic `--log-net-log=<tmp>/netlog.json` (which starts on Chromium's initial `about:blank` browser), send repeated `http://127.0.0.1:<port>` static and hydrated SPA render requests spanning past Chromium's 1-minute initial component-updater delay (pumping the message loop actively via renders), repeat with a warm session and a controlled local `--proxy-server=http://127.0.0.1:<proxy_port>`, stop cleanly, and verify `<tmp>/netlog.json` contains **zero non-loopback `HOST_RESOLVER` / `TCP_CONNECT` / `QUIC` entries**, `Local State.updateclientdata` is absent, `Local State.network_time` is absent, and zero component-updater payload directories (`WidevineCdm`, `WasmTtsEngine`, `OnDeviceHeadSuggestModel`, `OptimizationHints`, `CertificateRevocation`) are populated. Treat `<tmp>/netlog.json` as sensitive diagnostic output and delete it after inspection. If a newer Chromium introduces a new background probe, suppress it in `cef/renderer_core.h` (merging into `--disable-features`) or qualify `SECURITY.md §3.1` before shipping.
   - Verify `cargo test --features cronet --locked` and `ratchet == 1.000` on `macOS arm64`, `Linux x86_64`, and `Linux aarch64`.

## 3. Instant Rollback Procedure

If a Chromium bump introduces TLS regressions, FFI symbol drift, or CEF sandbox failures:

1. `git revert <bump-commit>` restores `data/native-deps.json`, `src/transport/mod.rs`, `scripts/download-cronet-*.sh`, and `scripts/install-cef-*.sh` in one atomic commit.
2. Re-run `bash scripts/download-cronet-*.sh` (re-verifies the prior SHA-256 against the immutable `MeSH-Inc` mirror tag).
3. Rebuild the host binary (`cargo install --path . --features cronet --locked`) and CEF renderer (`pleb daemon stop || true && bash scripts/install-cef-*.sh --force`).
