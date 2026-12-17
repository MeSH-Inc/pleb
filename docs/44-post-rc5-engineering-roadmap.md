# Engineering roadmap after rc.5

**rc.6 is published.** See [51 — release verification](51-rc6-release.md) for the published artifacts and installs, [50](50-rc6-candidate.md) for qualification and [49](49-rc6-qualification.md) for the initial comparison. G1a, G1b, article recovery, MCP cancellation and CEF startup diagnostics have landed. The original assessment below records the pre-release baseline.

**Original recommendation for 2026-12-15.** Finish the rc.5 extraction and ranking work. At handoff, fix the help snapshot that fails with Buildkite's `PLEB_HOME` setting. Decide GA on the resulting qualification evidence and the installed candidate's soak. Keep the acquisition redesign, MCP cancellation and new public fields off that critical path unless a reproduced release blocker changes the decision.

This proposal leaves [STABILITY.md](../STABILITY.md) unchanged. The [rc.4 report](43-v1-rc4-qualification-report.md) qualifies tag `8de243a`. I checked a clean export of **`9f1476c` (A22)** on Apple Silicon with Cronet and repeated the corpus on **`764845f` (A23)** in both feature modes. Both revisions identify as rc.4. Use the actual rc.5 commit and its results at handoff. The active DOM and query-ranking work stays with its current owners.

**If there's time for only three changes**, make the help snapshot independent of the test environment, test both MCP profiles at the real maximum ID, and correct the claim that the daemon replays CEF responses from its digest buffer. After GA, separate HTTP observations from storage decisions as the first substantial refactor. Make cancellable reads the first new agent capability.

**Jump to** [assessment](#2-what-the-grades-actually-support) · [release decision](#3-the-release-decision) · [first run](#4-d-make-the-first-successful-read-obvious) · [behavior tests](#5-t-characterize-the-decisions-before-moving-them) · [errors](#6-e-give-each-failure-one-meaning-before-advertising-more-detail) · [architecture](#7-h-r-and-a-reduce-coupling-in-reversible-steps) · [lifecycles](#8-l-host-reliability-needs-two-different-tests) · [test cleanup](#9-test-maintenance-without-losing-behavioral-coverage) · [quality](#10-q-extraction-retrieval-and-performance) · [interfaces](#11-w-spend-the-remaining-interface-budget-on-decisions) · [iteration checklist](#12-how-to-land-each-iteration)

## 1. Order of work

The order below is for one maintainer. **Requires** lists only the dependencies that must precede a change. The row labels are local to this plan. The A20–A23 records and H6 benchmark hill retain their meanings in documents 35 and 36. Tests of existing behavior may land earlier.

| Order | Work and recommended window | Requires | Exit or decision |
| --- | --- | --- | --- |
| 0 | **G0** Close the current wave, then take custody of rc.5 | Current wave owner and verifier | One revision, binary, qualification record and residual list |
| 1 | **G1** Repair the qualification environment and check real wire limits | G0 for the baseline | Identical help in two environments. Both profiles fit with a maximum ID |
| 2 | **G2** Reconcile release claims, run native checks and installed soak | G0, G1a–b | Decide GA or isolate a specific fix and requalify |
| 3 | **D** First-run documentation and setup journey, independently shippable | G0 and the capability facts in G2 | Reader can pick a build, get a passage, stop on a challenge and undo setup |
| Alongside 3–10 | **S1 → S4** Test maintenance, one test target at a time | Baseline at G0, start after G2. Keep G1 independent | Demonstrate the same failures with less setup. Measure actual runtime separately |
| 4 | **T** Add characterization tests at the boundaries about to move | G0 | Each changed decision has a positive case, inverse and observable effect |
| 5 | **E** Centralize internal failure mapping and advice | G1c and T error rows | One typed mapping, existing wire and exit meanings preserved |
| 6 | **H1 → H2** Remove reverse imports, then separate hop facts from admission | T custody rows. H2 builds on H1 | No cache-store logic in transport, identical multi-hop outcomes |
| 7 | **R** Hide renderer selection and readiness behind runtime operations | T renderer rows | Status, setup and fetch agree. No direct MCP renderer probe |
| 8 | **A1 → A2** Isolate acquisition planning, then simplify the page handoff | H2, R and T replay rows | A pure choice of next action and one owner for each effect |
| 9 | **L0 → L1** Test owner death, fix proven leaks, support cancellable reads | L0 needs T only. L1 needs L0 results and E | Bounded outstanding work, responsive control messages, no lost commits |
| 10 | **Q** Improve extraction and retrieval under independent gates | G0, relevant T rows and a validated evaluator for any gain claim | Structural parity for refactors, measured gain for behavior changes |
| 11 | **W** Consider optional error detail, MCP copy and deadline controls in a minor | G1b, E for errors, D for copy, L1 for deadlines | Old clients still work and measured tasks improve |

**How to shorten the queue.** After G0, start the relevant T tests and offline Q measurements. Draft D as soon as capabilities are verified. R and L0 can proceed independently once their tests exist. If agent hosts are the next priority, run T error/lifecycle cases → E → L0 → L1 before H1. L1 can ship without A2. If L0 demonstrates an unbounded child or T shows incorrect custody, challenge retries, false absence or broken replay, stop feature work and repair that case first. If only one internal cleanup fits, stop after H2 and measure how many decisions disappeared before committing to A1.

**Release boundaries.** Through GA, preserve defaults, exit codes, public shapes, tool sets and archived bytes. After GA, behavior-preserving internal work can ship in small patches. A public option, variant, protocol revision or optional field belongs in a separately reviewed minor. Ship independent changes as soon as their gates pass. Replacing an existing `kind`, changing default timeouts, renaming flags or breaking inputs requires the charter's incompatible-change process. Historical `cite:` replay always needs a reader or an explicit migration.

## 2. What the grades actually support

The A− in the original review is a useful impression of the last release effort. There is no scoring dataset that converts the seven dimensions into that composite. The important distinction for planning is **what has been demonstrated once, what reruns automatically, and what a future edit can silently change**.

| Dimension | Assessment | Best current evidence | What would change the assessment |
| --- | --- | --- | --- |
| Release engineering | Strong artifacts, incomplete proof of repeatability | Three rc.4 archives, macOS notarization, Linux glibc ceiling, SPDX, published crate and tap recorded in [43](43-v1-rc4-qualification-report.md) | A clean run with the real CI environment and required tools, with skips visible |
| Testing and compatibility | Strong deterministic tests, uneven coverage of transitions | Goldens, real serialized payloads, corpus, old evidence reader, daemon loopback | Detect a wrong decision even when parsing succeeds and the schema still validates |
| Security and custody | Strong explicit contracts. Preserve the distinctions | [Threat model](../SECURITY.md), request validation, per-hop refusal, isolated sessions, vault and evidence fixtures | One matrix demonstrates the allowed effects for each path, including fallback, replay and failure |
| Reliability | Strong local supervision, incomplete end-to-end cancellation | Daemon disconnect tests, Cronet cancellation, PDF supervisor, evidence recovery | A held request can be stopped without collateral work or an ambiguous write |
| Module boundaries | Highest structural cost | Mutual dependencies inside a single Rust crate, concrete runtime fields, repeated probes | A storage decision can change without changing header capture, renderer discovery or MCP |
| Simplicity | More duplicated decisions than duplicated algorithms | 17/18-argument acquisition functions, strategy strings, duplicated page state | Fewer inputs that can disagree and fewer places that can commit or retry |
| Product legibility | Good task guidance after installation, harder before it | The [skill](../skills/pleb/SKILL.md) gives reading tactics. The [README](../README.md) opens with stack details and three install paths | A new user chooses a suitable binary and diagnoses an incomplete result without reading the architecture |

### Baseline and corrections

- **History and size.** At A22 there were 714 reachable commits, 105 Rust files under `src/`, 135,776 physical lines including tests, and 43 numbered design documents. There were zero merges from rc.3 through A22, with 16 in inherited history. `research/` is ignored by Git and excluded by [Cargo.toml](../Cargo.toml). Removing local comparison trees buys no reduction in the tracked product. The Rust library is hidden, explicitly unstable test and binary plumbing in [lib.rs](../src/lib.rs). That freedom does not extend to serialized data.
- **Corpus.** The [scorecard](../tests/corpus_evaluation.rs) counts three binary signatures and four structured cases (PDF, CSV, TSV, NDJSON) in addition to HTML-file contracts. At rc.4, 147 ratcheted files + 7 inline = 154. At A22, 156 files = 154 ratcheted + 2 frontier. The fresh run gave **161/161**, frontier **0/2**, classification **1.000**, frontier recall **0.271**, original-cohort density **0.523** against a **0.522** floor. The overall 0.456 density has a different denominator. Count the line-one tier, never the filename prefix.
- **A23 follow-up.** The new non-ASCII pair raised the file count to 158 (156 ratchet, 2 frontier). The default and Cronet runs both scored **163/163**, frontier **0/2**, baseline density **0.523**. `frontier_article_linked_result_rows_kept` loses match rows. `frontier_article_member_list_beside_description` loses member names and join dates. Both classify correctly. Recheck their status after rc.5 before scheduling a repair. This is why a successful acquisition and a complete answer need separate tests.
- **Already shipped.** [40](40-oc-lessons-swarm-plan.md) and [41](41-pre-ga-tradeoff-tightening.md) describe plans. The [changelog](../CHANGELOG.md), [schema](../src/schema.rs) and implementation already include `find`, MCP search `budget`, core profile, digest buffer, env proxy and stdin cookie input. Keep [42](42-extract-parser-consolidation.md)'s RawValue, CommonMark, XML and completeness work. Do not budget a second implementation for these.
- **Evidence collected here.** On the pinned Cronet debug build, the corpus test, 7 CLI tests, 5 daemon tests, 6 evidence tests, 3 page-cache tests, 3 search tests, one auth test, one challenge test, 4 parser regressions and 5 library tests passed under isolated conditions. A separate environment variant of the help test failed reproducibly below. The review also ran loopback MCP and retrieval probes. It did not run a full release matrix, native CEF owner-death tests, a fresh fuzz campaign, live provider comparisons or a sealed benchmark.

### Which modules should move first?

| A22 file | Physical lines | Where complexity actually sits |
| --- | ---: | --- |
| [fetch/acquire/mod.rs](../src/fetch/acquire/mod.rs) | 1,900 | `acquire_page_inner` starts at 500 and runs to EOF. Cache, discovery, rendering, classification and writes all affect its next branch |
| [fetch/mod.rs](../src/fetch/mod.rs) | 5,266 | The test module begins at 2,294. Split the page handoff and PDF commit path before considering cosmetic file moves |
| [extract/dom.rs](../src/extract/dom.rs) | 7,927 | Test module at 6,988. Root selection, reusable metrics, pruning and link preservation share node identity |
| [extract/focus.rs](../src/extract/focus.rs) | 8,528 | A long test section starts at 4,712. `focused_projection_with_source` and `apply_find` span roughly 420 and 470 lines respectively |
| [extract/data.rs](../src/extract/data.rs) | 7,295 | Test module at 4,549. JSON, record streams and delimited rows have genuinely different loss and budget semantics |

Line markers locate the relevant code. Counting non-merge commits touching each path over `v1.0.0-rc.3..9f1476c` gives `extract/mod.rs` 26, focus 23, DOM 19, data 17, `fetch/mod.rs` 15 and acquisition 12. Recent extraction churn includes the parser consolidation and the active quality wave. Prioritize where an edit can change an unrelated decision. Moving tests by itself earns no simplification credit.

## 3. The release decision

### G0. Finish the current wave and rebase the evidence

Use [35, part A](35-hillclimb-record-and-sota-comparison.md) as the running record and [36, §§5–6](36-webmainbench-hillclimb-protocol.md) as the acceptance rule. A20 widened the root when footer boxes dominated landmark-free pages, A21 separated layout wrappers from data tables, A22 addressed link-heavy chrome and A23 corrected non-ASCII link measurement. At A23 the recorded **1,497-page dev** climb F1 was 0.7315, published-row F1 0.6848, default F1 0.6431 and tail 120. These are provisional dev results. They cannot establish a full-set milestone or predict the next barrier.

1. Let the current verifier finish the open/fine runs, previous-barrier comparison, Scrapinghub recheck, discount review and subtraction pass. Carry forward the holdout look count. No additional holdout or vault look for this roadmap.
2. Record the actual tag or commit, build ID, features, explicit binary path, archive digest, renderer protocol, fixture tiers, scorecard, three golden hashes and last barrier ID. Diff from rc.4 and from A22. List separately what landed, what was reverted and what remains frontier.
3. Reproduce G1 on that revision. Remove already resolved items from this queue with a link to their tests. Do not move pruning code, change benchmark thresholds or regenerate goldens as part of handoff.
4. Take the evaluator revision from the [companion protocol](45-meta-hillclimb-protocol.md). Where the scorer changed, replay both baselines under it. Report a corrected score separately from gains due to the product. Leave outstanding evaluator work with its current owner.

### G1. Make the release checks reproducible

**G1a. Help snapshot.** [ci-verify.sh](../.buildkite/scripts/ci-verify.sh) exports `PLEB_HOME`. [cli.rs](../src/cli.rs) binds it to `--state-dir`. [contract_golden_snapshots_are_current](../tests/cli_tests/schema.rs) constructs Clap in the test process, so the current environment can appear in rendered help. The helper in [cli_tests/main.rs](../tests/cli_tests/main.rs) isolates child commands only. With one test executable, a private temporary HOME and no home CEF or Keychain, unset → set to the temporary directory → unset gave **pass → stale cli_help.txt → pass**. Schema and tools stayed current. This reproduces the script's environment locally. The status of any remote job is unknown.

- First change the test. Render in a child with a documented, scrubbed set of Clap-bound variables, including `PLEB_HOME`, or construct the snapshot command with identical *empty displayed values* for every bound option. Keep the variable names. Do not change environment variables process-wide during parallel tests, remove hermetic state from CI, or check in a path-dependent golden.
- Run the same test with an unset and two distinct private `PLEB_HOME` values, plus benign proxy and profile overrides. Require identical bytes and no path in the diff. Independently check that a real CLI invocation still honors those overrides. If it fails only under another variable, extend isolation at the same boundary.
- Re-run the script's default and Cronet legs. A golden update is appropriate only for an explicitly reviewed contract change.

**G1b. Wire accounting.** Fresh `pleb mcp --no-daemon --profile <profile>` processes, protocol `2025-11-25`, compact JSON. The largest accepted ID was a string of 1,022 ASCII characters plus quotes. Wire lengths include the newline. The last column accounts for the strict inequality.

| Profile | Tools array | Response, ID 3 | Response, 20-digit ID | Response, 1,024-byte ID | Frozen cap | Usable extra bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| full | 10,357 | 10,402 | 10,421 | **11,425** | < 12,288 | 862 |
| core | 2,162 | 2,207 | 2,226 | **3,230** | < 4,096 | 865 |

[Full schema tests](../tests/cli_tests/schema.rs) already use the 1,022-character string. The [core test](../tests/cli_tests/mcp_and_setup.rs) uses `u64::MAX` and reserializes without the newline. [Archive smoke](../scripts/test-release.sh) checks full at max ID. [Soak](../scripts/soak-daemon-mcp.sh) uses ID 2. Different measurements explain why a report's live figure is a poor spending limit. Extend the full wire assertion to core, exercise both profiles in archive smoke and report the measurement convention. Keep the smaller-ID cases too. Verify the 1,025-byte rejection followed by a valid ping.

**G1c. Typed-error gate (follow-up before E).** [daemon_tests.rs](../tests/daemon_tests.rs) scans eight strings under `src/transport` and `src/daemon`, stopping at the first `#[cfg(test)]` in each file. For example, [http1.rs](../src/transport/http1.rs) has a test-only helper near 669 followed by production code. A zero count is a useful check with limited reach. Add positive and negative scanner fixtures for code after a test-only item, imports, multiline expressions, benign response-body parsing and test messages. Cover the fetch adapter too. Keep typed, executable mapping tests as the primary proof. Do not outlaw ordinary text matching in HTML classification.

### G2. Ask for evidence that matches the claim

| Claim | What to record on the exact release candidate | Failure response |
| --- | --- | --- |
| Three supported builds | Per-target default + Cronet results, clippy, rustdoc, MSRV 1.92, deny and SPDX. Record native versus emulated execution. [Buildkite](../.buildkite/pipeline.yml) declares three queues. The verification script conditionally runs deny and MSRV | A missing required check is unverified. Provision it or supply a separate run before signing off |
| Publishable artifacts | Correlate tag, three SHA-256 values, glibc ≤ 2.34, macOS signing/notarization, archive smoke, formula checksums, package contents and SBOM. [Attestation script](../.buildkite/scripts/release-sign-and-attest.sh) signs blobs and SBOM, and renders the formula conditionally | Verify the actual bundles. Count provenance separately only when a provenance document and verification result exist |
| Native runtime | Distinguish mocked banners, the two ignored [CEF tests](../tests/cef_protocol_tests.rs), and OS-level sandbox evidence. Record explicit staged renderer path, protocol/capability, OS/arch, cold start, hydration and refusal. Cover Linux PDF limits on both architectures | `PLEB_RUN_LIVE_CEF` is forwarded to a container but does not itself run ignored tests. Execute the claimed check on a provisioned target or mark it unverified |
| Long-running health | The [rc.4 report](43-v1-rc4-qualification-report.md) records 2,748 CLI calls and 687 short MCP sessions in 60 seconds. Re-run this baseline and add one persistent session, cancellation cycles, post-drain PID/child counts, open descriptors and RSS samples after warmup | The script checks active requests at the end and prints endpoint RSS. It cannot certify no transient peaks or zombies. Require zero outstanding work after drain, investigate monotonic growth separately |
| Distribution truth | `digest_buffer_page_evidence` and `digest_buffer_meta_compatible` in [cache.rs](../src/fetch/acquire/cache.rs) explicitly exclude CEF and CDP. The CEF exclusion test passed. The rc.4 changelog and [41 §4.1](41-pre-ga-tradeoff-tightening.md) include CEF | Publish a clarification with the current behavior. Keep browser responses out of the buffer. Historical intent does not grant retention permission |

**Decision rule.** Use the latest [qualification guidance](43-v1-rc4-qualification-report.md#5-remaining-step-for-v100-ga) and state the actual installed soak duration, build and incidents. Earlier [foundation goals](29-v1-foundation.md) and a one-minute stress run describe different activities. Do not infer elapsed dogfood time from either. Proceed when the agreed checks on the candidate pass and there are zero unresolved P0/P1 regressions. Examples warranting a hold include changed archived bytes, a new unauthorized side effect, a duplicate challenge attempt, a failed Tier-1 install or a reproducible unbounded process leak. If a binary fix is necessary, isolate it, rerun affected tests and the release matrix on the replacement and restart affected soak observations. A test-only correction needs a fresh green run. A stale planning note, optional cancellation or a large file alone does not justify delaying GA.

## 4. D. Make the first successful read obvious

The current opening promises to unblock 403s, then names Cronet, CEF, CDP, Kitesurf and signing. The [full guide](../README-FULL.md) also introduces a Rust library. Mark that target as private wherever it appears in the opening. The installer already says crates.io lacks Chrome TLS. The problem is the order in which a reader learns that. Keep attribution, privacy, unsupported platforms, release verification and all supported installation routes. Put the first successful read before hooks, provider signup and renderer installation.

**Candidate opening for a later docs change**

> Read a web page from your machine and return just the passage your agent needs. When a cloud fetch gets a 403 or an empty page, pleb can try locally and use an optional browser for JavaScript. It reports challenges and incomplete pages explicitly. Save a local snapshot when you need to verify a citation later.

| Reader's first decision | Proposed route | Check before moving on |
| --- | --- | --- |
| I want the Chrome network stack | Highlight Homebrew on Tier 1 and link the matching prebuilt release. Give source builders the pinned download + Cronet build in the full guide | `pleb status` shows the expected capability. Include Intel Mac's source-only qualification |
| I need a portable source install or offline extraction | Put the default Rust HTTP/1.1 build in its own row. State the prerelease version when the example promises an RC | Run the same offline example on both builds. A missing optional renderer should be understandable |
| I have a page | Start with `pleb fetch https://example.com --focus "Example Domain"`. Use `--find` for an exact check, then outline → pinned sections for multi-part questions | A reader distinguishes an excerpt miss from certified absence, or re-outlines on digest mismatch |
| I have a JavaScript shell, a challenge or no source | Install CEF only for a rendering need. On exit 2 read `block_reason`, stop on a challenge. Use keyless search to find a source when needed | No repeated renderer attempts, implicit provider enrollment or inference that a shell proves absence |
| I want ongoing harness integration | Show setup's default redirect effect, fallback, `--hooks none` and `--remove` together. Explain core versus full and optional provider onboarding | Run setup twice and remove against fake harness homes. Preserve unrelated settings and exercise the decline path |

**Acceptance.** Exercise one fresh prebuilt and one default build in separate temporary homes. Record first command, result, wrong turns and whether a user can undo integration using the opening alone. Check the [documentation tests](../tests/cli_tests/documentation.rs), [README anchors and parity](../tests/cli_tests/cli.rs), setup tests and both `llms` files. Separate any CLI help or skill changes from the first docs edit. This review did not change the shipped copy.

## 5. T. Characterize the decisions before moving them

Keep these tests next to their existing owners. Start with one case for the next change. Extend a table when an axis changes the answer. A full Cartesian product of renderer, URL, cache state, content type, projection and output mode would be expensive and difficult to diagnose.

### Custody, replay and effects

For each test, record the returned outcome **and** origin hits, renderer starts, permitted writes, redirect decisions and whether a subsequent request can reuse bytes. Use a fake clock for freshness and explicit barriers for races. Retain the existing distinctions in [public.rs](../src/fetch/public.rs), [SECURITY.md](../SECURITY.md) and [evidence access](../src/mcp/evidence.rs).

| Boundary and existing tests | Paired cases and expected effects |
| --- | --- |
| [Egress and robots](../tests/transport_tests/egress_and_robots.rs), [public MCP](../tests/cli_tests/mcp_and_setup.rs) | Explicit development URL on ordinary single fetch versus `--public-only`, batch, map, crawl and public evidence. Recheck redirect destinations and cached robots decisions. No browser fallback on restricted paths |
| [Classification](../tests/policy_tests.rs), [acquisition](../src/fetch/acquire/evidence_tests.rs) | Active challenge versus ordinary 429, login wall and unhydrated shell. Challenge wins even when the body also disqualifies storage. Exit 2, correct `block_reason`, one triggering hit and zero further renderer attempts. Preserve allowed ordinary retry behavior |
| [Page cache](../tests/transport_tests/page_cache.rs) | Fresh compatible hit versus stale 304, 304 introducing `no-store`, changed URI and lost revision during refresh. No stale overwrite or resurrection after clear. Only a permitted unconditional retry |
| [Digest replay](../src/fetch/acquire/cache.rs), [daemon](../tests/daemon_tests.rs) | Same request, proxy partition, class and explicit digest versus different digest, bare URL, different selector or disallowed source. Eligible private or Set-Cookie response may be reused in RAM only. Any-hop `no-store` still wins. Expiry, eviction and restart remove reuse |
| [Authenticated sessions](../tests/transport_tests/auth_storage_state.rs), [auth](../tests/auth_tests.rs) | Anonymous request versus pinned storage state or stdin jar. No sharing the anonymous cache, digest buffer or daemon session. Test credential survival on clear and byte-identical vault after failed open. Check diagnostics with synthetic markers only |
| [Auth and search](../tests/auth_and_search_adversarial_tests.rs), [search](../tests/search_tests.rs) | Same-origin versus changed-origin redirect, changed key fingerprint, exhausted versus unknown allowance and forced provider versus auto. Preserve explicit choice, never forward a key on a changed origin, never claim local estimates are provider balances |
| [Evidence](../tests/evidence_tests.rs), [store](../src/evidence/store.rs) | Unsigned public capture versus refusal, read-only versus write-enabled collection, missing versus corrupt versus future schema. Reopen the frozen 0.10 fixture with the origin gone. Compare projection bytes, unit ranges, snippet text and digests across CLI/MCP |

**Three storage answers must remain independent.** Page-cache admission needs reusable freshness and compatible request metadata. Public evidence capture needs admissible provenance and complete custody information even when no freshness exists. The daemon's bounded digest buffer serves explicitly pinned eligible reads only (32 entries, 64 MiB total, 300 s TTL at A22). A value excluded from one may be eligible for another. Never replace these with a shared `cacheable` boolean. A bare URL may use an eligible disk entry, never a digest-buffer lookup.

**Crash consistency.** [Directory operations](../src/evidence/store/directory.rs) and [commit](../src/evidence/store.rs) already publish data before manifest replacement. Add test-only interruptions after sequence advance, blob sync, snapshot sync and manifest replacement, plus delete after manifest update but before unlink. On reopen, either the old membership or the fully published new membership must verify. A skipped sequence is fine. A visible record without its projection is not. Verify members before orphan collection and keep shared blobs while referenced. Repeat after another open to prove repair is idempotent. Test cancellation at this boundary before changing MCP scheduling.

### Errors, agents and runtime

- Use the existing [daemon round trip](../tests/daemon_tests.rs), [backend adapter](../src/fetch/acquire/escalation.rs) and [schema tests](../tests/cli_tests/schema.rs). For every typed cause, test direct and daemon paths where supported, CLI JSON, individual JSONL failures, legacy MCP text and negotiated structured errors. Change the diagnostic string while holding the type fixed. The action must stay the same.
- With a held loopback response, observe client disconnect, daemon count, child ownership, next successful request and exactly which reply lines were written. Existing daemon HTTP and mock-CEF disconnect tests passed here. A daemon test cannot establish MCP behavior.
- Keep data-plane tests deterministic. Run native checks separately with an explicitly staged binary and isolated HOME. The ignored cold-start test has a home fallback. Set the override explicitly, keep `PLEB_NO_HOME_CEF=1`, and fail setup if the staged path is missing. A skipped renderer is never a successful sandbox test.

## 6. E. Give each failure one meaning before advertising more detail

Follow [TransportErrorKind](../src/transport/mod.rs) → [map_backend_error](../src/fetch/acquire/escalation.rs) → [FetchError](../src/fetch/mod.rs) → [CLI](../src/cli_output.rs), [batch](../src/fetch/batch.rs) and [MCP](../src/mcp/mod.rs). The general claim that transport errors all become exit 1 misses the downcasts and special cases.

| Cause at the adapter | Current typical single-fetch result | Preserve or investigate |
| --- | --- | --- |
| Typed challenge with context | `challenge`, exit 2, block reason | Terminal. A bare enum tag cannot reconstruct the URL, status and reason |
| Timeout / network | `timeout` or `transport`, exit 7 | Keep the cause and the internal retryability flag distinct. Exit 7 alone grants no automatic retry |
| Body limit / digest mismatch | `response_too_large` / `digest_mismatch`, exit 8 | State the limit or refresh the pinned outline. Do not retry unchanged input |
| Renderer protocol or startup failure | Backend-specific unavailable, exit 8 on mapped paths | Test daemon skew separately. Generic `map_transport_error` passes `CefUnavailable` as its protocol mapper. Verify the originating backend before giving rebuild advice |
| Invalid selector, blocked redirect, canceled operation, load failure reaching the generic arm | `transport`, usually exit 1 | Preserve typed cause before formatting. The current generic connectivity hint can recommend the wrong next step |
| Public capture refusal | Wrapped transport error before evidence-specific conversion | Preserve the evidence refusal vocabulary and sanitization. Do not flatten it to network failure |

**First commit.** Add the T table and include 404, unsupported type, ordinary throttling and authenticated login hints as controls. Assert mixed-batch exit 4, per-record exits, one default-budget JSONL record per accepted input including omitted records, and SIGINT 130 separately. Structured MCP deliberately removes `exit_code`. Older text responses and batch records have their own shapes.

**Second commit.** Keep `error_kinds!` and the existing schema vocabulary. Compute cause, permitted recovery and retry decision from types at the last layer that still knows the backend. Preserve sanitization in authenticated and public paths. Let formatters supply presentation only. Remove duplicated decisions, leave truly untyped internal failures without invented causes and compare old rendered fixtures. An intentional hint correction gets its own test and diff.

**W follow-up.** If two errors sharing `transport` still require different agent actions, trial an optional `transport_kind` on eligible output envelopes in a minor. Use a small stable mapping reviewed for callers, e.g. `invalid_selector` versus `redirect_blocked`. Preserve `kind`, `block_reason`, existing exits, required keys, strict inputs and version negotiation. Update [schema.rs](../src/schema.rs), exact-key assertions, batch omission cases, goldens, docs and old-reader tests together. Reject it if a consumer still needs message parsing or if exposing a private IPC enum would freeze implementation details.

## 7. H, R and A. Reduce coupling in reversible steps

### H1. Move values to their owners

These are Rust module dependencies inside one crate. An arrow means “uses”. Several are legitimate uses of shared facts. The useful unit of work is a specific reverse edge removed.

| Existing path | Smallest change | Completion check |
| --- | --- | --- |
| [policy/cache.rs](../src/policy/cache.rs) and [page_cache.rs](../src/policy/page_cache.rs) → fetch for SHA-256 and `ContentOutcome` | Move the digest operation to a small private helper. Move the serialized outcome to the document contract. Re-export through fetch while callers migrate | No production `policy → fetch` dependency for these values. Old keys, digests and snake-case outcomes unchanged |
| Page cache → DOM `LinkPriority`, extraction → fetch `ProjectionUnitStart` | Own link ranking with navigation data and unit starts with projection metadata. Preserve the tuple representation and serde defaults for old records | Old mirror link navigation, OpenAPI unit headings and citation positioning round-trip |
| [data.rs](../src/extract/data.rs) → search for `civil_from_days`, [http1.rs](../src/transport/http1.rs) → context for `SearchRedirectError` | Move calendar arithmetic only when editing both consumers. Put redirect errors with the operation enforcing the origin constraint | UTC month boundaries, epoch annotations and same-origin search tests remain green |
| [classify.rs](../src/policy/classify.rs) → DOM parsing and transport diagnostics, DOM → URL policy | Keep classification over borrowed input and reuse `ParsedHtml`. Share the existing pure URL predicates at a lower level if needed | Same challenge and login inverses, same parsed-tree reuse. No second parse or copied safety predicate |

Do not count test imports as production cycles. For example, the `FetchError` reference in the classifier's test section differs from the live dependencies in page cache. Keep [robots](../src/policy/robots.rs) transport I/O separate from its parser if it impedes tests. Avoid a new catch-all `common` module, a multi-crate migration or an interface for every type.

### H2. Split observations from storage policy

[HttpCacheEvidence](../src/transport/mod.rs) captures bounded headers, tracks ephemeral facts and also calls [page-cache policy](../src/policy/page_cache.rs) while folding hops. Simply relocating the struct would leave the decisions intertwined.

1. Characterize `capture_header`, `merge_hop`, `record_refusal`, `classify_single_hop_refusal`, `classify_hop_evidence_refusal` and `explicit_hop_deadline_unix`. Extend the existing monotonic merge test with fixed receipt times and three-hop chains. Include combined Set-Cookie + no-store, invalid directives, clipped headers, missing dates, differing validators and final 304.
2. Put bounded header observations and the pure per-hop reduction in a private module with no filesystem, renderer or fetch dependencies. Supply time explicitly. Retain the **ordered** first refusal, OR for cookie use and no-store, AND for completeness and public attestation, earliest applicable prior deadline, final validators and redirect order. Keep cookie contents out. A serde round trip must never manufacture in-process public-egress verification.
3. Let the page cache own expiry, generation and revision checks, evidence own capture refusal, and the digest buffer own replay eligibility. Keep the early hop decision available to both HTTP backends before following a redirect. Preserve definitive challenge precedence in header and body paths. No policy that runs only after the full chain can replace a required early stop.
4. Migrate one consumer at a time. Compare old/new decisions on the same in-memory observations, then delete the old implementation. No duplicated network calls. Pass cache, evidence, direct/daemon, legacy serde and challenge tests. Stop when transport has no dependency on the page-cache store for these decisions. Leave shared URL and classification rules explicit.

### R. Encapsulate renderer capabilities without hiding policy

[RuntimeContext](../src/context.rs) already owns lazy clients, `cef_usable`, `configured_cdp_url` and `cdp_renderer`. [MCP status](../src/mcp/mod.rs) probes the override directly. [CLI status](../src/main.rs) and [setup reporting](../src/skill_setup_command.rs) also know concrete probes. Separate **installed/protocol-compatible**, **usable with these runtime settings**, and **allowed for this request**. An installed renderer can be unusable under a proxy and forbidden for evidence.

- Start with one side-effect-free status projection accepting state path and explicit override. Use it for CLI, setup and MCP. Preserve sanitized CDP display and distinguish missing, mismatch and ready. Status must work without starting a browser or constructing a fetch context that creates state.
- Move direct CEF execution behind a narrow operation. Move proxy checks and rebuild advice to one owner. Make the concrete field private once production call sites and tests use the new boundary. Keep daemon ownership in the daemon. Preserve passive CDP attach as a separate, read-only operation.
- Narrow `site_cache`, `page_cache`, `robots` and public config access only as their users migrate. A getter returning the whole mutable service achieves little. Test missing executable, bad protocol, unsupported proxy, explicit override, public-only, authenticated and ordinary auto cases. Require identical status keys and zero launches during probes.

### A1. Pull selection out of execution

[acquire_page](../src/fetch/acquire/mod.rs) takes 17 arguments including context. It computes the effective selector for digest storage, calls an 18-argument inner function that resolves the selector again, then conditionally stores the result. Inside, a compatible fresh entry suppresses a learned strategy, `SiteCacheEntry::applies_to_source` can suppress a learned CEF hint for Markdown discovery, and [plan_strategy](../src/policy/mod.rs) resolves explicit rules and availability. These are three related decisions made with different data.

1. Keep `PublicFetchRequest` validation. Build an immutable per-attempt input from validated options, `AcquisitionMode`, URL/rules, effective selector, accept class, pin and resource limits. Make explicit which values are derived. Separate request authority from a static reveal probe and from the result selected for return. No global bag of optional fields.
2. Keep I/O outside the decision. Supply a summary of compatible fresh/stale state, redirect history availability, learned preference, renderer eligibility and clock. Return the next allowed step and any fallback restriction. Keep the existing renderer plan. Convert learned strings to internal preferences at the [site-cache boundary](../src/policy/cache.rs), retaining legacy `reqwest` normalization, expiration, unknown-value handling and serialized strategy names.
3. Test precedence in pairs. A fresh compatible representation beats a learned browser hint. An explicit rule still wins where permitted. A new discovery key cannot inherit a sibling's CEF requirement. `--source literal` cannot replay a mirror. `--no-cache` bypasses representation reuse without erasing independent site knowledge. A static probe failing the pin cannot renew the wrong bytes. Authenticated, public and ordinary paths retain their distinct renderer choices.
4. Extract one branch at a time, starting with selection, then revalidation, then escalation. Leave [raw/forge, feed and mirror resolution](../src/fetch/acquire/source.rs) distinct where their terminal behavior differs. Use an in-memory test trace of choices, effects and remaining budget to prove parity. Do not send traces outside the test or add runtime logging.

### A2. Keep representation, projection and effects separate

[AcquiredPage](../src/fetch/mod.rs) already splits through `into_handoff` into [AcquiredRepresentation](../src/fetch/representation.rs) and `AcquiredPageDetails`. Build on that seam. `content_outcome` appears on both sides, the final URL exists as text and a parsed URL, and a pending PDF cache write travels with bytes also used for projection.

| Owner | Keep there | Remove from its responsibilities |
| --- | --- | --- |
| Selected representation | Exact raw bytes and digest, requested/final/representation URLs, MIME, status, strategy, recipe and outcome | Live renderer handles, mutable cache access |
| Transient extraction inputs | Parsed DOM reuse, decode provenance, base URL, AX tree, reveal metadata, navigational links and imperative tools where needed | Persistent admission and duplicate mutable outcome |
| Acquisition caller | Cache generation, stale revision, pending PDF action and site learning | Mutating a stored projection during replay |

Move the deferred write first. On PDF success commit with the worker's actual outcome. On failure evict only the matching stale revision. Cancellation must not publish a partial result or evict a newer entry. Then remove duplicated fields one at a time. Compare live and offline recipe projection for raw code, negotiated and mirrored Markdown, HTML, OpenAPI, PDF and lossy text. Prove one parse, unchanged digest and links, no unconditional body clone, and identical frozen evidence bytes. Revert a slice if it merely moves the same booleans across a larger interface.

## 8. L. Host reliability needs two different tests

### L0. Who owns the process?

| Event | Existing mechanism | Missing observation |
| --- | --- | --- |
| MCP client loses its daemon socket | [Server](../src/daemon/server.rs) races HTTP and CEF work against client disconnect. Active and slot guards release work | With two clients, remove one during startup and mid-render. The other's request finishes and the shared daemon stays healthy |
| Direct renderer future dropped, timeout or ordinary shutdown | [CefRenderer](../src/transport/cef.rs) uses a separate process group, `KillOnDrop`, an idle child and a short graceful close before kill and wait | Record startup, active render and idle reuse separately. Confirm all owned helpers terminate, then run another render |
| Actual renderer owner receives SIGKILL | Rust destructors cannot run. [Native loop](../cef/renderer_core.h) reads stdin between calls to `render_url_v6`. EOF may already terminate an idle renderer | Measure time to exit and surviving descendants on macOS and Linux. Test direct MCP death and daemon death separately. **An indefinite orphan is unproven** |
| PDF client cancels | [PDF supervisor](../src/extract/pdf.rs) owns the permit through child termination and reap | Show a later job gets the permit only after cleanup, including timeout and worker failure |

Use a test-owned helper tree with a ready signal and a blocking step before native trials. Run each phase with a finite observation deadline, record process identities, and always clean the test tree. Never target an ambient daemon, a borrowed CDP browser or an unrelated process group. A surviving shared daemon after one client exits is expected. Classify bounded drain separately from leaked or stuck work.

If a leak reproduces, start with an ownership channel whose write end belongs only to the actual owner and whose closure is observed independently of a busy render. Check inherited descriptors, startup races, helper cleanup and normal shutdown. Compare with a platform-specific parent-death facility only if needed. A single Linux signal cannot establish macOS parity or descendant cleanup. Require a second successful session and the native checks from G2 before landing any CEF change. If the existing behavior is bounded and acceptable, keep the regression test and stop.

### L1. Read control messages while a tool runs

**Observed.** [serve_io](../src/mcp/mod.rs) reads a frame, skips notifications and awaits dispatch before reading again. On `mcp --no-daemon` with `2025-11-25`, initialize and send `notifications/initialized`. Start literal `pleb_fetch` ID 2 against a loopback origin. Once the origin confirms the request, hold its response, send `notifications/cancelled` with `requestId: 2` and a ping with ID 3. No response arrived during a 500 ms observation window. Releasing the origin produced a successful ID 2 with the body, then ID 3. The ordering is the defect to test. The 500 ms window was a diagnostic choice.

**Design in increments.** Cancellation is optional in the [oldest supported MCP revision](https://modelcontextprotocol.io/specification/2024-11-05/basic/utilities/cancellation) and [2025-11-25](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/cancellation). Preserve initialization, version negotiation and legacy response shapes. Keep ordinary tool work serial initially.

1. Give one reader ownership of the partially read frame. Never discard bytes by repeatedly canceling a partially completed read. Keep the 4 MiB line limit and parse-error recovery. Give one writer ownership of complete JSON lines. Limit any queued data by count **and** bytes. Document the overload outcome and prove a full work queue cannot prevent handling control messages.
2. Associate the active call with the exact JSON ID and its session. Numeric 2 and string "2" differ. Service pings while waiting. On a valid cancel that wins before completion, stop the read, release resources and suppress its result. Ignore unknown, late, duplicate or malformed cancellation. Do not cancel initialization. Ensure only one of completion and cancellation wins.
3. Preserve piped clients. [Soak](../scripts/soak-daemon-mcp.sh) and [task evaluation](../bench/task_eval/evaluate.py) write multiple frames and close stdin while expecting replies. Drain accepted requests on ordinary input EOF within a bound. Handle broken stdout, explicit cancellation and owner death separately. Exercise a partial line, oversized line, slow writer, ping, queued request and subsequent valid call.
4. Prove cancellation down to the effect. Drop daemon I/O to trigger disconnect, exercise direct Cronet and HTTP/1.1, close owned browser work, drain PDF supervision, stop queued batch/crawl work, and test search before reservation and after provider dispatch. Preserve incurred credit accounting. `spawn_blocking` work and committed writes require explicit ownership. Once a capture or delete has crossed the commit boundary, let it finish consistently. Never report a rollback that did not occur.
5. Only then consider an **opt-in** overall deadline in W. The CLI already has network, CEF and CDP timeouts, search has per-hop constraints and the daemon has its own I/O limits. If needed, pass an absolute deadline with remaining time through queue, retry, render and projection. Use the lesser of remaining time and existing stage limits. Preserve defaults, distinguish timeout from cancellation and keep cleanup bounded separately.

**Acceptance.** Repeat the held-origin case with the daemon enabled and disabled. The ping completes before the origin is released. A canceled read cannot publish a late result or trigger another acquisition. A second request succeeds. Active work returns to baseline. Test four supported revisions, both profiles, ID reuse after completion, ordinary EOF and cancellation racing a successful reply. Exercise an independent client throughout. Retain MCP wire caps, input validation and [CDP teardown/event order](../tests/transport_tests/cdp.rs).

## 9. Test maintenance without losing behavioral coverage

**Placement in the queue.** Measure at G0. Start mechanical work after G2, ahead of new T fixtures in the same test target. G1 must be green before consolidating wire checks or caching any schema. Keep time-sensitive edits out of H2 and L0 while those behaviors are changing. The first pass preserves every distinct case. This stream can stop at any row. It does not gate a production fix.

The accompanying static test audit at A22 estimated **79,614 lines inside test functions**. A recount of Rust test attributes confirms **1,146 declarations in 97 files** (591 under `src`, 555 under `tests`, including conditional and ignored cases). Platform and feature selection control which declarations run. The seven cleanup candidates total **452–622 net lines** by estimate, well below 1% of that test-body count. The main benefit is one place to maintain test setup. Wholesale test deletion has no case here.

| Order | Candidate and location at A22 | Estimated net lines removed | What must stay independently observable |
| --- | --- | ---: | --- |
| **S1a** | In [fetch unit tests](../src/fetch/mod.rs), around 3330 and peers, replace 18 repeated path constructions and manual cleanup with a test-only RAII owner. In [PDF/data](../tests/extract_tests/pdf_and_data.rs) replace `HermeticStateDir` with [common::TempStateDir](../tests/common/mod.rs) | 100–135 | Per-process sequence, 0700 creation, short socket paths, parallel isolation and cleanup on panic. Library tests must not depend on integration binaries |
| **S1b** | Extract only first-request-line path parsing for the ~19 matching [integration cases](../tests/fetch_tests.rs) around 858 and 13 [library cases](../src/fetch/mod.rs) around 2513. One small helper per target | 100–115 | Route and query handling, existing fallback for a missing path, each server's hit counts, timing, framing and disconnect behavior |
| **S1c** | Share text and image-only PDF fixture builders between [MCP/CEF](../tests/mcp_and_cef_tests.rs) and [PDF/data](../tests/extract_tests/pdf_and_data.rs). Use `common::build_minimal_text_pdf` and share assembly with optional trailer | 55–80 | Page order, text escaping, image dimensions where relevant, valid offsets, encryption/trailer variants and watchdog cases. Leave the library PDF engine's fixtures separate |
| **S2a** | Remove subset checks around [mcp_and_setup.rs:180–212](../tests/cli_tests/mcp_and_setup.rs) only after verifying [schema.rs:1179–1340](../tests/cli_tests/schema.rs) owns the array cap, lack of output schema and coverage of all descriptions | 25–32 | Real initialized session, seven-tool order, ping, fetch, diagnostics, status, core restrictions and G1 max-ID wire tests. Keep explicit required names if no other test catches their disappearance |
| **S2b** | Share the list of at least 29 common README-FULL and llms-full requirements in [cli.rs:1044–1156](../tests/cli_tests/cli.rs) | 17–25 | File-specific assertions, command examples, links, retired names, flag/env parity and skill parity. Review competitor-name copy requirements separately |
| **S4a** | Factor the stale listener, reply, shutdown and relaunch scaffolding in [daemon_tests.rs:381,843](../tests/daemon_tests.rs) | 45–60 | Both named restart cases, different lock expectations, build-ID skew versus protocol skew and no duplicate upstream action |
| **S4b** | Factor option construction, fence closure, re-extraction without links and payload assertions in [focus.rs:7358–8528](../src/extract/focus.rs). Name cases by behavior | 110–175 | Independent find/offset, quote, list, code, frontmatter and tight-budget counterexamples. Keep failure output tied to the exact input |

**S3 fits between S2 and S4.** Measure each change separately from the line estimates.

1. In [schema tests](../tests/cli_tests/schema.rs) cache immutable `schema_catalog()` and `evidence_schema()` values per process with `OnceLock`. Clone only where a test mutates the value. Never cache the independent launches proving offline determinism or feeding the golden comparison. Exclude environment-sensitive cases. Estimate 8–10 launches avoided.
2. In [the installation test](../tests/cli_tests/cli.rs) around 2585 compare installed bytes directly with the canonical skill file. Keep the separate print parity test around 1271. Estimate one launch avoided.
3. In [credit_budgets_route_around_exhausted_and_unknown_providers](../tests/search_tests.rs) age only Brave's `last_used_epoch_ms` in the fixture, preserving exhaustion and key identity. Remove the 1.2 s wait under `ENV_LOCK` only when the ignore path would fail if ranking were wrong. Retain `brave_burst_spillover_and_intent_routing`.
4. In [redirect_hop_freshness_bounds_and_stale_redirect_origin_revalidation](../tests/transport_tests/page_cache.rs) keep the real wait until a controlled clock advances **during acquisition** and again before revalidation. Pausing Tokio alone does not advance Unix timestamps. Keep the slow final response, original-URL rediscovery and newer body assertions. Potential 1.2–2.2 s saved. Skip this change if it requires a broad runtime clock abstraction.

**How to verify the savings.** Record compiler, feature set, target, concurrency and binary revision. Compare a clean build, warm no-change run and a representative single-file rebuild separately. Alternate before/after runs under the same load, report median, range, process count and actual elapsed time. The estimates of **9–11 fewer launches and 2.4–3.4 s of aggregate waits** cannot be added to predict elapsed time under parallel execution. Keep [the optional verify profile](../.config/nextest.toml) distinct from the standard Cargo gates.

Compare the named test inventory and assert equivalent failures with a disposable test mutation per changed family, e.g. an empty descriptor, a dropped query component, a bad PDF trailer, a missed restart or one removed code payload. Discard the mutation before shipping. No modified-suite timings or mutation results are claimed here. Reject any cleanup that masks a case, changes test isolation or makes the responsible assertion difficult to find.

## 10. Q. Extraction, retrieval and performance

### Use the same judge for both builds

The [evaluation protocol adopted after this snapshot](45-meta-hillclimb-protocol.md) supplies the dependency order for quality claims. Follow its ledger before starting a new experiment.

1. **Validate the scorer.** Require identical task IDs, scorer, tokenizer, inputs and budgets on both sides. Reject critical corruptions such as a correct number assigned to the wrong engine, unit or release. Accept valid equivalent renderings. Discard partial comparisons. Keep real failures and timeouts in the denominator.
2. **Catch silent losses.** Start with the nested-ledger and bare-body paragraph wrappers in [wave 2](45-meta-hillclimb-protocol.md#wave-2--find-silent-losses). Compare article and clean output, retained facts, links and hierarchy. Add the two frontier lists if still unsolved.
3. **Measure complete journeys.** Score supported answers and correct unavailability separately at 1,200, 2,000 and 4,000 emitted tokens. Keep shipped defaults separate from explicit caps. Count failed attempts, recovery calls and actual origin requests. Use independent answer and citation review for completion claims.
4. **Optimize only after validation.** Vary one decision at a time, preserve the custody and evidence vetoes, record rejected attempts and check transfer on fresh cases. Revisit accepted gains three waves later. The diagnostics below predate this protocol and cannot establish an efficacy gain by themselves.

### Measure the user's task separately from document fidelity

A22, isolated fixture server, explicit Cronet debug binary, `python3 -S bench/task_eval/retrieval.py --pleb-bin <binary>`. The fallback counter is `ceil(UTF-8 bytes / 4)` per visible response. Totals below estimate response volume for the whole row. The second experiment reused the harness cases with the actual literal parameter.

| Experiment | Passed the original check | Estimated total | Interpretation |
| --- | ---: | ---: | --- |
| Original anchored focus | 9/9 | 9,364 | Preserve this behavior when tuning longer questions |
| Full natural-language question | 7/9 | 13,724 | Inspect Rust mutex poison recovery and RFC 9421 signature-base rules first |
| Outline then preselected pinned sections | 9/9 | 9,660 | Good recovery path with known headings. The harness supplies selectors, so it cannot prove blind navigation |
| Focus absence, CLI / MCP | 6/6 each | 5,667 / 6,178 | Tests warning and `focus_outcome` |
| Find absence, CLI / MCP | 6/6 each | 1,059 / 1,428 | Exact missing string, zero matches, complete and certified |
| Focus presence, CLI / MCP | 6/6 each | 2,403 / 2,645 | Preserves evidence under a contextual query |
| Find presence, CLI / MCP | 6/6 each | 2,399 / 2,692 | Exact string, positive count, complete and no absence certificate |

[retrieval.py](../bench/task_eval/retrieval.py) uses `--focus` and `focus=` even for its absent/present rows. To reproduce the extra rows, zip `ABSENT` with `PRESENT`, retain the same fixture URL and send the missing or present literal alone to `run_pleb(..., ["--find", literal])` and `run_pleb_mcp_fetch(..., {"url": url, "find": literal})`. Require success and inspect `find_result` as above. This small comparison supports choosing the right tool for an exact question. Different query inputs prevent a blanket efficiency claim.

**Next experiment after handoff.** Re-run the same cases on the final rc.5 ranking code first. If a miss has already been fixed, keep it as a regression example. Check that query normalization preserves quoted identifiers, negations, words such as “must” and “may” in exact searches, and non-English text. Add named `find` rows to the harness, including incomplete and lossy sources that must refuse certification. On the two missed questions, record required passages, heading ranks, pruning reason, byte cap and any lost exception. Compare a short anchor, original question, revised ranking and blind outline navigation on the same bytes. Evaluate on fresh paraphrases and distractors as well as the two misses. Keep the 9/9 anchored and guided baselines, zero newly false absence or injected answers, and publish token differences with the tokenizer. Stop if an apparent gain requires hardcoded phrases, larger defaults or sacrificing caveats.

### Separate safe refactors from new heuristics

| Slice | Work order | Reject the change if |
| --- | --- | --- |
| Focus | First isolate visible-text ↔ source spans and literal matching. Then separate BM25 selection from window packing. Keep the shared [CommonMark helpers](../src/extract/cmark.rs) | Offset, snippet bytes, Unicode alignment, CR-only lines, fence reopening, link targets, heading descendants or unfinished-source wording change during a refactor |
| DOM | After the current barrier, isolate metrics, root selection and pruning in that order. Keep node IDs and one parsed tree. Retain the [node visit ratio](../tests/extract_tests.rs) ≤ 12 for 10× input. Pair linked result/member lists with true archive navigation and non-ASCII inverses | Retained content drops, the branch needs site prose, or a second traversal changes scaling. Keep [UI gates](../src/extract/ui_gates.rs) and concealed-content tests independent |
| Data | Separate JSON array distillation from NDJSON streams and delimited projection. Share row scoring or bounded packing only where outputs agree | Verbatim numbers, malformed-row accounting, quoted delimiters, row order, truncation or the distinction between records and synthetic annotations changes |
| Other formats | Hold [XML](../src/extract/xml.rs), feed, transcript, OpenAPI and PDF parsers steady. Extend only on a reproducer | Page/unit attribution, missing transcript signals, scan-only outcomes, external worker bounds or archived replay regress |
| Throughput | For cold and warm reads record origin hits, parses, bytes copied, output size, p50/p95 time and peak RSS. Exercise a wide code line, deep HTML, large JSON, a PDF and a capped batch. Double input sizes on the same host | A speedup comes from dropping content, skipping validation, growing temporary buffers without a bound or shifting work to a later request |

For new extraction behavior use [AGENTS.md](../AGENTS.md) fixture first, verify the frontier failure, add the inverse, fix the structural mechanism and promote. Use [36 §5](36-webmainbench-hillclimb-protocol.md) for eligible climbs. A normal climb needs a positive paired lower bound, recall delta ≥ −0.005, tail review, no published-row drop and default delta ≥ −0.002, plus the other gates. Respect separate structure, repair and subtraction rules. Keep H6 shelved absent independent task evidence. For a pure refactor aim for byte equality on locked fixtures and compare representative dev outputs. Do not use a score improvement to waive unexplained drift.

At the barrier require the existing holdout gain rule (at least half the dev gain with positive lower bound), Scrapinghub loss ≤ 0.005, open structure losses ≤ 0.01 and holdout tail growth ≤ 5. Follow the verifier's discount review and rollback order. Keep vault use limited to milestone claims. [37](37-goodhart-risks-blind-spots-and-automated-climbing.md) suggests measuring risk versus coverage before tuning thresholds. Count lost required passages among results labeled complete, plus the proportion for which a usable result is returned. A higher success rate obtained by declaring more pages incomplete should be visible.

### Give fuzzing semantic checks

The [seven fuzz entry points](../fuzz/fuzz_targets/) complement [deterministic parser regressions](../tests/extract_tests/parser_fuzz_regression.rs). The rc.4 report records 410,268 executions over 95 seconds and a bare-CR defect found during qualification. Those are campaign facts. A parser can return the wrong answer without panicking.

1. For accepted citation handles, format and parse again, checking semantic equality. Resolve generated slices against known UTF-8 units, check exact bytes and reject invalid boundaries. [fuzz_citation_and_cache](../fuzz/fuzz_targets/fuzz_citation_and_cache.rs) currently parses citations and exercises outline/focus. Its name alone supplies no cache invariant.
2. For multi-hop observations, adding a later clean hop may never clear earlier no-store, cookie use or incompleteness. Restrict the oracle to monotonic fields. Reordering hops can legitimately change the first refusal and final validators.
3. For [completeness](../src/extract/mod.rs), add one loss reason at a time to a controlled zero-match case. A newly incomplete source cannot gain `certified_absent`. Keep metadata and text consistent after late finalization. Do not equate a clipped displayed excerpt with an incomplete source scan.
4. For classification use generated, labeled positive/inverse pairs with fixed headers and known clean wrappers. Arbitrary HTML has no independent ground truth. Keep resource ceilings, minimize every failure and add it to the deterministic suite before fixing the implementation.

## 11. W. Spend the remaining interface budget on decisions

**Copy trial, separate from schema expansion.** The [full catalog golden](../tests/golden/mcp_tools_list.json) has 27 fetch and 19 extract properties. The descriptions exist. A label such as “Known term.” says little about when to use it. [description_summary](../src/schema.rs) emits the first paragraph from the typed input. Edit that source in [document arguments](../src/arguments/document.rs), [fetch arguments](../src/arguments/fetch.rs) and [MCP planning](../src/mcp/plan.rs). Core also has its own tool summaries.

| Location | Proposed first paragraph |
| --- | --- |
| Fetch and extract `focus` | Rank passages using short anchors. |
| Fetch and extract `find` | Check a literal phrase. Trust absence only if certified_absent. |
| Fetch `expected_sha256` | Pin the acquired_sha256 from your outline. |
| Full search | Find sources and return ranked snippets. Fetch for exact passages. |
| Evidence | Read saved citations. Capture and delete require write access. |
| Evidence `right` | Match the left operand type. |

Substituting only those strings in memory into the compact golden added 272 bytes. Projected max-ID full wire **11,697 B**, core **3,319 B** if it inherits only the fetch property changes. The evidence descriptor rises **1,460 → 1,524 B**, just **12 B** under its independent ≤ 1,536 B limit. Shorten that text first if more guidance is needed. Verify emitted bytes after generation. No shipped descriptor was changed.

Run paired tasks for source discovery, a missing exact literal, a section retry after digest mismatch, and read-only evidence. Record first tool/option chosen, unnecessary requests, output volume, correct citation and false claims. Keep an edit only if it resolves confusion while retaining both profile limits and the evidence sublimit. Do not add a tool, widen the cap or drop an annotation for copy. Update generated references and review help, schema and catalog diffs independently.

**Search and exploration.** Keep [ranking and fusion](../src/search/mod.rs), [credit policy](../src/search/budget.rs) and [reservations](../src/search/state.rs) separate. Use stub providers and a fixed month boundary. Check a hung first provider, empty unmetered versus paid results, exhausted and unknown credits, `free-only`, explicit choice and federated partial responses. Measure attempted calls, duplicates, first usable source, total latency and recovery after cancellation. For [batch](../src/fetch/batch.rs), [crawl and map](../src/crawl.rs), record distinct pages, attempts, redirects, failed robots checks and bytes under the same budgets. Never optimize these paths by broadening egress, spending credits during tests or skipping per-item failure records.

**Peer framing.** Replace comparative grades with experiments. [35](35-hillclimb-record-and-sota-comparison.md) provides historical context. It cannot establish present-day superiority.

| Comparison | Fair unit and next evidence |
| --- | --- |
| Small CLI or focused systems tool | From an empty install to a verified answer, count wrong commands, help reads, startup latency and upgrade breakage. Compare only shared tasks |
| Hosted reader or scrape service | Same permitted public tasks and scoring rules. Separate usable content, honest refusal, false usability, time, bytes leaving the machine and cost. Keep private pages out |
| Browser automation | Report static, optional local rendering and attached browser separately. Never score excluded challenge handling as a feature target |
| Extractors and search APIs | Use paired inputs, identical scope, tokenizer, date and confidence intervals. Grade search on authoritative supporting passages and requests consumed, independently of extraction F1 |

No fresh competitor ranking follows from this review. Use offline tasks first. Any future live comparison needs its own frozen task list, public-data handling, cost limits and decision it could change. Defer a new MCP revision, static docs indexing, learned scoring, new renderers and an SDK to their own proposals if a measured need survives. Do not reopen challenge evasion or relax custody.

## 12. How to land each iteration

1. **Name the decision and the invariant.** One issue, one observer, one expected improvement and one inverse. State whether it changes behavior, moves code, strengthens proof or changes a public contract. Pin the base and compare against it.
2. **Prove the test can distinguish the outcomes.** Use a failing reproducer for a defect or paired characterization for a refactor. For release-only drift use the real environment, for cancellation a held origin, for durability an interrupted writer, for extraction the frontier protocol. Never teach the test to accept a new result in the refactor commit.
3. **Make one reversible change.** Keep a compiling linear history on `main`. Follow the [repository tiers](../AGENTS.md) and [wave protocol](02-swarm-hillclimb-protocol.md) when triggered. A cross-seam capability needs its own approved scope and compiling shared signatures before disjoint slices. Keep one editor per shared hub. Serialize tests and production edits that share a file. No overlapping cleanup of `focus.rs` with a ranking change, or restart-test refactor with a lifecycle fix.
4. **Run focused checks, then close the wave.** Use `~/.local/bin/cargo`, the external target or repository symlink, and the test helper's private `/tmp/pleb-t-<pid>-<seq>` directories (0700). Set `PLEB_NO_HOME_CEF=1` and `PLEB_NO_KEYCHAIN=1`. Use `env!("CARGO_BIN_EXE_pleb")` for daemon auto-spawn. Preserve developer state, avoid ambient providers and use the explicit built binary for measurements.
5. **Publish the outcome.** Record revision, before/after, skipped checks, fixture and wire deltas, timings, remaining risks and the next decision. Revert only the failing slice. Delete superseded paths, debug traces and temporary compatibility shims once equivalence is established. Follow repository push and host sync rules for code, skill and CEF changes.

| Iteration | Fastest useful check before the common gates |
| --- | --- |
| G1, D, W | `--test cli_tests` filtered to `contract_golden_snapshots_are_current`, `tools_list_matches_catalog_properties_without_privileged_or_future_inputs`, `mcp_core_profile`, `documentation::` and setup cases. Run archive smoke separately |
| E, H, A | Library mapping, hop and acquisition tests, then `page_cache_tests`, `policy_tests`, `egress_and_robots_tests`, `daemon_tests`, `evidence_tests` and the changed auth or search targets |
| R, L | `cef_protocol_tests`, `mcp_and_cef_tests`, `cdp_tests`, `daemon_tests`, `pdf_and_data_tests`, then explicitly provisioned live checks and persistent-session soak |
| S, Q | Changed test target and counterexamples first, then `parser_fuzz_regression_tests`, `corpus_evaluation -- --nocapture`, offline retrieval and the applicable [benchmark gate](36-webmainbench-hillclimb-protocol.md) |

**Common close for implementation waves.** Run `~/.local/bin/cargo fmt --check`, clippy with `--all-targets --locked -- -D warnings` in both feature modes, and `~/.local/bin/cargo test --locked` with and without `--features cronet`. Require full ratchet including inline cases, original cohort density ≥ 0.522, zero untyped error matches, documentation parity and reviewed golden changes. Use the full platform and artifact checks in G2 for a release. A successful targeted run is evidence for the slice only. Use the release build and its checksum for the installed soak.

**Stop condition.** Ship a verified improvement when the named failure disappears or the old dependency is gone and the counterexamples still distinguish correct behavior. If a proposed split adds forwarding layers, a test shortcut weakens its oracle, or a benchmark win fails to improve a supported task, stop that line of work. Judge the release by the observable result for callers.
