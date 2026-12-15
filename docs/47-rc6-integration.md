# 47 — A smaller first research session for rc.6

**Historical first pass.** The four article failures and the cancellation
failure below were reproduced before the fixes. See [48](48-article-recovery.md)
for the extraction comparison and [49](49-rc6-qualification.md) for the
combined candidate and remaining gates.

**Working scope after v1.0.0-rc.5.** This is a candidate plan and evidence log.
[44](44-post-rc5-engineering-roadmap.md) orders the engineering work.
[45](45-meta-hillclimb-protocol.md) defines the independent measures.
Use [46](46-v1-rc5-qualification-report.md) for the prior release only.

**Result.** One more of eight questions fits 2,000 emitted tokens on MCP
in all five trials. [Read the paired results](#decision-after-the-paired-run)
or [go to the remaining work](#order-from-here).

## Decision before changing MCP instructions

The development pilot identified an avoidable fixed cost. A full-profile
initialization repeats the transport pitch and lists tools already described
by discovery. The client pays for it on every fresh session. Test one change
to this text. Keep advice for blocked and empty pages, public batch input,
key handling, onboarding, evidence grants and citations. Give agents a rule
for choosing ranked versus literal retrieval and interpreting absence.
Leave the core profile, tool descriptors, capabilities, negotiated protocol,
answers, error payloads, evidence bytes and client strategy alone.

Use the released macOS arm64 Cronet archive and a release-mode Cronet build.
Freeze the Wave 3 runner and judge across both runs. Run the eight answerable
and four unavailable tasks five times on each surface in fresh state. Use
the same tokenizer and count every emitted reply, including setup, imports,
failures and retries. The primary outcome is verified **MCP** deliveries
within **2,000 tokens**. Retain every previously passing task, gain at least
one task consistently, preserve all correct abstentions and require unchanged
origin request counts. Report 1,200 and 4,000 tokens and CLI controls as well.
Keep failed attempts in the denominator. Verify a lower initialization cost
directly and check that the answer passages still match independent review.

The pilot informed this choice. This is a regression panel. Its scripted client
already knows the tools, so it cannot measure the impact of the wording on
tool selection, a full catalog discovery session or a new reader's answers.
Report discovery cost separately. Do not generalize to live sites or claim
the same savings per call in a long-running session.

## Decision after the paired run

**Keep the CLI help fix, the shorter full MCP greeting and the qualification
changes together for rc.6.** These changes improve the first session while
preserving the protocol and evidence format. The candidate met the declared
budget gate. It has not been tagged, signed for distribution or released.
The binary still reports 1.0.0-rc.5. Use the build IDs below to distinguish it.

| macOS arm64 Cronet | Source | Build ID | Executable SHA-256 |
| --- | --- | --- | --- |
| Released archive | `c98a97e` | `358169483358401b` | `c03a1ce05c218ef8dd42bed75b78fc71c67357aea30ae6a0db8ed9c862e1c484` |
| Candidate, also installed locally | `a143c62` | `8b12cd99797e4987` | `5d0a68afeab92a63269e582eb8b9a369af734d736d3640c831fc8e2eb348dee7` |

The [research panel](../bench/task_eval/research/journey.py) and
[judge](../bench/task_eval/research/score.py) are pinned at `6ab24bd`.
The collector contract was `055bc31ca38c45caa047c4fc87f7a7843bbdf4b1e562b43ba09467da24fdcfe9`.
See [45](45-meta-hillclimb-protocol.md) for questions, independent review
and reproduction commands. Both legs ran at the same private path with the
same archive installer files. A discarded comparison mixed a standalone
binary with the archive. Login and shell diagnostics included the full
installer path in only one arm. This alone added 31 CLI and 62 MCP tokens
there. Preserve the layout checks when rerunning on a release build.

### Five repetitions per task, o200k_base, tiktoken 0.14.0

Counts show released → candidate. Each arm has 120 attempts plus three
separate CLI first-use checks. The MCP workflow uses CLI download, grant
and import. Credit requires verified replay of the reviewed passage or the
correct terminal diagnosis. Each attempt is charged for the whole trace.

| Cohort | ≤1,200 | ≤2,000 | ≤4,000 | Total emitted tokens | Origin requests per arm |
| --- | --- | --- | --- | --- | ---: |
| CLI evidence | 0 → 0 / 40 | 35 → 35 / 40 | 40 → 40 / 40 | 63,843 → 63,864 | 130 |
| Full MCP evidence | 0 → 0 / 40 | **10 → 15 / 40** | 40 → 40 / 40 | 87,477 → 84,688 | 130 |
| CLI unavailable | 20 → 20 / 20 | 20 → 20 / 20 | 20 → 20 / 20 | 11,155 → 11,155 | 40 |
| Full MCP unavailable | 20 → 20 / 20 | 20 → 20 / 20 | 20 → 20 / 20 | 20,025 → 18,665 | 40 |

- **One additional question** fit at 2,000 in every repetition. The PDF
  went from 2,002–2,023 tokens to 1,941–1,962. Definitions and Spanish
  reference stayed within budget. No paired loss at any threshold. All
  three cold CLI trials in each arm fit 4,000 and exceeded 2,000.
- Every full `initialize` reply fell from 961 to 689 bytes and 243 to 175
  tokens. The 68-token saving occurs **once per session**. Variable metadata
  also affects totals. A client requesting `tools/list` with numeric ID 2
  spends another 2,671 tokens for full or 552 for core on either binary.
  A fresh full catalog alone exceeds the primary budget. Use core for
  fetch, search and status when evidence tools are unnecessary.
- Origin sequences matched for every pair. Stale pins and changed CSV bytes
  each required one recovery request. Challenge, login, missing and shell
  cases received no extra attempt. Both binaries passed [corruption
  controls](../bench/task_eval/research/check.py). A local import proves
  integrity of supplied bytes, without certifying remote provenance.

### Long documents and cancellation

[Navigation controls](../bench/task_eval/research/navigation.py) at
`7095dd3` cover six known sources, six strategies and two surfaces. Both
binaries returned identical selections, passages, origin sequences and
unbudgeted outcomes in all 72 pairs. At 1,200 tokens, MCP focus improved
5 → 6, outline 1 → 2 and outline with recovery 1 → 2. The latter two
changes are the same table case. No selection algorithm changed.

On each surface three pairs of section selectors left required facts outside
the byte limit. Two pairs included a large parent with its own child. The recovery policy
uses a separate `find` with the same digest when clipped. It recovered all
three cases, giving 5/6 within 2,000 and 6/6 within 4,000. Starting with a
known literal fit 6/6 at 1,200. The six negative controls passed as well.
These results motivate the [first-read guidance](../README.md). Test
unaided choice on new questions before claiming better agent decisions.

**Open limitation on both builds.** In the [persistent MCP
control](../bench/task_eval/research/session.py), 501 ordinary fetches and
five held fetches completed per arm. Zero of five pings returned during
the 500 ms holds. All five cancelled calls delivered their content after
release. Every drain returned to 17 descriptors, zero observed children
and zero pending reply IDs. Candidate RSS went from 22,118,400 to
22,724,608 bytes. The single session saved exactly 68 tokens overall.
Cancellation remains unsupported in this path. Successful draining says
nothing about responsiveness during a blocked fetch.

## Local qualification on macOS arm64

| Gate | Evidence |
| --- | --- |
| G1a, `b064029` | Before the fix, the isolated Buildkite-style `PLEB_HOME` made only the help golden stale. [Clap bindings](../src/cli.rs) now display names without values. Sixty environment annotations changed. Schema and tools goldens stayed byte-identical. Passed unset, two private paths, proxy and profile overrides, plus runtime handling tests. |
| G1b, `b11b047` | [Subprocess tests](../tests/cli_tests/schema.rs) measured compact JSON replies including LF. IDs of 1 and 1,024 serialized bytes gave full 10,402 / 11,425 B and core 2,207 / 3,230 B. The strict caps leave 862 and 865 bytes respectively. The evidence descriptor is 1,460 B of 1,536. Both profiles rejected 1,025 bytes with null ID and −32600, then answered a ping. Retired duplicated subset assertions while retaining session and schema checks. |
| Rust | Default 1,141 passed and Cronet 1,144 passed, five ignored each, excluding nested worker summaries. All-target Clippy and rustdoc with warnings denied passed in both modes, as did formatting, MSRV 1.92 checks, cargo-deny and SPDX generation. |
| Regression | 163/163 ratchet, 0/4 frontier and zero matches in the existing typed-error scan. The 579 variants still lost facts on 12/185 article, 0/386 clean and 0/8 full. The 18 task tests, four WebMainBench tests and four navigation tests passed. |
| Distribution | [Archive smoke](../scripts/test-release.sh) passed on the SHA-256 verified, notarized rc.5 archive and a locally packaged, ad hoc signed candidate. Both profiles passed at maximum ID on both archives. Both normally ignored native CEF tests passed with an explicitly staged v6-meta renderer. |
| Installed build | [60-second stress test](../scripts/soak-daemon-mcp.sh) after Cronet reinstall completed 2,892 CLI fetches and 723 short MCP sessions with stable daemon PID and zero active requests at drain. RSS endpoints 19,408 → 17,632 KiB. Commit `7e31af5` checks PID and drain before success. This run cannot establish peak RSS, descendant lifetimes or elapsed field use. |
| First use | The released binary, default HTTP/1.1 build and candidate returned the Example Domain passage. In separate private state, all three found the train example once and certified the absent control. Both CLI suites rechecked setup, removal, hook behavior, onboarding and references. |

## Order from here

1. **Freeze rc.6 scope.** Carry the above changes, reports and first-use
   guidance. Preserve the existing seven and three tools, evidence replay,
   challenge handling, routing, and CLI defaults. Keep the four frontier
   cases visible. An extraction change needs its own evidence before inclusion.
2. **Qualify the exact versioned candidate.** Refresh the pinned install
   example when publishing. Repeat the paired panel and controls on that
   binary, rerun both feature modes on the three supported targets and
   record native versus emulated coverage. Verify Linux linkage and PDF
   limits, macOS signing and notarization, each archive, package contents,
   checksums, SBOM and distribution metadata. Restart affected observations
   after any binary change. The remaining ignored live canary and public
   capture require separate evidence. Record installed use and incidents
   before a GA decision. Hold on new custody, replay, challenge or
   supported-install failures.
3. **Next extraction iteration.** Start with the two wrapped-paragraph
   frontiers. Isolate dominant-child descent from sibling retention and add
   inverse controls for genuine navigation. Then take linked rows and
   member lists separately. Require the original 579 paired outcomes, fewer
   article misses, no new clean/full losses, the corpus gate and the
   [dev and barrier checks](36-webmainbench-hillclimb-protocol.md). A short
   article alone cannot justify switching scopes. No WebMainBench holdout
   or vault was opened for this candidate.
4. **Next runtime iteration.** Use the reproduced cancellation behavior
   as the starting test for [L1](44-post-rc5-engineering-roadmap.md#l1-read-control-messages-while-a-tool-runs).
   First prove timely ping, cancellation by exact ID and safe EOF drain
   with bounded buffering. Then prove cleanup with and without the daemon,
   including outstanding writes and provider credits. Preserve existing
   serial tool ordering. Avoid a cosmetic fix that only hides late replies.
5. **Next agent study.** Give new readers unseen questions. Charge catalog
   discovery where applicable. Compare first option chosen, recovery calls,
   supported answers and correct abstentions at the same budgets. Keep
   public HTTP capture separate from local imports. Revisit catalog
   wording or new controls only if the errors show which decision failed.

G1c still precedes the error refactor. Its current scanner has the coverage
limits recorded in [44 §3](44-post-rc5-engineering-roadmap.md#3-the-release-decision).
The rest of the test simplification and module moves retain their original
dependencies and can land in isolated behavior-preserving commits.
