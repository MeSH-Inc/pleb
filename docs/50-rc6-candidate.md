# 50 — Versioned rc.6 candidate

**2026-12-15.** All six suites and three local package checks passed.
The four article repairs and MCP cancellation passed again on each
unpacked executable. [Distribution](#remaining-work) is still pending.

The production code for `1.0.0-rc.6` is at `fe7bed5`. The final test
revision and verified crate are at `e91a307`. The candidate includes [article
recovery](48-article-recovery.md), [MCP cancellation](49-rc6-qualification.md#mcp-cancellation)
and the CEF fix in `20336aa`. The [earlier comparison](49-rc6-qualification.md)
used two binaries with the rc.5 version string. Its hashes identify those
builds only. There is no rc.6 tag or published artifact in this record.

## What failed on Linux

[Two intermittent failures](49-rc6-qualification.md#linux-environment-and-reruns)
affected renderer startup. The same Linux arm64 VM ran nine offline tests
per process with eight test threads. Each row uses fresh processes and
private state. These are observed counts under variable load.

| Change | Rounds | Failed rounds | What was visible |
| --- | ---: | ---: | --- |
| Original tests at `7401668` | 60 | 3 | Two missing diagnostics and a single launch where the test expected two |
| Check the specific error on each simulated crash | 100 | 4 | Two missing diagnostics and two `ETXTBSY` failures in the metadata mock |
| Open the mock for writing in a separate process | 100 | 0 | All nine tests passed each time |
| Also wait for startup diagnostics within the existing grace | 200 | 0 | All nine tests passed each time |

The first run did not capture the cause of the launch count mismatch.
The [crash test](../tests/cef_protocol_tests.rs) now requires a typed
`LoadError` and immediate eviction on **each** attempt, plus two recorded
launches. It still checks the separate oversized response error.

### Executable files

On Linux another concurrent fork can inherit the test process's writable
file descriptor until exec. Closing the original descriptor leaves a window
where executing the script can fail with `ETXTBSY`. The [test helper](../tests/common/mod.rs)
pipes the bytes to `tee`, waits for it to exit successfully and then marks
the private script executable. The test process never holds a writable
descriptor for the script. The [MCP cancellation test](../tests/mcp_cancellation.rs)
uses the same helper. There is no renderer launch retry.

### Startup diagnostics

The renderer can exit and close stdout before the stderr reader has
recorded its last message. A second process can keep the pipe open.
The [launcher](../src/transport/cef.rs) now owns a cancellable stderr
reader alongside the renderer. On early EOF the child exit and pipe drain
share the existing 250 ms grace. The reader finishes immediately on EOF.
Dropping the owner also stops a reader left waiting for more bytes.
The limit is a cleanup allowance after early EOF. It does not cap the
entire render or operating system scheduling time.

The new test starts a renderer that exits with code 42. Its helper emits
a diagnostic after closing stdout and holds stderr open while waiting
for stdin to close. The old launcher lost that diagnostic on macOS and
Linux even with the isolated writer. The fix passed ten additional
arm64 Linux repetitions. The final test also fills the 64 KiB buffer
and checks that the oldest prefix is gone, the final message remains,
the error retains its type and exit code, the caller returns before the
helper's failsafe, there is exactly one launch and no URL reaches stdin.

To run those nine cases again, build the Cronet integration target and
use the following filter. Run the delayed-pipe case separately. The full
suite includes both sets of tests.

```sh
~/.local/bin/cargo test --locked --features cronet --test cef_protocol_tests -- \
  --test-threads=8 --skip live_cef --skip header --skip v5_poller \
  --skip node_vm --skip v6_meta_c_protocol --skip chromium_cronet \
  --skip early_exit_collects_late_stderr
~/.local/bin/cargo test --locked --features cronet --test cef_protocol_tests early_exit_collects
```

## Installed binary and public behavior

The macOS arm64 Cronet build installed from this checkout reported
`pleb 1.0.0-rc.6`, build ID `5ce97683bb58c61a`. It matched the release
output before archive stripping. The comparison used the same released
rc.5 executable as [the earlier run](49-rc6-qualification.md#paired-results-on-macos-arm64).

| Binary | SHA-256 |
| --- | --- |
| Released rc.5 | `c03a1ce05c218ef8dd42bed75b78fc71c67357aea30ae6a0db8ed9c862e1c484` |
| Local rc.6 | `f00afc00f79be4e7649e1619f96a48fe34c21250641b5d542acf9755b7abdac4` |

### Session and retrieval

The [strict session test](../bench/task_eval/research/session.py) used one
persistent connection per binary, with 501 ordinary reads and five held
requests. Both ended with 17 descriptors at each drain and no children
or outstanding requests. On rc.5 all five pings missed the 500 ms window
and all five cancelled requests returned results. **On rc.6 all five
pings arrived in the window and no cancelled request returned a result.**
A separate local browser peer verified one close for a late target and
one disposal for an owned private context. Committed writes, synchronous
work and live browser connectivity retain the [documented limits](49-rc6-qualification.md#mcp-cancellation).

The first [stress run](../scripts/soak-daemon-mcp.sh) overlapped heavy
build activity. The repeat used the same executable path for both versions
and bracketed the candidate with two shorter runs of the release. Each
run kept its own daemon PID and ended with zero active requests.

| Run | Seconds | CLI fetches | MCP sessions | RSS KiB start → end |
| --- | ---: | ---: | ---: | ---: |
| rc.6, first | 60 | 452 | 113 | 19,488 → 15,920 |
| rc.5, before | 30 | 1,168 | 292 | 19,168 → 17,008 |
| rc.6, repeat | 60 | 2,604 | 651 | 19,376 → 17,184 |
| rc.5, after | 30 | 1,324 | 331 | 19,264 → 17,056 |

Host load varied. These short runs check drain and PID continuity.
They cannot establish throughput gains or long-term memory behavior.

The [paired protocol](45-meta-hillclimb-protocol.md#reproduction) used the
same executable path and package layout on both sides. Five repeats
give 40 answerable attempts and 20 unavailable attempts per interface.
All paired outcomes, origin requests and trace corruption controls
passed. No passing budget was lost.

| Answerable questions | rc.5 | rc.6 |
| --- | ---: | ---: |
| CLI within 2,000 tokens | 35/40 | 35/40 |
| MCP within 2,000 tokens | 10/40 | 15/40 |
| MCP within 4,000 tokens | 40/40 | 40/40 |
| Total MCP tokens across 40 attempts | 87,277 | 84,725 |

One PDF question explains the entire 2,000-token gain. Its five attempts
went from 2,016–2,030 tokens to 1,934–1,969. This client knows the
tools already. Both profiles still fit at the largest request ID, at
3,230 bytes for core and 11,425 for full including the newline.

The 87 retrieval rows retained the same outcomes. Nine original questions
and eight paraphrases passed out of nine in each group. All 24 literal
presence and absence checks passed. The 72 navigation pairs preserved
selected content, selectors, requests and outcomes. The same three
clipped outline tasks still needed recovery on each interface.

### Known public tasks and H15

The [known public checks](49-rc6-qualification.md#known-public-tasks)
agreed on the measured outcomes of all 16 tasks in the first pass,
including three results for H15 on both builds. The subsequent search
calls again varied. Every call requested up to three DuckDuckGo results
for `RFC 9309 robots exclusion protocol` in a fresh private state directory.

| Run | Order | Result counts in order |
| --- | --- | --- |
| Public panel | rc.5, rc.6 | 3, 3 |
| Ten seconds apart | rc.6, rc.5, rc.5, rc.6 | 2, 3, 3, 2 |
| Same path and package layout, 15 seconds apart | rc.5, rc.6, rc.6, rc.5 | 3, 2, 3, 3 |

All eight repeat calls returned the RFC Editor HTML page first. Both
result count and subsequent URLs varied. Two consecutive calls to
the same rc.6 executable returned different sets. The search-provider
and HTTP client sources are unchanged. With live provider responses
and no fixed input bytes, this cannot isolate a binary effect. No
search-quality claim follows from these calls.

## Qualification on the versioned tree

The [locked matrix](49-rc6-qualification.md#qualification-record) ran
one feature mode at a time for each target. Both Linux builds ran in
AlmaLinux 9 containers without external networking, with vendored
dependencies and checksum-verified Node 24.22.1. The arm64 VM used
Rosetta for x86_64. The final Linux tree matched the checkout on all 379
files checked across sources, tests, benchmarks, CEF, reference
documentation, manifests, bundled skills and data.

| Platform | Default passed | Cronet passed | Failed | Ignored per run |
| --- | ---: | ---: | ---: | ---: |
| macOS arm64 | 1,159 | 1,162 | 0 | 5 |
| Linux arm64 | 1,158 | 1,161 | 0 | 5 |
| Linux x86_64 via Rosetta | 1,158 | 1,161 | 0 | 5 |

Each count sums 25 top-level targets and excludes nested worker output.
Each suite passed all 11 [cancellation tests](../tests/mcp_cancellation.rs),
17 offline CEF tests, 28 search tests and the existing typed-error check.
The scan's [coverage limits](44-post-rc5-engineering-roadmap.md) remain.
Formatting, Clippy with warnings denied, rustdoc and Rust 1.92 all-target
checks passed in the matrix. All 26 Python evaluation tests passed on
macOS. `cargo deny` passed all four checks with the existing warning
about two versions of `syn`.

### Changes to the test runs

- The first arm64 Linux default suite returned Serper in a case expecting
  Brave. The [credit budget test](../tests/search_tests.rs) slept for
  1.2 seconds under a lock to get outside a 1.1-second burst window.
  The exact cause of this failure is unconfirmed. In `e91a307` the
  fixture moves only Brave's last reservation 60 seconds into the past,
  checks that its budget is still exhausted and then exercises the
  explicit ignore policy. The separate pacing test still checks the
  1,099 and 1,100 ms boundaries. No search implementation changed.
- The updated test file reached the x86_64 build directory with a
  timestamp older than a compiled default test. I excluded the run
  that reused it and advanced the staged file's timestamp after checking
  its hash. The source bytes stayed identical.
- My first public capture invocation lacked the required URL. The
  configured run with `PLEB_TEST_PUBLIC_EVIDENCE_URL=https://example.com/`
  passed the capture schema check.

### Extraction and live checks

The [corpus](../tests/corpus_evaluation.rs) passed **167/167** on
each platform with no open frontiers. In the [variant
panel](../tests/corpus_evaluation/metamorphic.rs) all 579 outputs were
complete, untruncated and free of warnings. The judge found zero silent
losses. Requiring identical article and clean text would reject 50 good
outputs. Rejecting every output with UI gates would reject 52 others.
The two groups were disjoint on this panel.

The staged macOS v6-meta renderer passed signature verification and
both native CEF tests. The live Cronet canary returned five verified
documents and identified one Reddit challenge, with zero errors or
incomplete shells. The public capture and these three checks ran
explicitly on macOS. The other ignored entry is a subprocess worker
exercised by its parent. Linux used offline protocol tests and the real
PDF worker on both architectures.

## Local artifacts

All three Cronet archives passed checksum verification and
[release smoke](../scripts/test-release.sh), including layout, native
linkage, version, skill installation, local HTML, PDF extraction,
daemon operation, schema and both negotiated MCP profiles. Both Linux
executables required at most GLIBC 2.34 and each bundled Cronet library
at most 2.17. The macOS build used ad hoc signing.

Each unpacked executable ran the offline article checks in private state.
The four fixtures checked required text, minimum size and any expected
title. All three platforms returned the
same output lengths of 948 and 1,077 bytes for the two wrapped-paragraph
cases, 2,636 for linked rows and 1,370 for the member list.

For cancellation, each executable ran one direct MCP session and one
daemon-backed session, with five held requests per session. All 30
cancellations closed the origin connection, yielded a ping reply within
500 ms, allowed a subsequent seven-tool listing and produced no late
result. Each daemon kept its PID and went from one active request to
zero on every cycle. The table shows the slowest observed ping per
five attempts in milliseconds. The sample is too small to estimate
latency percentiles.

| Platform | Direct ms | Daemon ms | Local archive SHA-256 |
| --- | ---: | ---: | --- |
| macOS arm64 | 0.45 | 0.30 | `5ff07c1d1996a08b193c6da1fce1dab51677495682ad73257ba97f460255c720` |
| Linux arm64 | 3.45 | 13.30 | `7672c7349530a550d1d38d6f28456fa9e07fb7018f5040fcac362ec0877f63ac` |
| Linux x86_64 | 2.48 | 2.24 | `9dca4ff92ebc12fba22cc609ca4ba696dc217aa280398047a52be80676fcf812` |

`cargo package --locked --offline` built and verified a 360-file,
2.1 MiB crate at `e91a307`. Its SHA-256 is
`2718f3b407bd11f20d2beacfe339a9716930ded129730b2046211c2f86377994`.
The package contains the revised search test and the production changes.
Each generated SPDX 2.3 SBOM records rc.6 and 145 packages. A temporary
[Homebrew formula](../scripts/render-homebrew-formula.py) rendered from
the local archives and a Git export of `e91a307` passed `--check` and
`ruby -c`. The source checksum is specific to the local export.

### Reproducing the archive checks

The accompanying qualification bundle includes `archive-replay.py`.
From a checkout of `e91a307`, set `BIN` to the absolute path of the
unpacked executable and `BUNDLE` to the extracted qualification directory.
The script starts a loopback origin and creates its own temporary state.

```sh
python3 -B "$BUNDLE/archive-replay.py" "$BIN"
python3 -B "$BUNDLE/archive-replay.py" "$BIN" --daemon
```

Run `verify.py` and `behavior.py` from that bundle to check the saved
counts and paired outcomes without starting a browser or calling a live
provider. The test logs include the excluded attempts described above.

## Remaining work

1. **Keep the candidate fixed for distribution.** The changelog still
   lists rc.6 under Unreleased. The registry install example stays
   pinned to rc.5 until publication. For an authorized release, finalize
   release metadata and obtain the signed and notarized macOS archive.
   Check the final binaries, hashes, SBOMs, signatures, crate contents,
   hosted source checksum, tap and supported installations. Rerun smoke
   and both replays on the actual packages. Repeat affected qualification
   if the binaries change. No tag, registry upload, tap update or hosted
   release was made here.
2. **Keep independent extraction verification on schedule.** The
   [wave barrier](36-webmainbench-hillclimb-protocol.md#6-wave-barrier)
   is due after three to six accepted changes or one week, whichever
   comes first. This was one climb since Barrier 2. An independent
   verifier owns the holdout, transfer and structure checks. No new
   holdout or vault scores were taken. The [development result and
   precision tradeoff](48-article-recovery.md) remain provisional.
3. **Decide GA separately.** Record installed usage duration and
   incidents for the actual build. No new sanitizer campaign or extended
   field soak was completed here. A new custody, replay, challenge or
   supported-install regression should stop distribution. Keep short
   openers, very deep HTML and clipped outline recovery visible in
   [later work](49-rc6-qualification.md#release-order).
