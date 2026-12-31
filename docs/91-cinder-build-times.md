# Compiling pleb with a profile-guided rustc

31 December 2026 · pleb `8c5cd09` · Apple M4 Pro · macOS 26.7.4 arm64 · Cronet · development profile

**The Cinder recipe with eight frontend threads was fastest for edits.** It beat both stock stable and Cranelift on all eight matched edits. The median saving per edit was 1.99 s against stable (10.4%) and 3.76 s against Cranelift (18.2%). For clean builds, the tuned compiler with default threading had the lowest mean, beating stable in both passes by 5.58 s and 2.13 s.

For repeated local edit builds, the tuned compiler with eight frontend threads is worth trying in a separate target directory. Keep stable as the default for verification and releases. The parallel setting needs unstable compiler options. The final optimized compiler build took 404 seconds. At the observed median saving, roughly 200 edit builds would recover that step alone. Allow additional time to build the instrumented compiler, train it and repeat the process on Rust upgrades. This study covers developer build time on one Mac. It does not measure runtime speed or release builds.

## Results

Each row covers two clean builds and eight incremental builds. Pass B reversed the order of the configurations within each step of pass A. [Per-build measurements](91-cinder-build-times.csv) include the run order and each compilation step. Times are seconds. CPU is the sum of user and system time, and peak RSS is the largest single process measurement in MiB, both from `/usr/bin/time -lp`.

| Compiler | Clean A | Clean B | Clean mean | Edit median | Eight edits total | Clean CPU mean | Edit CPU median | Peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Stable 1.99.1 | 40.74 | 39.09 | 39.92 | 21.29 | 167.27 | 69.70 | 7.39 | 2,174 |
| Tuned 1.99.1 | 35.16 | 36.96 | 36.06 | 21.73 | 163.16 | 62.99 | 7.01 | 2,445 |
| Stable, 8 threads | 40.09 | 42.13 | 41.11 | 21.34 | 167.36 | 74.24 | 7.88 | 2,721 |
| Tuned, 8 threads | 33.49 | 44.93 | 39.21 | 16.47 | 137.53 | 69.54 | 7.48 | 2,638 |
| Nightly LLVM, 3 threads | 51.03 | 37.16 | 44.10 | 22.94 | 181.30 | 73.41 | 8.15 | 2,813 |
| Nightly Cranelift, 3 threads | 34.53 | 41.50 | 38.02 | 19.60 | 164.14 | 70.53 | 8.19 | 2,733 |

### How much came from parallelism?

- With default threading the tuned compiler used less CPU on every edit and won five of eight on elapsed time. Its largest consistent benefit was on clean builds, which used about 10% less CPU.
- Giving stock stable eight frontend threads helped in three of eight edits. Giving the tuned compiler those threads helped in seven of eight. Comparing the two eight-thread compilers directly, the tuned compiler was faster on six edits. Its median paired saving was 3.53 s.
- The parallel tuned build spent about the same CPU time as stock stable across the eight edits (60.08 s versus 59.23 s). Peak memory use was higher than on stock stable.

For paired results, subtract the two times for the same edit in the same pass, then take the median of those differences. Calculate the percentage within each pair as well. Subtracting independent column medians gives a different answer. For example, the unusually fast search edit in pass A accounts for 13.48 s of the total 29.74 s saved against stable.

The absolute times varied considerably. Stable's edits ranged from 11.49 to 27.77 s. The [earlier study](90-build-times-and-compiler-choices.md) saw faster absolute times, used a different Cargo release for nightly, and ran Cranelift last. This comparison uses fresh controls throughout. Two clean samples and two passes over the same edits provide a local estimate. They cannot establish a general ranking for other machines, projects or toolchains.

### Incremental builds in seconds

| Pass and change | Stable | Tuned | Stable 8 | Tuned 8 | Nightly LLVM | Cranelift |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| A · calendar | 24.43 | 25.04 | 24.55 | 22.91 | 27.01 | 27.18 |
| A · search | 26.98 | 25.22 | 20.26 | 13.50 | 28.56 | 13.97 |
| A · restore calendar | 25.49 | 28.88 | 26.46 | 24.26 | 22.37 | 24.50 |
| A · restore search | 27.77 | 26.75 | 28.26 | 20.72 | 26.56 | 28.62 |
| B · calendar | 18.15 | 17.79 | 22.42 | 17.57 | 23.50 | 18.46 |
| B · search | 16.01 | 10.46 | 14.58 | 15.36 | 17.16 | 19.37 |
| B · restore calendar | 16.95 | 18.42 | 11.79 | 14.49 | 17.53 | 19.82 |
| B · restore search | 11.49 | 10.60 | 19.04 | 8.72 | 18.61 | 12.22 |

## Compiler and output checks

Both tuned configurations passed the full non-ignored Cronet suite. Each had 1,959 passes, zero failures and 16 ignored tests, with 241/241 on the corpus ratchet. The suite used stable rustdoc. The nightly configurations received targeted checks only.

For all 60 builds, the observed rustc invocation for `src/lib.rs` matched the intended executable, frontend flags and backend. The stable and tuned drivers had distinct SHA-256 prefixes (`ebf983c7473e` and `3115d166e47e`, respectively). Cargo reported the same package features and the same build ID for equivalent inputs. Each clean build compiled 155 Cargo artifacts and each edit recompiled only the library and CLI. In private state directories, every binary produced matching stdout for `--version`, `--help`, `schema` and `extract tests/corpus/frontier_article_body_container.html`. The final binaries from stable and tuned rustc matched in size but differed in content.

A separate test panicked deliberately inside `catch_unwind` with a local guard whose destructor sets a flag. All five LLVM configurations caught the panic and observed cleanup. With Cranelift the panic reached the harness and the test failed, consistent with [Cranelift's macOS limitation](https://github.com/rust-lang/rust/blob/main/compiler/rustc_codegen_cranelift/Readme.md). The [generated page tests](../tests/generated_pages.rs) use this recovery mechanism.

## What was tuned

This is a local reproduction of [Cinder's compiler recipe](https://github.com/CapSoftware/cinder/blob/2a96b0551fd7bf1ae6e4115a74bfd33b078bb58a/benchmarks/tuned-toolchain/README.md) for pleb's installed stable version. The upstream experiment used Rust 1.93.0 trained on ripgrep and Cinder. This build used Rust 1.99.1 trained on pleb. [Cinder's routing logic](https://github.com/CapSoftware/cinder/blob/2a96b0551fd7bf1ae6e4115a74bfd33b078bb58a/src/toolchain.rs) selects a locally available compiler and can fall back to stock. Each trial set `RUSTC` to an absolute path and ran Cargo directly. These times exclude Cinder's cache, recording and command reuse.

- Start from the [Rust 1.99.1 source distribution](https://static.rust-lang.org/dist/2026-10-15/rustc-1.99.1-src.tar.xz) at `58cf8f9c35b355199727627d07ae34a4e2846d67` and verify the [checksum](https://static.rust-lang.org/dist/2026-10-15/rustc-1.99.1-src.tar.xz.sha256). Use the same release as the bootstrap compiler, the stable channel, `build.local-rebuild = true` and `build.description = ""`. The [empty description](https://github.com/rust-lang/rust/blob/1.99.1/bootstrap.example.toml) preserves the release metadata format. The stable and tuned compilers reported identical verbose versions and used the same host standard library. Rust CI's LLVM 23.1.1 library matched the installed one byte for byte.
- Build `compiler/rustc` with ThinLTO, one codegen unit and no incremental compilation. In the temporary build harness, extend [the ThinLTO check](https://github.com/rust-lang/rust/blob/1.99.1/src/bootstrap/src/core/build_steps/compile.rs) and [the PGO check](https://github.com/rust-lang/rust/blob/1.99.1/src/bootstrap/src/core/builder/cargo.rs) to apply the usual stage 2 flags to this same-version local rebuild at stage 1. The installed release serves as the bootstrap compiler. No files under Rust’s `compiler/` tree changed. Check the actual driver compilation commands for `-Clto=thin`, `-Zdylib-lto`, `codegen-units=1` and the profile path on both builds.
- Generate a Rust profile with `pgo.rustc.generate`. Train on one clean build of the Cronet CLI, then two incremental builds adding explicit `usize` types to `specificity` in `src/policy/robots.rs` and `index` in `src/crawl.rs`. Restore both files. The timed edits use different modules. Training and measurement share the same project and dependency graph.
- Merge only the training runs with LLVM 23.1.1 `llvm-profdata merge`. The 372 raw files all used format 11, with no profiling warnings. The resulting profile covered 91,941 functions. Rebuild with `pgo.rustc.use` pointing to that file. The comparison measures the combined effect of the compiler build settings and training. Isolating the effect of PGO alone would require a matching unprofiled local compiler.

### Two profiling pitfalls on this Mac

Apple Clang 21 inherited Rust's profiling flags in native dependencies. Its version 10 profile records mixed with Rust's version 11 records, crashing `__llvm_profile_instrument_target` before training. This matches [Rust issue 163640](https://github.com/rust-lang/rust/issues/163640). Set both `CFLAGS_aarch64_apple_darwin` and `CXXFLAGS_aarch64_apple_darwin` to `-fno-profile-generate -fno-profile-instr-generate -fno-profile-use -fno-profile-instr-use` for both compiler builds. Verify that cached native objects also picked up the change. The Rust compiler code remains instrumented.

Sharing one raw profile per module triggered warnings about exhausted value counters. Using `LLVM_PROFILE_FILE=/absolute/training/directory/%p-%m.profraw` kept each process's records separate until the offline merge. The profile from the warning-producing run was discarded.

## How the measurements were taken

Each configuration used the same exported checkout, prebuilt Cronet archive and stable Cargo. Compiler wrappers were disabled. Each pass started with a separate empty external target directory per configuration. Dependencies were available offline. Filesystem caches and other applications were left alone.

```sh
RUSTC="$compiler" RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_TARGET_DIR="$output" \
  ~/.local/bin/cargo +1.99.1 build --locked --offline --features cronet --bin pleb \
  --timings --message-format=json -j 3
```

- For the two parallel stable-version variants, add `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zthreads=8` to the build environment. This is [Cinder's documented parallel setting](https://github.com/CapSoftware/cinder/blob/2a96b0551fd7bf1ae6e4115a74bfd33b078bb58a/docs/architecture.md#the-tuned-development-toolchain) and applies to dependencies too. The three Cargo jobs are a separate limit.
- For both nightly variants, use `rustc 1.100.0-nightly f7575a9da` and `RUSTC_BOOTSTRAP=1` for stable Cargo's `-Zprofile-rustflags`. Apply `-Zunstable-options --jobs-frontend=3` only to package `pleb`. For Cranelift, append `-Zcodegen-backend=/absolute/path/to/backend.dylib` from the matching 25 September 2026 nightly component. Dependencies use LLVM in both cases. The nightly pair controls for the different rustc revision.
- Repeat the [calendar and search edits](90-build-times-and-compiler-choices.md#measuring-the-full-build), then undo them one at a time in the same order. Every configuration sees the same file contents at each step. Start pass A with stable, tuned, Cranelift, tuned 8, stable 8 and nightly LLVM in that order. Move the first entry to the end after each step. Repeat with fresh target directories and reverse the order within each step. Use Cargo elapsed time to exclude host admission waits. The edit sample includes the two restorations per pass.
