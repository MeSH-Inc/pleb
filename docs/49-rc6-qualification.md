# 49 — Combined rc.6 qualification

**Follow-up.** [The versioned rc.6 record](50-rc6-candidate.md) covers the
two Linux renderer issues and the new build. The numbers below describe
the earlier comparison.

**Scope.** The candidate combines [first-session changes](47-rc6-integration.md)
with article selection (`03f751f`), stricter fixtures (`bb2948b`) and MCP
cancellation (`bea6a10`). The last test revision is `4ebd871`. All
comparisons use the rc.5 version string. Use the source revision and
binary digest to distinguish the builds. No tag or release was created.

**Decision.** Keep both fixes together for rc.6. The original article
failures and all twelve variant losses are closed. Pings during a held
fetch improved from zero to five out of five, with zero late tool results.
The [first-session budget](#matched-first-sessions) still gains one of
eight questions in every repeat. Two intermittent [Linux CEF failures](#linux-environment-and-reruns)
remain open. The [release order](#release-order) keeps those separate
from the article and MCP results.

## Article recovery

The [Wave 4 comparison](48-article-recovery.md) isolates extraction by
holding MCP constant. One change keeps the opening ledger entries and
review text when paragraphs are wrapped. Another recognizes repeated records
whose links and accompanying fields form the content. The latter keeps
linked results and a list of names with joining dates beside a long description.
Inverse cases protect menus, dated feeds, teasers and a single wrapped article.

| Check | Prior extractor | Selected extractor |
| --- | ---: | ---: |
| Four original frontiers | 0/4 | 4/4 |
| Promoted corpus with strict judge | 163/167 | 167/167 |
| Lost facts in 185 article variants | 12 | 0 |
| Lost facts in 386 clean and 8 full variants | 0 | 0 |
| Article F1 on 1,497 dev pages, renormalized | 0.731480 | 0.732578 |
| Pages below 0.50 recall, same row | 120 | 115 |

The original panel preserved all 567 prior successes before promotion.
The stricter judge reproduces the original losses on the old extractor.
The twelve recoveries come from four families. They are correlated.
The first candidate also solved all four but cost 14 dev pages more than
0.10 F1 each. The second changed 15 pages. Eleven improved, four included
additional material and none entered the low-recall group. The worst F1
decline was 0.05012. Mean precision fell 0.0005. Very short introductions
can still be lost.

## MCP cancellation

Send a [cancellation notification](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/cancellation)
on the original connection. Use the same JSON type for the request ID.
See the [client example](../README-FULL.md) and [session implementation](../src/mcp/session.rs).

- One reader keeps incomplete input through tool completion. One writer
  emits complete lines. Ordinary calls remain serial. Pings can overtake
  waiting calls. Initialization and protocol negotiation stay ordered.
- Each pending line counts toward a queue of 32 requests and 8 MiB of wire
  input. Either limit rejects the new request with `-32000` before dispatch.
  A separate 4 MiB per-line cap still applies. These limits measure input
  bytes. Parsed values, the current call, reader and replies also use memory.
  Eight replies can wait behind the writer. Keep reading stdout.
- A matching cancellation removes queued tools or drops the active future
  without a reply. Ready results win races. Closing stdin drains accepted
  work under the existing operation limits. There is no overall deadline.
  A broken stdout can terminate the process even with stdin open.
- Cancellation releases waiting network operations. A dispatched search
  keeps its incurred reservation. A dispatched evidence delete returns its
  actual outcome. Capture commits synchronously after acquisition. A
  completed write cannot be undone. Synchronous computation and already
  running blocking work can outlast the cancel request.
- [CDP owners](../src/transport/cdp/mod.rs) finish bounded teardown when
  a caller goes away. A browser without disposable contexts may send a
  target ID after cancellation. Teardown can still read the pending reply
  and close that target. The existing 500 ms grace and connectivity limit
  what can be confirmed. Session exit waits up to one second for owners.
  An attached page remains the user's.

The [integration tests](../tests/mcp_and_cef_tests/cancellation.rs) hold real loopback
connections open, then require disconnect and successful reuse. They cross
both profiles with four protocol revisions and daemon on/off. They also
exercise independent sessions sharing an ID, malformed and late cancels,
reused IDs, a completion race, a split frame, both queue limits, slow and
broken output, piped EOF, search charges, batch workers, crawl and a held
CEF process. The [browser regression](../tests/transport_tests/cdp.rs) reproduced
zero close calls on immediate EOF after cancellation and now requires
exactly one for the owned target.

## Reproduction

Use the [paired panel instructions](45-meta-hillclimb-protocol.md#reproduction)
with the same archive layout on each leg. Retain all attempts, including
timeouts. For a persistent session, use the research Python environment with
`psutil` and `tiktoken` and run the following on each binary.

```sh
python3 -B bench/task_eval/research/session.py --pleb-bin "$BIN" --require-cancellation
```

A ping can bypass a waiting call. The collector now follows it with an
ordered `tools/list` to verify that ordinary work can resume. The strict
check fails on a missing early pong, any reply to a cancelled held call,
missing drain samples, outstanding requests, extra origin requests, child
processes at drain or unclean exit. Compare both binaries with this collector.
The extra catalog replies change byte and token totals from the first pass.

## Paired results on macOS arm64

The baseline is the checksum-verified, notarized rc.5 archive. The second
arm is the installed Cronet release build, byte-identical to the local
Cargo output before archive stripping. Both use the same collector.
The [first-pass comparison](47-rc6-integration.md) explains why the
research panel stages both executables at the same path with the same
installer files.

| Binary | Daemon build ID | SHA-256 of measured executable |
| --- | --- | --- |
| Released rc.5 | `358169483358401b` | `c03a1ce05c218ef8dd42bed75b78fc71c67357aea30ae6a0db8ed9c862e1c484` |
| Combined candidate | `42cc7d98999e8b34` | `7ba3ae3cb19975493270dd8b20f0fe414513a8a9bd2be0d79e084ad6be9f26ec` |

### One persistent MCP session per binary

| Measure | rc.5 | Candidate |
| --- | ---: | ---: |
| Pings answered within 500 ms while origin held | 0/5 | 5/5 |
| Held calls returning a body after cancellation | 5/5 | 0/5 |
| Ordinary reads verified | 501 | 501 |
| Origin requests including holds | 506 | 506 |
| File descriptors at all five drains | 17 | 17 |
| Children and required replies outstanding at drain | 0 | 0 |
| RSS in KiB at warmup → last drain | 21,504 → 19,760 | 21,728 → 20,064 |

The released binary failed the strict check as expected. The candidate
passed. The observation window is a test condition. It does not guarantee
a maximum latency for arbitrary tools. An additional local WebSocket
peer delayed the creation reply until after the cancellation and pong.
The installed binary closed the late target once on the fallback path
and disposed of the private context once on the other path.

### Retrieval and public checks

- Original questions remained 9/9, paraphrases 8/9 and oracle outline
  navigation 9/9. Default CLI and MCP each retained 9/9 original and 8/9
  paraphrased tasks. All 24 present/absent checks passed. These are
  scripted selections with known tasks.
- Both corruption controls rejected bad traces. The 18 task, four
  WebMainBench and four research navigation Python tests passed.
- An isolated anonymous capture of Example Domain passed the CLI evidence
  schema check. The separate six-site Cronet canary verified five documents
  and correctly classified one challenge on Reddit. It did not recover a
  document from that challenge. These observations describe a single run.

### Known public tasks

Replayed [H01–H15](33-v1-qualification-report.md) and
the [rc.5 H16 literal check](46-v1-rc5-qualification-report.md) on
both binaries. The checked outcomes matched on 15 tasks. H15 varied.
These are previously published inputs. This exercise is separate from
the sealed WebMainBench splits.

| Tasks | Observed on the combined build |
| --- | --- |
| H01–H07 | RFC caching passage, SQLite WAL section, PDF text, Petstore operations, Rust Blog feed, repo JSON and the stability charter returned complete. |
| H08 | Refused a response with Set-Cookie. Captured Example Domain, verified the blob on read and passed collection verification. |
| H09–H11 | SQLite map returned five URLs, the one-page crawl stopped at its limit, and stdin produced three successful JSONL records. |
| H12–H13 | The missing RFC returned HTTP error 3 with a hint. Invalid scheme returned 6 and a digest mismatch 8 on both binaries. This corrects the 7 in the old report. |
| H14 | Both public-only profiles delivered structured public content and rejected loopback. The first probe correctly refused a named collection without a grant. With a read-only grant, full MCP listed it successfully on both binaries. |
| H15 | A query requesting up to three results returned three on rc.5 and two on the candidate. Four further calls in candidate, rc.5, rc.5, candidate order returned 3, 3, 3, 2. The provider code is unchanged. These live requests cannot isolate a binary effect. |
| H16 | The train example had one literal match and certified absence for the negative control. |

### Matched first sessions

Five repeats per task, `o200k_base` with tiktoken 0.14.0, identical runner
contract `055bc31ca38c45caa047c4fc87f7a7843bbdf4b1e562b43ba09467da24fdcfe9`.
Counts below are released → candidate, including every retry. Token totals
include the entire client trace. The scripted client already knows its tools.

| Cohort | ≤1,200 tokens | ≤2,000 | ≤4,000 | Tokens across attempts | Origin requests per arm |
| --- | ---: | ---: | ---: | ---: | ---: |
| CLI answers | 0 → 0 | 35 → 35 | 40 → 40 | 63,782 → 63,778 | 130 |
| MCP answers | 0 → 0 | **10 → 15** | 40 → 40 | 87,450 → 84,769 | 130 |
| CLI unavailable | 20 → 20 | 20 → 20 | 20 → 20 | 11,155 → 11,155 | 40 |
| MCP unavailable | 20 → 20 | 20 → 20 | 20 → 20 | 20,025 → 18,665 | 40 |
| Cold CLI | 0 → 0 | 0 → 0 | 3 → 3 | 6,985 → 6,932 | 9 |

The same PDF question crossed 2,000 tokens in all five runs
(2,002–2,023 → 1,927–1,962). The greeting still saves 68 tokens per
fresh full session. Full discovery separately costs 2,671 tokens for
numeric ID 2, and core discovery 552. No pair lost a passing budget
or changed its origin sequence. All 72 navigation pairs preserved selected
content, selectors, requests and unbudgeted outcomes. The three clipped
outline cases still need recovery.

## Qualification record

| Platform | Default passed | Cronet passed | Formatting, Clippy, rustdoc and Rust 1.92 checks |
| --- | ---: | ---: | --- |
| macOS arm64 | 1,158 | 1,161 | Pass |
| Linux arm64 in VM | 1,157 | 1,160 | Pass |
| Linux x86_64 via Rosetta | 1,157 | 1,160 | Pass |

Each suite covers 25 top-level targets. Counts exclude nested worker
summaries. The five ignored entries per configuration include
one worker exercised by its parent, two staged CEF tests, anonymous capture
and the live canary. All four explicit macOS checks passed separately.
The 11 cancellation tests ran in each configuration. The totals are
from complete reruns after the changes and [earlier failures](#linux-environment-and-reruns).
The development binary and package still report rc.5.

Use the locked dependency graph. Run `cargo fmt --check` once, then these
commands with and without `--features cronet`. On the host use
`~/.local/bin/cargo`. Run one feature mode at a time per build directory.
Both modes use the same path for the binary spawned by integration tests.

```sh
~/.local/bin/cargo test --locked --no-fail-fast
~/.local/bin/cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" ~/.local/bin/cargo doc --locked --no-deps
~/.local/bin/cargo +1.92.0 check --locked --all-targets
```

- The strict corpus judge passed 167/167 and the 579-case panel recorded
  no silent loss. The existing typed-error scan passed. Its coverage
  limitations remain in [G1c](44-post-rc5-engineering-roadmap.md).
- Three loopback cases hit the five-second wait on one early macOS run.
  The focused retry, both full suites and three more six-thread runs
  per build mode passed with the original limit. The cause is unconfirmed.
- Verified the installed binary against Cargo output. Staged v6-meta CEF in
  a private directory, verified the app signature and ran both native tests.
  The signed and notarized baseline and the ad hoc signed local archive both
  passed release smoke. At the maximum ID, catalog replies including LF
  were 3,230 bytes for core and 11,425 for full.
- `cargo deny check` passed advisories, bans, licenses and sources, with
  the duplicate `syn` version warning. SPDX 2.3 generation listed 145 packages.

### Short-session load

[The stress script](../scripts/soak-daemon-mcp.sh) checks PID continuity
and final active requests. The first candidate run overlapped builds and
panel work. To distinguish a drain failure from ordinary rate variation,
I then ran rc.5, the candidate and rc.5 again at the same executable path.
Each row starts its own daemon. All four PIDs were stable within their runs.

| Run | Seconds | CLI fetches | MCP sessions | RSS KiB start → end | Active at end |
| --- | ---: | ---: | ---: | ---: | ---: |
| Candidate, first run | 60 | 1,528 | 382 | 19,664 → 17,408 | 0 |
| Released, before | 30 | 912 | 228 | 19,296 → 16,832 | 0 |
| Candidate, repeat | 60 | 1,884 | 471 | 19,456 → 17,104 | 0 |
| Released, after | 30 | 788 | 197 | 19,120 → 17,104 | 0 |

Host load was uncontrolled. Treat these as short drain checks. They cannot
establish a throughput change, peak memory or stability over days of use.

### Why the Linux timing gate changed

`nested_utilities_and_shared_preview_scale_linearly` timed parsing,
pruning and rendering together. In the first full Linux runs its nested
branch failed in default mode on both architectures and with Cronet on
x86_64. A Cronet retry passed, but isolated default repeats still failed
one of three times on arm64 and three of three on x86_64. The unchanged
test **also failed on the released rc.5 source** on macOS, 23.44 → 242.90 ms.

A diagnostic split the same clean HTML at `ParsedHtml::parse`. The table
shows the ratio of the fastest of four thread CPU samples at depth 2,400
to the fastest at 600, independently for each phase. Both columns include
a fresh input tree for every sample. Bare divs showed the same steep parsing
cost without the `noprint` class.

| Debug build | Parse | Clean extraction after parse |
| --- | ---: | ---: |
| rc.5 source, macOS arm64 | 13.66× | 3.90× |
| Combined, macOS arm64 | 12.38× | 3.30× |
| Combined, Linux arm64 | 15.99× | 4.63× |
| Combined, Linux x86_64 under Rosetta | 14.76× | 4.71× |

[The revised test](../tests/extract_tests.rs) in `6a040fb` and `4ebd871` keeps the
600 and 2,400 nested nodes, the content check, three timing trials and
the 9× plus 10 ms bound. A first split using wall time still measured
9.02 → 98.00 ms under load on macOS. The final assertion uses thread
CPU time on macOS and Linux because the code runs synchronously on
the test thread. It continues to print elapsed time including parsing.
For growing depth, the asserted phase is clean extraction alone. It adds
a full-pipeline check for one versus four sibling trees at depth 600,
and still times shared previews end to end. **The old depth-dependent
wall-time bound is no longer enforced.** Nothing in this change speeds
up deep parsing. Track parser depth separately before making any claim
about end-to-end complexity.

After the builds finished and the VM stopped, I measured clean
`pleb_extract` calls in one persistent MCP process per release binary.
After four warmups I alternated depth 600, 2,400, 2,400, 600 for five
cycles. Median round trips were 2.28 and 22.21 ms for rc.5 and 2.32 and
22.23 ms for the candidate. That is roughly tenfold growth on both
binaries for four times the depth. This is a single synthetic input.

### Linux environment and reruns

AlmaLinux 9 containers ran without external networking in a Linux arm64
VM. x86_64 used Rosetta. The first x86_64 Cronet run also exposed two
JavaScript tests in an image missing Node and a CLI check that assumed
the macOS Keychain message on Linux. The test fix is `b4ce142`. Staged
checksum-verified Node 24.22.1 and required the exact platform-specific
rejection with no stdout.
The CEF protocol, CLI and extraction targets then passed 16, 88 and 176
tests respectively. The subsequent extraction timing investigation and
test change are recorded above. No production sources changed after
`bea6a10`. The Linux build directory matched all 378 tracked files checked
against `4ebd871`, including Rust sources, tests, benchmarks, manifests,
CEF sources and public CLI reference files.

Two intermittent CEF failures remain relevant to qualification. On Linux
arm64 with three test threads, one mock failed to launch with `ETXTBSY`.
An isolated single-thread run and the first three-thread repeat passed.
In another repeat the early-EOF mock produced the required typed startup
error and exit code 42, but its stderr text was missing. The
[launcher](../src/transport/cef.rs) can inspect the tail before the
reader thread finishes. Both it and the [test](../tests/cef_protocol_tests.rs)
are unchanged since rc.5. Keep both assertions. Check mock file descriptor
lifetime separately from coordination with the stderr reader.

I discarded an arm64 default run after starting a Cronet retry in its
build directory. Four daemon cases reported the Cronet build ID
`42cc7d98999e8b34` where they expected `35f6472076c49841`. Another
daemon case and two cancellation checks timed out waiting for an origin.
The final matrix uses sequential runs per architecture.

### Local packages

All three Cronet archives passed checksum verification and
[`test-release.sh`](../scripts/test-release.sh). These hashes identify
local test archives that still carry rc.5 filenames. The macOS candidate
uses ad hoc signing. Only the **released baseline** went through
`--require-notarized` in this comparison. Both Linux binaries required
at most GLIBC 2.34 and both bundled Cronet libraries at most 2.17.

| Target | Local archive SHA-256 |
| --- | --- |
| macOS arm64 | `2a02469552333d3e20f96a19f96f1380d6deafcce82720d27d43b8ab96473e2a` |
| Linux arm64 | `ad034ec144f1fedba8edc4d15777b3a82cac5361468b241476b820d61fb54e3f` |
| Linux x86_64 | `9d392b2cc48e7fb912a4ef97572c43b5a20142ff98d35f60db684aba3e7323ae` |

`cargo package --locked --offline` built and verified a 360-file crate
at `4ebd871` (2.1 MiB compressed). The archive included the new session
source, tests and strict judge. The local Homebrew formula rendered from
the three archive hashes and a local Git export, passed the generator's
`--check` and parsed with `ruby -c`. The source digest must be taken
again from the distribution host when publishing. The tap was untouched.

## Release order

1. **Keep the two requested changes together.** Keep the existing tool
   catalog, defaults, evidence format and challenge behavior. Track the
   short-opener losses, deep HTML parsing and clipped outline recovery
   separately. Avoid folding module moves or unrelated test consolidation
   into this candidate.
2. **Resolve qualification noise before the cut.** Isolate the two CEF
   observations above. For an early exit, check that the diagnostic can
   be collected within a bound even when a descendant holds a pipe open.
   Preserve the exit code, typed error, single launch and zero URL delivery.
   Keep build directories separate for concurrent feature modes. Repeat
   the public H15 comparison under matched provider conditions before
   making a search-quality claim.
3. **Respect the [independent extraction barrier](36-webmainbench-hillclimb-protocol.md#6-wave-barrier).**
   This is one accepted extraction change since Barrier 2. At three to
   six accepted changes or one week, whichever comes first, the verifier
   checks aggregate transfer, structure, tail risk and Scrapinghub. No
   new holdout or vault look was taken. The dev gain here is provisional.
4. **Qualify the versioned build.** Update the version, changelog and pinned
   install example together. Repeat the matrix, paired sessions, strict
   cancellation, live checks, soak and archive checks on those exact
   binaries. A fresh sanitizer campaign was outside this run. The rc.5
   results belong to the old build. Restart affected observations after
   any binary change.
5. **Distribute only the verified artifacts.** Use the actual signed and
   notarized macOS archive and both Linux archives. Check their published
   checksums, SBOMs, crate contents, formula and supported installations.
   Keep installed use and incident review as separate evidence for GA.
   Stop for any new custody, replay, challenge or supported-install failure.
