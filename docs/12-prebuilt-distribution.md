# Milestone 12: Prebuilt Cronet Binary & Homebrew Distribution

## 1. Purpose and Scope

Through `v0.5.0`, `pleb` has shipped source-only releases on `crates.io` and in the `MeSH-Inc/homebrew-tap` Homebrew formula. Because prebuilt Chromium 154 Cronet archives (`libcronet.a` on macOS `arm64`, `libcronet.so` on Linux `x86_64`/`aarch64`) are too large for `crates.io` and cannot be downloaded inside Homebrew's offline build sandbox, both channels compile `pleb` from source with the pure-Rust `reqwest`/`rustls` fallback. Acquiring Chromium 154 Cronet TLS/HTTP2/QUIC fingerprinting currently requires cloning the repository, installing a Rust toolchain, running `./scripts/download-cronet-*.sh`, and running `cargo install --path . --features cronet --locked`.

**Milestone 12 delivers checksum-verified prebuilt Cronet release archives and routes direct downloads and Homebrew installs through those identical bytes**:

- A fresh agent host without a Rust toolchain or repository checkout installs a single versioned archive (`pleb-v<VERSION>-<TARGET>.tar.gz`), verifies `cronet_enabled == true`, fetches pages over Cronet, extracts PDFs through the env-scrubbed worker subprocess, installs the version-locked `SKILL.md`, and initializes `pleb mcp`.
- Homebrew (`packaging/homebrew/pleb.rb` and `MeSH-Inc/homebrew-tap`) consumes the exact same GitHub Release archives and SHA-256 digests on supported targets, falling back to source build only where no prebuilt Cronet archive exists.
- Linux release binaries are strictly relocatable via ELF `$ORIGIN` with `libcronet.so` colocated beside `pleb` and zero checkout-specific `RPATH`/`RUNPATH` entries.

### Explicit Non-Goals

- Prebuilt CEF `v6-meta` renderer bundles (CEF remains an explicit opt-in install via `scripts/install-cef-*.sh`).
- A separate Homebrew bottle build pipeline (`brew bottle`) distinct from GitHub Release archives.
- A new `pleb doctor` command (`pleb status --json` remains the single diagnostics surface).
- Background update checks, automatic self-updaters, or install telemetry.
- Daemon protocol bumps (`PROTOCOL_VERSION` stays `6`), CEF protocol changes (`v6-meta`), or new extraction/search features.
- macOS `x86_64` Cronet binaries (`SagerNet/cronet-go` does not ship static `darwin_amd64` archives; Intel macOS remains on the source `reqwest` fallback).

---

## 2. Release Archive Contract

### 2.1 Supported Targets and Naming

Every prebuilt archive is published to the tagged GitHub Release (`v<VERSION>`) with a matching SHA-256 digest file:

| Target triple | Host OS / Arch | Cronet linkage | Archive filename |
| :--- | :--- | :--- | :--- |
| `aarch64-apple-darwin` | macOS Apple Silicon (`arm64`) | Static `libcronet.a` (system frameworks only) | `pleb-v<VERSION>-aarch64-apple-darwin.tar.gz` |
| `x86_64-unknown-linux-gnu` | Linux `x86_64` | Dynamic `libcronet.so` colocated in `bin/` (`$ORIGIN`) | `pleb-v<VERSION>-x86_64-unknown-linux-gnu.tar.gz` |
| `aarch64-unknown-linux-gnu` | Linux `aarch64` | Dynamic `libcronet.so` colocated in `bin/` (`$ORIGIN`) | `pleb-v<VERSION>-aarch64-unknown-linux-gnu.tar.gz` |

Each archive is accompanied by `<archive>.sha256` containing `<hex>  <basename>` (standard `shasum -a 256` / `sha256sum` format). Deterministic tar output and pinned-digest container rebuilds are deferred.

### 2.2 Archive Layout

Every tarball extracts into one top-level versioned root directory (`pleb-v<VERSION>-<TARGET>/`) whose internal layout serves both direct prefix extraction and Homebrew `pkgshare` installation without rewriting helper script relative paths:

```text
pleb-v<VERSION>-<TARGET>/
  bin/
    pleb                      # Release binary built with --features cronet --locked
    libcronet.so              # Linux targets only (colocated beside pleb for $ORIGIN)
  share/pleb/
    cef/                      # Source files for optional CEF v6-meta renderer
    scripts/
      install-cef-mac.sh      # Resolves ../cef automatically
      install-cef-linux.sh    # Resolves ../cef automatically
      install-skill.sh        # Resolves ../skills/pleb/SKILL.md automatically
    skills/pleb/
      SKILL.md                # Canonical version-locked agent reference
  LICENSE
  THIRD_PARTY_NOTICES.md      # Attribution for pleb, wickproject/wick, and Chromium 154 Cronet
```

### 2.3 Linkage and Relocation Invariants

1. **Zero checkout path leakage (`PLEB_RELEASE_RPATH=1`)**:
   - In `build.rs`, local development builds on Linux keep `-Wl,-rpath,$ORIGIN` plus `-Wl,-rpath,{CARGO_MANIFEST_DIR}/lib/linux_<arch>` so `cargo test` and `cargo run` execute from external build directories.
   - When `PLEB_RELEASE_RPATH=1` is set (re-checked via `cargo:rerun-if-env-changed=PLEB_RELEASE_RPATH`), `build.rs` emits ONLY `-Wl,-rpath,$ORIGIN` and omits the checkout directory path.
   - Release smoke verification inspects the packaged binary (`otool -L` / `otool -l` on macOS, `readelf -d` / `ldd` on Linux) and fails if any dependency or `RPATH`/`RUNPATH` references the source checkout, `/Users/`, `/home/`, `/Volumes/`, or non-system third-party libraries (other than `libcronet.so` via `$ORIGIN` on Linux).
2. **Env-scrubbed PDF worker survival**:
   - `src/extract/pdf.rs` spawns `std::env::current_exe()` with `env_clear()` for PDF extraction isolation. Because `LD_LIBRARY_PATH` is cleared in the child worker, Linux Cronet binaries MUST resolve `libcronet.so` purely through `$ORIGIN`.
   - `scripts/test-release.sh` explicitly clears `LD_LIBRARY_PATH`, extracts the archive into an isolated `/tmp/pleb-reltest-*` directory outside the checkout, and runs a real local HTTP PDF extraction through the packaged binary to prove the env-scrubbed worker starts and extracts text cleanly.
3. **Hermetic packaging**:
   - `scripts/package-release.sh` writes output archives only to `--out-dir` (defaulting to `${TMPDIR:-/tmp}/pleb-dist`, never inside the repository working tree) and respects `CARGO_TARGET_DIR` / the repository's external `/target` symlink.

---

## 3. Dependency-Ordered Waves

### Wave 1 — Specification, `PLEB_RELEASE_RPATH` Hygiene, Packaging Tooling, and macOS `arm64` Verification

- **Objective**: Commit `docs/12-prebuilt-distribution.md` and `THIRD_PARTY_NOTICES.md`; gate Linux checkout `rpath` behind `PLEB_RELEASE_RPATH=1` in `build.rs`; add `scripts/package-release.sh` and `scripts/test-release.sh`; build and smoke-test the macOS `arm64` static Cronet release archive outside the checkout.
- **Touched Files**: `docs/12-prebuilt-distribution.md`, `THIRD_PARTY_NOTICES.md`, `build.rs`, `scripts/package-release.sh`, `scripts/test-release.sh`, `README.md`, `README-FULL.md`.
- **Acceptance**:
  - `bash scripts/package-release.sh --out-dir /tmp/pleb-dist` builds `pleb-v<VERSION>-aarch64-apple-darwin.tar.gz` and writes its `.sha256` sidecar using the pinned `lib/darwin_arm64/libcronet.a` (`SHA-256` verified by `scripts/download-cronet-macos.sh`).
  - `bash scripts/test-release.sh /tmp/pleb-dist/pleb-v<VERSION>-aarch64-apple-darwin.tar.gz` passes all checks in an isolated `/tmp/pleb-reltest-*` prefix (`0o700`, `PLEB_HOME` isolated, `PLEB_NO_HOME_CEF=1`, `PLEB_NO_KEYCHAIN=1`, cleared `LD_LIBRARY_PATH`):
    - The mandatory `.sha256` sidecar names the exact archive basename and its SHA-256 matches the archive bytes.
    - Binary links only system frameworks/`/usr/lib/*` with zero checkout paths.
    - `pleb --version` matches archive version.
    - `pleb status --json` reports `cronet_enabled == true`.
    - `pleb skill print` emits valid `SKILL.md` frontmatter. Its output, archived `share/pleb/skills/pleb/SKILL.md`, and the copy written by `pleb skill install --dir <isolated>` are byte-identical. The install also writes `.pleb-skill.sha256`.
    - Local HTTP HTML fetch extracts expected Markdown over Cronet.
    - Local HTTP PDF fetch extracts expected page text through the env-scrubbed PDF worker subprocess.
    - `pleb mcp` responds cleanly to JSON-RPC `initialize` and `tools/list`.
    - Packaged `share/pleb/cef/protocol.h` and `share/pleb/scripts/install-cef-*.sh` exist and resolve `../cef`.

### Wave 2 — Native Linux (`x86_64` and `aarch64`) Relocation Verification

- **Objective**: Run `scripts/package-release.sh --container` (building inside `docker.io/library/rust:1-bullseye` with `PLEB_RELEASE_RPATH=1` and `CARGO_TARGET_DIR=/tmp/pleb-cargo-target` so published Linux archives bind `GLIBC <= 2.31` rather than a rolling-distro host glibc) and `scripts/test-release.sh --max-glibc 2.31` on Linux `x86_64` (and `aarch64` when a native runner is available) using `scripts/download-cronet-linux.sh`.
- **Invariants**:
  - `readelf -d bin/pleb` shows exactly one `RPATH` or `RUNPATH` entry with the exact value `$ORIGIN`.
  - `readelf -V` succeeds and finds GLIBC symbol versions in both `bin/pleb` and `bin/libcronet.so`. The maximum in each binary is at most `GLIBC_2.31` when the smoke runs with `--max-glibc 2.31`.
  - Extracting into an isolated directory with `LD_LIBRARY_PATH` unset succeeds for `pleb status --json` (`cronet_enabled == true`), local HTTP HTML fetch, env-scrubbed PDF worker extraction, and `pleb mcp`.
  - A Linux target is attached to a GitHub Release only after its native `scripts/test-release.sh --max-glibc 2.31` run passes.

### Wave 3 — Binary-Backed Homebrew Formula, Release Publication, and Upgrade Verification

- **Objective**: Cut the next versioned release with prebuilt GitHub Release archive(s) attached; switch `packaging/homebrew/pleb.rb` and `MeSH-Inc/homebrew-tap` `Formula/pleb.rb` to `on_macos` / `on_linux` binary-backed `url` + `sha256` blocks (retaining the source-build fallback for unsupported architectures such as macOS `x86_64`); update `README.md`, `README-FULL.md`, `llms.txt`, and `llms-full.txt` install/upgrade instructions.
- **Acceptance**:
  - Fresh `brew install MeSH-Inc/tap/pleb` on macOS `arm64` installs without invoking `cargo`, reports `cronet_enabled: true` in `pleb status --json`, preserves `pkgshare/scripts`, `pkgshare/cef`, and `pkgshare/skills/pleb`, and passes `brew test pleb`.
  - Upgrading over a running older `daemon.sock` process automatically replaces the daemon on the next `pleb` invocation via `PLEB_BUILD_ID` mismatch, while preserving `~/.pleb/` state and refreshing unmodified `SKILL.md` copies via `pleb skill install`.
  - Cold install and upgrade timings are measured and recorded against the previous `v0.5.0` source-formula baseline.

---

## 4. Standing Gates and Verification Checklist

Every Milestone 12 commit and release candidate must satisfy:

- `cargo fmt --check`
- `cargo clippy --all-targets --features cronet -- -D warnings`
- `cargo clippy --all-targets -- -D warnings`
- `PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 cargo test --features cronet`
- `corpus_evaluation`: `ratchet == 1.000` and original-cohort `baseline_signal_density >= 0.522`
- `untyped_error_matches == 0` across `src/transport/` and `src/daemon/`
- `README.md` / `README-FULL.md` CLI and environment contract parity (`tests/cli_tests.rs`)
- `scripts/test-release.sh <archive>` passing on every target before publication, with `--max-glibc 2.31` on Linux
