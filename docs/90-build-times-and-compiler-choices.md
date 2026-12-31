# Build times and compiler choices on Apple Silicon

31 December 2026 · Source `6d82f25` · Rust 1.99.1 · Apple M4 Pro · macOS 26.7.4 arm64

Optimizing the tokenizer cut about half a second from the build script on each source edit in this study. Total rebuild time varied. Cranelift was the fastest backend in this round, but it failed a panic recovery test on macOS.

## Changes in this checkout

[The build script](../build.rs) reads the Rust sources for the daemon's build ID. At this revision, 127 files totaling 6,017,232 bytes contain `#[cfg(test)]` and go through `proc-macro2` to identify test bodies. The Cronet build also streams a 46 MiB archive. Both steps run again after a source edit.

[The Cargo configuration](../.cargo/config.toml) sets `opt-level = 2` for `proc-macro2` in development and inherited test builds. The [package override](https://doc.rust-lang.org/cargo/reference/profiles.html#overrides) also applies when derive macros and tests use that crate. It leaves the fingerprint algorithm, input list, debug assertions, release and preview settings intact. There is no new cache to invalidate.

Six runs per executable and transport, alternating order, gave the following medians. The executables came from the first pair of Cargo builds below. Both ran against the same source tree with `TARGET=aarch64-apple-darwin` and `CARGO_MANIFEST_DIR` set to the checkout. The Cronet case additionally set `CARGO_FEATURE_CRONET=1`. All Cargo directives matched byte for byte within each comparison.

| Build script alone | Before | After | Build ID in both runs |
| --- | ---: | ---: | --- |
| Default transport | 638 ms | 120 ms | `e33f1e0ae62a90e4` |
| Cronet | 746 ms | 226 ms | `6e0776bd3b887664` |

The saving applies when the script runs. Cargo skips it on a no-op rebuild. In the first pair of clean builds, the `proc-macro2` library itself took 0.36 s to compile before and 1.21 s after. That one-time cost can overlap other work.

Eight [integration targets](https://doc.rust-lang.org/cargo/reference/cargo-targets.html#integration-tests) now import [the state directory helper](../tests/common/state_dir.rs) directly. The compiler's dependency files confirm that all eight still depend on that helper and no longer read `tests/common/mod.rs`. Editing only that 1,543-line file now invalidates 24 targets instead of 32. Cargo metadata lists the same 39 integration targets, so focused `--test` commands still work.

## Measuring the full build

Use a disposable export of the revision above, with the same prebuilt Cronet archive. Give each variant its own empty external target directory. Use this command for the original configuration.

```sh
RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_TARGET_DIR="$output" \
  ~/.local/bin/cargo build --locked --offline --features cronet --bin pleb \
  --timings --message-format=json -j 3
```

Append `--config 'profile.dev.package.proc-macro2.opt-level=2'` for the optimized variant. That setting is now the checkout default. Cargo's elapsed times below exclude waits for host admission. All builds ran sequentially. The filesystem cache and activity from other applications varied.

Following the [calendar study](76-foundation-study.md), change `hour > 23` to `hour >= 24` in `src/calendar.rs`, rebuild, then annotate `let delta: u64` in `parse_retry_after` in `src/search/state.rs` and rebuild. The first pair also undid the two edits one at a time in the same order. Reverse the order of the two configurations between steps and start the second pair in the opposite order. Each edit rebuilt only pleb's library and CLI, as checked in Cargo's artifact stream.

| Cargo elapsed seconds | Original | Optimized tokenizer |
| --- | ---: | ---: |
| First clean build | 37.58 | 38.03 |
| Calendar edit | 11.06 | 10.23 |
| Search edit | 7.98 | 9.04 |
| Restore calendar | 10.47 | 6.24 |
| Restore search | 6.84 | 10.02 |
| Second clean build | 40.15 | 34.96 |
| Calendar edit | 10.44 | 14.26 |
| Search edit | 12.25 | 12.97 |

**The measured win is in build-script execution.** The optimized script was faster in every pair. Across the six edits, Cargo recorded 4.65 seconds in the script before the change and 1.39 seconds after. The full edit builds were faster in two of six pairs. Summed across the six edits, user plus system CPU time fell from 44.89 to 42.54 seconds while Cargo elapsed time rose from 59.04 to 62.76 seconds. CPU times come from `/usr/bin/time -lp` around the guarded Cargo command after admission. Library compilation alone varied from 4.42 to 11.41 seconds. These observations do not establish a consistent wall-clock improvement for the entire build.

Both configurations emitted the same build ID at every step. All four final binaries produced byte-identical stdout for `--help`, `schema` and `extract tests/corpus/frontier_article_body_container.html` under private state directories. The development binaries themselves differed in size.

## Compiler experiments

On the first clean build with stable Rust, Cargo attributed 16.46 seconds of the library's 21.22 seconds to the frontend and 4.76 seconds to code generation. A different code generator addresses only part of the cost.

These builds used the installed nightly snapshot (`rustc 1.100.0-nightly f7575a9da`, 24 September 2026) with the same optimized tokenizer. The Rust project [enabled a parallel frontend by default on later nightlies](https://blog.rust-lang.org/2026/11/16/enabling-parallel-frontend-on-nightly/). For this comparison the thread count was explicit. To repeat the three-thread LLVM build, use the same source and an empty external target directory for each variant.

```sh
RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_TARGET_DIR="$output" \
  ~/.local/bin/cargo +nightly build --locked --offline --features cronet --bin pleb \
  --timings --message-format=json -j 3 -Zprofile-rustflags \
  --config 'profile.dev.package.proc-macro2.opt-level=2' \
  --config 'profile.dev.package.pleb.rustflags=["-Zunstable-options","--jobs-frontend=3"]'
```

For one thread, change `--jobs-frontend=3` to `--jobs-frontend=1`. For the Cranelift trial, append `"-Zcodegen-backend=/absolute/path/to/backend.dylib"` to the three-thread array using the matching rustup component. The [profile flags](https://doc.rust-lang.org/cargo/reference/unstable.html#profile-rustflags) apply only to pleb. Registry dependencies kept LLVM.

| Nightly backend and frontend threads | Clean build | Calendar edit | Search edit | Clean peak RSS |
| --- | ---: | ---: | ---: | ---: |
| LLVM, 1 | 45.30 s | 11.42 s | 10.01 s | 2,761 MiB |
| LLVM, 3 | 37.06 s | 15.03 s | 10.32 s | 2,972 MiB |
| Cranelift, 3 | 32.07 s | 7.10 s | 6.32 s | 2,786 MiB |

Each cell is a single observation. The LLVM runs alternated order at each step, then Cranelift ran last under lighter host load. Peak RSS is the largest process measurement from `/usr/bin/time -lp`. The stable and nightly releases differ, so use the two three-thread rows to compare backends. Across all 25 builds, the package features and build IDs matched for equivalent inputs. The three nightly binaries matched stable on all three CLI checks above.

**Keep stable LLVM for development, tests and releases.** Three frontend threads helped the clean LLVM build and slowed both edits in this sample. Repeat that comparison on the next toolchain update. Cranelift had the shortest times and merits a separate experiment for CLI smoke checks where a panic means discarding the run.

An isolated crate ran two tests for `aarch64-apple-darwin` with one test thread. The first used the build ID test from [build.rs](../build.rs). The second deliberately panicked inside `catch_unwind` with a local guard whose `Drop` sets a flag. Both nightly backends passed the identity test. LLVM caught the panic and observed cleanup. With Cranelift the original panic reached the test harness and the test failed. This matters because [the generated page tests](../tests/generated_pages.rs) catch panics in worker threads. [Cranelift documents missing macOS unwinding support](https://github.com/rust-lang/rust/blob/main/compiler/rustc_codegen_cranelift/Readme.md). Recheck that behavior before trying it as a test backend.

After the changes, stable Rust passed formatting, Clippy with warnings denied for all targets with Cronet enabled, and the Cronet suite (1,959 passed, 16 ignored). The corpus ratchet was 241/241. A warm locked Cronet install left the installed binary's SHA-256 unchanged. This study did not measure release performance or other platforms.

## Other compilers and build tools

This review draws on project documentation. None of the following tools was timed on pleb.

| Candidate | Fit for pleb |
| --- | --- |
| [Cinder's tuned rustc](https://github.com/CapSoftware/cinder/blob/main/benchmarks/tuned-toolchain/README.md) | Cinder is a Cargo wrapper. Its authors also rebuilt rustc with profile-guided optimization on Apple Silicon and tested parallel compilation separately. Edit timings were mixed. A version-matched compiler trained on pleb is worth testing if the training cost can be shared across many builds. |
| [Blaze](https://github.com/indexable-inc/blaze/blob/main/packages/site-web/guides/install.md#what-works-today) | An independent compiler targeting Apple Silicon. Its guide identifies missing Rust lint checks and limits on build scripts. First verify Cargo feature selection, generated build IDs, native Cronet linkage and the test executables. Keep rustc and Clippy as the verification path. |
| [Relax](https://github.com/makepad/relax) | Its JIT targets arm64 and x86-64. A running process can defer a [code generation error until first use](https://github.com/makepad/relax/blob/main/libs/relax/KNOWN_GAPS.md). The CLI tests also need a standalone executable to spawn as a daemon and a PDF worker. |
| [rustd](https://github.com/DioxusLabs/rustd/blob/main/docs/cargo.md) | Changes to inputs watched by a build script reload the workspace. Our build script watches all of `src`, which covers every ordinary production edit. Its [compiler status](https://github.com/DioxusLabs/rustd#status) also lists missing borrow checking. |
| [TPDE](https://github.com/tpde2/tpde) | Promising for unoptimized builds on Linux. It emits ELF, while this Mac needs Mach-O. The [rustc integration](https://technop.org/blog/tpde/) requires a custom compiler build and excludes LTO. |
| [rustc-brr](https://github.com/eisbaw/rustc-brr) | Research patches to rustc, Cargo and Cranelift. Published measurements cover Arm Linux. Check panic handling and edit invalidation on the target host before comparing speed. |
| [GCC backend](https://github.com/rust-lang/rustc_codegen_gcc), [gccrs](https://rust-gcc.github.io/) and [mrustc](https://github.com/thepowersgang/mrustc) | The first targets additional architectures with a patched libgccjit. The second is an experimental Rust frontend. The third targets bootstrapping rustc. None documents a faster verified loop for pleb's Rust 1.92+ dependency graph and Apple Silicon native build. |
